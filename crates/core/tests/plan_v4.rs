//! 方案文件 ABI v4（post_fir）的往返、版本/域、规范形式与拒绝测试。

use khaen_core::crc32c::crc32c;
use khaen_core::plan::{
    ContentSection, CrossoverFilter, CrossoverSection, Fold, LaneFir, MatrixSection, Plan,
    PlanError, PostFirSection, ProtectionEntry, ProtectionSection, RoutingSection, ABI_VERSION,
    ABI_VERSION_V4, GRAPH_ID_DOMAIN, GRAPH_ID_DOMAIN_V4, MAX_POST_FIR_TAPS,
};
use khaen_core::sha256::{sha256, sha256_hex};

const HEADER_BYTES: usize = 32;
const TRAILER_BYTES: usize = 36;
const TABLE_ENTRY_BYTES: usize = 22;

fn sample_v3_plan() -> Plan {
    Plan {
        post_fir: None,
        block_size: 256,
        sample_rate: 96_000,
        content: Some(ContentSection {
            in_channels: 2,
            out_lanes: 2,
            folds: vec![
                Fold {
                    src: 0,
                    dst: 0,
                    gain: 1.0,
                    filter: None,
                },
                Fold {
                    src: 1,
                    dst: 1,
                    gain: 0.5,
                    filter: None,
                },
            ],
        }),
        crossover: Some(CrossoverSection {
            lanes: 2,
            filters: vec![
                CrossoverFilter::fir(0, vec![0.5, 0.5]),
                CrossoverFilter::fir(1, vec![1.0]),
            ],
        }),
        matrix: Some(MatrixSection {
            bands: Vec::new(),
            rows: 2,
            cols: 2,
            decimation: 8,
            interpolation: 32,
            taps: 2,
            coeffs: vec![1.0, 0.0, 0.0, 0.5, 0.0, 1.0, 0.25, 0.0],
        }),
        protection: Some(ProtectionSection {
            lanes: 2,
            entries: vec![
                ProtectionEntry {
                    lane: 0,
                    delay: 12,
                    polarity: 1,
                    gain_db: -1.5,
                    peq: Vec::new(),
                },
                ProtectionEntry {
                    lane: 1,
                    delay: 0,
                    polarity: -1,
                    gain_db: 0.0,
                    peq: Vec::new(),
                },
            ],
        }),
        routing: Some(RoutingSection {
            dac_channels: 4,
            routes: vec![(0, 0), (1, 1)],
        }),
    }
}

fn sample_post_fir() -> PostFirSection {
    PostFirSection {
        lanes: 2,
        latency_samples: 2,
        entries: vec![
            LaneFir {
                lane: 0,
                phase_family: 0,
                coeffs: vec![0.0, 0.25, 1.0, 0.25, 0.0],
            },
            LaneFir {
                lane: 1,
                phase_family: 1,
                coeffs: vec![0.0, 0.0, 1.0],
            },
        ],
    }
}

fn sample_v4_plan() -> Plan {
    Plan {
        post_fir: Some(sample_post_fir()),
        ..sample_v3_plan()
    }
}

fn domain_for(abi: u16) -> &'static [u8] {
    if abi == ABI_VERSION_V4 {
        GRAPH_ID_DOMAIN_V4
    } else {
        GRAPH_ID_DOMAIN
    }
}

fn body_end(bytes: &[u8]) -> usize {
    bytes.len() - TRAILER_BYTES
}

fn stored_graph_id(bytes: &[u8]) -> [u8; 32] {
    let end = body_end(bytes);
    let mut id = [0u8; 32];
    id.copy_from_slice(&bytes[end + 4..end + 36]);
    id
}

/// 重写 header 的 abi 与 trailer 的 CRC / graph_id（可指定与 abi 不匹配的域来构造敌意字节）。
fn reframe(bytes: &[u8], abi: u16, domain: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    out[8..10].copy_from_slice(&abi.to_le_bytes());
    let end = body_end(&out);
    let crc = crc32c(&out[..end]);
    out[end..end + 4].copy_from_slice(&crc.to_le_bytes());
    let mut input = Vec::with_capacity(domain.len() + end);
    input.extend_from_slice(domain);
    input.extend_from_slice(&out[..end]);
    let id = sha256(&input);
    out[end + 4..end + 36].copy_from_slice(&id);
    out
}

