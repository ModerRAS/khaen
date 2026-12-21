//! 公共测试注册（integrator 独占；crate khaen-modal-design）。
//!
//! 约定（见 rt-stack/README.md §测试约定）：
//! - leaf 测试文件放本目录的功能名子目录（如 tests/ingest/main.rs），目录名即 cargo test target 名；
//! - 合入时由 integrator 在本文件加 #[path = "<功能名>/main.rs"] mod ...; 行，
//!   不直接改 leaf 文件；各功能目录的 main.rs 由 Cargo 自动发现为独立 integration test 目标。
//!
//! T06 scaffold 阶段：尚无 leaf 测试注册（0 tests 合法，见 evidence/T06/manifest.md）。
