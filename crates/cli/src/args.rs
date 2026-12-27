//! 参数解析：纯函数、纯数据，无 IO（单测直接覆盖）。
//!
//! 顶层只有两类入口：**产品命令**与 **`dev` 命名空间**，在 [`Command`] 里是不同分支，
//! 不存在「一个名字既算产品命令又算 dev 命令」的可能——这是 产品与开发命令隔离的硬要求（发布件只装
//! 产品入口，开发期工具只能从 `khaen dev …` 进）。
//!
//! 唯一的例外是**隐藏子命令** `measure-worker`（D-041）：它是同一个 `khaen` 二进制的第二个
//! 角色（daemon 的测量 worker），不面向用户，因此不属于产品命令表，也不在 `khaen dev` 下；
//! 解析时 argv 原样带走（见 [`MEASURE_WORKER_SUBCOMMAND`]）。
//!
//! `khaen dev sound` 的子命令名与参数**逐字沿用**现有 `khaen-sound`（用户 2026-12-13 定：
//! 工作区 AGENTS.md §5.1 的四步协议按这些名字写死，改名即失效）：本模块只认子命令名，
//! 其余参数原样交给 [`SoundCommand::argv`]，不做重写、不加新参数。

use std::fmt;

/// 顶层命令。
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// `--help`，以及不带任何参数时。
    Help,
    /// `--version`。
    Version,
    /// `khaen status [--json]`。
    Status { json: bool },
    /// `khaen doctor [--json]`。
    Doctor { json: bool },
    /// `khaen volume …`。
    Volume(VolumeCommand),
    /// 产品命令里尚未实现的部分（占位，退出码 4）。
    NotImplemented { product: ProductCommand },
    /// `khaen measure-worker …`（**隐藏**子命令，D-041）：daemon 的测量 worker。
    ///
    /// 不列进 `khaen --help`；argv 逐字交给 `khaen-measure` 的库入口（同一份实现、同一组
    /// 退出码），CLI 不重新解析测量参数。
    MeasureWorker { argv: Vec<String> },
    /// `khaen dev …`（开发期工具，不用于用户环境）。
    Dev(DevCommand),
}

/// 隐藏子命令名：`khaen measure-worker`（D-041）。
///
/// 只由 daemon 的测量 job 调用：不列进 `khaen --help` 的产品命令表，也不在 `khaen dev` 下。
/// 名字与 daemon 侧 `calibration/measure_tool.rs` 的拼装口径必须一致（daemon 默认程序 =
/// 同目录 `khaen` + 这个子命令）；改名即让发布件里的测量 job 找不到 worker。
pub const MEASURE_WORKER_SUBCOMMAND: &str = "measure-worker";

/// 产品命令里还没实现的那几个（既有产品入口只含 status / doctor / volume）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductCommand {
    Project,
    Measure,
    Solve,
    Apply,
}

impl ProductCommand {
    /// 命令名（与帮助文本、错误信息共用一份）。
    pub fn name(self) -> &'static str {
        match self {
            ProductCommand::Project => "project",
            ProductCommand::Measure => "measure",
            ProductCommand::Solve => "solve",
            ProductCommand::Apply => "apply",
        }
    }

    /// 为什么还没实现（人读原因，不编一个假的成功）。
    pub fn reason(self) -> &'static str {
        match self {
            ProductCommand::Project => {
                "方案/项目文件的读写还没接到控制面（docs/CONTRACTS.md 的方案 ABI v3 已定，CLI 还没转发）"
            }
            ProductCommand::Measure => {
                "产品测量链路（daemon 编排的停引擎→扫频→录回）还没接；开发期测量走 `khaen dev sound`"
            }
            ProductCommand::Solve => {
                "参数拟合/方案编译在 daemon 的 /api/calibration/* 里，CLI 还没接"
            }
            ProductCommand::Apply => {
                "方案下发/回滚还没接（daemon 有 prepare/commit/abort op，CLI 还没转发）"
            }
        }
    }
}

