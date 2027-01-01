mod common;

use common::{make_multilayer_4d_mask, make_probabilistic_4d_mask, make_seg_keys};

use git_med::smart::pl0::{Pl0Expr, parse_pl0};
use git_med::smart::segmentation::{SegmentationKeys, SegmentationType};

#[test]
fn segmentation_keys_validation_and_trailing_axis_rules() {
    // 1. Single-layer deterministic: MUST keep native 3D `(X,Y,Z)`, NOT `(X,Y,Z,1)`
    let single = SegmentationKeys::brats_default(3);
    assert!(single.validate().is_ok());
    assert_eq!(single.expected_trailing_planes(), None);
    assert!(single.validate_tensor_dims(&[16, 16, 8], 3).is_ok());
    assert!(single.validate_tensor_dims(&[16, 16, 8, 1], 3).is_err());

    // 2. Multi-layer deterministic with [0] omitted from layers: +1D on axis=-1 with L planes
    let multi = make_seg_keys(
        SegmentationType::Deterministic,
        &[("0", "background"), ("1", "tumor"), ("2", "white_matter")],
        Some(vec![("0", vec![1]), ("1", vec![2])]), // 0 omitted!
        Some(vec![("overlap", "1 and 2"), ("either", "1 xor 2")]),
    );
    assert!(multi.validate().is_ok());
    assert_eq!(multi.expected_trailing_planes(), Some(2));
    assert!(multi.validate_tensor_dims(&[8, 8, 4, 2], 3).is_ok());
    assert!(multi.validate_tensor_dims(&[8, 8, 4], 3).is_err());

    // 3. Reject spaces in label names!
    let bad_space = make_seg_keys(
        SegmentationType::Deterministic,
        &[("0", "background"), ("1", "white matter")],
        None,
        None,
    );
    assert!(bad_space.validate().is_err());

    // 4. Reject duplicate non-zero class ID across layers!
    let bad_dup = make_seg_keys(
        SegmentationType::Deterministic,
        &[("0", "bg"), ("1", "tumor"), ("2", "edema")],
        Some(vec![("0", vec![0, 1]), ("1", vec![0, 1, 2])]),
        None,
    );
    assert!(bad_dup.validate().is_err());

    // 5. Reject cyclic composite definitions!
    let cyclic = make_seg_keys(
        SegmentationType::Deterministic,
        &[("0", "bg"), ("1", "a")],
        None,
        Some(vec![("c1", "1 or c2"), ("c2", "c1 and not 0")]),
    );
    let errs = cyclic.validate().unwrap_err();
    assert!(errs.iter().any(|e| e.contains("cyclic")));
}

#[test]
fn pl0_parser_precedence_and_deterministic_and_probabilistic_eval() {
    // Precedence check: `not` > `and` > `xor` > `or`, left-associative
    let ast = parse_pl0("1 or 2 and not 3 xor 4").unwrap();
    // Should parse as: 1 or ((2 and (not 3)) xor 4)
    assert_eq!(
        ast,
        Pl0Expr::Or(
            Box::new(Pl0Expr::ClassId(1)),
            Box::new(Pl0Expr::Xor(
                Box::new(Pl0Expr::And(
                    Box::new(Pl0Expr::ClassId(2)),
                    Box::new(Pl0Expr::Not(Box::new(Pl0Expr::ClassId(3)))),
                )),
                Box::new(Pl0Expr::ClassId(4)),
            )),
        )
    );

    // Deterministic 4D multi-layer volume evaluation
    let multi_schema = make_seg_keys(
        SegmentationType::Deterministic,
        &[("0", "bg"), ("1", "tumor"), ("2", "white_matter")],
        Some(vec![("0", vec![1]), ("1", vec![2])]),
        Some(vec![
            ("both", "1 and 2"),
            ("only_tumor", "1 and not 2"),
            ("union_all", "both or only_tumor or 2"),
        ]),
    );
    let vol4d = make_multilayer_4d_mask([4, 4, 2]);
    let planes = vol4d.trailing_axis_planes_f64(false);
    assert_eq!(planes.len(), 2);
    let res = multi_schema.evaluate_composites_f64(&planes, None).unwrap();
    // idx % 3 == 0 -> class 1, idx % 2 == 0 -> class 2
    for (idx, (&both, (&only_tumor, &union_all))) in res["both"]
        .iter()
        .zip(res["only_tumor"].iter().zip(res["union_all"].iter()))
        .enumerate()
        .take(32)
    {
        let is_1 = idx.is_multiple_of(3);
        let is_2 = idx.is_multiple_of(2);
        assert_eq!(both, is_1 && is_2);
        assert_eq!(only_tumor, is_1 && !is_2);
        assert_eq!(union_all, is_1 || is_2);
    }

    // Probabilistic 4D volume evaluation (default threshold 0.5, axis=-1 sorted by layer)
    let prob_schema = make_seg_keys(
        SegmentationType::Probabilistic,
        &[("1", "necrosis"), ("2", "edema"), ("3", "enhancing")],
        Some(vec![("0", vec![1, 2]), ("1", vec![3])]),
        Some(vec![
            ("tumor_core", "1 or 3"),
            ("whole_tumor", "tumor_core or 2"),
        ]),
    );
    assert_eq!(prob_schema.expected_trailing_planes(), Some(3));
    let prob_vol = make_probabilistic_4d_mask([4, 4, 2]);
    let prob_planes = prob_vol.trailing_axis_planes_f64(false);
    let pres = prob_schema
        .evaluate_composites_f64(&prob_planes, None)
        .unwrap();
    for (idx, (&tumor_core, &whole_tumor)) in pres["tumor_core"]
        .iter()
        .zip(pres["whole_tumor"].iter())
        .enumerate()
        .take(32)
    {
        let p1 = idx.is_multiple_of(4); // 0.85 >= 0.5
        let p2 = idx % 4 == 1; // 0.75 >= 0.5
        let p3 = idx.is_multiple_of(2); // 0.60 >= 0.5
        assert_eq!(tumor_core, p1 || p3);
        assert_eq!(whole_tumor, p1 || p2 || p3);
    }
}
