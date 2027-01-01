use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::smart::pl0::{eval_pl0_mask, validate_and_sort_composites};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SegmentationType {
    Deterministic,
    Probabilistic,
}

/// Normative SMART v0.1.0-rc `segmentation_keys.json` / `segmentation_keys_<short_id>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentationKeys {
    #[serde(rename = "type")]
    pub seg_type: SegmentationType,
    /// Integer string ID (`"0"`, `"1"`, ...) -> label name (no spaces; `_` or `-`).
    pub value: BTreeMap<String, String>,
    /// Optional layer index (`"0"`, `"1"`, ...) -> ordered list of integer class IDs.
    /// Must have `>= 2` layers when present. Non-zero class IDs MUST be unique across all layers
    /// and every non-zero class ID in `value` MUST be assigned to a layer; `0` MAY be repeated across
    /// distinct layers or omitted (never duplicated within the same layer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<BTreeMap<String, Vec<i64>>>,
    /// Optional composite label name -> PL0 boolean algebra expression (no stored voxel value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composite: Option<BTreeMap<String, String>>,
    /// Required in mixed/multi-schema repos: `"repo_spec@branch#commit"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    /// Optional integer value ignored during training/eval (e.g., 255).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore: Option<i64>,
    /// Optional ontology code mapping (e.g., SNOMED-CT, RadLex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codes: Option<BTreeMap<String, String>>,
}

/// Flat downstream harmonization map (`segmentation_keys_<short_id>.resolution.json`).
pub type SegmentationResolution = BTreeMap<String, String>;

impl SegmentationKeys {
    /// Parse integer keys from `value` map and validate all normative SMART v0.1.0-rc constraints.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        let mut valid_ids: HashSet<i64> = HashSet::new();
        let mut value_label_names: HashSet<&str> = HashSet::new();

        if self.value.is_empty() {
            errors.push("'value' map must contain at least one class entry".to_string());
        }

        for (k, label) in &self.value {
            match k.parse::<i64>() {
                Ok(id) if id >= 0 => {
                    valid_ids.insert(id);
                }
                Ok(id) => {
                    errors.push(format!(
                        "'value' key '{k}' ({id}) must be a non-negative integer string"
                    ));
                }
                Err(_) => {
                    errors.push(format!("'value' key '{k}' must be an integer string"));
                }
            }
            if label.is_empty() || label.chars().any(char::is_whitespace) {
                errors.push(format!(
                    "label name '{label}' for class '{k}' must be non-empty and contain no spaces (use '_' or '-')"
                ));
            } else {
                value_label_names.insert(label.as_str());
            }
        }

        if let Some(ref layers) = self.layers {
            if layers.len() < 2 {
                errors.push(format!(
                    "'layers' must define at least 2 layers when present (got {}); omit 'layers' for single-layer schemas",
                    layers.len()
                ));
            }
            let mut seen_nonzero: HashSet<i64> = HashSet::new();
            let mut parsed_layer_indices: Vec<usize> = Vec::new();
            for (lk, ids) in layers {
                match lk.parse::<usize>() {
                    Ok(idx) => parsed_layer_indices.push(idx),
                    Err(_) => errors.push(format!(
                        "layer key '{lk}' must be a non-negative integer string"
                    )),
                }
                if ids.is_empty() {
                    errors.push(format!("layer '{lk}' must not be empty"));
                }
                let mut seen_in_this_layer: HashSet<i64> = HashSet::new();
                for &cid in ids {
                    if !valid_ids.contains(&cid) {
                        errors.push(format!("layer '{lk}' references unknown class ID {cid}"));
                    }
                    if !seen_in_this_layer.insert(cid) {
                        errors.push(format!("class ID {cid} is duplicated within layer '{lk}'"));
                    }
                    if cid != 0 && !seen_nonzero.insert(cid) {
                        errors.push(format!(
                            "non-zero class ID {cid} appears in multiple layers (must be unique across layers)"
                        ));
                    }
                }
            }
            parsed_layer_indices.sort();
            for (expected, &actual) in parsed_layer_indices.iter().enumerate() {
                if expected != actual {
                    errors.push(format!(
                        "layer indices must be contiguous starting at 0 (expected {expected}, got {actual})"
                    ));
                    break;
                }
            }
            // Every non-zero class ID declared in `value` MUST be assigned to some layer
            for &cid in &valid_ids {
                if cid != 0 && !seen_nonzero.contains(&cid) {
                    errors.push(format!(
                        "non-zero class ID {cid} declared in 'value' is not assigned to any layer"
                    ));
                }
            }
        }

