use dicom_core::header::Tag;
use dicom_core::value::{DataSetSequence, PrimitiveValue, Value};
use dicom_core::{DataElement, VR};
use dicom_dictionary_std::tags;
use dicom_object::{
    DefaultDicomObject, FileMetaTableBuilder, InMemDicomObject, StandardDataDictionary, open_file,
};
use dicom_pixeldata::PixelDecoder;
use serde_json::{Map, Value as JsonValue};
use std::io;
use std::path::Path;

use crate::codecs::nifti::NiftiDType;
use crate::core::env_config::dicom_implementation_class_uid;

/// JPEG 2000 & HTJ2K DICOM Transfer Syntax UIDs decoded via pure-Rust `dicom-toolkit-jpeg2000`.
const J2K_TRANSFER_SYNTAXES: &[&str] = &[
    "1.2.840.10008.1.2.4.90",  // JPEG 2000 Image Compression (Lossless Only)
    "1.2.840.10008.1.2.4.91",  // JPEG 2000 Image Compression
    "1.2.840.10008.1.2.4.92",  // JPEG 2000 Part 2 Multi-component Lossless
    "1.2.840.10008.1.2.4.93",  // JPEG 2000 Part 2 Multi-component
    "1.2.840.10008.1.2.4.201", // High-Throughput JPEG 2000 Lossless
    "1.2.840.10008.1.2.4.202", // High-Throughput JPEG 2000 with RPCL
    "1.2.840.10008.1.2.4.203", // High-Throughput JPEG 2000
];

/// Parsed DICOM slice ready for validation, lossless metadata extraction, and 3D volume stacking.
#[derive(Debug, Clone)]
pub struct ParsedDicomSlice {
    pub patient_id: String,
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub sop_class_uid: String,
    pub frame_of_reference_uid: Option<String>,
    pub modality: String,
    pub series_description: Option<String>,
    pub instance_number: i32,
    pub rows: usize,
    pub cols: usize,
    pub num_frames: usize,
    pub samples_per_pixel: u16,
    pub bits_allocated: u16,
    pub bits_stored: u16,
    pub pixel_representation: u16,
    pub dtype: NiftiDType,
    pub rescale_slope: f64,
    pub rescale_intercept: f64,
    /// `[row_spacing, col_spacing]` per DICOM (0028,0030)
    pub pixel_spacing: [f64; 2],
    pub slice_thickness: f64,
    pub spacing_between_slices: Option<f64>,
    pub image_position_patient: [f64; 3],
    pub image_orientation_patient: [f64; 6],
    /// Decoded native little-endian pixel bytes (rows * cols * num_frames * samples_per_pixel * bytes_per_voxel)
    pub pixel_bytes_le: Vec<u8>,
    /// Lossless non-pixel DICOM metadata map (human-readable tag names + standard hex keys)
    pub tags_json: Map<String, JsonValue>,
}

/// Hierarchical SMART §2 split of extracted clinical DICOM metadata:
/// - Patient/Study/Series clinical tags go to L3/L4/L5 `_restricted_meta.json`
/// - Open-safe acquisition physics go to L5 `_meta.json`
/// - Instance tags (and UID provenance added by caller) go to L6 `<inst>.meta.json`
#[derive(Debug, Clone, Default)]
pub struct SplitDicomMetadata {
    pub patient_restricted: Map<String, JsonValue>,
    pub study_restricted: Map<String, JsonValue>,
    pub series_restricted: Map<String, JsonValue>,
    pub series_open: Map<String, JsonValue>,
    pub instance_meta: Map<String, JsonValue>,
}

