//! Exact `f64` 4x4 spatial affine math for NIfTI `qform`/`sform` and DICOM LPS <-> NIfTI RAS+ conversion.

pub type Mat4 = [[f64; 4]; 4];
pub type Vec3 = [f64; 3];

pub const IDENTITY_MAT4: Mat4 = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

pub fn dot3(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub fn cross3(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub fn norm3(a: Vec3) -> f64 {
    dot3(a, a).sqrt()
}

pub fn normalize3(a: Vec3) -> Vec3 {
    let n = norm3(a);
    if n < 1e-12 {
        [0.0, 0.0, 1.0]
    } else {
        [a[0] / n, a[1] / n, a[2] / n]
    }
}

pub fn sub3(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub fn mat4_mul_point(m: &Mat4, p: Vec3) -> Vec3 {
    [
        m[0][0] * p[0] + m[0][1] * p[1] + m[0][2] * p[2] + m[0][3],
        m[1][0] * p[0] + m[1][1] * p[1] + m[1][2] * p[2] + m[1][3],
        m[2][0] * p[0] + m[2][1] * p[1] + m[2][2] * p[2] + m[2][3],
    ]
}

/// Convert a 4x4 affine between DICOM LPS and NIfTI RAS+ (`diag(-1, -1, 1, 1) * M`).
/// This transformation is its own inverse.
pub fn flip_lps_ras(m: &Mat4) -> Mat4 {
    let mut out = *m;
    for row in &mut out[..2] {
        for cell in row.iter_mut() {
            *cell = -*cell;
        }
    }
    out
}

/// Build NIfTI RAS+ 4x4 affine from DICOM slice geometry:
/// - `iop`: `[rx, ry, rz, cx, cy, cz]` (`ImageOrientationPatient`)
/// - `pixel_spacing`: `[row_spacing (Δr along c), col_spacing (Δc along r)]` (`PixelSpacing`)
/// - `first_ipp`: `ImagePositionPatient` of slice 0
/// - `last_ipp`: `ImagePositionPatient` of slice N-1 (optional if N==1)
/// - `num_slices`: number of stacked slices
/// - `fallback_slice_spacing`: `SpacingBetweenSlices` or `SliceThickness`
pub fn dicom_to_nifti_ras_affine(
    iop: [f64; 6],
    pixel_spacing: [f64; 2],
    first_ipp: Vec3,
    last_ipp: Option<Vec3>,
    num_slices: usize,
    fallback_slice_spacing: f64,
) -> (Mat4, [f64; 3]) {
    let r = normalize3([iop[0], iop[1], iop[2]]); // column index (x) direction
    let c = normalize3([iop[3], iop[4], iop[5]]); // row index (y) direction
    let n = normalize3(cross3(r, c));

    // DICOM PixelSpacing is [row_spacing, col_spacing]
    let delta_r = if pixel_spacing[0] > 0.0 {
        pixel_spacing[0]
    } else {
        1.0
    };
    let delta_c = if pixel_spacing[1] > 0.0 {
        pixel_spacing[1]
    } else {
        1.0
    };

    let slice_step = if num_slices > 1 {
        if let Some(last) = last_ipp {
            let diff = sub3(last, first_ipp);
            let step = [
                diff[0] / ((num_slices - 1) as f64),
                diff[1] / ((num_slices - 1) as f64),
                diff[2] / ((num_slices - 1) as f64),
            ];
            if norm3(step) > 1e-9 {
                step
            } else {
                let dz = if fallback_slice_spacing > 0.0 {
                    fallback_slice_spacing
                } else {
                    1.0
                };
                [n[0] * dz, n[1] * dz, n[2] * dz]
            }
        } else {
            let dz = if fallback_slice_spacing > 0.0 {
                fallback_slice_spacing
            } else {
                1.0
            };
            [n[0] * dz, n[1] * dz, n[2] * dz]
        }
    } else {
        let dz = if fallback_slice_spacing > 0.0 {
            fallback_slice_spacing
        } else {
            1.0
        };
        [n[0] * dz, n[1] * dz, n[2] * dz]
    };

    let col_x = [r[0] * delta_c, r[1] * delta_c, r[2] * delta_c];
    let col_y = [c[0] * delta_r, c[1] * delta_r, c[2] * delta_r];
    let col_z = slice_step;
    let dz_norm = norm3(col_z).max(1e-6);

    let m_lps: Mat4 = [
        [col_x[0], col_y[0], col_z[0], first_ipp[0]],
        [col_x[1], col_y[1], col_z[1], first_ipp[1]],
        [col_x[2], col_y[2], col_z[2], first_ipp[2]],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let m_ras = flip_lps_ras(&m_lps);
    (m_ras, [delta_c, delta_r, dz_norm])
}

/// Extract DICOM slice geometry (`iop`, `pixel_spacing = [row, col]`, `slice_thickness`, `ipp_for_slice(k)`)
/// from a NIfTI RAS+ 4x4 affine.
#[derive(Debug, Clone)]
pub struct ExtractedDicomGeometry {
    pub m_lps: Mat4,
    pub iop: [f64; 6],
    /// `[row_spacing, col_spacing]` per DICOM (0028,0030)
    pub pixel_spacing: [f64; 2],
    pub slice_spacing: f64,
}

impl ExtractedDicomGeometry {
    pub fn from_nifti_ras(m_ras: &Mat4) -> Self {
        let m_lps = flip_lps_ras(m_ras);
        let vx = [m_lps[0][0], m_lps[1][0], m_lps[2][0]];
        let vy = [m_lps[0][1], m_lps[1][1], m_lps[2][1]];
        let vz = [m_lps[0][2], m_lps[1][2], m_lps[2][2]];
        let col_spacing = norm3(vx).max(1e-6);
        let row_spacing = norm3(vy).max(1e-6);
        let slice_spacing = norm3(vz).max(1e-6);
        let rx = normalize3(vx);
        let ry = normalize3(vy);
        Self {
            m_lps,
            iop: [rx[0], rx[1], rx[2], ry[0], ry[1], ry[2]],
            pixel_spacing: [row_spacing, col_spacing],
            slice_spacing,
        }
    }

    pub fn ipp_for_slice(&self, k: usize) -> Vec3 {
        mat4_mul_point(&self.m_lps, [0.0, 0.0, k as f64])
    }
}

/// Decompose a NIfTI RAS+ 4x4 affine into NIfTI qform parameters `(quatern_b, quatern_c, quatern_d, qoffset, qfac, pixdim_xyz, has_shear)`.
pub fn mat4_to_nifti_qform(m: &Mat4) -> ([f64; 3], [f64; 3], f64, [f64; 3], bool) {
    let mut r = [
        [m[0][0], m[0][1], m[0][2]],
        [m[1][0], m[1][1], m[1][2]],
        [m[2][0], m[2][1], m[2][2]],
    ];
    let qoffset = [m[0][3], m[1][3], m[2][3]];

    let mut dx = (r[0][0] * r[0][0] + r[1][0] * r[1][0] + r[2][0] * r[2][0]).sqrt();
    let mut dy = (r[0][1] * r[0][1] + r[1][1] * r[1][1] + r[2][1] * r[2][1]).sqrt();
    let mut dz = (r[0][2] * r[0][2] + r[1][2] * r[1][2] + r[2][2] * r[2][2]).sqrt();
    if dx < 1e-12 {
        dx = 1.0;
    }
    if dy < 1e-12 {
        dy = 1.0;
    }
    if dz < 1e-12 {
        dz = 1.0;
    }

    for row in &mut r {
        row[0] /= dx;
        row[1] /= dy;
        row[2] /= dz;
    }

    let c0 = [r[0][0], r[1][0], r[2][0]];
    let c1 = [r[0][1], r[1][1], r[2][1]];
    let c2 = [r[0][2], r[1][2], r[2][2]];
    let max_shear = dot3(c0, c1)
        .abs()
        .max(dot3(c0, c2).abs())
        .max(dot3(c1, c2).abs());
    let has_shear = max_shear > 1e-4;

    let det = r[0][0] * (r[1][1] * r[2][2] - r[1][2] * r[2][1])
        - r[0][1] * (r[1][0] * r[2][2] - r[1][2] * r[2][0])
        + r[0][2] * (r[1][0] * r[2][1] - r[1][1] * r[2][0]);

    let qfac = if det < 0.0 {
        for row in &mut r {
            row[2] = -row[2];
        }
        -1.0
    } else {
        1.0
    };

    // Orthogonalize via polar projection (exact when orthogonal)
    let r = polar_orthogonalize(r);

    // Standard NIfTI-1/2 `nifti_mat44_to_quatern` extraction
    let mut a = r[0][0] + r[1][1] + r[2][2] + 1.0;
    let (b, c, d);
    if a > 0.5 {
        a = 0.5 * a.sqrt();
        b = 0.25 * (r[2][1] - r[1][2]) / a;
        c = 0.25 * (r[0][2] - r[2][0]) / a;
        d = 0.25 * (r[1][0] - r[0][1]) / a;
    } else {
        let xd = 1.0 + r[0][0] - (r[1][1] + r[2][2]);
        let yd = 1.0 + r[1][1] - (r[0][0] + r[2][2]);
        let zd = 1.0 + r[2][2] - (r[0][0] + r[1][1]);
        if xd > 1.0 {
            let mut bb = 0.5 * xd.sqrt();
            let mut cc = 0.25 * (r[0][1] + r[1][0]) / bb;
            let mut dd = 0.25 * (r[0][2] + r[2][0]) / bb;
            let aa = 0.25 * (r[2][1] - r[1][2]) / bb;
            if aa < 0.0 {
                bb = -bb;
                cc = -cc;
                dd = -dd;
            }
            b = bb;
            c = cc;
            d = dd;
        } else if yd > 1.0 {
            let mut cc = 0.5 * yd.sqrt();
            let mut bb = 0.25 * (r[0][1] + r[1][0]) / cc;
            let mut dd = 0.25 * (r[1][2] + r[2][1]) / cc;
            let aa = 0.25 * (r[0][2] - r[2][0]) / cc;
            if aa < 0.0 {
                bb = -bb;
                cc = -cc;
                dd = -dd;
            }
            b = bb;
            c = cc;
            d = dd;
        } else {
            let mut dd = 0.5 * zd.max(0.0).sqrt();
            let mut bb = if dd > 1e-12 {
                0.25 * (r[0][2] + r[2][0]) / dd
            } else {
                0.0
            };
            let mut cc = if dd > 1e-12 {
                0.25 * (r[1][2] + r[2][1]) / dd
            } else {
                0.0
            };
            let aa = if dd > 1e-12 {
                0.25 * (r[1][0] - r[0][1]) / dd
            } else {
                0.0
            };
            if aa < 0.0 {
                bb = -bb;
                cc = -cc;
                dd = -dd;
            }
            b = bb;
            c = cc;
            d = dd;
        }
    }

    ([b, c, d], qoffset, qfac, [dx, dy, dz], has_shear)
}

/// Reconstruct 4x4 RAS+ affine from NIfTI qform parameters.
pub fn nifti_qform_to_mat4(
    quatern: [f64; 3],
    qoffset: [f64; 3],
    pixdim: [f64; 3],
    qfac: f64,
) -> Mat4 {
    let [b, c, d] = quatern;
    let a_sq = (1.0 - (b * b + c * c + d * d)).max(0.0);
    let a = a_sq.sqrt();
    let dx = if pixdim[0] > 0.0 { pixdim[0] } else { 1.0 };
    let dy = if pixdim[1] > 0.0 { pixdim[1] } else { 1.0 };
    let dz = (if pixdim[2] > 0.0 { pixdim[2] } else { 1.0 }) * if qfac < 0.0 { -1.0 } else { 1.0 };

    let r00 = a * a + b * b - c * c - d * d;
    let r01 = 2.0 * (b * c - a * d);
    let r02 = 2.0 * (b * d + a * c);
    let r10 = 2.0 * (b * c + a * d);
    let r11 = a * a + c * c - b * b - d * d;
    let r12 = 2.0 * (c * d - a * b);
    let r20 = 2.0 * (b * d - a * c);
    let r21 = 2.0 * (c * d + a * b);
    let r22 = a * a + d * d - c * c - b * b;

    [
        [r00 * dx, r01 * dy, r02 * dz, qoffset[0]],
        [r10 * dx, r11 * dy, r12 * dz, qoffset[1]],
        [r20 * dx, r21 * dy, r22 * dz, qoffset[2]],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn polar_orthogonalize(mut q: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut c0 = normalize3([q[0][0], q[1][0], q[2][0]]);
    let raw1 = [q[0][1], q[1][1], q[2][1]];
    let proj = dot3(raw1, c0);
    let c1 = normalize3([
        raw1[0] - proj * c0[0],
        raw1[1] - proj * c0[1],
        raw1[2] - proj * c0[2],
    ]);
    let c2 = normalize3(cross3(c0, c1));
    c0 = normalize3(c0);
    for i in 0..3 {
        q[i][0] = c0[i];
        q[i][1] = c1[i];
        q[i][2] = c2[i];
    }
    q
}
