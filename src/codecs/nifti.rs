use flate2::read::MultiGzDecoder;
use flate2::{Compression, GzBuilder};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use crate::codecs::affine::{IDENTITY_MAT4, Mat4, mat4_to_nifti_qform, nifti_qform_to_mat4};
use crate::core::env_config::max_nifti_decompressed_bytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NiftiVersion {
    Nifti1,
    Nifti2,
}

/// Supported NIfTI scalar data types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NiftiDType {
    U8,
    I8,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    F32,
    F64,
}

impl NiftiDType {
    pub fn code(self) -> i16 {
        match self {
            Self::U8 => 2,
            Self::I16 => 4,
            Self::I32 => 8,
            Self::F32 => 16,
            Self::F64 => 64,
            Self::I8 => 256,
            Self::U16 => 512,
            Self::U32 => 768,
            Self::I64 => 1024,
            Self::U64 => 1280,
        }
    }

    pub fn from_code(code: i16) -> io::Result<Self> {
        match code {
            2 => Ok(Self::U8),
            4 => Ok(Self::I16),
            8 => Ok(Self::I32),
            16 => Ok(Self::F32),
            64 => Ok(Self::F64),
            256 => Ok(Self::I8),
            512 => Ok(Self::U16),
            768 => Ok(Self::U32),
            1024 => Ok(Self::I64),
            1280 => Ok(Self::U64),
            other => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported NIfTI datatype code {other}"),
            )),
        }
    }

    pub fn bitpix(self) -> i16 {
        match self {
            Self::U8 | Self::I8 => 8,
            Self::I16 | Self::U16 => 16,
            Self::I32 | Self::U32 | Self::F32 => 32,
            Self::I64 | Self::U64 | Self::F64 => 64,
        }
    }

    pub fn bytes_per_voxel(self) -> usize {
        (self.bitpix() / 8) as usize
    }
}

/// Lightweight NIfTI-1/NIfTI-2 header summary read without decompressing voxel payloads.
#[derive(Debug, Clone)]
pub struct NiftiHeaderInfo {
    pub version: NiftiVersion,
    pub dims: Vec<usize>,
    pub dtype: NiftiDType,
    pub pixdim: [f64; 8],
}

/// Complete, version-preserving in-memory NIfTI-1 / NIfTI-2 volume representation.
/// Voxels are stored in native NIfTI Fortran (column-major) little-endian byte order,
/// so trailing-axis (`axis = -1`) layers/channels are contiguous slices in memory.
#[derive(Debug, Clone)]
pub struct NiftiVolume {
    pub version: NiftiVersion,
    pub dims: Vec<usize>,
    pub pixdim: [f64; 8],
    pub dtype: NiftiDType,
    pub scl_slope: f64,
    pub scl_inter: f64,
    pub qform_code: i32,
    pub sform_code: i32,
    pub affine: Mat4,
    pub intent_code: i32,
    pub xyzt_units: i32,
    pub descrip: [u8; 80],
    pub aux_file: [u8; 24],
    pub db_name: [u8; 18],
    /// Raw voxel bytes normalized to little-endian native `dtype`.
    pub data_le: Vec<u8>,
}

impl NiftiVolume {
    pub fn new(
        version: NiftiVersion,
        dims: Vec<usize>,
        pixdim_xyz: [f64; 3],
        dtype: NiftiDType,
        affine: Mat4,
        data_le: Vec<u8>,
    ) -> Self {
        let mut pixdim = [1.0; 8];
        pixdim[1] = pixdim_xyz[0];
        pixdim[2] = pixdim_xyz[1];
        pixdim[3] = pixdim_xyz[2];
        Self {
            version,
            dims,
            pixdim,
            dtype,
            scl_slope: 1.0,
            scl_inter: 0.0,
            qform_code: 1,
            sform_code: 1,
            affine,
            intent_code: 0,
            xyzt_units: 10, // mm + sec
            descrip: [0u8; 80],
            aux_file: [0u8; 24],
            db_name: [0u8; 18],
            data_le,
        }
    }

    /// Returns `true` if all dimension extents fit in NIfTI-1 signed 16-bit `dim[]` (`<= 32767`).
    pub fn fits_nifti1(&self) -> bool {
        self.dims.len() <= 7 && self.dims.iter().all(|&d| d <= i16::MAX as usize)
    }

    /// Choose NIfTI-1 when dims fit `i16::MAX`, otherwise NIfTI-2 (for DICOM -> SMART & BIDS/BraTS exports).
    pub fn preferred_compact_version(&self) -> NiftiVersion {
        if self.fits_nifti1() {
            NiftiVersion::Nifti1
        } else {
            NiftiVersion::Nifti2
        }
    }

