//! `khaen` 可执行入口。
//!
//! 全部逻辑在库里（`khaen_cli`，便于单测）；这里只把退出码交给进程。

fn main() {
    std::process::exit(khaen_cli::run_from_env());
}