/// Split an extracted DICOM metadata map into SMART §2 open vs `_restricted_meta.json` tiers.
pub fn split_dicom_metadata_by_level(tags_json: &Map<String, JsonValue>) -> SplitDicomMetadata {
    let mut split = SplitDicomMetadata::default();

    const PATIENT_KEYS: &[&str] = &["PatientID", "PatientName", "PatientSex", "PatientAge"];
    const STUDY_KEYS: &[&str] = &[
        "StudyInstanceUID",
        "StudyDate",
        "StudyTime",
        "StudyDescription",
        "StudyID",
    ];
    const SERIES_RESTRICTED_KEYS: &[&str] = &[
        "SeriesInstanceUID",
        "SeriesDescription",
        "SeriesNumber",
        "ProtocolName",
        "FrameOfReferenceUID",
    ];
    const SERIES_OPEN_KEYS: &[&str] = &[
        "Modality",
        "Manufacturer",
        "ManufacturersModelName",
        "BodyPartExamined",
        "ScanningSequence",
        "SequenceVariant",
        "InPlanePhaseEncodingDirection",
        "MagneticFieldStrength",
        "RepetitionTimeMs",
        "RepetitionTime",
        "EchoTimeMs",
        "EchoTime",
        "InversionTimeMs",
        "FlipAngle",
        "SliceThickness",
        "SpacingBetweenSlices",
    ];
    const INSTANCE_KEYS: &[&str] = &[
        "SOPClassUID",
        "ImageType",
        "PhotometricInterpretation",
        "RescaleSlope",
        "RescaleIntercept",
    ];

    for &k in PATIENT_KEYS {
        if let Some(v) = tags_json.get(k) {
            split.patient_restricted.insert(k.to_string(), v.clone());
        }
    }
    for &k in STUDY_KEYS {
        if let Some(v) = tags_json.get(k) {
            split.study_restricted.insert(k.to_string(), v.clone());
        }
    }
    for &k in SERIES_RESTRICTED_KEYS {
        if let Some(v) = tags_json.get(k) {
            split.series_restricted.insert(k.to_string(), v.clone());
        }
    }
    for &k in SERIES_OPEN_KEYS {
        if let Some(v) = tags_json.get(k) {
            split.series_open.insert(k.to_string(), v.clone());
        }
    }
    for &k in INSTANCE_KEYS {
        if let Some(v) = tags_json.get(k) {
            split.instance_meta.insert(k.to_string(), v.clone());
        }
    }

    // Partition raw PS3.18 `dicom_tags` hex map so Patient/Study/Series raw tags stay in
    // `_restricted_meta.json` and only non-PHI instance tags live in `<inst>.meta.json`.
    if let Some(JsonValue::Object(raw_tags)) = tags_json.get("dicom_tags") {
        let mut pat_raw = Map::new();
        let mut stu_raw = Map::new();
        let mut ser_raw = Map::new();
        let mut inst_raw = Map::new();
        for (hex, val) in raw_tags {
            if hex.starts_with("0010") {
                pat_raw.insert(hex.clone(), val.clone());
            } else if matches!(
                hex.as_str(),
                "00080020"
                    | "00080030"
                    | "00080050"
                    | "00080090"
                    | "00081030"
                    | "0020000D"
                    | "00200010"
            ) {
                stu_raw.insert(hex.clone(), val.clone());
            } else if matches!(
                hex.as_str(),
                "00080021"
                    | "00080031"
                    | "00080080"
                    | "00080081"
                    | "00081010"
                    | "0008103E"
                    | "00081040"
                    | "00081050"
                    | "00081070"
                    | "00181030"
                    | "0020000E"
                    | "00200011"
                    | "00200052"
            ) {
                ser_raw.insert(hex.clone(), val.clone());
            } else {
                inst_raw.insert(hex.clone(), val.clone());
            }
        }
        if !pat_raw.is_empty() {
            split
                .patient_restricted
                .insert("dicom_tags".to_string(), JsonValue::Object(pat_raw));
        }
        if !stu_raw.is_empty() {
            split
                .study_restricted
                .insert("dicom_tags".to_string(), JsonValue::Object(stu_raw));
        }
        if !ser_raw.is_empty() {
            split
                .series_restricted
                .insert("dicom_tags".to_string(), JsonValue::Object(ser_raw));
        }
        if !inst_raw.is_empty() {
            split
                .instance_meta
                .insert("dicom_tags".to_string(), JsonValue::Object(inst_raw));
        }
    }

    split
}

/// Fast Part 10 DICOM header validation (checks 128B preamble + `"DICM"`, required presentation tags, pixel data).
pub fn validate_dicom_file(path: &Path) -> Result<DefaultDicomObject, String> {
    let raw_head = {
        use std::io::Read;
        let mut f = std::fs::File::open(path).map_err(|e| format!("cannot open file: {e}"))?;
        let mut b = [0u8; 132];
        f.read_exact(&mut b)
            .map_err(|_| "file is shorter than 132-byte DICOM Part 10 preamble".to_string())?;
        b
    };
    if &raw_head[128..132] != b"DICM" {
        return Err("missing DICOM Part 10 'DICM' magic at byte offset 128".to_string());
    }
    let obj = open_file(path).map_err(|e| format!("failed to parse DICOM Part 10 dataset: {e}"))?;

    for (tag, label) in [
        (tags::SOP_CLASS_UID, "SOPClassUID (0008,0016)"),
        (tags::SOP_INSTANCE_UID, "SOPInstanceUID (0008,0018)"),
        (tags::MODALITY, "Modality (0008,0060)"),
        (tags::STUDY_INSTANCE_UID, "StudyInstanceUID (0020,000D)"),
        (tags::SERIES_INSTANCE_UID, "SeriesInstanceUID (0020,000E)"),
        (tags::ROWS, "Rows (0028,0010)"),
        (tags::COLUMNS, "Columns (0028,0011)"),
        (tags::BITS_ALLOCATED, "BitsAllocated (0028,0100)"),
        (tags::PIXEL_DATA, "PixelData (7FE0,0010)"),
    ] {
        if obj.element(tag).is_err() {
            return Err(format!("missing required DICOM tag {label}"));
        }
    }
    Ok(obj)
}