    pub fn voxel_count(&self) -> usize {
        self.dims
            .iter()
            .copied()
            .fold(1usize, |acc, d| acc.saturating_mul(d))
    }

    /// Zero PHI free-text fields (`descrip`, `aux_file`, `db_name`) for `data/open/` hygiene.
    pub fn scrub_phi_headers(&mut self) {
        self.descrip = [0u8; 80];
        self.aux_file = [0u8; 24];
        self.db_name = [0u8; 18];
    }

    /// Effective scaling `(slope, intercept)` per NIfTI specification (`slope == 0 || NaN` => unscaled `(1.0, 0.0)`).
    pub fn effective_scaling(&self) -> (f64, f64) {
        if self.scl_slope == 0.0 || !self.scl_slope.is_finite() {
            (1.0, 0.0)
        } else {
            (
                self.scl_slope,
                if self.scl_inter.is_finite() {
                    self.scl_inter
                } else {
                    0.0
                },
            )
        }
    }

    /// Decode all voxels into `Vec<f64>` (optionally applying `scl_slope * raw + scl_inter`).
    pub fn to_f64_voxels(&self, apply_scaling: bool) -> Vec<f64> {
        let bpv = self.dtype.bytes_per_voxel();
        let max_from_buf = self.data_le.len() / bpv.max(1);
        let n = self.voxel_count().min(max_from_buf);
        let (slope, inter) = if apply_scaling {
            self.effective_scaling()
        } else {
            (1.0, 0.0)
        };
        let mut out = Vec::with_capacity(n);
        for chunk in self.data_le.chunks_exact(bpv).take(n) {
            let raw = decode_voxel_le(self.dtype, chunk);
            out.push(raw * slope + inter);
        }
        out
    }

    /// Extract contiguous trailing-axis (`axis = -1`) planes as `Vec<Vec<f64>>`
    /// for SMART `+1D` segmentation & PL0 composite evaluation.
    /// If `self.dims.len() == 3`, returns 1 plane of length `X * Y * Z`.
    /// If `self.dims.len() >= 4`, returns `P = *dims.last()` planes, each of length `total / P`.
    pub fn trailing_axis_planes_f64(&self, apply_scaling: bool) -> Vec<Vec<f64>> {
        let all = self.to_f64_voxels(apply_scaling);
        if self.dims.len() <= 3 {
            return vec![all];
        }
        let n_planes = (*self.dims.last().unwrap_or(&1)).max(1);
        let plane_len = all.len() / n_planes;
        (0..n_planes)
            .map(|p| all[p * plane_len..(p + 1) * plane_len].to_vec())
            .collect()
    }

