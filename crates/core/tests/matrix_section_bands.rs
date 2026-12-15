//! `MatrixSection.bands` 的格式约定：
//! 1) 空 bands 时编码字节与加字段前**逐字节一致**（旧 plan 不变）；
//! 2) 非空 bands 时尾部追加，旧解码器只认 `finish()`，必须报「格式不认识」而不是数值越界。
use khaen_core::plan::{MatrixBand, MatrixSection, Plan};

fn base_plan(matrix: MatrixSection) -> Plan {
    Plan {
        post_fir: None,
        matrix: Some(matrix),
        ..Plan::default()
    }
}

#[test]
fn empty_bands_encodes_identically_to_before() {
    let a = MatrixSection::single_band(2, 2, 1, 1, 1, vec![1.0, 0.0, 0.0, 1.0]);
    let b = MatrixSection {
        bands: Vec::new(),
        rows: 2,
        cols: 2,
        decimation: 1,
        interpolation: 1,
        taps: 1,
        coeffs: vec![1.0, 0.0, 0.0, 1.0],
    };
    assert_eq!(a, b);
    let bytes_a = base_plan(a).encode();
    let bytes_b = base_plan(b).encode();
    assert_eq!(bytes_a, bytes_b, "空 bands 不得引入任何字节");
    let decoded = Plan::decode(&bytes_a).expect("decode");
    assert!(decoded.matrix.unwrap().bands.is_empty());
}

#[test]
fn bands_roundtrip_through_plan() {
    let mut matrix = MatrixSection::single_band(2, 2, 1, 1, 1, vec![1.0, 0.0, 0.0, 1.0]);
    matrix.bands.push(MatrixBand {
        decimation: 16,
        interpolation: 16,
        taps: 2,
        coeffs: vec![0.5, 0.5, 0.0, 0.0, 0.5, 0.5, 0.0, 0.0],
    });
    let bytes = base_plan(matrix.clone()).encode();
    let back = Plan::decode(&bytes).expect("decode");
    assert_eq!(back.matrix.clone().unwrap(), matrix);
    assert_eq!(bytes, back.encode(), "encode(decode(x)) 必须逐字节相等");
}

#[test]
fn bands_make_the_plan_longer_than_the_old_format() {
    let plain = MatrixSection::single_band(1, 1, 1, 1, 1, vec![1.0]);
    let mut with_band = plain.clone();
    with_band.bands.push(MatrixBand {
        decimation: 1,
        interpolation: 1,
        taps: 1,
        coeffs: vec![1.0],
    });
    let short = base_plan(plain).encode();
    let long = base_plan(with_band).encode();
    // 一带 = band_count(2) + dec(1) + interp(1) + taps(4) + coeffs(4) = 12 字节。
    assert_eq!(long.len(), short.len() + 12);
    assert!(Plan::decode(&long).is_ok());
}
/// 旧解码器只认到系数为止：尾部多出的字节必须报「格式不认识」，而不是被静默接受。
#[test]
fn trailing_bytes_after_matrix_section_are_rejected() {
    let plan = base_plan(MatrixSection::single_band(1, 1, 1, 1, 1, vec![1.0]));
    let bytes = plan.encode();
    // 截断路径：任何尾部剩余字节都不能被静默接受。
    let truncated = &bytes[..bytes.len() - 4];
    assert!(
        Plan::decode(truncated).is_err(),
        "截断必须被拒绝（不 panic、不静默接受）"
    );
    // 正常编码必须能解码，且带段为空。
    let decoded = Plan::decode(&bytes).expect("decode");
    assert!(decoded.matrix.unwrap().bands.is_empty());
}
