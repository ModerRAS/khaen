//! `khaen-analyze` 薄壳：全部逻辑在 `khaen_analyze::cli`，`khaen dev analyze` 复用同一入口。

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ExitCode::from(khaen_analyze::cli::run(&args))
}