    /// Read a `.nii.gz` (or `.nii` for external non-SMART inputs) from disk.
    /// Uses `MultiGzDecoder` (BGZF-safe) with a configurable decompression cap to prevent gzip bombs.
    pub fn read_from_path(path: &Path) -> io::Result<Self> {
        let limit = max_nifti_decompressed_bytes();
        let is_gz = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase().ends_with(".gz"))
            .unwrap_or(false);
        let raw = if is_gz {
            let dec = MultiGzDecoder::new(File::open(path)?);
            let mut buf = Vec::new();
            dec.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
            if (buf.len() as u64) > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "decompressed NIfTI '{}' exceeds maximum allowed size ({limit} bytes)",
                        path.display()
                    ),
                ));
            }
            buf
        } else {
            let meta = std::fs::metadata(path)?;
            if meta.len() > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "NIfTI '{}' ({} bytes) exceeds maximum allowed size ({limit} bytes)",
                        path.display(),
                        meta.len()
                    ),
                ));
            }
            std::fs::read(path)?
        };
        Self::parse_uncompressed(&raw)
    }

    /// Parse uncompressed NIfTI-1 or NIfTI-2 bytes (auto-detecting version and endianness).
    pub fn parse_uncompressed(raw: &[u8]) -> io::Result<Self> {
        if raw.len() < 348 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("NIfTI stream too short ({} bytes)", raw.len()),
            ));
        }
        let b4 = [raw[0], raw[1], raw[2], raw[3]];
        let sz_le = i32::from_le_bytes(b4);
        let sz_be = i32::from_be_bytes(b4);
        if sz_le == 348 {
            parse_nifti1(raw, true)
        } else if sz_be == 348 {
            parse_nifti1(raw, false)
        } else if sz_le == 540 {
            parse_nifti2(raw, true)
        } else if sz_be == 540 {
            parse_nifti2(raw, false)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid NIfTI sizeof_hdr ({sz_le}/{sz_be})"),
            ))
        }
    }

    /// Serialize to uncompressed NIfTI-1 or NIfTI-2 bytes (little-endian).
    pub fn to_uncompressed_bytes(
        &self,
        version_override: Option<NiftiVersion>,
    ) -> io::Result<Vec<u8>> {
        let ver = version_override.unwrap_or(self.version);
        match ver {
            NiftiVersion::Nifti1 => {
                if !self.fits_nifti1() {
                    return serialize_nifti2(self);
                }
                serialize_nifti1(self)
            }
            NiftiVersion::Nifti2 => serialize_nifti2(self),
        }
    }

    /// Write deterministic `.nii.gz` (`mtime = 0`, `os = 255`, empty filename) so identical volumes
    /// produce bit-identical bytes and deterministic BLAKE3 hashes across all platforms.
    pub fn write_nii_gz(
        &self,
        dst_path: &Path,
        version_override: Option<NiftiVersion>,
    ) -> io::Result<()> {
        let bytes = self.to_nii_gz_bytes(version_override)?;
        if let Some(p) = dst_path.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::write(dst_path, bytes)
    }

    pub fn to_nii_gz_bytes(&self, version_override: Option<NiftiVersion>) -> io::Result<Vec<u8>> {
        let uncompressed = self.to_uncompressed_bytes(version_override)?;
        let mut enc = GzBuilder::new()
            .mtime(0)
            .operating_system(255)
            .write(Vec::new(), Compression::default());
        enc.write_all(&uncompressed)?;
        enc.finish()
    }
}

/// Detect the NIfTI version (`Nifti1` | `Nifti2`) of a `.nii.gz` file by reading only its first 4 bytes.
pub fn detect_nifti_gz_version(path: &Path) -> io::Result<NiftiVersion> {
    let mut dec = MultiGzDecoder::new(File::open(path)?);
    let mut b = [0u8; 4];
    dec.read_exact(&mut b)?;
    let le = i32::from_le_bytes(b);
    let be = i32::from_be_bytes(b);
    if le == 348 || be == 348 {
        Ok(NiftiVersion::Nifti1)
    } else if le == 540 || be == 540 {
        Ok(NiftiVersion::Nifti2)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unrecognized NIfTI header size ({le}/{be})"),
        ))
    }
}

/// Stream-read ONLY the first 540 bytes of a `.nii.gz` (or `.nii`) file and parse dimensions,
/// datatype, and pixdims without decompressing or allocating voxel data.
pub fn read_nifti_header(path: &Path) -> io::Result<NiftiHeaderInfo> {
    let is_gz = path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase().ends_with(".gz"))
        .unwrap_or(false);
    let mut hdr = vec![0u8; 540];
    let mut read_total = 0usize;
    if is_gz {
        let mut dec = MultiGzDecoder::new(File::open(path)?);
        while read_total < hdr.len() {
            match dec.read(&mut hdr[read_total..]) {
                Ok(0) => break,
                Ok(n) => read_total += n,
                Err(e) => return Err(e),
            }
        }
    } else {
        let mut f = File::open(path)?;
        while read_total < hdr.len() {
            match f.read(&mut hdr[read_total..]) {
                Ok(0) => break,
                Ok(n) => read_total += n,
                Err(e) => return Err(e),
            }
        }
    }
    if read_total < 348 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("truncated NIfTI header ({read_total} bytes)"),
        ));
    }
    let b4 = [hdr[0], hdr[1], hdr[2], hdr[3]];
    let sz_le = i32::from_le_bytes(b4);
    let sz_be = i32::from_be_bytes(b4);
    if sz_le == 348 || sz_be == 348 {
        let le = sz_le == 348;
        if &hdr[344..348] != b"n+1\0" && &hdr[344..348] != b"ni1\0" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid NIfTI-1 magic",
            ));
        }
        let ndim = read_i16(&hdr, 40, le).clamp(1, 7) as usize;
        let mut dims = Vec::with_capacity(ndim);
        for i in 0..ndim {
            let d = read_i16(&hdr, 42 + i * 2, le);
            if d <= 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("non-positive NIfTI-1 dim[{}]={d}", i + 1),
                ));
            }
            dims.push(d as usize);
        }
        let dtype = NiftiDType::from_code(read_i16(&hdr, 70, le))?;
        let mut pixdim = [1.0f64; 8];
        for (i, slot) in pixdim.iter_mut().enumerate() {
            *slot = read_f32(&hdr, 76 + i * 4, le) as f64;
        }
        Ok(NiftiHeaderInfo {
            version: NiftiVersion::Nifti1,
            dims,
            dtype,
            pixdim,
        })
    } else if (sz_le == 540 || sz_be == 540) && read_total >= 540 {
        let le = sz_le == 540;
        if &hdr[4..8] != b"n+2\0" && &hdr[4..8] != b"ni2\0" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid NIfTI-2 magic",
            ));
        }
        let dtype = NiftiDType::from_code(read_i16(&hdr, 12, le))?;
        let ndim = read_i64(&hdr, 16, le).clamp(1, 7) as usize;
        let mut dims = Vec::with_capacity(ndim);
        for i in 0..ndim {
            let d = read_i64(&hdr, 24 + i * 8, le);
            if d <= 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("non-positive NIfTI-2 dim[{}]={d}", i + 1),
                ));
            }
            let d_usize = usize::try_from(d).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "NIfTI-2 dimension overflow")
            })?;
            dims.push(d_usize);
        }
        let mut pixdim = [1.0f64; 8];
        for (i, slot) in pixdim.iter_mut().enumerate() {
            *slot = read_f64(&hdr, 104 + i * 8, le);
        }
        Ok(NiftiHeaderInfo {
            version: NiftiVersion::Nifti2,
            dims,
            dtype,
            pixdim,
        })
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unrecognized NIfTI sizeof_hdr ({sz_le}/{sz_be})"),
        ))
    }
}

