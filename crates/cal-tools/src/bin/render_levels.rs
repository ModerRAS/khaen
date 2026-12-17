//! `khaen-cal-tools` 薄壳：逻辑在 `khaen_cal_tools::tools::render_levels`，`khaen dev cal-tools` 复用同一入口。

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ExitCode::from(khaen_cal_tools::tools::render_levels::run(&args))
}
