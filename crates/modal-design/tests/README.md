# tests/ —— khaen-modal-design 私有测试占位

- 公共注册文件：`public_registration.rs`（integrator 独占）。
- leaf 私有集成测试放 `tests/<功能名>/main.rs`（例如 `tests/ingest/main.rs`），目录名即 cargo test target 名，
  运行：`cargo test -p <crate> --test <功能名>`。功能名与 `src/` 模块对应（ingest、timebase、target、solve、
  regularize、validate、artifact）；测试函数名保留任务关键字，便于 `<keyword>` 过滤。
- 合入时由 integrator 在 `public_registration.rs` 添加 `#[path = ...] mod ...;` 注册；
  **不要在 leaf 任务里改 Cargo.toml / lib.rs / public_registration.rs**。
- 测试内可引用 WBS 规定的 issue/evidence 路径；禁止写入 spec/ 与 reference/ 产物。