#[inline]
fn decode_voxel_le(dtype: NiftiDType, chunk: &[u8]) -> f64 {
    match dtype {
        NiftiDType::U8 => chunk[0] as f64,
        NiftiDType::I8 => (chunk[0] as i8) as f64,
        NiftiDType::I16 => i16::from_le_bytes([chunk[0], chunk[1]]) as f64,
        NiftiDType::U16 => u16::from_le_bytes([chunk[0], chunk[1]]) as f64,
        NiftiDType::I32 => i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64,
        NiftiDType::U32 => u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64,
        NiftiDType::I64 => i64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]) as f64,
        NiftiDType::U64 => u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]) as f64,
        NiftiDType::F32 => f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64,
        NiftiDType::F64 => f64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]),
    }
}

#[inline]
fn read_i16(raw: &[u8], o: usize, le: bool) -> i16 {
    let b = [raw[o], raw[o + 1]];
    if le {
        i16::from_le_bytes(b)
    } else {
        i16::from_be_bytes(b)
    }
}

#[inline]
fn read_i32(raw: &[u8], o: usize, le: bool) -> i32 {
    let b = [raw[o], raw[o + 1], raw[o + 2], raw[o + 3]];
    if le {
        i32::from_le_bytes(b)
    } else {
        i32::from_be_bytes(b)
    }
}

#[inline]
fn read_i64(raw: &[u8], o: usize, le: bool) -> i64 {
    let b = [
        raw[o],
        raw[o + 1],
        raw[o + 2],
        raw[o + 3],
        raw[o + 4],
        raw[o + 5],
        raw[o + 6],
        raw[o + 7],
    ];
    if le {
        i64::from_le_bytes(b)
    } else {
        i64::from_be_bytes(b)
    }
}

#[inline]
fn read_f32(raw: &[u8], o: usize, le: bool) -> f32 {
    let b = [raw[o], raw[o + 1], raw[o + 2], raw[o + 3]];
    if le {
        f32::from_le_bytes(b)
    } else {
        f32::from_be_bytes(b)
    }
}

#[inline]
fn read_f64(raw: &[u8], o: usize, le: bool) -> f64 {
    let b = [
        raw[o],
        raw[o + 1],
        raw[o + 2],
        raw[o + 3],
        raw[o + 4],
        raw[o + 5],
        raw[o + 6],
        raw[o + 7],
    ];
    if le {
        f64::from_le_bytes(b)
    } else {
        f64::from_be_bytes(b)
    }
}

// ============================================================================
// NIfTI-1 (348B header + 4B extender = 352B vox_offset)
// Per nifti1.h: sizeof_hdr=0..4, data_type=4..14, db_name=14..32, extents=32..36
// ============================================================================