/// 手工组帧：按给定区段（kind 升序）构造规范 v4/v3 文件，用于解码器拒绝路径。
fn frame(abi: u16, block_size: u32, sample_rate: u32, sections: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut body = vec![0u8; HEADER_BYTES];
    let mut table = Vec::with_capacity(2 + sections.len() * TABLE_ENTRY_BYTES);
    table.extend_from_slice(&(sections.len() as u16).to_le_bytes());
    for (kind, payload) in sections {
        let offset = body.len() as u64;
        body.extend_from_slice(payload);
        table.extend_from_slice(&kind.to_le_bytes());
        table.extend_from_slice(&offset.to_le_bytes());
        table.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        table.extend_from_slice(&crc32c(payload).to_le_bytes());
    }
    let table_offset = body.len() as u64;
    body.extend_from_slice(&table);
    let total = (body.len() + TRAILER_BYTES) as u32;
    body[0..8].copy_from_slice(b"KHAENPLN");
    body[8..10].copy_from_slice(&abi.to_le_bytes());
    body[10..12].copy_from_slice(&(sections.len() as u16).to_le_bytes());
    body[12..16].copy_from_slice(&block_size.to_le_bytes());
    body[16..20].copy_from_slice(&sample_rate.to_le_bytes());
    body[20..28].copy_from_slice(&table_offset.to_le_bytes());
    body[28..32].copy_from_slice(&total.to_le_bytes());
    let crc = crc32c(&body);
    let mut input = Vec::with_capacity(domain_for(abi).len() + body.len());
    input.extend_from_slice(domain_for(abi));
    input.extend_from_slice(&body);
    let id = sha256(&input);
    body.extend_from_slice(&crc.to_le_bytes());
    body.extend_from_slice(&id);
    body
}

fn postfir_payload_with_taps(lanes: u16, latency_samples: u32, lane: u16, taps: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&lanes.to_le_bytes());
    out.extend_from_slice(&latency_samples.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&lane.to_le_bytes());
    out.push(0);
    out.extend_from_slice(&taps.to_le_bytes());
    // 不解码系数：taps 超限在读取系数前就被拒绝，无需真的补 4097 个 f32。
    out
}

#[test]
fn plan_without_post_fir_stays_abi_v3_and_graph_id_domain_unchanged() {
    let plan = sample_v3_plan();
    let bytes = plan.encode();
    assert_eq!(&bytes[0..8], b"KHAENPLN");
    assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), ABI_VERSION);
    assert_eq!(u16::from_le_bytes([bytes[10], bytes[11]]), 5);
    let end = body_end(&bytes);
    let mut input = Vec::with_capacity(GRAPH_ID_DOMAIN.len() + end);
    input.extend_from_slice(GRAPH_ID_DOMAIN);
    input.extend_from_slice(&bytes[..end]);
    assert_eq!(stored_graph_id(&bytes), sha256(&input));
    assert_eq!(plan.graph_id_hex(), sha256_hex(&input));
    assert_ne!(
        stored_graph_id(&bytes),
        sha256(&{
            let mut v4 = Vec::with_capacity(GRAPH_ID_DOMAIN_V4.len() + end);
            v4.extend_from_slice(GRAPH_ID_DOMAIN_V4);
            v4.extend_from_slice(&bytes[..end]);
            v4
        })
    );
    let decoded = Plan::decode(&bytes).expect("v3 decode");
    assert_eq!(decoded, plan);
    assert_eq!(decoded.encode(), bytes);
}

#[test]
fn post_fir_plan_encodes_as_abi_v4_with_v4_domain_and_roundtrips() {
    let plan = sample_v4_plan();
    let bytes = plan.encode();
    assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), ABI_VERSION_V4);
    assert_eq!(u16::from_le_bytes([bytes[10], bytes[11]]), 6);
    let end = body_end(&bytes);
    let mut input = Vec::with_capacity(GRAPH_ID_DOMAIN_V4.len() + end);
    input.extend_from_slice(GRAPH_ID_DOMAIN_V4);
    input.extend_from_slice(&bytes[..end]);
    assert_eq!(stored_graph_id(&bytes), sha256(&input));
    assert_eq!(plan.graph_id_hex(), sha256_hex(&input));
    let decoded = Plan::decode(&bytes).expect("v4 decode");
    assert_eq!(decoded, plan);
    assert_eq!(
        decoded.post_fir.as_ref().unwrap().entries[1].phase_family,
        1
    );
    assert_eq!(decoded.encode(), bytes, "v4 bytes must be deterministic");
}

