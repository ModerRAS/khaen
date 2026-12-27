//! 帮助文本：**产品命令**与 **dev 命令**必须一眼能分开（产品与开发命令隔离的验收点之一）。
//!
//! 这份文本是用户/运维看的第一手说明，改动时要连带改 `docs/CLI.md`（两份口径必须一致）。

/// `khaen --help` / 无参数时的完整帮助。
pub const HELP: &str = "\
khaen —— 统一入口（薄客户端 + 运维入口）

用法：
  khaen <产品命令> [选项]
  khaen dev <开发期工具> [参数…]

产品命令（发布件里唯一的用户入口；/opt/khaen/current/bin 只装 khaen、khaen-daemon、khaen-rt-host）
  status                    读 rt-host 控制通道的运行时状态（--json 原样输出）
  doctor                    只读自检：平台、控制通道、daemon 探活、发布件布局
  volume                    读软件总音量（rt-host 回读；--json）
  volume set <dB>           设软件总音量（-60..0 dB；--dry-run 只打印请求不发送）
  volume mute | unmute      静音开关（--dry-run 只打印请求不发送）
  project                   未实现（占位：退出码 4，不假装成功）
  measure                   未实现（占位：退出码 4）
  solve                     未实现（占位：退出码 4）
  apply                     未实现（占位：退出码 4）

dev 命令（开发期工具，不用于用户环境；这些工具不随发布件分发）
  khaen dev list            列出开发期工具与迁移状态
  khaen dev sound <子命令>  出声/测量工具入口：子命令名与参数与 khaen-sound 逐字一致
      gate                            问权限：现在能不能出声（0=允许 / 3=拒绝）
      inspect <WAV>                   看文件响多久、最长连续几秒（不播放）
      play <WAV> [--device DEV] [--dry-run] [--allow-loud]
      measure --wav <WAV> --out <DIR> --tag <NAME> [--lead] [--tail] [--gain-db] [--dry-run] [--allow-loud]
      status|log|campaign|music|decay|banddecay|abkick|modelerr|music-ab|lab
                                      其余子命令（全部在 khaen 进程内执行，`khaen dev sound -h` 看用法）
  khaen dev measure <子命令>  研发期测量工具：参数与 khaen-measure 逐字一致（进程内走 khaen-measure 库）
  khaen dev motu <子命令>     MOTU CueMix 控制：参数与 khaen-motu 逐字一致（进程内走 khaen-motu-cuemix 库）
  khaen dev rt-check <子命令> 离线 RT 契约检查：参数与 rt-check 逐字一致（进程内走 khaen-rt-check 库）
  khaen dev analyze <子命令>  离线 WAV 分析：参数与 khaen-analyze 逐字一致（进程内走 khaen-analyze 库）
  khaen dev render <子命令>   离线测量 WAV 渲染/回读：参数与 khaen-render 逐字一致（进程内走 khaen-render 库）
  khaen dev cal-tools <工具> [参数…]
                             13 个离线校准 CLI 的组入口（旧 khaen-* 参数逐字一致；`khaen dev cal-tools list` 看工具）

发布件硬规则：
  /opt/khaen/current/bin 只允许 khaen、khaen-daemon、khaen-rt-host 三个可执行文件。
  khaen-sound / khaen-analyze / khaen-cal-tools / khaen-sweep / khaen-render /
  khaen-measure / khaen-closed-loop* 等只在工作区构建，不进发布件；
  要出声/声学测量走 khaen dev sound；研发期测量工具走 khaen dev measure（开发期工具）。

退出码：
  0 成功    1 运行失败（连不上/契约不符/自检有失败项）    2 用法错误
  3 策略闸门拒绝（时段/连续时长/配额；dev sound gate）
  4 未实现（产品占位命令；7 个 dev 工具均已接入口）
  6 声压上限拒绝（dev sound measure/play 预测 SPL > 80 dB SPL；--allow-loud 可显式越权）

环境变量：
  KHAEN_CONTROL_SOCKET / KHAEN_RT_SOCKET  rt-host 控制 socket（默认 /run/khaen/rt-host.sock）
  KHAEN_DAEMON_URL                        daemon 基地址（默认 http://127.0.0.1:8730）
  KHAEN_SOUND_AUDIT                       出声审计日志（默认 /var/lib/khaen-sound/audit.jsonl）
";

/// 解析失败时的一行指路（比整份帮助短，避免刷屏）。
pub const USAGE_HINT: &str = "用法：khaen <status|doctor|volume|project|measure|solve|apply> … 或 khaen dev <工具> …；`khaen --help` 看完整说明";

#[cfg(test)]
mod tests {
    use super::*;

    /// 帮助必须把两类命令分开写：产品命令段落里不许出现 dev 工具，反之亦然。
    #[test]
    fn help_text_separates_product_and_dev_namespaces() {
        // 分节标记：产品命令段 = 标记 A 到标记 B 之间。
        let product_marker = "产品命令（";
        let dev_marker = "dev 命令（";
        let product_start = HELP.find(product_marker).expect("帮助里要有产品命令段");
        let dev_start = HELP.find(dev_marker).expect("帮助里要有 dev 命令段");
        assert!(product_start < dev_start, "产品命令段要在 dev 段之前");
        let product = &HELP[product_start..dev_start];
        let dev = &HELP[dev_start..];

        // 产品命令全在，且产品段里不提 dev 命名空间。
        for product_command in [
            "status", "doctor", "volume", "project", "measure", "solve", "apply",
        ] {
            assert!(
                product.contains(product_command),
                "产品段缺 {product_command}"
            );
        }
        assert!(
            !product.contains("khaen dev"),
            "产品段里不该出现 dev 命名空间（要分开写）"
        );
        assert!(
            !product.contains("khaen-sound"),
            "产品段里不该出现开发期工具"
        );

        // dev 段要说清“开发期、不用于用户环境”，并列出原来的工具名。
        assert!(dev.contains("开发期工具"), "dev 段要写明是开发期工具");
        assert!(dev.contains("不用于用户环境"), "dev 段要写明不用于用户环境");
        for subcommand in ["gate", "inspect", "play", "measure"] {
            assert!(dev.contains(subcommand), "dev sound 段缺 {subcommand}");
        }
        assert!(dev.contains("khaen-sound"), "dev 段要说明原工具名");
        // 三个可执行的硬规则要在帮助里出现（发布件的唯一约定）。
        assert!(HELP.contains("khaen-daemon") && HELP.contains("khaen-rt-host"));
        assert!(HELP.contains("退出码") && HELP.contains("未实现"));
        assert!(USAGE_HINT.contains("khaen dev"));
    }

    /// 隐藏子命令（D-041）不许出现在帮助里：它不是给用户看的入口。
    ///
    /// 这条断言同时挡住两种回归：① 有人把它写进产品命令表；② 有人把它写进解析失败的
    /// 一行指路（USAGE_HINT）。两者都会让用户以为要手动跑 worker。
    #[test]
    fn hidden_measure_worker_is_not_advertised() {
        assert!(
            !HELP.contains("measure-worker"),
            "measure-worker 是隐藏子命令，不许进 `khaen --help`"
        );
        assert!(
            !USAGE_HINT.contains("measure-worker"),
            "measure-worker 也不许进解析失败时的一行指路"
        );
        // 账号：帮助里也不许把 worker 写成第 4 个可执行。
        assert!(!HELP.contains("khaen-measure-worker"));
    }
}