fn parse_nifti1(raw: &[u8], le: bool) -> io::Result<NiftiVolume> {
    if &raw[344..348] != b"n+1\0" && &raw[344..348] != b"ni1\0" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid NIfTI-1 magic",
        ));
    }

    let ndim = read_i16(raw, 40, le).clamp(1, 7) as usize;
    let mut dims = Vec::with_capacity(ndim);
    for i in 0..ndim {
        let d = read_i16(raw, 42 + i * 2, le);
        if d <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("non-positive NIfTI-1 dim[{}]={d}", i + 1),
            ));
        }
        dims.push(d as usize);
    }

    let intent_code = read_i16(raw, 68, le) as i32;
    let dtype = NiftiDType::from_code(read_i16(raw, 70, le))?;
    let mut pixdim = [1.0f64; 8];
    for (i, slot) in pixdim.iter_mut().enumerate() {
        *slot = read_f32(raw, 76 + i * 4, le) as f64;
    }
    let vox_offset_raw = read_f32(raw, 108, le);
    if !vox_offset_raw.is_finite()
        || vox_offset_raw < 0.0
        || (vox_offset_raw as f64) > (raw.len() as f64)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid NIfTI-1 vox_offset ({vox_offset_raw})"),
        ));
    }
    let vox_offset = (vox_offset_raw as usize).max(352);
    let scl_slope = read_f32(raw, 112, le) as f64;
    let scl_inter = read_f32(raw, 116, le) as f64;
    let xyzt_units = raw[123] as i32;

    // Official nifti1.h: db_name[18] is at byte offset 14..32 (extents is 32..36).
    let mut db_name = [0u8; 18];
    db_name.copy_from_slice(&raw[14..32]);
    let mut descrip = [0u8; 80];
    descrip.copy_from_slice(&raw[148..228]);
    let mut aux_file = [0u8; 24];
    aux_file.copy_from_slice(&raw[228..252]);

    let qform_code = read_i16(raw, 252, le) as i32;
    let sform_code = read_i16(raw, 254, le) as i32;
    let quatern = [
        read_f32(raw, 256, le) as f64,
        read_f32(raw, 260, le) as f64,
        read_f32(raw, 264, le) as f64,
    ];
    let qoffset = [
        read_f32(raw, 268, le) as f64,
        read_f32(raw, 272, le) as f64,
        read_f32(raw, 276, le) as f64,
    ];
    let sform: Mat4 = [
        [
            read_f32(raw, 280, le) as f64,
            read_f32(raw, 284, le) as f64,
            read_f32(raw, 288, le) as f64,
            read_f32(raw, 292, le) as f64,
        ],
        [
            read_f32(raw, 296, le) as f64,
            read_f32(raw, 300, le) as f64,
            read_f32(raw, 304, le) as f64,
            read_f32(raw, 308, le) as f64,
        ],
        [
            read_f32(raw, 312, le) as f64,
            read_f32(raw, 316, le) as f64,
            read_f32(raw, 320, le) as f64,
            read_f32(raw, 324, le) as f64,
        ],
        [0.0, 0.0, 0.0, 1.0],
    ];

    let affine = if sform_code > 0 {
        sform
    } else if qform_code > 0 {
        nifti_qform_to_mat4(
            quatern,
            qoffset,
            [pixdim[1], pixdim[2], pixdim[3]],
            pixdim[0],
        )
    } else {
        let mut diag = IDENTITY_MAT4;
        diag[0][0] = if pixdim[1] > 0.0 { pixdim[1] } else { 1.0 };
        diag[1][1] = if pixdim[2] > 0.0 { pixdim[2] } else { 1.0 };
        diag[2][2] = if pixdim[3] > 0.0 { pixdim[3] } else { 1.0 };
        diag
    };

    let data_le = extract_voxel_bytes(raw, vox_offset, &dims, dtype, le)?;
    Ok(NiftiVolume {
        version: NiftiVersion::Nifti1,
        dims,
        pixdim,
        dtype,
        scl_slope,
        scl_inter,
        qform_code,
        sform_code,
        affine,
        intent_code,
        xyzt_units,
        descrip,
        aux_file,
        db_name,
        data_le,
    })
}