/// `khaen volume` 的动作。
#[derive(Debug, Clone, PartialEq)]
pub enum VolumeCommand {
    /// 读软件总音量（rt-host 回读 + daemon 持久值）。
    Show { json: bool },
    /// 设软件总音量（-60..0 dB）。
    Set { db: f64, dry_run: bool },
    /// 静音开关。
    Mute { muted: bool, dry_run: bool },
}

/// `khaen dev` 的动作。
#[derive(Debug, Clone, PartialEq)]
pub enum DevCommand {
    /// `khaen dev list`：开发期工具与迁移状态。
    List,
    /// `khaen dev sound …`：出声/测量工具入口。
    Sound(SoundCommand),
    /// `khaen dev measure …`：研发期测量工具入口；argv 原样交给 `khaen_measure::cli`（与 `khaen-measure` 逐字一致）。
    Measure { argv: Vec<String> },
    /// `khaen dev motu …`：MOTU CueMix 控制工具入口；argv 原样交给 `khaen_motu_cuemix::cli`（与 `khaen-motu` 逐字一致）。
    Motu { argv: Vec<String> },
    /// `khaen dev rt-check …`：RT 契约检查入口；argv 原样交给 `khaen_rt_check::cli`（与 `rt-check` 逐字一致）。
    RtCheck { argv: Vec<String> },
    /// `khaen dev analyze …`：离线 WAV 分析入口；argv 原样交给 `khaen_analyze::cli`（与 `khaen-analyze` 逐字一致）。
    Analyze { argv: Vec<String> },
    /// `khaen dev render …`：离线测量 WAV 渲染/回读入口；argv 原样交给 `khaen_render::cli`（与 `khaen-render` 逐字一致）。
    Render { argv: Vec<String> },
    /// `khaen dev cal-tools …`：13 个离线校准 CLI 的组入口；argv 原样交给 `khaen_cal_tools::cli`（`<工具> [参数…]`）。
    CalTools { argv: Vec<String> },
    /// 还没迁移的工具（占位，退出码 4，报出原可执行文件名）。
    NotImplemented { tool: String },
}

/// `khaen dev sound` 的参数：**子命令名 + 原样参数**。
///
/// 为什么整个 argv 原样带：`khaen-sound` 的子命令与开关是既有契约（AGENTS.md §5.1 的四步），
/// 在这里重新解析一遍只会制造第二份语法；argv 交给 [`crate::dev`] 逐字转发或兜底执行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundCommand {
    /// 子命令及其参数，顺序与用户输入完全一致（可能为空：等于 `khaen-sound` 裸调用）。
    pub argv: Vec<String>,
}

/// `khaen-sound` 现有子命令（子命令表只用于校验与帮助；名字一个都不许改）。
pub const SOUND_SUBCOMMANDS: &[&str] = &[
    "gate",
    "inspect",
    "status",
    "log",
    "play",
    "measure",
    "campaign",
    "music",
    "decay",
    "banddecay",
    "abkick",
    "modelerr",
    "music-ab",
    "lab",
    "help",
    "-h",
    "--help",
];

/// `dev` 命名空间里的工具表：名字、原来的可执行文件、迁移状态。
///
/// 这张表是「发布件里不再有这些工具」的说明源：`khaen dev list` 与未知工具报错都读它。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DevTool {
    /// `khaen dev <name>`。
    pub name: &'static str,
    /// 原来的可执行文件名（发布件里不再提供）。
    pub original: &'static str,
    /// 迁移状态（人读）。
    pub status: &'static str,
}

