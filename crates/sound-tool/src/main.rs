//! `khaen-sound` 可执行入口（**薄壳**）。
//!
//! 全部逻辑在库的 [`khaen_sound::cli`] 里：旧 `khaen-sound` bin 与发布件的
//! `khaen dev sound …`（crates/cli，**进程内**调用同一个库）共用一份 argv 解析与执行代码
//! （D-040：发布件只装 `khaen` / `khaen-daemon` / `khaen-rt-host` 三个可执行，不新增第 4 个）。
//!
//! 这里只把 argv 交进去、把退出码交给进程——**行为与搬迁前逐字一致**（参数、输出、退出码、
//! 闸门判定与审计行都不变）。

fn main() -> std::process::ExitCode {
    khaen_sound::cli::run(std::env::args().skip(1))
}