fn serialize_nifti1(vol: &NiftiVolume) -> io::Result<Vec<u8>> {
    let mut hdr = vec![0u8; 352];
    hdr[0..4].copy_from_slice(&348i32.to_le_bytes());
    // Official nifti1.h: db_name[18] is at byte offset 14..32 (leaving extents at 32..36 untouched)
    hdr[14..32].copy_from_slice(&vol.db_name);
    hdr[39] = 0; // dim_info

    hdr[40..42].copy_from_slice(&(vol.dims.len() as i16).to_le_bytes());
    for (i, &d) in vol.dims.iter().take(7).enumerate() {
        hdr[42 + i * 2..44 + i * 2].copy_from_slice(&(d as i16).to_le_bytes());
    }

    hdr[68..70].copy_from_slice(&(vol.intent_code as i16).to_le_bytes());
    hdr[70..72].copy_from_slice(&vol.dtype.code().to_le_bytes());
    hdr[72..74].copy_from_slice(&vol.dtype.bitpix().to_le_bytes());

    let (quatern, qoffset, qfac, qpix, has_shear) = mat4_to_nifti_qform(&vol.affine);
    let mut pixdim = vol.pixdim;
    pixdim[0] = qfac;
    if pixdim[1] <= 0.0 {
        pixdim[1] = qpix[0];
    }
    if pixdim[2] <= 0.0 {
        pixdim[2] = qpix[1];
    }
    if pixdim[3] <= 0.0 {
        pixdim[3] = qpix[2];
    }
    for (i, &pd) in pixdim.iter().enumerate() {
        hdr[76 + i * 4..80 + i * 4].copy_from_slice(&(pd as f32).to_le_bytes());
    }
    hdr[108..112].copy_from_slice(&352.0f32.to_le_bytes());
    hdr[112..116].copy_from_slice(&(vol.scl_slope as f32).to_le_bytes());
    hdr[116..120].copy_from_slice(&(vol.scl_inter as f32).to_le_bytes());
    hdr[123] = vol.xyzt_units as u8;
    hdr[148..228].copy_from_slice(&vol.descrip);
    hdr[228..252].copy_from_slice(&vol.aux_file);

    let qcode = if has_shear {
        0i16
    } else {
        vol.qform_code.max(1) as i16
    };
    let scode = vol.sform_code.max(1) as i16;
    hdr[252..254].copy_from_slice(&qcode.to_le_bytes());
    hdr[254..256].copy_from_slice(&scode.to_le_bytes());
    for i in 0..3 {
        hdr[256 + i * 4..260 + i * 4].copy_from_slice(&(quatern[i] as f32).to_le_bytes());
        hdr[268 + i * 4..272 + i * 4].copy_from_slice(&(qoffset[i] as f32).to_le_bytes());
    }
    for row in 0..3 {
        for col in 0..4 {
            let off = 280 + (row * 4 + col) * 4;
            hdr[off..off + 4].copy_from_slice(&(vol.affine[row][col] as f32).to_le_bytes());
        }
    }
    hdr[344..348].copy_from_slice(b"n+1\0");
    // Bytes 348..352 remain 0 (no NIfTI extensions)
    hdr.extend_from_slice(&vol.data_le);
    Ok(hdr)
}

// ============================================================================
// NIfTI-2 (540B header + 4B extender = 544B vox_offset)
// ============================================================================