#[test]
fn v4_header_without_post_fir_is_accepted_and_canonicalizes_to_v3() {
    let plan = sample_v3_plan();
    let v3_bytes = plan.encode();
    let v4_empty = reframe(&v3_bytes, ABI_VERSION_V4, GRAPH_ID_DOMAIN_V4);
    let decoded = Plan::decode(&v4_empty).expect("v4 without post_fir is readable");
    assert_eq!(decoded, plan);
    assert!(decoded.post_fir.is_none());
    assert_eq!(decoded.encode(), v3_bytes, "re-encode canonicalizes to v3");
}

#[test]
fn cross_version_graph_id_domain_is_rejected() {
    let v3_bytes = sample_v3_plan().encode();
    // v4 头但用 v3 域算 graph_id：fail-closed。
    let wrong_domain = reframe(&v3_bytes, ABI_VERSION_V4, GRAPH_ID_DOMAIN);
    assert!(matches!(
        Plan::decode(&wrong_domain),
        Err(PlanError::GraphIdMismatch)
    ));
    // v4 文件改成 v3 域：同样拒绝。
    let v4_bytes = sample_v4_plan().encode();
    let wrong_domain = reframe(&v4_bytes, ABI_VERSION_V4, GRAPH_ID_DOMAIN);
    assert!(matches!(
        Plan::decode(&wrong_domain),
        Err(PlanError::GraphIdMismatch)
    ));
}

#[test]
fn v3_file_with_post_fir_section_is_rejected_as_unknown() {
    let payload = postfir_payload_with_taps(1, 0, 0, 1);
    let bytes = frame(ABI_VERSION, 128, 48_000, &[(6, payload)]);
    assert!(matches!(
        Plan::decode(&bytes),
        Err(PlanError::UnknownSection(6))
    ));
}

#[test]
fn unknown_abi_is_rejected() {
    let payload = postfir_payload_with_taps(1, 0, 0, 1);
    let mut bytes = frame(ABI_VERSION_V4, 128, 48_000, &[(6, payload)]);
    bytes[8..10].copy_from_slice(&5u16.to_le_bytes());
    assert!(matches!(
        Plan::decode(&bytes),
        Err(PlanError::UnsupportedAbi(5))
    ));
}

#[test]
fn encode_rejects_post_fir_taps_above_limit() {
    let mut plan = sample_v4_plan();
    if let Some(section) = plan.post_fir.as_mut() {
        section.entries[0].coeffs = vec![0.0; MAX_POST_FIR_TAPS as usize + 1];
    }
    assert!(matches!(
        plan.encode_checked(),
        Err(PlanError::PostFirTapsTooLong { lane: 0, .. })
    ));
    // 恰好在上限：编码成功。
    let mut at_limit = sample_v4_plan();
    if let Some(section) = at_limit.post_fir.as_mut() {
        section.entries[0].coeffs = vec![0.0; MAX_POST_FIR_TAPS as usize];
    }
    let bytes = at_limit.encode_checked().expect("4096 taps allowed");
    assert_eq!(
        Plan::decode(&bytes).expect("decode 4096").post_fir,
        at_limit.post_fir
    );
}

#[test]
fn encode_rejects_more_post_fir_entries_than_u16() {
    let mut plan = sample_v4_plan();
    if let Some(section) = plan.post_fir.as_mut() {
        section.entries = (0..=u16::MAX)
            .map(|lane| LaneFir {
                lane,
                phase_family: 0,
                coeffs: vec![1.0],
            })
            .collect();
    }
    assert!(matches!(
        plan.encode_checked(),
        Err(PlanError::TooManyPostFirEntries { .. })
    ));
}

#[test]
fn decode_rejects_post_fir_taps_above_limit() {
    let payload = postfir_payload_with_taps(1, 0, 0, MAX_POST_FIR_TAPS + 1);
    let bytes = frame(ABI_VERSION_V4, 128, 48_000, &[(6, payload)]);
    assert!(matches!(
        Plan::decode(&bytes),
        Err(PlanError::BadPayload("post_fir taps exceed limit"))
    ));
}
