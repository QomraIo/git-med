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
    /// Non-zero class IDs MUST be unique across all layers; `0` MAY be repeated or omitted.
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

        if self.value.is_empty() {
            errors.push("'value' map must contain at least one class entry".to_string());
        }

        for (k, label) in &self.value {
            match k.parse::<i64>() {
                Ok(id) => {
                    valid_ids.insert(id);
                }
                Err(_) => {
                    errors.push(format!("'value' key '{k}' must be an integer string"));
                }
            }
            if label.is_empty() || label.chars().any(char::is_whitespace) {
                errors.push(format!(
                    "label name '{label}' for class '{k}' must be non-empty and contain no spaces (use '_' or '-')"
                ));
            }
        }

        if let Some(ref layers) = self.layers {
            let mut seen_nonzero: HashSet<i64> = HashSet::new();
            let mut parsed_layer_indices: Vec<usize> = Vec::new();
            for (lk, ids) in layers {
                match lk.parse::<usize>() {
                    Ok(idx) => parsed_layer_indices.push(idx),
                    Err(_) => errors.push(format!("layer key '{lk}' must be a non-negative integer string")),
                }
                if ids.is_empty() {
                    errors.push(format!("layer '{lk}' must not be empty"));
                }
                for &cid in ids {
                    if !valid_ids.contains(&cid) {
                        errors.push(format!("layer '{lk}' references unknown class ID {cid}"));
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
        }

        if let Some(ref composites) = self.composite {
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
    pub fn validate_tensor_dims(&self, dims: &[usize], base_spatial_ndim: usize) -> Result<(), String> {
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

    /// Return the layer plane index for class `class_id` in deterministic mode, or the channel plane index in probabilistic mode.
    pub fn plane_index_for_class(&self, class_id: i64) -> Option<usize> {
        let ordered = self.ordered_layers();
        match self.seg_type {
            SegmentationType::Deterministic => {
                for (plane_idx, (_, ids)) in ordered.iter().enumerate() {
                    if ids.contains(&class_id) {
                        return Some(plane_idx);
                    }
                }
                None
            }
            SegmentationType::Probabilistic => {
                let mut idx = 0usize;
                for (_, ids) in &ordered {
                    for &cid in ids {
                        if cid == class_id {
                            return Some(idx);
                        }
                        idx += 1;
                    }
                }
                None
            }
        }
    }

    /// Evaluate ALL composite masks on a flattened volume (`planes[plane_idx][voxel_idx]`).
    /// For probabilistic maps, thresholds each plane at `>= threshold` (default `0.5`) and rejects `NaN`/out-of-range `[0, 1]`.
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
                return Err(format!("plane {i} length {} != plane 0 length {n_voxels}", p.len()));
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
            let plane_idx = self
                .plane_index_for_class(cid)
                .ok_or_else(|| format!("class ID {cid} is not mapped to any plane"))?;
            let plane = planes
                .get(plane_idx)
                .ok_or_else(|| format!("plane index {plane_idx} out of range ({})", planes.len()))?;
            match self.seg_type {
                SegmentationType::Deterministic => {
                    let target = cid as f64;
                    Ok(plane.iter().map(|&v| (v - target).abs() < 1e-6).collect())
                }
                SegmentationType::Probabilistic => {
                    Ok(plane.iter().map(|&v| v >= thresh).collect())
                }
            }
        };

        let mut resolved: HashMap<String, Vec<bool>> = HashMap::new();
        for key in topo {
            let mask = eval_pl0_mask(&parsed[&key], &eval_class, &resolved)?;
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
