# tests/ —— khaen-designer 私有测试占位

- 公共注册文件：`public_registration.rs`（集成维护）。
- 家族测试请放按功能命名的 `tests/<family>_cases/<name>.rs`（例如 `tests/linear_contract/`），
  测试函数名使用功能关键字，以便 `cargo test -p <crate> <keyword>` 过滤。
- 新家族可采用 `src/<module>.rs` 末尾 `#[cfg(test)] include!` 自注册，或由集成维护在 `public_registration.rs` 注册；
  **不要在独立模块任务里改 Cargo.toml / lib.rs / public_registration.rs**。
- 测试说明使用正常功能名称，历史证据以功能说明或交接索引注明；禁止写入 spec/ 与 reference/ 产物。
