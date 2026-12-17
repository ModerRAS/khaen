//! `rt-check` 薄壳：全部逻辑在 `khaen_rt_check::cli`，`khaen dev rt-check` 复用同一入口。

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `cli::run` 返回 i32（0=PASS / 1=失败 / 2=用法或 IO / 3=未实现），这里转回进程退出码。
    let code = khaen_rt_check::cli::run(&args);
    u8::try_from(code).map_or(ExitCode::FAILURE, ExitCode::from)
}