/// 开发期工具表（与 workspace 里仍可构建的 bin 一一对应）。
pub const DEV_TOOLS: &[DevTool] = &[
    DevTool {
        name: "sound",
        original: "khaen-sound",
        status: "已接入口：17 个子命令在 khaen 进程内走 khaen-sound 库（与旧 bin 逐字一致）；库不认识时才找外部 khaen-sound",
    },
    DevTool {
        name: "analyze",
        original: "khaen-analyze",
        status: "已接入口：参数与 khaen-analyze 逐字一致（进程内走 khaen-analyze 库）",
    },
    DevTool {
        name: "cal-tools",
        original: "khaen-cal-tools",
        status: "已接入口：`khaen dev cal-tools <工具> [参数…]`（13 个工具，旧 khaen-* 参数逐字一致）",
    },
    DevTool {
        name: "render",
        original: "khaen-render",
        status: "已接入口：参数与 khaen-render 逐字一致（进程内走 khaen-render 库）",
    },
    DevTool {
        name: "measure",
        original: "khaen-measure",
        status: "已接入口：参数与 khaen-measure 逐字一致（进程内走 khaen-measure 库）",
    },
    DevTool {
        name: "motu",
        // 原可执行名是 `khaen-motu`（bin target 名），不是 crate 名 `khaen-motu-cuemix`：
        // 这个字段会被 `khaen doctor` 的 release-layout 检查拿去做**文件名**比对，
        // 写 crate 名就永远匹配不上（开发期工具混进发布件也查不出来）。
        original: "khaen-motu",
        status: "已接入口：参数与 khaen-motu 逐字一致（进程内走 khaen-motu-cuemix 库）",
    },
    DevTool {
        name: "rt-check",
        original: "rt-check",
        status: "已接入口：参数与 rt-check 逐字一致（进程内走 khaen-rt-check 库）",
    },
];

/// 解析错误（只装人读信息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    message: String,
}

impl ParseError {
    /// 造一条解析错误。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}

/// 解析命令行（不含程序名）。
pub fn parse(argv: &[String]) -> Result<Command, ParseError> {
    if argv.is_empty() {
        return Ok(Command::Help);
    }
    let (head, tail) = (argv[0].as_str(), &argv[1..]);
    if matches!(head, "-h" | "--help" | "help") {
        return Ok(Command::Help);
    }
    if matches!(head, "-V" | "--version" | "version") {
        return Ok(Command::Version);
    }
    // 隐藏子命令（D-041）：argv 一律原样带走，**连 `--help` 也不拦截**——那是 khaen-measure
    // 自己的用法文本（gate/plan/snapshot/run 的参数表）；拦成 `khaen` 的全局帮助会把 worker
    // 真正接受的参数藏掉。
    if head == MEASURE_WORKER_SUBCOMMAND {
        return Ok(Command::MeasureWorker {
            argv: tail.to_vec(),
        });
    }
    // `dev` 自己处理命名空间内的 `--help`（要给出 dev 的帮助，不是全局帮助）。
    if head == "dev" {
        return parse_dev(tail).map(Command::Dev);
    }
    // 其余命令里的 `--help` 一律回全局帮助：它们本来就是产品命令，看全表更有用。
    if tail
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        return Ok(Command::Help);
    }
    match head {
        "status" => Ok(Command::Status {
            json: only_json("status", tail)?,
        }),
        "doctor" => Ok(Command::Doctor {
            json: only_json("doctor", tail)?,
        }),
        "volume" => parse_volume(tail).map(Command::Volume),
        "project" => parse_product(ProductCommand::Project, tail),
        "measure" => parse_product(ProductCommand::Measure, tail),
        "solve" => parse_product(ProductCommand::Solve, tail),
        "apply" => parse_product(ProductCommand::Apply, tail),
        other => Err(ParseError::new(format!(
            "未知子命令：{other}（产品命令见 `khaen --help`；开发期工具在 `khaen dev …` 下）"
        ))),
    }
}

fn parse_product(product: ProductCommand, tail: &[String]) -> Result<Command, ParseError> {
    let name = product.name();
    let scanned = scan(name, tail, &[], &[])?;
    no_positionals(name, &scanned)?;
    Ok(Command::NotImplemented { product })
}