        if let Some(ref composites) = self.composite {
            for comp_key in composites.keys() {
                if value_label_names.contains(comp_key.as_str()) {
                    errors.push(format!(
                        "composite key '{comp_key}' collides with a class label name in 'value'"
                    ));
                }
            }
            if let Err(e) = validate_and_sort_composites(composites, &valid_ids) {
                errors.push(e);
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Return ordered layer list `[(layer_idx, &[class_ids])]`.
    pub fn ordered_layers(&self) -> Vec<(usize, Vec<i64>)> {
        if let Some(ref layers) = self.layers {
            let mut out: Vec<(usize, Vec<i64>)> = layers
                .iter()
                .filter_map(|(k, v)| k.parse::<usize>().ok().map(|i| (i, v.clone())))
                .collect();
            out.sort_by_key(|(i, _)| *i);
            out
        } else {
            let mut ids: Vec<i64> = self
                .value
                .keys()
                .filter_map(|k| k.parse::<i64>().ok())
                .collect();
            ids.sort();
            vec![(0, ids)]
        }
    }

    /// Expected trailing-axis (`axis = -1`) plane count according to SMART v0.1.0-rc `+1D` layout:
    /// - Single-layer deterministic (no `layers` or `<2` layers): `None` (keep native 3D/4D shape!).
    /// - Multi-layer deterministic (`>= 2` layers): `Some(L)` (1 plane/layer in ascending layer order).
    /// - Probabilistic: `Some(P)` (1 plane/label sorted by layer, then layer list order).
    pub fn expected_trailing_planes(&self) -> Option<usize> {
        match self.seg_type {
            SegmentationType::Deterministic => match &self.layers {
                Some(l) if l.len() >= 2 => Some(l.len()),
                _ => None,
            },
            SegmentationType::Probabilistic => {
                let ordered = self.ordered_layers();
                let count: usize = ordered.iter().map(|(_, ids)| ids.len()).sum();
                Some(count)
            }
        }
    }

    /// Validate that a NIfTI volume's `dims` (length `ndim`, e.g., `[X, Y, Z]` or `[X, Y, Z, P]`)
    /// matches this schema's `+1D` `axis = -1` rule.
    pub fn validate_tensor_dims(
        &self,
        dims: &[usize],
        base_spatial_ndim: usize,
    ) -> Result<(), String> {
        match self.expected_trailing_planes() {
            None => {
                if dims.len() != base_spatial_ndim {
                    return Err(format!(
                        "single-layer deterministic mask must keep native {base_spatial_ndim}D shape (got {}D: {:?})",
                        dims.len(),
                        dims
                    ));
                }
                Ok(())
            }
            Some(expected_planes) => {
                if dims.len() != base_spatial_ndim + 1 {
                    return Err(format!(
                        "{:?} mask requires +1D trailing axis ({}D shape with {} planes on axis=-1), got {}D: {:?}",
                        self.seg_type,
                        base_spatial_ndim + 1,
                        expected_planes,
                        dims.len(),
                        dims
                    ));
                }
                let actual_planes = *dims.last().unwrap_or(&0);
                if actual_planes != expected_planes {
                    return Err(format!(
                        "trailing axis plane count mismatch: schema expects {expected_planes} planes, volume has {actual_planes}"
                    ));
                }
                Ok(())
            }
        }
    }

    /// Return all plane indices containing `class_id` (unique for non-zero IDs; may be 0, 1, or N for background `0`).
    pub fn plane_indices_for_class(&self, class_id: i64) -> Vec<usize> {
        let ordered = self.ordered_layers();
        let mut indices = Vec::new();
        match self.seg_type {
            SegmentationType::Deterministic => {
                for (plane_idx, (_, ids)) in ordered.iter().enumerate() {
                    if ids.contains(&class_id) {
                        indices.push(plane_idx);
                    }
                }
            }
            SegmentationType::Probabilistic => {
                let mut idx = 0usize;
                for (_, ids) in &ordered {
                    for &cid in ids {
                        if cid == class_id {
                            indices.push(idx);
                        }
                        idx += 1;
                    }
                }
            }
        }
        indices
    }

    /// Return the first plane index for class `class_id` in deterministic or probabilistic mode.
    pub fn plane_index_for_class(&self, class_id: i64) -> Option<usize> {
        self.plane_indices_for_class(class_id).into_iter().next()
    }

    /// Evaluate ALL composite masks on a flattened volume (`planes[plane_idx][voxel_idx]`).
    /// For probabilistic maps, thresholds each plane at `>= threshold` (default `0.5`) and rejects `NaN`/out-of-range `[0, 1]`.
    /// Handles multi-layer background `0` deterministically (omitted or repeated `0` = background across all layers).
    pub fn evaluate_composites_f64(
        &self,
        planes: &[Vec<f64>],
        threshold: Option<f64>,
    ) -> Result<HashMap<String, Vec<bool>>, String> {
        let Some(ref composites) = self.composite else {
            return Ok(HashMap::new());
        };
        if planes.is_empty() {
            return Err("no planes provided for composite evaluation".to_string());
        }
        let n_voxels = planes[0].len();
        for (i, p) in planes.iter().enumerate() {
            if p.len() != n_voxels {
                return Err(format!(
                    "plane {i} length {} != plane 0 length {n_voxels}",
                    p.len()
                ));
            }
            if self.seg_type == SegmentationType::Probabilistic {
                for &v in p {
                    if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                        return Err(format!(
                            "probabilistic plane {i} contains invalid probability value {v} (must be finite in [0.0, 1.0])"
                        ));
                    }
                }
            }
        }

        let valid_ids: HashSet<i64> = self
            .value
            .keys()
            .filter_map(|k| k.parse::<i64>().ok())
            .collect();
        let (parsed, topo) = validate_and_sort_composites(composites, &valid_ids)?;
        let thresh = threshold.unwrap_or(0.5);

        let eval_class = |cid: i64| -> Result<Vec<bool>, String> {
            let matching_planes = self.plane_indices_for_class(cid);
            // Deterministic handling of multi-layer background `0`:
            // - If `0` is omitted or repeated across multiple layers, a voxel is background `0` iff
            //   every layer is `0` (deterministic) or every foreground plane is `< thresh` (probabilistic).
            if cid == 0 && matching_planes.len() != 1 {
                match self.seg_type {
                    SegmentationType::Deterministic => {
                        let check_indices: Vec<usize> = if matching_planes.is_empty() {
                            (0..planes.len()).collect()
                        } else {
                            matching_planes
                        };
                        let mut out = vec![true; n_voxels];
                        for pi in check_indices {
                            let plane = planes.get(pi).ok_or_else(|| {
                                format!("plane index {pi} out of range ({})", planes.len())
                            })?;
                            for (o, &v) in out.iter_mut().zip(plane.iter()) {
                                *o = *o && v.abs() < 1e-6;
                            }
                        }
                        return Ok(out);
                    }
                    SegmentationType::Probabilistic => {
                        if matching_planes.is_empty() {
                            // Omitted background: voxel is background iff no foreground plane >= thresh
                            let mut out = vec![true; n_voxels];
                            for plane in planes {
                                for (o, &v) in out.iter_mut().zip(plane.iter()) {
                                    *o = *o && v < thresh;
                                }
                            }
                            return Ok(out);
                        } else {
                            // Repeated background planes: voxel is background iff all bg planes >= thresh
                            let mut out = vec![true; n_voxels];
                            for pi in matching_planes {
                                let plane = planes.get(pi).ok_or_else(|| {
                                    format!("plane index {pi} out of range ({})", planes.len())
                                })?;
                                for (o, &v) in out.iter_mut().zip(plane.iter()) {
                                    *o = *o && v >= thresh;
                                }
                            }
                            return Ok(out);
                        }
                    }
                }
            }

            let plane_idx = matching_planes
                .into_iter()
                .next()
                .ok_or_else(|| format!("class ID {cid} is not mapped to any plane"))?;
            let plane = planes.get(plane_idx).ok_or_else(|| {
                format!("plane index {plane_idx} out of range ({})", planes.len())
            })?;
            match self.seg_type {
                SegmentationType::Deterministic => {
                    let target = cid as f64;
                    Ok(plane.iter().map(|&v| (v - target).abs() < 1e-6).collect())
                }
                SegmentationType::Probabilistic => Ok(plane.iter().map(|&v| v >= thresh).collect()),
            }
        };

        let mut resolved: HashMap<String, Vec<bool>> = HashMap::new();
        for key in topo {
            let expr = parsed
                .get(&key)
                .ok_or_else(|| format!("missing parsed AST for composite '{key}'"))?;
            let mask = eval_pl0_mask(expr, &eval_class, &resolved)?;
            resolved.insert(key, mask);
        }
        Ok(resolved)
    }

    /// Standard BraTS segmentation_keys template (`et_value`: `3` for BraTS 2023+, `4` for legacy).
    pub fn brats_default(et_value: i64) -> Self {
        let mut value = BTreeMap::new();
        value.insert("0".to_string(), "background".to_string());
        value.insert("1".to_string(), "necrotic_tumor_core".to_string());
        value.insert("2".to_string(), "peritumoral_edema".to_string());
        value.insert(et_value.to_string(), "enhancing_tumor".to_string());

        let mut composite = BTreeMap::new();
        composite.insert("tumor_core".to_string(), format!("1 or {et_value}"));
        composite.insert("whole_tumor".to_string(), format!("1 or 2 or {et_value}"));

        Self {
            seg_type: SegmentationType::Deterministic,
            value,
            layers: None,
            composite: Some(composite),
            provenance: None,
            ignore: None,
            codes: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(
        seg_type: SegmentationType,
        vals: &[(&str, &str)],
        layers: Option<Vec<(&str, Vec<i64>)>>,
        comp: Option<Vec<(&str, &str)>>,
    ) -> SegmentationKeys {
        SegmentationKeys {
            seg_type,
            value: vals
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            layers: layers.map(|l| l.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            composite: comp.map(|c| {
                c.into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            }),
            provenance: None,
            ignore: None,
            codes: None,
        }
    }

    #[test]
    fn rejects_invalid_layers_and_colliding_composites() {
        // 1-layer "layers" is invalid
        let one_layer = mk(
            SegmentationType::Deterministic,
            &[("0", "bg"), ("1", "a")],
            Some(vec![("0", vec![0, 1])]),
            None,
        );
        assert!(one_layer.validate().is_err());

        // Duplicate 0 inside the same layer is invalid
        let dup_zero = mk(
            SegmentationType::Deterministic,
            &[("0", "bg"), ("1", "a"), ("2", "b")],
            Some(vec![("0", vec![0, 0, 1]), ("1", vec![0, 2])]),
            None,
        );
        assert!(dup_zero.validate().is_err());

        // Unassigned non-zero ID when layers present is invalid
        let unassigned = mk(
            SegmentationType::Deterministic,
            &[("0", "bg"), ("1", "a"), ("2", "b"), ("3", "orphan")],
            Some(vec![("0", vec![1]), ("1", vec![2])]),
            None,
        );
        assert!(unassigned.validate().is_err());

        // Composite colliding with value label name is invalid
        let collide = mk(
            SegmentationType::Deterministic,
            &[("0", "bg"), ("1", "tumor")],
            None,
            Some(vec![("tumor", "1")]),
        );
        assert!(collide.validate().is_err());
    }

    #[test]
    fn evaluates_multilayer_zero_deterministically() {
        let sk = mk(
            SegmentationType::Deterministic,
            &[("0", "bg"), ("1", "tumor"), ("2", "wm")],
            Some(vec![("0", vec![1]), ("1", vec![2])]),
            Some(vec![("is_bg", "0"), ("any_fg", "not 0")]),
        );
        assert!(sk.validate().is_ok());
        // 4 voxels: (0,0), (1,0), (0,2), (1,2)
        let planes = vec![vec![0.0, 1.0, 0.0, 1.0], vec![0.0, 0.0, 2.0, 2.0]];
        let res = sk.evaluate_composites_f64(&planes, None).unwrap();
        assert_eq!(res["is_bg"], vec![true, false, false, false]);
        assert_eq!(res["any_fg"], vec![false, true, true, true]);
    }
}
