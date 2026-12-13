//! `khaen measure-worker`：**隐藏**子命令（D-041），daemon 的测量 worker。
//!
//! # 为什么是隐藏子命令
//!
//! D-040 把发布件收敛到三个可执行（`khaen` / `khaen-daemon` / `khaen-rt-host`），测量必须由
//! **同一个 `khaen` 二进制**的第二个角色承担，不能新增第 4 个可执行。因此它是子命令，而不是
//! `khaen-measure` 那样单独分发的工具；也**不列进 `khaen --help` 的产品命令表**（不面向用户
//! 手动调用，只由 daemon 的测量 job 编排）。
//!
//! # 为什么原样转发给库
//!
//! 参数表、输出与退出码是 `khaen-measure` 的既有契约（`plan` / `gate` / `snapshot` / `run` 与
//! 那套选项）。在 CLI 这里重新解析一遍只会制造第二份语法；`khaen_measure::cli` 就是同一份
//! 实现，`khaen-measure` 的 bin 也是它的薄壳——两条入口不会漂移。
//!
//! # 退出码
//!
//! 原样返回 `khaen_measure::cli::exit_code`：0 全部通过 / 1 有失败组 / 2 用法或配置错误 /
//! 3 被闸门拒绝 / 4 运行错误。daemon 只看 0 / 非 0，读到的是工具自己的原因，不伪装成功。
//!
//! # 边界
//!
//! 本模块不打开设备、不解析测量参数、不写任何文件：真测量（独占 ALSA、发声、采集、写回执）
//! 由 `khaen-measure` 那条链路负责。worker 的真实测量契约与直接 ALSA 实现仍待裁决；在它落地
//! 之前，这里只会如实转发出工具自己的错误与退出码。

/// 执行 `khaen measure-worker <argv…>`：argv 逐字交给 `khaen_measure::cli`。
pub fn run(argv: &[String]) -> i32 {
    i32::from(khaen_measure::cli::exit_code(argv.iter().cloned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 退出码给人的约定：`--help` = 0；无参数 / 未知子命令 = 2（与 `khaen-measure` 一致）。
    #[test]
    fn passthrough_matches_the_measure_tool_exit_codes() {
        let argv =
            |items: &[&str]| -> Vec<String> { items.iter().map(|item| item.to_string()).collect() };
        assert_eq!(run(&argv(&["--help"])), 0);
        assert_eq!(run(&argv(&[])), 2);
        assert_eq!(run(&argv(&["bogus"])), 2);
    }
}