fn parse_volume(tail: &[String]) -> Result<VolumeCommand, ParseError> {
    let Some(head) = tail.first().map(String::as_str) else {
        return Ok(VolumeCommand::Show { json: false });
    };
    let rest = &tail[1..];
    match head {
        "get" | "--json" => {
            let scanned = scan("volume get", rest, &["--json"], &[])?;
            no_positionals("volume get", &scanned)?;
            Ok(VolumeCommand::Show {
                json: head == "--json" || scanned.has("--json"),
            })
        }
        "set" => {
            let scanned = scan("volume set", rest, &["--dry-run"], &["--db"])?;
            let text = match scanned.value("--db") {
                Some(value) => value.to_string(),
                None => scanned.positionals.first().cloned().ok_or_else(|| {
                    ParseError::new("volume set 需要一个 dB 值（`khaen volume set -12`）")
                })?,
            };
            if scanned.positionals.len() > 1 {
                return Err(ParseError::new("volume set 只接受一个 dB 值"));
            }
            let db = text
                .parse::<f64>()
                .map_err(|_| ParseError::new(format!("volume set 的 dB 值看不懂：{text}")))?;
            Ok(VolumeCommand::Set {
                db,
                dry_run: scanned.has("--dry-run"),
            })
        }
        "mute" | "unmute" => {
            let scanned = scan("volume mute", rest, &["--dry-run"], &[])?;
            no_positionals("volume mute", &scanned)?;
            Ok(VolumeCommand::Mute {
                muted: head == "mute",
                dry_run: scanned.has("--dry-run"),
            })
        }
        other => Err(ParseError::new(format!(
            "volume 下没有 {other}（可用：get / set <dB> / mute / unmute）"
        ))),
    }
}

fn parse_dev(args: &[String]) -> Result<DevCommand, ParseError> {
    let Some(head) = args.first().map(String::as_str) else {
        return Ok(DevCommand::List);
    };
    let rest = &args[1..];
    if head == "sound" {
        return parse_sound(rest).map(DevCommand::Sound);
    }
    // 测量工具：argv 逐字交给 khaen_measure::cli（`--help`/裸调用也由库自己处理，不被 dev 的 help 分支吞掉）。
    if head == "measure" {
        return Ok(DevCommand::Measure {
            argv: rest.to_vec(),
        });
    }
    // MOTU 控制工具：同样整段 argv 留给自己（`--help`/`--version`/裸调用都由 khaen-motu 库处理）。
    if head == "motu" {
        return Ok(DevCommand::Motu {
            argv: rest.to_vec(),
        });
    }
    // RT 契约检查：同样整段 argv 留给自己（`--help`/未知命令/裸调用由 rt-check 库处理）。
    if head == "rt-check" {
        return Ok(DevCommand::RtCheck {
            argv: rest.to_vec(),
        });
    }
    // 离线 WAV 分析：整段 argv 留给自己（`--help`/裸调用/未知命令由 khaen-analyze 库处理）。
    if head == "analyze" {
        return Ok(DevCommand::Analyze {
            argv: rest.to_vec(),
        });
    }
    // 离线渲染/回读：整段 argv 留给自己（`--help`/裸调用/未知命令由 khaen-render 库处理）。
    if head == "render" {
        return Ok(DevCommand::Render {
            argv: rest.to_vec(),
        });
    }
    // 13 个离线校准 CLI 的组入口：整段 argv 留给组内分派（`list`/`help`/未知工具由库处理）。
    if head == "cal-tools" {
        return Ok(DevCommand::CalTools {
            argv: rest.to_vec(),
        });
    }
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        return Ok(DevCommand::List);
    }
    if head == "list" {
        let scanned = scan("dev list", rest, &[], &[])?;
        no_positionals("dev list", &scanned)?;
        return Ok(DevCommand::List);
    }
    if let Some(tool) = DEV_TOOLS.iter().find(|tool| tool.name == head) {
        return Ok(DevCommand::NotImplemented {
            tool: tool.name.to_string(),
        });
    }
    let names: Vec<&str> = DEV_TOOLS.iter().map(|tool| tool.name).collect();
    Err(ParseError::new(format!(
        "dev 下没有 {head}（可用：{}；`khaen dev list` 看迁移状态）",
        names.join(", ")
    )))
}