fn parse_nifti2(raw: &[u8], le: bool) -> io::Result<NiftiVolume> {
    if raw.len() < 540 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated NIfTI-2 header",
        ));
    }
    if &raw[4..8] != b"n+2\0" && &raw[4..8] != b"ni2\0" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid NIfTI-2 magic",
        ));
    }

    let dtype = NiftiDType::from_code(read_i16(raw, 12, le))?;
    let ndim = read_i64(raw, 16, le).clamp(1, 7) as usize;
    let mut dims = Vec::with_capacity(ndim);
    for i in 0..ndim {
        let d = read_i64(raw, 24 + i * 8, le);
        if d <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("non-positive NIfTI-2 dim[{}]={d}", i + 1),
            ));
        }
        let d_usize = usize::try_from(d).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "NIfTI-2 dimension overflow")
        })?;
        dims.push(d_usize);
    }

    let mut pixdim = [1.0f64; 8];
    for (i, slot) in pixdim.iter_mut().enumerate() {
        *slot = read_f64(raw, 104 + i * 8, le);
    }
    let vox_offset_raw = read_i64(raw, 168, le);
    if vox_offset_raw < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("negative NIfTI-2 vox_offset ({vox_offset_raw})"),
        ));
    }
    let vox_offset = usize::try_from(vox_offset_raw)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "NIfTI-2 vox_offset overflow"))?
        .max(544);
    let scl_slope = read_f64(raw, 176, le);
    let scl_inter = read_f64(raw, 184, le);

    let mut descrip = [0u8; 80];
    descrip.copy_from_slice(&raw[240..320]);
    let mut aux_file = [0u8; 24];
    aux_file.copy_from_slice(&raw[320..344]);

    let qform_code = read_i32(raw, 344, le);
    let sform_code = read_i32(raw, 348, le);
    let quatern = [
        read_f64(raw, 352, le),
        read_f64(raw, 360, le),
        read_f64(raw, 368, le),
    ];
    let qoffset = [
        read_f64(raw, 376, le),
        read_f64(raw, 384, le),
        read_f64(raw, 392, le),
    ];
    let sform: Mat4 = [
        [
            read_f64(raw, 400, le),
            read_f64(raw, 408, le),
            read_f64(raw, 416, le),
            read_f64(raw, 424, le),
        ],
        [
            read_f64(raw, 432, le),
            read_f64(raw, 440, le),
            read_f64(raw, 448, le),
            read_f64(raw, 456, le),
        ],
        [
            read_f64(raw, 464, le),
            read_f64(raw, 472, le),
            read_f64(raw, 480, le),
            read_f64(raw, 488, le),
        ],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let intent_code = read_i32(raw, 504, le);
    let xyzt_units = read_i32(raw, 500, le);

    let affine = if sform_code > 0 {
        sform
    } else if qform_code > 0 {
        nifti_qform_to_mat4(
            quatern,
            qoffset,
            [pixdim[1], pixdim[2], pixdim[3]],
            pixdim[0],
        )
    } else {
        let mut diag = IDENTITY_MAT4;
        diag[0][0] = if pixdim[1] > 0.0 { pixdim[1] } else { 1.0 };
        diag[1][1] = if pixdim[2] > 0.0 { pixdim[2] } else { 1.0 };
        diag[2][2] = if pixdim[3] > 0.0 { pixdim[3] } else { 1.0 };
        diag
    };

    let data_le = extract_voxel_bytes(raw, vox_offset, &dims, dtype, le)?;
    Ok(NiftiVolume {
        version: NiftiVersion::Nifti2,
        dims,
        pixdim,
        dtype,
        scl_slope,
        scl_inter,
        qform_code,
        sform_code,
        affine,
        intent_code,
        xyzt_units,
        descrip,
        aux_file,
        db_name: [0u8; 18],
        data_le,
    })
}

fn serialize_nifti2(vol: &NiftiVolume) -> io::Result<Vec<u8>> {
    let mut hdr = vec![0u8; 544];
    hdr[0..4].copy_from_slice(&540i32.to_le_bytes());
    hdr[4..12].copy_from_slice(b"n+2\0\r\n\x1a\n");
    hdr[12..14].copy_from_slice(&vol.dtype.code().to_le_bytes());
    hdr[14..16].copy_from_slice(&vol.dtype.bitpix().to_le_bytes());
    hdr[16..24].copy_from_slice(&(vol.dims.len() as i64).to_le_bytes());
    for (i, &d) in vol.dims.iter().take(7).enumerate() {
        hdr[24 + i * 8..32 + i * 8].copy_from_slice(&(d as i64).to_le_bytes());
    }

    let (quatern, qoffset, qfac, qpix, has_shear) = mat4_to_nifti_qform(&vol.affine);
    let mut pixdim = vol.pixdim;
    pixdim[0] = qfac;
    if pixdim[1] <= 0.0 {
        pixdim[1] = qpix[0];
    }
    if pixdim[2] <= 0.0 {
        pixdim[2] = qpix[1];
    }
    if pixdim[3] <= 0.0 {
        pixdim[3] = qpix[2];
    }
    for (i, &pd) in pixdim.iter().enumerate() {
        hdr[104 + i * 8..112 + i * 8].copy_from_slice(&pd.to_le_bytes());
    }
    hdr[168..176].copy_from_slice(&544i64.to_le_bytes());
    hdr[176..184].copy_from_slice(&vol.scl_slope.to_le_bytes());
    hdr[184..192].copy_from_slice(&vol.scl_inter.to_le_bytes());
    hdr[240..320].copy_from_slice(&vol.descrip);
    hdr[320..344].copy_from_slice(&vol.aux_file);

    let qcode = if has_shear {
        0i32
    } else {
        vol.qform_code.max(1)
    };
    let scode = vol.sform_code.max(1);
    hdr[344..348].copy_from_slice(&qcode.to_le_bytes());
    hdr[348..352].copy_from_slice(&scode.to_le_bytes());
    for i in 0..3 {
        hdr[352 + i * 8..360 + i * 8].copy_from_slice(&quatern[i].to_le_bytes());
        hdr[376 + i * 8..384 + i * 8].copy_from_slice(&qoffset[i].to_le_bytes());
    }
    for row in 0..3 {
        for col in 0..4 {
            let off = 400 + (row * 4 + col) * 8;
            hdr[off..off + 8].copy_from_slice(&vol.affine[row][col].to_le_bytes());
        }
    }
    hdr[500..504].copy_from_slice(&vol.xyzt_units.to_le_bytes());
    hdr[504..508].copy_from_slice(&vol.intent_code.to_le_bytes());
    // Bytes 540..544 remain 0 (no NIfTI extensions)
    hdr.extend_from_slice(&vol.data_le);
    Ok(hdr)
}

