//! `khaen-render` 薄壳：全部逻辑在 `khaen_render::cli`，`khaen dev render` 复用同一入口。

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ExitCode::from(khaen_render::cli::run(&args) as u8)
}