/// Read and decode a DICOM Part 10 file (including uncompressed, RLE, Deflated, JPEG, JPEG-XL,
/// and pure-Rust JPEG 2000 / HTJ2K transfer syntaxes) into a `ParsedDicomSlice`.
pub fn read_dicom_slice(path: &Path) -> Result<ParsedDicomSlice, String> {
    let obj = validate_dicom_file(path)?;

    let patient_id = get_str(&obj, tags::PATIENT_ID).unwrap_or_else(|| "anonymous".to_string());
    let study_instance_uid = get_str(&obj, tags::STUDY_INSTANCE_UID)
        .ok_or_else(|| "missing StudyInstanceUID".to_string())?;
    let series_instance_uid = get_str(&obj, tags::SERIES_INSTANCE_UID)
        .ok_or_else(|| "missing SeriesInstanceUID".to_string())?;
    let sop_instance_uid = get_str(&obj, tags::SOP_INSTANCE_UID)
        .ok_or_else(|| "missing SOPInstanceUID".to_string())?;
    let sop_class_uid = get_str(&obj, tags::SOP_CLASS_UID)
        .unwrap_or_else(|| "1.2.840.10008.5.1.4.1.1.4".to_string());
    let frame_of_reference_uid = get_str(&obj, tags::FRAME_OF_REFERENCE_UID);
    let modality = get_str(&obj, tags::MODALITY).unwrap_or_else(|| "MR".to_string());
    let series_description = get_str(&obj, tags::SERIES_DESCRIPTION);
    let instance_number = get_i32(&obj, tags::INSTANCE_NUMBER).unwrap_or(1);

    let rows = get_u16(&obj, tags::ROWS).ok_or("missing Rows")? as usize;
    let cols = get_u16(&obj, tags::COLUMNS).ok_or("missing Columns")? as usize;
    let num_frames = get_i32(&obj, tags::NUMBER_OF_FRAMES).unwrap_or(1).max(1) as usize;
    let samples_per_pixel = get_u16(&obj, tags::SAMPLES_PER_PIXEL).unwrap_or(1);
    if samples_per_pixel == 0 {
        return Err("invalid DICOM SamplesPerPixel == 0".to_string());
    }
    let bits_allocated = get_u16(&obj, tags::BITS_ALLOCATED).unwrap_or(16);
    let bits_stored = get_u16(&obj, tags::BITS_STORED).unwrap_or(bits_allocated);
    let pixel_representation = get_u16(&obj, tags::PIXEL_REPRESENTATION).unwrap_or(0);

    let rescale_slope = get_f64(&obj, tags::RESCALE_SLOPE).unwrap_or(1.0);
    let rescale_intercept = get_f64(&obj, tags::RESCALE_INTERCEPT).unwrap_or(0.0);

    let pixel_spacing = get_f64_vec(&obj, tags::PIXEL_SPACING)
        .filter(|v| v.len() >= 2)
        .map(|v| [v[0], v[1]])
        .unwrap_or([1.0, 1.0]);
    let slice_thickness = get_f64(&obj, tags::SLICE_THICKNESS).unwrap_or(1.0);
    let spacing_between_slices = get_f64(&obj, tags::SPACING_BETWEEN_SLICES);

    let image_position_patient = get_f64_vec(&obj, tags::IMAGE_POSITION_PATIENT)
        .filter(|v| v.len() >= 3)
        .map(|v| [v[0], v[1], v[2]])
        .unwrap_or([0.0, 0.0, (instance_number - 1) as f64 * slice_thickness]);

    let image_orientation_patient = get_f64_vec(&obj, tags::IMAGE_ORIENTATION_PATIENT)
        .filter(|v| v.len() >= 6)
        .map(|v| [v[0], v[1], v[2], v[3], v[4], v[5]])
        .unwrap_or([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);

    let ts_uid = obj
        .meta()
        .transfer_syntax
        .trim()
        .trim_end_matches('\0')
        .to_string();
    let (pixel_bytes_le, dtype) = decode_pixel_data_pure_rust(
        &obj,
        &ts_uid,
        rows,
        cols,
        num_frames,
        samples_per_pixel,
        bits_allocated,
        pixel_representation,
    )?;

    let tags_json = extract_lossless_tags(&obj);

    Ok(ParsedDicomSlice {
        patient_id,
        study_instance_uid,
        series_instance_uid,
        sop_instance_uid,
        sop_class_uid,
        frame_of_reference_uid,
        modality,
        series_description,
        instance_number,
        rows,
        cols,
        num_frames,
        samples_per_pixel,
        bits_allocated,
        bits_stored,
        pixel_representation,
        dtype,
        rescale_slope,
        rescale_intercept,
        pixel_spacing,
        slice_thickness,
        spacing_between_slices,
        image_position_patient,
        image_orientation_patient,
        pixel_bytes_le,
        tags_json,
    })
}

/// Assemble encapsulated J2K/HTJ2K fragments into per-frame codestreams using DICOM Basic Offset Table
/// (or concatenating fragments when `num_frames == 1`, or splitting on J2K SOC marker `0xFF 0x4F`).
fn assemble_j2k_frames(
    fragments: &[&[u8]],
    offset_table: &[u32],
    num_frames: usize,
) -> Vec<Vec<u8>> {
    if fragments.is_empty() {
        return Vec::new();
    }
    if num_frames <= 1 {
        let total: usize = fragments.iter().map(|f| f.len()).sum();
        let mut combined = Vec::with_capacity(total);
        for f in fragments {
            combined.extend_from_slice(f);
        }
        return vec![combined];
    }

    // Use Basic Offset Table when present and matching frame count (DICOM PS3.5 A.4):
    // Each fragment occupies 8 bytes (item tag + length) + fragment byte length.
    if offset_table.len() == num_frames {
        let mut frag_starts: Vec<u64> = Vec::with_capacity(fragments.len());
        let mut cursor = 0u64;
        for f in fragments {
            frag_starts.push(cursor);
            cursor = cursor.saturating_add(8).saturating_add(f.len() as u64);
        }
        let mut frames = Vec::with_capacity(num_frames);
        for frame_idx in 0..num_frames {
            let start_off = u64::from(offset_table[frame_idx]);
            let end_off = offset_table
                .get(frame_idx + 1)
                .map(|&v| u64::from(v))
                .unwrap_or(u64::MAX);
            let mut frame_buf = Vec::new();
            for (frag, &foff) in fragments.iter().zip(frag_starts.iter()) {
                if foff >= start_off && foff < end_off {
                    frame_buf.extend_from_slice(frag);
                }
            }
            if !frame_buf.is_empty() {
                frames.push(frame_buf);
            }
        }
        if frames.len() == num_frames {
            return frames;
        }
    }

    // If 1 fragment per frame, map directly
    if fragments.len() == num_frames {
        return fragments.iter().map(|f| f.to_vec()).collect();
    }

    // Multi-fragment without BOT: start a new frame whenever a fragment starts with J2K SOC (0xFF 0x4F)
    let mut frames: Vec<Vec<u8>> = Vec::new();
    for f in fragments {
        let is_soc = f.len() >= 2 && f[0] == 0xFF && f[1] == 0x4F;
        if is_soc || frames.is_empty() {
            frames.push(f.to_vec());
        } else if let Some(last) = frames.last_mut() {
            last.extend_from_slice(f);
        }
    }
    frames
}

#[allow(clippy::too_many_arguments)]
fn decode_pixel_data_pure_rust(
    obj: &DefaultDicomObject,
    ts_uid: &str,
    rows: usize,
    cols: usize,
    num_frames: usize,
    samples_per_pixel: u16,
    bits_allocated: u16,
    pixel_representation: u16,
) -> Result<(Vec<u8>, NiftiDType), String> {
    let dtype = match (bits_allocated, pixel_representation) {
        (8, 0) => NiftiDType::U8,
        (8, _) => NiftiDType::I8,
        (16, 0) => NiftiDType::U16,
        (16, _) => NiftiDType::I16,
        (32, 0) => NiftiDType::U32,
        (32, _) => NiftiDType::I32,
        other => return Err(format!("unsupported DICOM bit layout {:?}", other)),
    };

    let expected = rows
        .checked_mul(cols)
        .and_then(|v| v.checked_mul(num_frames))
        .and_then(|v| v.checked_mul(samples_per_pixel as usize))
        .and_then(|v| v.checked_mul(dtype.bytes_per_voxel()))
        .ok_or_else(|| "DICOM pixel buffer byte size overflow".to_string())?;

    // Pure-Rust JPEG 2000 & HTJ2K path via `dicom-toolkit-jpeg2000`
    if J2K_TRANSFER_SYNTAXES.contains(&ts_uid) {
        let elem = obj
            .element(tags::PIXEL_DATA)
            .map_err(|e| format!("missing PixelData: {e}"))?;
        let (fragments, offset_table): (Vec<&[u8]>, Vec<u32>) = match elem.value() {
            Value::PixelSequence(pfs) => (
                pfs.fragments().iter().map(|f| f.as_slice()).collect(),
                pfs.offset_table().to_vec(),
            ),
            Value::Primitive(_) => (Vec::new(), Vec::new()),
            _ => return Err("unexpected PixelData value for J2K transfer syntax".to_string()),
        };

        let settings = dicom_toolkit_jpeg2000::DecodeSettings::default();
        let mut all_bytes = Vec::new();
        if !fragments.is_empty() {
            let frames = assemble_j2k_frames(&fragments, &offset_table, num_frames);
            for frame_codestream in frames {
                let img = dicom_toolkit_jpeg2000::Image::new(&frame_codestream, &settings)
                    .map_err(|e| format!("pure-Rust J2K header decode failed: {e}"))?;
                let raw = img
                    .decode_native()
                    .map_err(|e| format!("pure-Rust J2K pixel decode failed: {e}"))?;
                all_bytes.extend_from_slice(&raw.data);
            }
        } else if let Ok(raw_slice) = elem.to_bytes() {
            let img = dicom_toolkit_jpeg2000::Image::new(raw_slice.as_ref(), &settings)
                .map_err(|e| format!("pure-Rust J2K decode failed: {e}"))?;
            let raw = img
                .decode_native()
                .map_err(|e| format!("pure-Rust J2K pixel decode failed: {e}"))?;
            all_bytes.extend_from_slice(&raw.data);
        }

        if all_bytes.len() < expected {
            return Err(format!(
                "decoded J2K pixel buffer too short: got {}, expected {}",
                all_bytes.len(),
                expected
            ));
        }
        all_bytes.truncate(expected);
        return Ok((all_bytes, dtype));
    }

    // Standard pure-Rust `dicom-pixeldata` path (Uncompressed, Deflated, RLE, JPEG, JPEG-XL)
    let decoded = obj
        .decode_pixel_data()
        .map_err(|e| format!("DICOM pixel decode failed for TS '{ts_uid}': {e}"))?;

    let bytes = decoded.data().to_vec();
    if bytes.len() < expected {
        return Err(format!(
            "decoded DICOM pixel buffer too short: got {}, expected {}",
            bytes.len(),
            expected
        ));
    }
    Ok((bytes[..expected].to_vec(), dtype))
}

/// Extract lossless non-pixel DICOM metadata into a structured JSON object (both standard keywords and tag numbers).
pub fn extract_lossless_tags(obj: &DefaultDicomObject) -> Map<String, JsonValue> {
    let mut out = Map::new();
    let mut raw_tags = Map::new();

    for (tag, key) in [
        (tags::PATIENT_ID, "PatientID"),
        (tags::PATIENT_NAME, "PatientName"),
        (tags::PATIENT_SEX, "PatientSex"),
        (tags::PATIENT_AGE, "PatientAge"),
        (tags::STUDY_INSTANCE_UID, "StudyInstanceUID"),
        (tags::STUDY_DATE, "StudyDate"),
        (tags::STUDY_TIME, "StudyTime"),
        (tags::STUDY_DESCRIPTION, "StudyDescription"),
        (tags::STUDY_ID, "StudyID"),
        (tags::SERIES_INSTANCE_UID, "SeriesInstanceUID"),
        (tags::SERIES_DESCRIPTION, "SeriesDescription"),
        (tags::SERIES_NUMBER, "SeriesNumber"),
        (tags::PROTOCOL_NAME, "ProtocolName"),
        (tags::MODALITY, "Modality"),
        (tags::SOP_CLASS_UID, "SOPClassUID"),
        (tags::FRAME_OF_REFERENCE_UID, "FrameOfReferenceUID"),
        (tags::MANUFACTURER, "Manufacturer"),
        (tags::MANUFACTURER_MODEL_NAME, "ManufacturersModelName"),
        (tags::BODY_PART_EXAMINED, "BodyPartExamined"),
        (tags::IMAGE_TYPE, "ImageType"),
        (
            tags::PHOTOMETRIC_INTERPRETATION,
            "PhotometricInterpretation",
        ),
        (tags::SCANNING_SEQUENCE, "ScanningSequence"),
        (tags::SEQUENCE_VARIANT, "SequenceVariant"),
        (
            tags::IN_PLANE_PHASE_ENCODING_DIRECTION,
            "InPlanePhaseEncodingDirection",
        ),
    ] {
        if let Some(s) = get_str(obj, tag) {
            out.insert(key.to_string(), JsonValue::String(s));
        }
    }

    for (tag, key) in [
        (tags::MAGNETIC_FIELD_STRENGTH, "MagneticFieldStrength"),
        (tags::REPETITION_TIME, "RepetitionTimeMs"),
        (tags::ECHO_TIME, "EchoTimeMs"),
        (tags::INVERSION_TIME, "InversionTimeMs"),
        (tags::FLIP_ANGLE, "FlipAngle"),
        (tags::SLICE_THICKNESS, "SliceThickness"),
        (tags::SPACING_BETWEEN_SLICES, "SpacingBetweenSlices"),
        (tags::RESCALE_SLOPE, "RescaleSlope"),
        (tags::RESCALE_INTERCEPT, "RescaleIntercept"),
    ] {
        if let Some(v) = get_f64(obj, tag)
            && let Some(num) = serde_json::Number::from_f64(v)
        {
            out.insert(key.to_string(), JsonValue::Number(num));
        }
    }

    // Store full lossless PS3.18-style tag map (excluding PixelData 7FE0,0010 and group-length tags)
    for elem in obj.iter() {
        let tag = elem.header().tag;
        if tag == tags::PIXEL_DATA || tag.1 == 0x0000 {
            continue;
        }
        let hex_key = format!("{:04X}{:04X}", tag.0, tag.1);
        let vr = format!("{:?}", elem.vr());
        let val_json = match elem.value() {
            Value::Primitive(p) => {
                let strs = p.to_multi_str();
                if strs.len() > 1 {
                    JsonValue::Array(strs.iter().cloned().map(JsonValue::String).collect())
                } else {
                    let s = p.to_str();
                    if s.is_empty() {
                        continue;
                    }
                    JsonValue::String(s.into_owned())
                }
            }
            Value::Sequence(DataSetSequence { .. }) => continue,
            Value::PixelSequence(_) => continue,
        };
        let mut entry = Map::new();
        entry.insert("vr".to_string(), JsonValue::String(vr));
        entry.insert("Value".to_string(), val_json);
        raw_tags.insert(hex_key, JsonValue::Object(entry));
    }
    out.insert("dicom_tags".to_string(), JsonValue::Object(raw_tags));
    out
}

/// Parameters for writing a single valid DICOM Part 10 slice (Explicit VR Little Endian).
pub struct DicomSliceWriteParams<'a> {
    pub patient_id: &'a str,
    pub study_instance_uid: &'a str,
    pub series_instance_uid: &'a str,
    pub sop_instance_uid: &'a str,
    pub sop_class_uid: &'a str,
    pub frame_of_reference_uid: Option<&'a str>,
    pub modality: &'a str,
    pub series_description: Option<&'a str>,
    pub instance_number: i32,
    pub rows: u16,
    pub cols: u16,
    pub dtype: NiftiDType,
    pub rescale_slope: f64,
    pub rescale_intercept: f64,
    pub pixel_spacing: [f64; 2],
    pub slice_thickness: f64,
    pub spacing_between_slices: f64,
    pub image_position_patient: [f64; 3],
    pub image_orientation_patient: [f64; 6],
    pub pixel_bytes_le: &'a [u8],
    pub extra_meta: Option<&'a Map<String, JsonValue>>,
}

