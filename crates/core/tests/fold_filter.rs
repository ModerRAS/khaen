//! `content.folds[]` 的可选滤波器：线格式、字节兼容与拒绝路径。
use khaen_core::plan::{
    decode_content_for_test, encode_content_for_test, ContentSection, Fold, FoldFilter,
    FoldFilterKind, FoldFilterMode, PeqSection,
};

fn section(folds: Vec<Fold>) -> ContentSection {
    ContentSection {
        in_channels: 2,
        out_lanes: 2,
        folds,
    }
}

fn biquad() -> PeqSection {
    PeqSection {
        b0: 0.5,
        b1: -0.25,
        b2: 0.125,
        a1: -1.5,
        a2: 0.75,
    }
}

#[test]
fn fold_without_filter_is_still_eight_bytes() {
    let bytes = encode_content_for_test(&section(vec![Fold::new(0, 1, 0.5)])).expect("encode");
    // 头 6 字节（in/out/count）+ 一条 8 字节记录。
    assert_eq!(bytes.len(), 14, "无滤波器的 fold 记录必须仍是 8 字节");
    // 布局：in(2) out(2) count(2) | src(2) dst(2) gain(4)；dst 的 bit15 不得置位。
    assert_eq!(bytes[8..10], [1u8, 0u8], "dst 应原样写回，不带标记位");
}

#[test]
fn iir_filter_roundtrips_with_coefficients() {
    let filter = FoldFilter {
        kind: FoldFilterKind::LowCut,
        mode: FoldFilterMode::Iir,
        label: 3,
        hz: 60.0,
        sections: vec![biquad(), biquad()],
        taps: Vec::new(),
    };
    let mut fold = Fold::new(0, 1, 0.25);
    fold.filter = Some(filter.clone());
    let bytes = encode_content_for_test(&section(vec![fold])).expect("encode");
    let decoded = decode_content_for_test(&bytes).expect("decode");
    assert_eq!(decoded.folds[0].filter.as_ref(), Some(&filter));
    assert_eq!(decoded.folds[0].dst, 1, "标记位不能泄漏到 lane 号");
}

#[test]
fn fir_filter_roundtrips_with_taps() {
    let filter = FoldFilter {
        kind: FoldFilterKind::HighCut,
        mode: FoldFilterMode::Fir,
        label: 9,
        hz: 120.0,
        sections: Vec::new(),
        taps: vec![0.5, 0.25, 0.125, 0.0625],
    };
    let mut fold = Fold::new(1, 0, 1.0);
    fold.filter = Some(filter.clone());
    let bytes = encode_content_for_test(&section(vec![fold])).expect("encode");
    let decoded = decode_content_for_test(&bytes).expect("decode");
    assert_eq!(decoded.folds[0].filter.as_ref(), Some(&filter));
}

#[test]
fn unknown_kind_is_rejected_instead_of_silently_dropped() {
    let filter = FoldFilter {
        kind: FoldFilterKind::LowCut,
        mode: FoldFilterMode::Iir,
        label: 0,
        hz: 60.0,
        sections: vec![biquad()],
        taps: Vec::new(),
    };
    let mut fold = Fold::new(0, 1, 1.0);
    fold.filter = Some(filter);
    let mut bytes = encode_content_for_test(&section(vec![fold])).expect("encode");
    // 记录头：src(2) dst(2) gain(4) → kind 在第 15 字节（0-based 14）。
    bytes[14] = 7;
    let error = decode_content_for_test(&bytes).expect_err("未知 kind 必须报错");
    assert!(
        error.to_string().contains("unsupported fold filter kind"),
        "错误文本必须点明是不支持的 fold 滤波器，实际: {error}"
    );
}

#[test]
fn unknown_mode_is_rejected() {
    let filter = FoldFilter {
        kind: FoldFilterKind::LowCut,
        mode: FoldFilterMode::Fir,
        label: 0,
        hz: 60.0,
        sections: Vec::new(),
        taps: vec![1.0],
    };
    let mut fold = Fold::new(0, 1, 1.0);
    fold.filter = Some(filter);
    let mut bytes = encode_content_for_test(&section(vec![fold])).expect("encode");
    bytes[15] = 9; // mode
    let error = decode_content_for_test(&bytes).expect_err("未知 mode 必须报错");
    assert!(
        error.to_string().contains("unsupported fold filter mode"),
        "错误文本必须点明不支持的 mode，实际: {error}"
    );
}