fn extract_voxel_bytes(
    raw: &[u8],
    vox_offset: usize,
    dims: &[usize],
    dtype: NiftiDType,
    le: bool,
) -> io::Result<Vec<u8>> {
    let bpv = dtype.bytes_per_voxel();
    let count: usize = dims
        .iter()
        .copied()
        .try_fold(1usize, |acc, d| acc.checked_mul(d))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "NIfTI dimensions overflow"))?;
    let expected = count
        .checked_mul(bpv)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "NIfTI byte size overflow"))?;
    let end = vox_offset.checked_add(expected).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "NIfTI vox_offset + voxel size overflow",
        )
    })?;
    if end > raw.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "truncated NIfTI voxel data: need {} bytes at offset {}, stream has {} bytes",
                expected,
                vox_offset,
                raw.len()
            ),
        ));
    }
    let slice = &raw[vox_offset..end];
    if le || bpv == 1 {
        Ok(slice.to_vec())
    } else {
        // Byte-swap big-endian payloads into canonical little-endian
        let mut out = Vec::with_capacity(expected);
        for chunk in slice.chunks_exact(bpv) {
            for &b in chunk.iter().rev() {
                out.push(b);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nifti1_db_name_uses_exact_14_to_32_offset_leaving_extents_intact() {
        let mut vol = NiftiVolume::new(
            NiftiVersion::Nifti1,
            vec![2, 2, 2],
            [1.0, 1.0, 1.0],
            NiftiDType::U8,
            IDENTITY_MAT4,
            vec![0u8; 8],
        );
        vol.db_name[..6].copy_from_slice(b"SECRET");
        let mut bytes = vol
            .to_uncompressed_bytes(Some(NiftiVersion::Nifti1))
            .unwrap();
        assert_eq!(&bytes[14..20], b"SECRET");
        // Set standard ANALYZE/NIfTI-1 extents=16384 at 32..36 and verify db_name ignores it
        bytes[32..36].copy_from_slice(&16384i32.to_le_bytes());
        let parsed = NiftiVolume::parse_uncompressed(&bytes).unwrap();
        assert_eq!(&parsed.db_name[..6], b"SECRET");
        assert_eq!(&parsed.db_name[6..], &[0u8; 12]);
    }

    #[test]
    fn rejects_overflowing_and_non_finite_vox_offset() {
        let vol = NiftiVolume::new(
            NiftiVersion::Nifti1,
            vec![2, 2, 2],
            [1.0, 1.0, 1.0],
            NiftiDType::U8,
            IDENTITY_MAT4,
            vec![0u8; 8],
        );
        let base = vol
            .to_uncompressed_bytes(Some(NiftiVersion::Nifti1))
            .unwrap();

        for bad_off in [f32::MAX, f32::NAN, f32::INFINITY, -10.0] {
            let mut crafted = base.clone();
            crafted[108..112].copy_from_slice(&bad_off.to_le_bytes());
            assert!(
                NiftiVolume::parse_uncompressed(&crafted).is_err(),
                "expected rejection for NIfTI-1 vox_offset={bad_off}"
            );
        }

        // NIfTI-2 i64::MAX vox_offset
        let vol2 = NiftiVolume::new(
            NiftiVersion::Nifti2,
            vec![2, 2, 2],
            [1.0, 1.0, 1.0],
            NiftiDType::U8,
            IDENTITY_MAT4,
            vec![0u8; 8],
        );
        let mut crafted2 = vol2
            .to_uncompressed_bytes(Some(NiftiVersion::Nifti2))
            .unwrap();
        crafted2[168..176].copy_from_slice(&i64::MAX.to_le_bytes());
        assert!(NiftiVolume::parse_uncompressed(&crafted2).is_err());

        crafted2[168..176].copy_from_slice(&(-1i64).to_le_bytes());
        assert!(NiftiVolume::parse_uncompressed(&crafted2).is_err());
    }
}