/// Write a standards-compliant DICOM Part 10 file (128B preamble + `"DICM"` + Group 0002 File Meta
/// + Explicit VR Little Endian dataset + native PixelData).
pub fn write_dicom_slice(dst_path: &Path, params: &DicomSliceWriteParams<'_>) -> io::Result<()> {
    let mut obj = InMemDicomObject::new_empty();

    let (bits_alloc, bits_stored, high_bit, pixel_rep): (u16, u16, u16, u16) = match params.dtype {
        NiftiDType::U8 => (8, 8, 7, 0),
        NiftiDType::I8 => (8, 8, 7, 1),
        NiftiDType::U16 => (16, 16, 15, 0),
        NiftiDType::I16 => (16, 16, 15, 1),
        NiftiDType::U32 => (32, 32, 31, 0),
        NiftiDType::I32 => (32, 32, 31, 1),
        NiftiDType::F32 | NiftiDType::F64 | NiftiDType::I64 | NiftiDType::U64 => (16, 16, 15, 1),
    };

    // Restore non-geometric preserved tags first so our canonical geometry/UIDs override cleanly
    if let Some(meta) = params.extra_meta {
        restore_optional_tags(&mut obj, meta);
    }

    obj.put(DataElement::new(
        tags::SPECIFIC_CHARACTER_SET,
        VR::CS,
        PrimitiveValue::from("ISO_IR 192"),
    ));
    obj.put(DataElement::new(
        tags::SOP_CLASS_UID,
        VR::UI,
        PrimitiveValue::from(params.sop_class_uid),
    ));
    obj.put(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(params.sop_instance_uid),
    ));
    obj.put(DataElement::new(
        tags::MODALITY,
        VR::CS,
        PrimitiveValue::from(params.modality),
    ));
    obj.put(DataElement::new(
        tags::PATIENT_ID,
        VR::LO,
        PrimitiveValue::from(params.patient_id),
    ));
    obj.put(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(params.study_instance_uid),
    ));
    obj.put(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(params.series_instance_uid),
    ));
    if let Some(for_uid) = params.frame_of_reference_uid {
        obj.put(DataElement::new(
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            PrimitiveValue::from(for_uid),
        ));
    }
    if let Some(desc) = params.series_description {
        obj.put(DataElement::new(
            tags::SERIES_DESCRIPTION,
            VR::LO,
            PrimitiveValue::from(desc),
        ));
    }
    obj.put(DataElement::new(
        tags::INSTANCE_NUMBER,
        VR::IS,
        PrimitiveValue::from(params.instance_number.to_string()),
    ));
    obj.put(DataElement::new(
        tags::SAMPLES_PER_PIXEL,
        VR::US,
        PrimitiveValue::from(1u16),
    ));
    obj.put(DataElement::new(
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        PrimitiveValue::from("MONOCHROME2"),
    ));
    obj.put(DataElement::new(
        tags::ROWS,
        VR::US,
        PrimitiveValue::from(params.rows),
    ));
    obj.put(DataElement::new(
        tags::COLUMNS,
        VR::US,
        PrimitiveValue::from(params.cols),
    ));
    obj.put(DataElement::new(
        tags::BITS_ALLOCATED,
        VR::US,
        PrimitiveValue::from(bits_alloc),
    ));
    obj.put(DataElement::new(
        tags::BITS_STORED,
        VR::US,
        PrimitiveValue::from(bits_stored),
    ));
    obj.put(DataElement::new(
        tags::HIGH_BIT,
        VR::US,
        PrimitiveValue::from(high_bit),
    ));
    obj.put(DataElement::new(
        tags::PIXEL_REPRESENTATION,
        VR::US,
        PrimitiveValue::from(pixel_rep),
    ));
    obj.put(DataElement::new(
        tags::PIXEL_SPACING,
        VR::DS,
        PrimitiveValue::from(format!(
            "{:.6}\\{:.6}",
            params.pixel_spacing[0], params.pixel_spacing[1]
        )),
    ));
    obj.put(DataElement::new(
        tags::SLICE_THICKNESS,
        VR::DS,
        PrimitiveValue::from(format!("{:.6}", params.slice_thickness)),
    ));
    obj.put(DataElement::new(
        tags::SPACING_BETWEEN_SLICES,
        VR::DS,
        PrimitiveValue::from(format!("{:.6}", params.spacing_between_slices)),
    ));
    obj.put(DataElement::new(
        tags::IMAGE_POSITION_PATIENT,
        VR::DS,
        PrimitiveValue::from(format!(
            "{:.6}\\{:.6}\\{:.6}",
            params.image_position_patient[0],
            params.image_position_patient[1],
            params.image_position_patient[2]
        )),
    ));
    obj.put(DataElement::new(
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        PrimitiveValue::from(format!(
            "{:.6}\\{:.6}\\{:.6}\\{:.6}\\{:.6}\\{:.6}",
            params.image_orientation_patient[0],
            params.image_orientation_patient[1],
            params.image_orientation_patient[2],
            params.image_orientation_patient[3],
            params.image_orientation_patient[4],
            params.image_orientation_patient[5]
        )),
    ));
    obj.put(DataElement::new(
        tags::RESCALE_SLOPE,
        VR::DS,
        PrimitiveValue::from(format!("{:.8}", params.rescale_slope)),
    ));
    obj.put(DataElement::new(
        tags::RESCALE_INTERCEPT,
        VR::DS,
        PrimitiveValue::from(format!("{:.8}", params.rescale_intercept)),
    ));

    let pixel_vr = if bits_alloc <= 8 { VR::OB } else { VR::OW };
    let pixel_val = if bits_alloc <= 8 {
        PrimitiveValue::U8(params.pixel_bytes_le.to_vec().into())
    } else {
        let u16s: Vec<u16> = params
            .pixel_bytes_le
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        PrimitiveValue::U16(u16s.into())
    };
    obj.put(DataElement::new(tags::PIXEL_DATA, pixel_vr, pixel_val));

    let impl_uid = dicom_implementation_class_uid();
    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax("1.2.840.10008.1.2.1") // Explicit VR Little Endian
                .media_storage_sop_class_uid(params.sop_class_uid)
                .media_storage_sop_instance_uid(params.sop_instance_uid)
                .implementation_class_uid(&impl_uid),
        )
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("DICOM meta build failed: {e}"),
            )
        })?;

    if let Some(p) = dst_path.parent() {
        std::fs::create_dir_all(p)?;
    }
    file_obj
        .write_to_file(dst_path)
        .map_err(|e| io::Error::other(format!("DICOM write failed: {e}")))
}

