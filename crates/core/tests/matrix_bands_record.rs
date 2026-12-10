use khaen_core::plan::{decode_matrix_bands, encode_matrix_bands, MatrixBand, MatrixBandsSection};

fn sample() -> MatrixBandsSection {
    MatrixBandsSection {
        rows: 2,
        cols: 2,
        bands: vec![
            MatrixBand {
                decimation: 16,
                interpolation: 16,
                taps: 2,
                coeffs: vec![0.5, 0.25, -0.125, 0.0, 1.0, 0.0, 0.0, 0.0],
            },
            MatrixBand {
                decimation: 1,
                interpolation: 1,
                taps: 1,
                coeffs: vec![1.0, 0.0, 0.0, 1.0],
            },
        ],
    }
}

#[test]
fn bands_roundtrip_is_canonical() {
    let section = sample();
    let bytes = encode_matrix_bands(&section).expect("encode");
    let decoded = decode_matrix_bands(&bytes).expect("decode");
    assert_eq!(decoded, section);
    let again = encode_matrix_bands(&decoded).expect("re-encode");
    assert_eq!(bytes, again, "encode(decode(x)) 必须逐字节相等");
}

#[test]
fn coefficient_count_mismatch_is_rejected() {
    let mut section = sample();
    section.bands[0].coeffs.pop();
    assert!(
        encode_matrix_bands(&section).is_err(),
        "系数个数不符必须拒绝"
    );
}

#[test]
fn empty_band_list_is_valid_and_roundtrips() {
    let section = MatrixBandsSection {
        rows: 2,
        cols: 2,
        bands: Vec::new(),
    };
    let bytes = encode_matrix_bands(&section).expect("encode");
    assert_eq!(decode_matrix_bands(&bytes).expect("decode"), section);
}