/// `khaen dev sound …`：只校验子命令名，参数原样保留。
fn parse_sound(args: &[String]) -> Result<SoundCommand, ParseError> {
    match args.first().map(String::as_str) {
        None => Ok(SoundCommand { argv: Vec::new() }),
        Some(sub) if SOUND_SUBCOMMANDS.contains(&sub) => Ok(SoundCommand {
            argv: args.to_vec(),
        }),
        Some(other) => Err(ParseError::new(format!(
            "dev sound 下没有 {other}（子命令与 khaen-sound 一致：{}）",
            SOUND_SUBCOMMANDS.join(", ")
        ))),
    }
}

/// `--json` 是唯一允许的开关。
fn only_json(command: &str, tail: &[String]) -> Result<bool, ParseError> {
    let scanned = scan(command, tail, &["--json"], &[])?;
    no_positionals(command, &scanned)?;
    Ok(scanned.has("--json"))
}

/// 扫过一组参数：白名单开关 + 白名单值参数 + 位置参数，其余一律报错。
///
/// 不引 clap：本 crate 要交叉编译到设备，参数表很小，手写更省依赖、也更好测。
#[derive(Debug, Default, PartialEq, Eq)]
struct Scanned {
    switches: Vec<String>,
    values: Vec<(String, String)>,
    positionals: Vec<String>,
}