fn restore_optional_tags(
    obj: &mut InMemDicomObject<StandardDataDictionary>,
    meta: &Map<String, JsonValue>,
) {
    let string_tags: &[(&str, Tag, VR)] = &[
        ("Manufacturer", tags::MANUFACTURER, VR::LO),
        (
            "ManufacturersModelName",
            tags::MANUFACTURER_MODEL_NAME,
            VR::LO,
        ),
        ("ProtocolName", tags::PROTOCOL_NAME, VR::LO),
        ("StudyDate", tags::STUDY_DATE, VR::DA),
        ("StudyTime", tags::STUDY_TIME, VR::TM),
        ("StudyDescription", tags::STUDY_DESCRIPTION, VR::LO),
        ("StudyID", tags::STUDY_ID, VR::SH),
        ("SeriesNumber", tags::SERIES_NUMBER, VR::IS),
        ("BodyPartExamined", tags::BODY_PART_EXAMINED, VR::CS),
        ("PatientSex", tags::PATIENT_SEX, VR::CS),
        ("PatientAge", tags::PATIENT_AGE, VR::AS),
    ];
    for &(key, tag, vr) in string_tags {
        if let Some(s) = meta.get(key).and_then(|v| v.as_str())
            && !s.trim().is_empty()
        {
            obj.put(DataElement::new(tag, vr, PrimitiveValue::from(s.trim())));
        }
    }

    if let Some(v) = meta.get("MagneticFieldStrength").and_then(|v| v.as_f64()) {
        obj.put(DataElement::new(
            tags::MAGNETIC_FIELD_STRENGTH,
            VR::DS,
            PrimitiveValue::from(format!("{v:.4}")),
        ));
    }
    let tr_ms = meta
        .get("RepetitionTimeMs")
        .and_then(|v| v.as_f64())
        .or_else(|| {
            meta.get("RepetitionTime")
                .and_then(|v| v.as_f64())
                .map(|s| s * 1000.0)
        });
    if let Some(v) = tr_ms {
        obj.put(DataElement::new(
            tags::REPETITION_TIME,
            VR::DS,
            PrimitiveValue::from(format!("{v:.4}")),
        ));
    }
    let te_ms = meta.get("EchoTimeMs").and_then(|v| v.as_f64()).or_else(|| {
        meta.get("EchoTime")
            .and_then(|v| v.as_f64())
            .map(|s| s * 1000.0)
    });
    if let Some(v) = te_ms {
        obj.put(DataElement::new(
            tags::ECHO_TIME,
            VR::DS,
            PrimitiveValue::from(format!("{v:.4}")),
        ));
    }
    if let Some(v) = meta.get("FlipAngle").and_then(|v| v.as_f64()) {
        obj.put(DataElement::new(
            tags::FLIP_ANGLE,
            VR::DS,
            PrimitiveValue::from(format!("{v:.4}")),
        ));
    }
}

