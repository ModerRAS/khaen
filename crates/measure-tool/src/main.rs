//! `khaen-measure` 可执行入口（**薄壳**）。
//!
//! 全部逻辑在库的 [`khaen_measure::cli`] 里：旧的 `khaen-measure` bin 与 `khaen` 的隐藏子命令
//! `measure-worker` 共用同一份 argv 解析与执行代码（D-041，发布件里不出现第 4 个可执行）。
//! 这里只把 argv 交进去、把退出码交给进程——**行为与搬迁前逐字一致**。

fn main() -> std::process::ExitCode {
    khaen_measure::cli::run(std::env::args().skip(1))
}