impl Scanned {
    fn has(&self, name: &str) -> bool {
        self.switches.iter().any(|switch| switch == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn scan(
    command: &str,
    args: &[String],
    switches: &[&str],
    valued: &[&str],
) -> Result<Scanned, ParseError> {
    let mut scanned = Scanned::default();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if switches.contains(&arg) {
            scanned.switches.push(arg.to_string());
            index += 1;
            continue;
        }
        if valued.contains(&arg) {
            let Some(value) = args.get(index + 1) else {
                return Err(ParseError::new(format!("{command} 的 {arg} 缺少值")));
            };
            scanned.values.push((arg.to_string(), value.clone()));
            index += 2;
            continue;
        }
        // 负数（`khaen volume set -12`）当位置参数，不当未知开关。
        if arg.starts_with('-') && arg.parse::<f64>().is_err() {
            return Err(ParseError::new(format!(
                "{command} 不认识参数 {arg}（`khaen --help` 看用法）"
            )));
        }
        scanned.positionals.push(arg.to_string());
        index += 1;
    }
    Ok(scanned)
}

fn no_positionals(command: &str, scanned: &Scanned) -> Result<(), ParseError> {
    match scanned.positionals.as_slice() {
        [] => Ok(()),
        [first, ..] => Err(ParseError::new(format!(
            "{command} 不接受位置参数：{first}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    /// 产品命令都能解析，且默认是「人读输出」（不是 JSON）。
    #[test]
    fn product_commands_parse() {
        assert_eq!(
            parse(&argv(&["status"])),
            Ok(Command::Status { json: false })
        );
        assert_eq!(
            parse(&argv(&["status", "--json"])),
            Ok(Command::Status { json: true })
        );
        assert_eq!(
            parse(&argv(&["doctor"])),
            Ok(Command::Doctor { json: false })
        );
        assert_eq!(
            parse(&argv(&["volume"])),
            Ok(Command::Volume(VolumeCommand::Show { json: false }))
        );
        assert_eq!(
            parse(&argv(&["volume", "set", "-12.5"])),
            Ok(Command::Volume(VolumeCommand::Set {
                db: -12.5,
                dry_run: false
            }))
        );
        assert_eq!(
            parse(&argv(&["volume", "set", "--db", "0", "--dry-run"])),
            Ok(Command::Volume(VolumeCommand::Set {
                db: 0.0,
                dry_run: true
            }))
        );
        assert_eq!(
            parse(&argv(&["volume", "mute"])),
            Ok(Command::Volume(VolumeCommand::Mute {
                muted: true,
                dry_run: false
            }))
        );
        assert_eq!(
            parse(&argv(&["volume", "unmute"])),
            Ok(Command::Volume(VolumeCommand::Mute {
                muted: false,
                dry_run: false
            }))
        );
        // 还没实现的产品命令是「占位」，不是「未知」。
        for name in ["project", "measure", "solve", "apply"] {
            let parsed = parse(&argv(&[name])).expect("占位命令要能解析");
            assert!(
                matches!(parsed, Command::NotImplemented { .. }),
                "{name} 必须是 NotImplemented"
            );
        }
        assert_eq!(parse(&argv(&[])), Ok(Command::Help));
        assert_eq!(parse(&argv(&["--version"])), Ok(Command::Version));
    }

    /// `dev` 与产品命令是两条互不相交的路：dev 工具只能从 `khaen dev …` 进，
    /// 产品命令名也不会被 dev 命名空间吃掉。
    #[test]
    fn dev_namespace_is_separate_from_product_commands() {
        assert_eq!(parse(&argv(&["dev"])), Ok(Command::Dev(DevCommand::List)));
        // `sound` / `measure` / `motu` / `rt-check` / `analyze` / `render` / `cal-tools` 有自己的解析器（argv 逐字转发），单独覆盖。
        for tool in DEV_TOOLS.iter().filter(|tool| {
            !matches!(
                tool.name,
                "sound" | "measure" | "motu" | "rt-check" | "analyze" | "render" | "cal-tools"
            )
        }) {
            assert_eq!(
                parse(&argv(&["dev", tool.name])),
                Ok(Command::Dev(DevCommand::NotImplemented {
                    tool: tool.name.to_string()
                })),
                "dev {} 必须走 dev 命名空间",
                tool.name
            );
        }
        for product in ["status", "doctor", "volume", "project", "solve", "apply"] {
            let error = parse(&argv(&["dev", product])).expect_err("产品命令不是 dev 工具");
            assert!(
                error.to_string().contains("dev 下没有"),
                "{product}: {error}"
            );
        }
        // 只在 dev 里有的工具名不能当产品命令（`measure` 两边都有，按产品命令算）。
        for tool in DEV_TOOLS.iter().filter(|tool| tool.name != "measure") {
            let error = parse(&argv(&[tool.name])).expect_err("dev 工具名不是产品命令");
            assert!(
                error.to_string().contains("未知子命令"),
                "{} 的错误要说清是未知子命令：{error}",
                tool.name
            );
        }
    }

    /// `khaen dev sound` 的子命令与参数**逐字**保留（AGENTS.md §5.1 的四步协议按名字写死）。
    #[test]
    fn dev_sound_keeps_sound_subcommands_verbatim() {
        assert_eq!(
            parse(&argv(&["dev", "sound", "gate"])),
            Ok(Command::Dev(DevCommand::Sound(SoundCommand {
                argv: vec!["gate".to_string()]
            })))
        );
        // 参数不改写、不增删：原样带走（顺序也一致）。
        assert_eq!(
            parse(&argv(&[
                "dev",
                "sound",
                "play",
                "a.wav",
                "--device",
                "hw:0",
                "--dry-run"
            ])),
            Ok(Command::Dev(DevCommand::Sound(SoundCommand {
                argv: vec![
                    "play".to_string(),
                    "a.wav".to_string(),
                    "--device".to_string(),
                    "hw:0".to_string(),
                    "--dry-run".to_string()
                ]
            })))
        );
        assert_eq!(
            parse(&argv(&[
                "dev", "sound", "measure", "--wav", "x.wav", "--out", "d", "--tag", "t"
            ])),
            Ok(Command::Dev(DevCommand::Sound(SoundCommand {
                argv: vec![
                    "measure".to_string(),
                    "--wav".to_string(),
                    "x.wav".to_string(),
                    "--out".to_string(),
                    "d".to_string(),
                    "--tag".to_string(),
                    "t".to_string()
                ]
            })))
        );
        // 裸调用 = 空 argv（与 `khaen-sound` 裸调用同等效果），不当错误。
        assert_eq!(
            parse(&argv(&["dev", "sound"])),
            Ok(Command::Dev(DevCommand::Sound(SoundCommand {
                argv: Vec::new()
            })))
        );
    }

    /// 未知子命令/未知参数必须是用法错误（退出码 2 的那一类），并说清去哪里看帮助。
    #[test]
    fn unknown_subcommand_is_a_usage_error() {
        let error = parse(&argv(&["bogus"])).expect_err("未知子命令必须失败");
        let text = error.to_string();
        assert!(text.contains("未知子命令"), "{text}");
        assert!(text.contains("khaen --help"), "要指路到帮助：{text}");

        let error = parse(&argv(&["status", "--nope"])).expect_err("未知开关必须失败");
        assert!(error.to_string().contains("不认识参数"), "{error}");

        let error = parse(&argv(&["volume", "set"])).expect_err("缺值必须失败");
        assert!(error.to_string().contains("dB"), "{error}");

        let error = parse(&argv(&["dev", "bogus"])).expect_err("未知 dev 工具必须失败");
        assert!(error.to_string().contains("dev 下没有"), "{error}");

        let error =
            parse(&argv(&["dev", "sound", "bogus"])).expect_err("未知 sound 子命令必须失败");
        assert!(error.to_string().contains("dev sound 下没有"), "{error}");
    }

    /// 隐藏子命令 `measure-worker`（D-041）：argv **逐字**带走，连 `--help` 也不拦。
    ///
    /// 为什么必须断言 `--help` 不被吞：worker 的参数表是 khaen-measure 的（plan/gate/
    /// snapshot/run）。若这里把它拦成 `khaen` 的全局帮助，daemon 之外的排障者会看到一份
    /// 与 worker 实际接受参数不一致的用法文本。
    #[test]
    fn measure_worker_is_hidden_and_passes_argv_verbatim() {
        assert_eq!(
            parse(&argv(&[MEASURE_WORKER_SUBCOMMAND])),
            Ok(Command::MeasureWorker { argv: Vec::new() })
        );
        assert_eq!(
            parse(&argv(&[MEASURE_WORKER_SUBCOMMAND, "--help"])),
            Ok(Command::MeasureWorker {
                argv: vec!["--help".to_string()]
            })
        );
        // 参数不改写、不增删、不排序（daemon 拼的是 measure --project … --json）。
        assert_eq!(
            parse(&argv(&[
                MEASURE_WORKER_SUBCOMMAND,
                "measure",
                "--project",
                "p1",
                "--output-dir",
                "/var/lib/khaen/projects/p1/measurement",
                "--audible",
                "--json",
            ])),
            Ok(Command::MeasureWorker {
                argv: vec![
                    "measure".to_string(),
                    "--project".to_string(),
                    "p1".to_string(),
                    "--output-dir".to_string(),
                    "/var/lib/khaen/projects/p1/measurement".to_string(),
                    "--audible".to_string(),
                    "--json".to_string(),
                ]
            })
        );
        // `measure` 产品命令仍是占位；`dev measure` 已接 khaen-measure 库，argv 原样带走。
        assert!(matches!(
            parse(&argv(&["measure"])),
            Ok(Command::NotImplemented { .. })
        ));
        assert_eq!(
            parse(&argv(&["dev", "measure"])),
            Ok(Command::Dev(DevCommand::Measure { argv: vec![] }))
        );
        assert_eq!(
            parse(&argv(&["dev", "measure", "--help"])),
            Ok(Command::Dev(DevCommand::Measure {
                argv: vec!["--help".to_string()]
            }))
        );
        assert_eq!(
            parse(&argv(&["dev", "measure", "run", "--project", "p1"])),
            Ok(Command::Dev(DevCommand::Measure {
                argv: vec!["run".to_string(), "--project".to_string(), "p1".to_string()]
            }))
        );
    }
}