fn get_str(obj: &DefaultDicomObject, tag: Tag) -> Option<String> {
    obj.element(tag)
        .ok()?
        .to_str()
        .ok()
        .map(|s| s.trim().trim_end_matches('\0').to_string())
        .filter(|s| !s.is_empty())
}

fn get_u16(obj: &DefaultDicomObject, tag: Tag) -> Option<u16> {
    obj.element(tag).ok()?.to_int::<u16>().ok()
}

fn get_i32(obj: &DefaultDicomObject, tag: Tag) -> Option<i32> {
    obj.element(tag)
        .ok()?
        .to_int::<i32>()
        .ok()
        .or_else(|| get_str(obj, tag)?.parse::<i32>().ok())
}

fn get_f64(obj: &DefaultDicomObject, tag: Tag) -> Option<f64> {
    obj.element(tag).ok()?.to_float64().ok().or_else(|| {
        get_str(obj, tag)?
            .split('\\')
            .next()?
            .trim()
            .parse::<f64>()
            .ok()
    })
}

fn get_f64_vec(obj: &DefaultDicomObject, tag: Tag) -> Option<Vec<f64>> {
    let elem = obj.element(tag).ok()?;
    if let Ok(vals) = elem.to_multi_float64()
        && !vals.is_empty()
    {
        return Some(vals);
    }
    let s = elem.to_str().ok()?;
    let parsed: Vec<f64> = s
        .split('\\')
        .filter_map(|t| t.trim().parse::<f64>().ok())
        .collect();
    (!parsed.is_empty()).then_some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembles_multi_fragment_j2k_single_and_bot_frames() {
        // Single-frame split across 3 fragments -> concatenated into 1 frame
        let f1 = [0xFFu8, 0x4F, 0x01];
        let f2 = [0x02u8, 0x03];
        let f3 = [0xFFu8, 0xD9];
        let frames = assemble_j2k_frames(&[&f1, &f2, &f3], &[], 1);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0], vec![0xFF, 0x4F, 0x01, 0x02, 0x03, 0xFF, 0xD9]);

        // 2-frame sequence with Basic Offset Table:
        // Frame 0 = f1 (len 3 -> item 11) + f2 (len 2 -> item 10) => offset 21 for frame 1
        let f4 = [0xFFu8, 0x4F, 0xAA, 0xFF, 0xD9];
        let frames2 = assemble_j2k_frames(&[&f1, &f2, &f4], &[0, 21], 2);
        assert_eq!(frames2.len(), 2);
        assert_eq!(frames2[0], vec![0xFF, 0x4F, 0x01, 0x02, 0x03]);
        assert_eq!(frames2[1], vec![0xFF, 0x4F, 0xAA, 0xFF, 0xD9]);
    }
}
