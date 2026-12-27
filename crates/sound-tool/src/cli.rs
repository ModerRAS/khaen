//! `khaen-sound` 的命令行实现（库形态）：一份代码、两个入口。
//!
//! # 为什么在库里（D-040）
//!
//! 发布件 `/opt/khaen/current/bin` 只装 `khaen` / `khaen-daemon` / `khaen-rt-host` 三个
//! 可执行（D-040），`khaen-sound` 不再分发；但它那 17 个子命令仍是工作区 AGENTS.md §5.1 出声
//! 四步的契约名。于是实现搬进库：`khaen dev sound …` 在 **`khaen` 进程内**直接调用本模块
//! （`crates/cli/src/dev.rs`），发布件里不新增第 4 个可执行；旧 `khaen-sound` bin 变成薄壳
//! （`src/main.rs`），两个入口共用这一份代码，不存在「发布件与工作区行为漂移」的第二真相源。
//!
//! **行为逐字不变**：参数表、输出文本、退出码、闸门判定与审计行都由旧 `src/main.rs` 原文
//! 搬迁而来，只多了一层 [`run`] / [`exit_code`] 包装和子命令表 [`SUBCOMMANDS`]。
//!
//! # 为什么要有这个工具（2026-12-09）
//!
//! 那天 13:32，一次本想「不出声」的自检实际把 39 s 文件（其中扫频 21 s）推给了功放。
//! 根因是设备上跑的是旧脚本、模块级直接 `sys.exit(main())`，调用方用字符串替换去
//! 「禁用入口」没命中，等于原样执行。脚本层的守卫靠自觉，靠不住。
//!
//! 所以把关卡做进二进制：任何要开 ALSA 播放设备的动作都必须先过 [`gate::check`]，判定常量
//! 编译进程序，不接受环境变量放宽，也不提供 `--force`。
//! 每一次尝试（允许或拒绝）都写进审计日志，事后能直接回答「什么时候响过、响了多久」。
//!
//! # 子命令
//!
//! `gate` `inspect` `status` `log` `play` `measure` `campaign` `music` `decay`
//! `banddecay` `abkick` `modelerr` `music-ab` `lab`，以及 `help` / `-h` / `--help`。

use crate::gate::{self, Audit, Deny};
use crate::wav;
use std::process::Command;

// ── stdout 输出：BrokenPipe 安全（T373） ─────────────────────────────────────
//
// 为什么不直接用 `println!`：agent/CI 里几乎总会 `| head` / `| tail` 截断输出。
// 读端一关，`println!` 就对写失败 unwrap，panic 成退出码 101，把一次正常调用
// 变成失败、还在 stderr 留一段 panic（2026-12-14 实测：`khaen-sound lab bench … | head -6`
// 打印 6 行后 panic）。本文件**所有 stdout 输出一律走 `outln!`**：
//
//   * 写失败且 kind == BrokenPipe ⇒ 立即 `std::process::exit(0)`：读端已经拿到它要的
//     前几行，等价 Unix 上 SIGPIPE 的效果（但不安装/依赖信号，Windows 同样成立；
//     Windows 的 os error 232/109 都被 std 映射成 BrokenPipe）；
//   * 其它写失败 ⇒ stderr 一行 + exit(1)，同样不 panic、也不假装成功。
//
// 有意**不装** `std::panic::set_hook`：hook 会把别的真 panic 一起吞掉。这里只收口
// 「读端关闭」这一种，其它 panic 照旧暴露，不掩盖。
#[inline]
fn stdout_failed(e: std::io::Error) -> ! {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        std::process::exit(0);
    }
    eprintln!("写 stdout 失败: {e}");
    std::process::exit(1);
}

/// 写一行到 stdout（`outln!` 的实现体；输出与 `println!` 逐字节一致）。
fn stdout_line(args: std::fmt::Arguments<'_>) {
    let mut out = std::io::stdout().lock();
    if let Err(e) = std::io::Write::write_fmt(&mut out, args) {
        stdout_failed(e);
    }
    if let Err(e) = std::io::Write::write_all(&mut out, b"\n") {
        stdout_failed(e);
    }
}

/// 替代 `println!` 的唯一 stdout 输出宏（见上面的说明）。
macro_rules! outln {
    () => { $crate::cli::stdout_line(::std::format_args!("")) };
    ($($arg:tt)*) => { $crate::cli::stdout_line(::std::format_args!($($arg)*)) };
}

/// 库实现覆盖的子命令名（含帮助名）：**名字一个都不许改**——工作区 AGENTS.md §5.1 的出声
/// 四步按这些名字写死，改名即失效。
///
/// `crates/cli` 用它判断一条 `khaen dev sound …` 该走库（进程内）还是退回外部
/// `khaen-sound` 二进制；发布件里没有那个二进制，因此库不认识的名字只能如实报未迁移（4）。
///
/// 这张表与 `execute` 的 `match` 必须一致：测试
/// `every_known_subcommand_is_dispatched` 逐个名字跑 bin，断言没有任何一个落进
/// 「未知子命令」分支。
pub const SUBCOMMANDS: &[&str] = &[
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

/// 本库是否实现该子命令（`khaen dev sound` 的库/外部两条路的分界）。
pub fn implements(sub: &str) -> bool {
    SUBCOMMANDS.contains(&sub)
}

/// 执行一次命令行，返回退出码（0 成功 / 1 运行失败 / 2 用法错误 / 3 闸门拒绝 /
/// 6 预测声压超过用户上限）。
///
/// 3 与 6 分开（2026-12-14，声压闸门/声压闸门修订）：3 = 时段 / 连续时长 / 日配额拒绝（等窗口或缩时长就行），
/// 6 = 预测声压超过 80 dB SPL（只能降 `--gain-db`，或显式 `--allow-loud` 越权）。
/// 脚本据此能分清「该等」还是「该改参数」，不必再靠人读输出。
///
/// 0 / 1 / 2 / 3 与旧 `khaen-sound` bin 逐字一致；6 是 声压闸门修订 新增的声压闸门
/// （不用 4：4 = 「未实现」，与「实现了但拒绝执行」语义相反；也不用 5：sound-lab 已占用）。
/// 4 / 5 本工具从不返回。
/// `khaen dev sound …` 需要的是 `i32`
/// （CLI 的 `dispatch` 返回 `i32`），所以单独留这个入口，不强迫调用方再包一层。
pub fn exit_code<I>(args: I) -> i32
where
    I: IntoIterator<Item = String>,
{
    execute(&args.into_iter().collect::<Vec<_>>())
}

/// 执行一次命令行，返回 [`std::process::ExitCode`]（`src/main.rs` 薄壳的入口）。
pub fn run<I>(args: I) -> std::process::ExitCode
where
    I: IntoIterator<Item = String>,
{
    // execute 的每条路径都只返回 0..=6；越界只可能是新代码写错，按用法错误收口。
    std::process::ExitCode::from(u8::try_from(exit_code(args)).unwrap_or(2))
}

const DEFAULT_OUT_DEV: &str = "hw:CARD=UltraLitemk5";
const DEFAULT_MIC_DEV: &str = "hw:CARD=U18dB";
/// 包络窗口：20 ms（50 Hz 正好一个周期，RMS 平稳）。
const ENV_WINDOW_S: f64 = 0.02;
/// 包络门限：**相对本文件峰值** −40 dB。低于它算静音。
///
/// 2026-12-12 修正：原来是相对满量程的 0.01（−37 dBFS），
/// 于是被 `--gain-db` 压到 −52 dBFS 的文件整段被判成静音，run_s = 0，
/// 连续时长与日配额一起失效。判据必须相对内容，不能相对满量程。
const ENV_THRESHOLD_REL_DB: f64 = -40.0;
/// 渲染电平上限（dBFS）。
///
/// 2026-12-09 教训：那天我把播放文件归一化到峰值 0.90（-0.9 dBFS），
/// 比用户惯用的电平高了二十多 dB，MOTU 输入直接被打到满量程（137 个样本顶住），
/// 现场听得见削波。用户明确：正常应该设 -24 或 -30 dBFS。
/// 所以把上限做进闸门，超过就拒绝，不依赖每次记得。
const MAX_PEAK_DBFS: f64 = -24.0;

/// 声压级校准：数字峰值 dBFS + 本常数 = 麦克风峰值 dB SPL。
///
/// 标定（2026-12-12，N150 + MOTU + Umik-1，五路 [0,1,2,3,7]，同一天三次一致）：
///   −52.0 dBFS → 79.7 dB SPL；−56.5 dBFS → 75.5 dB SPL ⇒ 131.7 / 132.0
/// 取 131.9。**不确定度 ±5 dB**：同一天 09:04 与 09:11 之间同一条基线差过 5.5 dB
/// （模拟侧状态变化），所以这个数只用于"播放前预警"，不参与闸门判定。
/// 校准变了就重测这两个点再改这个数，别拍脑袋。
const CHAIN_GAIN_DB: f64 = 131.9;

/// 文件数字峰值（dBFS）→ 预测麦克风峰值（dB SPL）。
fn predict_spl(peak_dbfs: f64) -> f64 {
    peak_dbfs + CHAIN_GAIN_DB
}

/// 预测声压上限（dB SPL，麦克风峰值口径）——用户的硬口径：**最大 80 dB**。
///
/// 为什么必须有这道闸门（2026-12-14 两次事故，都在 15:00 窗口）：
/// 1. 播放过一个 −24.5 dBFS 的渲染文件，现场实测 **102 dB SPL**，用户投诉；
///    他的口径是「最大 80 dB，100 dB 是失误」。
/// 2. 同一天：`measure --gain-db` 的**默认值是 0.0**，而链路常数 CHAIN_GAIN_DB = 131.9，
///    于是 −24.5 dBFS 的文件在单元增益下预测峰值 **107.4 dB SPL**；两个 15:00 窗口脚本
///    都漏了这个参数，靠人肉 `inspect` 才发现。
///
/// 结论：MAX_PEAK_DBFS（−24 dBFS）只防削顶，**完全不防声压**；靠人记住 `--gain-db`
/// 不可靠。所以把上限做进闸门：预测值超过就拒绝执行（退出码 6），唯一的越权方式是
/// 显式 `--allow-loud`，且必须留痕（stdout「用户显式越权」+ 审计行）。
///
/// 口径与 [`predict_spl`] 完全一致（数字峰值 + `--gain-db` + CHAIN_GAIN_DB），
/// **不改 CHAIN_GAIN_DB 的数值**；标定自身的不确定度 ±5 dB 见它的注释，
/// 闸门按预测值判，不做事后修正——宁可多拒一次，也不让 107 dB 再出现一次。
const SPL_CEILING_DB: f64 = 80.0;

/// 声压闸门的浮点容差（dB）：让「恰好 80.0」稳定判为放行。
///
/// 边界必须是 `<=`（用户口径是「≤ 80」），而 `80.0 - 131.9 + 131.9` 这种往返在 f64 里
/// 可能落在 80.00000000000001。1e-9 dB 远小于任何可测量、可打印的量级，只吸收表示误差，
/// 不放松判据：80.01 照样拒绝（见 `spl_ceiling_boundary_is_exactly_80`）。
const SPL_EPS_DB: f64 = 1e-9;

/// `--auto-gain` 的默认目标声压（dB SPL）。2026-12-14，分段增益口径修订。
///
/// 为什么是 70：同一天三次手算事故里唯一「对」的那个值是事后手算的 **−40 dB**
/// （−24.5 dBFS + (−40) + 131.9 = 67.4 dB SPL，SNR ≈ 25 dB）；70 与它同一档，
/// 又比用户硬口径 80 低 10 dB——正好给标定自身的 ±5 dB 不确定度留一倍余量。
///
/// 覆盖方式只有 `--spl-target`，而**目标本身仍受 [`SPL_CEILING_DB`] 管**：
/// 按目标算出的预测 > 80 就按 声压闸门修订 的出口拒绝（[EXIT_SPL_CEILING]），
/// 不是把上限改大。见 [`solve_auto_gain`]。
const DEFAULT_SPL_TARGET_DB: f64 = 70.0;

/// 声压上限拒绝的退出码：**6**。
///
/// 为什么是 6（2026-12-14 撞码裁决，声压闸门修订）：
/// - **4** 不能用：`khaen` CLI 的 `EXIT_NOT_IMPLEMENTED = 4` 是契约级常量
///   （`crates/cli/src/lib.rs`），上层（WebUI / daemon 的 unsupported 判定）看到 4 会理解成
///   「这个 op 没实现」；而声压拒绝恰恰是「实现了但拒绝执行」，语义相反。
/// - **5** 不能用：sound-lab 的 `lab bench` 预算不守、`lab stim --cancel` 夹断已经占了 5，
///   同一套 CLI 家族里「5 = 预算/削顶违规」是既有惯例，再让 5 表示声压拒绝会让 `git grep 5` 失效。
/// - **3** 不够：3 是时间窗 / 连续时长 / 日配额这类**策略**闸门（等一等或缩时长就行），
///   6 是**声压安全**闸门（只能降增益或显式越权）。脚本要能分清「该等」还是「该改参数」。
///
/// 本 crate 自带一个同名常量、不写 `use khaen_cli::…`：依赖方向是 `khaen-cli → khaen-sound`，
/// 反向依赖会成环。数值由 `crates/cli/src/lib.rs` 的 `EXIT_SPL_CEILING` 与之一一对应，
/// 且那边用 `const assert` 在编译期钉死相等（`git grep EXIT_SPL_CEILING` 至少能看到定义、使用、docs）。
pub const EXIT_SPL_CEILING: i32 = 6;

/// 声压闸门的判定结果（纯数据，便于单测；没有设备、时间或全局状态）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct SplPrediction {
    /// 按当前增益播放时的预测麦克风峰值（dB SPL）。
    predicted_spl: f64,
    /// 把预测压回上限所需的绝对 `--gain-db` 值（例：−27.4）。
    suggested_gain_db: f64,
}

/// 由「峰值电平 + 播放增益」算预测声压，并给出压回上限所需的增益。
///
/// 只做算术：`measure` / `play` 共用这一处判定，`--dry-run` 与真跑因此不可能给出两个答案
/// （判定发生在 dry / 真跑的分叉**之前**，见两个调用点）。
fn spl_gate(peak_dbfs: f64, gain_db: f64) -> SplPrediction {
    let predicted_spl = predict_spl(peak_dbfs + gain_db);
    SplPrediction {
        predicted_spl,
        suggested_gain_db: gain_db - (predicted_spl - SPL_CEILING_DB),
    }
}

/// 预测声压是否在用户口径内：**恰好 80.0 放行，80.01 拒绝**。
fn spl_within_ceiling(predicted_spl: f64) -> bool {
    predicted_spl <= SPL_CEILING_DB + SPL_EPS_DB
}

/// 声压数字的打印精度：一般 0.1 dB 够用；但只超一点点（< 0.05 dB）时改用 0.01 dB，
/// 否则 `80.01` 会被印成「80.0 超过 80.0」，越权建议会被印成「--gain-db -0.0」。
fn spl_text(v: f64, over_by: f64) -> String {
    if over_by.abs() < 0.05 {
        format!("{v:.2}")
    } else {
        format!("{v:.1}")
    }
}

/// 声压超上限时给人看的完整说明（measure / play 共用同一条文案骨架）。
///
/// 必须同时说清四件事，否则用户只会看到「被拒」然后重复今天那次失误：
/// ① 预测声压多少；② 上限多少；③ `--gain-db` 填多少才够；④ 越权开关叫什么、会留什么痕。
/// `peers` 是命令专属的补充（play 不做衰减，得说明只能重新渲染）。
fn spl_refusal_text(
    scope: &str,
    peak_dbfs: f64,
    gain_db: f64,
    p: &SplPrediction,
    peers: &str,
) -> String {
    // 只超一点点（< 0.05 dB）时，0.1 dB 精度会把 80.01 印成「80.0 超过 80.0」、
    // 建议增益印成「--gain-db -0.0」——自相矛盾。这种边界改用 0.01 dB（见 spl_text）。
    let over_by = p.predicted_spl - SPL_CEILING_DB;
    let predicted = spl_text(p.predicted_spl, over_by);
    let suggested = spl_text(p.suggested_gain_db, over_by);
    let ceiling = format!("{SPL_CEILING_DB:.1}");
    format!(
        "预测声压 {predicted} dB SPL 超过上限 {ceiling} dB SPL（口径={scope}峰值 {peak_dbfs:.2} dBFS + 增益 {gain_db:+.2} dB + 链路 {CHAIN_GAIN_DB:.1} dB；标定不确定度 ±5 dB）。加 --gain-db {suggested} 可把 {predicted} dB SPL 压到 {ceiling}{peers}。确认现场安全才越权：显式加 --allow-loud（输出与审计会写明「用户显式越权」）。"
    )
}

/// 声压闸门拒绝：stderr 打印 + 写审计行，返回退出码 **6**（[`EXIT_SPL_CEILING`]）。
///
/// 6 与 [`deny`] 的 3 分开：3 是时段/时长/配额，6 是声压超上限。这个区分是脚本可读的，
/// 也是事后审计里「这次是被声压闸门拦下的」的直接证据。
fn deny_loud(action: &str, target: &str, msg: &str) -> i32 {
    let audit = Audit::from_env();
    let _ = audit.append(action, target, &extra("denied", "-", 0.0, msg));
    eprintln!("REFUSED  {msg}");
    eprintln!("         目标: {target}");
    eprintln!("         这不是时间窗问题：等多久都还是拒，只能降增益（或显式 --allow-loud）。");
    EXIT_SPL_CEILING
}

/// 测量链的采样率（arecord/aplay 命令行里写死的那个）：48 kHz。
const MEASURE_RATE_HZ: u32 = 48_000;

/// 录音窗口比「播放 + 尾巴」多留的余量（秒）。
///
/// 为什么必须有（2026-12-13）：arecord 在 t=0 起录、-d 到点就退出；aplay 要等
/// sleep(lead) 之后才启动，还要加设备打开 + 首个缓冲的延迟。旧代码把窗口取成
/// ceil(lead + 文件 + tail)，等于只给 aplay 留 tail + 取整余量（13.2 s 文件、
/// lead 1.0、tail 1.5 时只有 1.8 s）。播放慢一点就变成「录音先结束」：先退出的一侧
/// 会关掉同一张 hw 卡上的 PCM，把还在放的 aplay 打断（rc 非 0 → ok=false，而旧代码
/// 只给一个 ok=false，看不出是哪条命令、为什么）。2 s 覆盖 22ch/48k 设备打开与调度抖动。
const REC_MARGIN_S: f64 = 2.0;

/// 判断「录到的字节数够不够」时允许的容差（秒）：arecord 按 period 粒度落盘。
const CAPTURE_TOL_S: f64 = 0.05;

/// 实测麦克风峰值比测量段预测低多少 dB 就判「没出声」（fail-closed，不许无声成功）。
///
/// 标定自身的不确定度是正负 5 dB（见 CHAIN_GAIN_DB 的注释），15 dB 已经远超它：
/// 2026-12-12 那次实测比预测低 20.3 dB，根源是「文件没放出去 / 只录到底噪」，
/// 这类结果以前会被当成一次成功的测量写进审计。
const NO_STIMULUS_DB: f64 = 15.0;

/// 判定「确实录到激励」的实测门槛：整段麦克风峰值必须比录音前导噪声峰值高这么多 dB。
///
/// 为什么需要它（2026-12-18 实测）：真实链路比固定标定 `CHAIN_GAIN_DB` 低 15–17 dB 时，
/// 按 pilot 实测把 96 dB 目标打准后，nominal 预测仍是 112.5 dB SPL、实测 95.9 dB SPL；
/// 旧判据「实测比预测低 15 dB → 没出声」会把有效高电平录音判 `ok=false`/审计 `failed`。
/// 所以在「实测比预测低 >15 dB」时再问一句录音里到底有没有信号：整段峰值相对前导
/// 噪声峰值 ≥ 6 dB 即视为有激励，改为 WARN 链路偏离标定；否则才是真的没出声。
/// 6 dB 取在噪声峰值的自然起伏之上、真正激励之下（12-18 L/R 两次实测余量 45–46 dB）。
const SIGNAL_OVER_NOISE_PEAK_DB: f64 = 6.0;

/// 测量段信噪比判据（dB）：**预测**声压相对录音底噪至少要高这么多。
///
/// 为什么要有它（2026-12-14 15:05 现场）：`campaign --gain-db -66` 把 −24.50 dBFS 的
/// 七方案渲染压到 −90.50 dBFS 才播，预测 41.4 dB SPL 与录音底噪 41.7 dB SPL 只差
/// 0.3 dB——麦克风录到的全是房间底噪（33/34 s 全程 −57 dBFS 平直、没有 2.5 s 起的扫频
/// 起点），反卷积把噪声当冲激响应，`bench-compare` 于是给出 EDC50 −1.75…−2.24 dB、
/// EDT 0.16–0.53 s，四条全判「OK」。
///
/// 为什么旧的 [`NO_STIMULUS_DB`] 抓不到：它只看「实测比预测**低** 15 dB」，
/// 而这次实测（底噪）比预测**高** 14–29 dB（`mic_minus_pred_db` 就是 +13.9…+28.9），
/// 于是 ok=true。单边判据管不了「预测本身就已经低于底噪」这一类。
///
/// 判据用**预测**而不是实测：预测声压与底噪都在播放前/录音后立刻可知，
/// 不依赖扫频是否真的被录到形态对不对，纯算术、可单测。
/// EDC50 要 25 dB 动态，12 dB 已经是松到不能再松的下限。
const MIN_STIMULUS_SNR_DB: f64 = 12.0;

/// 预测声压 − 录音底噪（dB）；负数说明预测的激励还不如底噪响。
fn stimulus_snr_db(predicted_spl: f64, noise_spl: f64) -> f64 {
    predicted_spl - noise_spl
}

/// 这段录音有没有可能评出衰减尾巴（见 [`MIN_STIMULUS_SNR_DB`]）。NaN 一律不放行。
fn stimulus_snr_ok(snr_db: f64) -> bool {
    snr_db.is_finite() && snr_db >= MIN_STIMULUS_SNR_DB
}

/// 录音后对「实测峰值 vs nominal 预测 + 噪声」的三分判定（纯函数，可单测）。
#[derive(Clone, Copy, Debug, PartialEq)]
enum StimulusPresence {
    /// 实测没有比 nominal 预测低超过 [`NO_STIMULUS_DB`]：照旧。
    AsPredicted,
    /// 实测比 nominal 预测低 >15 dB，但整段峰值明显高于前导噪声峰值：
    /// 是链路增益偏离固定标定，不是「没出声」。
    SignalPresentChainBelow {
        delta_db: f64,
        over_noise_peak_db: f64,
    },
    /// 实测比 nominal 预测低 >15 dB，且只比前导噪声峰值高不到 6 dB：真的没录到激励。
    NoStimulus {
        delta_db: f64,
        over_noise_peak_db: f64,
    },
}

fn classify_stimulus_presence(
    measured_spl_db: f64,
    predicted_spl_db: f64,
    noise_peak_spl_db: f64,
) -> StimulusPresence {
    let delta_db = predicted_spl_db - measured_spl_db;
    let over_noise_peak_db = measured_spl_db - noise_peak_spl_db;
    if delta_db.is_finite() && delta_db <= NO_STIMULUS_DB {
        return StimulusPresence::AsPredicted;
    }
    if over_noise_peak_db.is_finite() && over_noise_peak_db >= SIGNAL_OVER_NOISE_PEAK_DB {
        StimulusPresence::SignalPresentChainBelow {
            delta_db,
            over_noise_peak_db,
        }
    } else {
        StimulusPresence::NoStimulus {
            delta_db,
            over_noise_peak_db,
        }
    }
}

// ── 自动增益（2026-12-14，分段增益口径修订）──────────────────────────────────────────────
//
// 为什么要有它——同一天三次事故全部来自「手算 --gain-db」：
//   1. **−66 dB 事故**：给 −24.5 dBFS 的渲染文件配 `--gain-db -66`，实际播成 −90.5 dBFS，
//      预测 41.4 dB SPL 低于房间底噪（40.9–44.8）⇒ 只录到噪底；`bench-compare` 把噪声
//      当冲激响应，算出 EDC50 ≈ −1.8 dB 且**全程无报错**（见 MIN_STIMULUS_SNR_DB 的注释）。
//   2. **107.4 dB 事故**：另一批文件漏了增益（默认 0），预测 107.4 dB SPL，远超 80 dB 口径
//      （声压闸门 闸门拦下，但那已经是「先算错、再被拦」）。
//   3. 正确值是我事后手算的 −40（预测 67.4 dB SPL，SNR ≈ 25 dB）——**手动挡本身就不可靠**。
//
// 所以增益不该由人算：`--auto-gain` 直接按目标声压反解，并把口径打印成一行账本
// （文件峰值 / 测量段峰值 + gain + 预测 + 目标），让「这次到底播多响」有可复核的证据。

/// `--auto-gain` 的输入：目标声压 + 可选底噪。
///
/// `noise_spl_db` 来自**上一次** measure 输出的 `mic_noise_spl`（房间底噪，dB SPL）；
/// 给不了就传 `None`，SNR 那一步整步跳过并在输出里注明——**不猜**。
#[derive(Debug, Clone, Copy, PartialEq)]
struct AutoGainRequest {
    spl_target_db: f64,
    noise_spl_db: Option<f64>,
}

/// `--auto-gain` 的账本：打印与 JSON 都从这一个结构取数，两处不可能给出两个数。
#[derive(Debug, Clone, Copy, PartialEq)]
struct AutoGain {
    /// 用户给的目标声压（dB SPL）。
    spl_target_db: f64,
    /// 最终要用的播放增益（dB，已经含 SNR 抬高量）。
    gain_db: f64,
    /// 按最终增益的预测声压（dB SPL）。
    predicted_spl_db: f64,
    /// SNR 判据要求的抬升量（dB）；0 = 按目标算出来就已满足。
    snr_need_db: f64,
    /// 实际抬升量（dB）：∈ [0, snr_need_db]，且不许把预测抬过上限。
    snr_lift_db: f64,
    /// 底噪（dB SPL）；`None` = 不可得，SNR 那一步没执行。
    noise_spl_db: Option<f64>,
    /// 底噪可得时：抬高后的预测是否满足 SNR 判据。底噪不可得时恒 false 且无意义。
    snr_ok: bool,
}

/// 由「目标声压 + 峰值 + 可选底噪」反解播放增益（纯算术：无设备、无 IO、无时钟）。
///
/// 公式与 [`predict_spl`] 是同一个刻度，**不改 CHAIN_GAIN_DB**：
/// ```text
///   预测 = 峰值 + gain + CHAIN_GAIN_DB
///   令 预测 = 目标  ⇒  gain = 目标 − CHAIN_GAIN_DB − 峰值
/// ```
/// 代入上面三次事故：−24.5 dBFS、目标 70 ⇒ gain = 70 − 131.9 + 24.5 = **−37.4**；
/// 若按用户硬口径 80 ⇒ −27.4（也就正好是 声压闸门 拒绝时建议的那个值，两处口径自动自洽）。
///
/// 第二步是与 SNR闸门 的 SNR 闸门联动：底噪可得且「预测 − 底噪 < MIN_STIMULUS_SNR_DB」时，
/// 按 SNR 要求抬高 gain——但**绝不许把预测抬过 [`SPL_CEILING_DB`]**（安全上限永远优先于
/// 信噪比；抬不动就如实报 `snr_ok = false`，让 SNR闸门 在测量后照旧判失败）。
///
/// 这里**不做上限拒绝**：目标 > 80 是「该拒绝」而不是「算错」，由调用方按 声压闸门修订 的出口
/// 处理（退出码 6 / `--allow-loud` 留痕），measure 与 play 因此共用同一条出口。
fn solve_auto_gain(req: &AutoGainRequest, peak_dbfs: f64) -> AutoGain {
    let gain_db = req.spl_target_db - CHAIN_GAIN_DB - peak_dbfs;
    let predicted_spl_db = predict_spl(peak_dbfs + gain_db);
    let mut out = AutoGain {
        spl_target_db: req.spl_target_db,
        gain_db,
        predicted_spl_db,
        snr_need_db: 0.0,
        snr_lift_db: 0.0,
        noise_spl_db: None,
        snr_ok: false,
    };
    let Some(noise) = req.noise_spl_db.filter(|n| n.is_finite()) else {
        return out;
    };
    out.noise_spl_db = Some(noise);
    let need = noise + MIN_STIMULUS_SNR_DB - predicted_spl_db;
    if need > 0.0 {
        out.snr_need_db = need;
        // 天花板是硬上限：SNR 再重要也不能把预测推过 80 dB SPL。
        let room = (SPL_CEILING_DB - predicted_spl_db).max(0.0);
        let lift = need.min(room);
        out.snr_lift_db = lift;
        out.gain_db += lift;
        out.predicted_spl_db = (predicted_spl_db + lift).min(SPL_CEILING_DB);
    }
    out.snr_ok = stimulus_snr_ok(out.predicted_spl_db - noise);
    out
}

/// 账本行（measure 与 play 共用同一份格式化；单测直接断言整行字符串）。
///
/// 格式钉死成一行，因为它是「这次到底播多响」的唯一可复核证据：
/// `auto-gain: 文件峰值 -24.50 dBFS + gain -37.40 dB => 预测 70.0 dB SPL（目标 70.0）`
fn auto_gain_ledger(a: &AutoGain, peak_label: &str, peak_dbfs: f64) -> String {
    format!(
        "auto-gain: {peak_label}峰值 {peak_dbfs:.2} dBFS + gain {:+.2} dB => 预测 {:.1} dB SPL（目标 {:.1}）",
        a.gain_db, a.predicted_spl_db, a.spl_target_db
    )
}

/// SNR 那一步的说明：必须回答「抬了没有、抬高多少、还差多少」。
fn auto_gain_snr_note(a: &AutoGain) -> String {
    let Some(noise) = a.noise_spl_db else {
        return "auto-gain: 底噪不可得（没给 --noise-spl；上一次 measure 的 mic_noise_spl 就是它）→ 跳过 SNR 抬高（SNR闸门 仍会在录完后判 SNR）".to_string();
    };
    let snr = a.predicted_spl_db - noise;
    if a.snr_lift_db > 0.0 && a.snr_ok {
        format!(
            "auto-gain: 为 SNR 抬高 {:.2} dB（底噪 {noise:.1} dB SPL，预测抬到 {:.1} dB SPL ⇒ SNR {snr:.1} dB ≥ 判据 {MIN_STIMULUS_SNR_DB:.0} dB）",
            a.snr_lift_db, a.predicted_spl_db
        )
    } else if a.snr_lift_db > 0.0 {
        format!(
            "auto-gain: 为 SNR 本要抬高 {:.2} dB，但抬到上限 {:.1} dB SPL 只能抬 {:.2} dB ⇒ SNR {snr:.1} dB 仍 < 判据 {MIN_STIMULUS_SNR_DB:.0} dB（抬高让给了安全上限；这次录到的激励仍贴着底噪）",
            a.snr_need_db, SPL_CEILING_DB, a.snr_lift_db
        )
    } else if a.snr_ok {
        format!(
            "auto-gain: 底噪 {noise:.1} dB SPL ⇒ SNR {snr:.1} dB（判据 ≥ {MIN_STIMULUS_SNR_DB:.0} dB），不用抬高"
        )
    } else {
        format!(
            "auto-gain: 底噪 {noise:.1} dB SPL ⇒ 按目标算出的预测 {:.1} dB SPL 已在上限、SNR 只有 {snr:.1} dB < 判据 {MIN_STIMULUS_SNR_DB:.0} dB ⇒ 抬不动；先把房间底噪降下来或换更响的激励",
            a.predicted_spl_db
        )
    }
}

/// `--auto-gain` 账本的 JSON 片段：字段与 [`auto_gain_ledger`] 是同一组数、同样精度。
///
/// 精度跟账本对齐（SPL 一位小数、增益两位小数）：measure 的 JSON 是给下游脚本核账用的，
/// 「打印说 −37.40、JSON 说 −37.3999999」就等于两个真相源。
fn auto_gain_json(a: &AutoGain) -> String {
    let noise = match a.noise_spl_db {
        Some(n) => format!("{n:.1}"),
        None => "null".to_string(),
    };
    // 底噪不可得时 snr_ok 没有意义：给 null，不给一个会被误读成「不达标」的 false。
    let snr_ok = if a.noise_spl_db.is_some() {
        a.snr_ok.to_string()
    } else {
        "null".to_string()
    };
    format!(
        "{{\"spl_target_db\": {:.1}, \"gain_db\": {:.2}, \"predicted_spl_db\": {:.1}, \"snr_lift_db\": {:.2}, \"noise_spl_db\": {noise}, \"snr_ok\": {snr_ok}}}",
        a.spl_target_db, a.gain_db, a.predicted_spl_db, a.snr_lift_db
    )
}

/// 目标本身越过硬上限时的拒绝说明（声压闸门修订 出口：退出码 6 / `--allow-loud` 越权）。
///
/// 必须说清四件事，否则用户只会看到「被拒」然后去手算（那就是今天三次事故的来源）：
/// ① 目标多少；② 上限多少；③ 目标该填多少；④ 越权开关叫什么、会留什么痕。
fn auto_gain_ceiling_text(a: &AutoGain, peak_label: &str, peak_dbfs: f64) -> String {
    format!(
        "--auto-gain 的目标 {:.2} dB SPL 超过上限 {:.1} dB SPL（口径={peak_label}峰值 {peak_dbfs:.2} dBFS + gain {:+.2} dB + 链路 {:.1} dB；标定不确定度 ±5 dB）——目标只能 ≤ {:.1}：改 --spl-target {:.1}；确认现场安全才越权：显式加 --allow-loud（输出与审计会写明「用户显式越权」）。",
        a.spl_target_db,
        SPL_CEILING_DB,
        a.gain_db,
        CHAIN_GAIN_DB,
        SPL_CEILING_DB,
        SPL_CEILING_DB
    )
}

/// 一次 `--auto-gain` 求解的上下文（口径与出口参数打包，免得七八个位置参数）。
struct AutoGainCtx<'a> {
    /// 反解用的峰值（dBFS）：measure 是「测量段优先、否则全文件」，play 是全文件。
    peak_dbfs: f64,
    /// 口径标签（账本行里用）：`"文件"` 或 `"测量段"`。
    peak_label: &'a str,
    /// 审计 action（`"measure"` / `"play"`）。
    action: &'a str,
    /// 审计 target（measure 的 tag / play 的路径）。
    target_name: &'a str,
    allow_loud: bool,
    dry: bool,
}

impl AutoGainCtx<'_> {
    /// 求解 → 打印账本 → 按 声压闸门修订 判硬上限；返回最终该用的 [`AutoGain`]。
    ///
    /// 退出码语义（与 声压闸门/声压闸门修订 完全一致，不新造码）：
    /// * 目标算出 > 80 dB SPL 且没有 `--allow-loud` ⇒ **6**（[`EXIT_SPL_CEILING`]）；
    ///   `--dry-run` 打印同一判定（判定在 dry/真跑分叉之前）；
    /// * 有 `--allow-loud` ⇒ 照算、返回 Ok：下游主闸门会 WARN + 写审计「用户显式越权」，
    ///   越权只在这一处、也只留这一种痕。
    fn resolve(&self, req: &AutoGainRequest) -> Result<AutoGain, i32> {
        let a = solve_auto_gain(req, self.peak_dbfs);
        outln!("{}", auto_gain_ledger(&a, self.peak_label, self.peak_dbfs));
        outln!("{}", auto_gain_snr_note(&a));
        if spl_within_ceiling(a.predicted_spl_db) {
            return Ok(a);
        }
        let msg = auto_gain_ceiling_text(&a, self.peak_label, self.peak_dbfs);
        if self.allow_loud {
            // 越权交给主闸门留痕（声压闸门 的唯一越权口），这里不重复 WARN。
            return Ok(a);
        }
        if self.dry {
            outln!("DRY-RUN 真的跑的话会被拒绝: {msg}");
            return Err(EXIT_SPL_CEILING);
        }
        Err(deny_loud(self.action, self.target_name, &msg))
    }
}

/// 解析好的增益参数（解析与求解分开：互斥 / 缺参要**连文件都不读**就能拒，退出码 2）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct GainArgs {
    /// `--gain-db` 的值（没给时 0.0）；开了 `--auto-gain` 时它必须没给。
    gain_db: f64,
    /// 开了 `--auto-gain` 时的求解请求。
    auto: Option<AutoGainRequest>,
}

/// 严格解析一个数值型开关：**给了但缺参/非法必须报错**（不许静默回退默认值）。
///
/// 为什么不用 [`opt_f64`]：它对「没给」与「给了个 `7O`（字母 O）」返回同一个默认值，
/// 于是参数没生效却没人知道——今天要消灭的正是这一类（手算/手填参数不可靠）。
/// 返回 `Ok(None)` = 根本没给这个开关。
fn opt_f64_strict(args: &[String], name: &str) -> Result<Option<f64>, String> {
    let Some(raw) = opt(args, name) else {
        return if flag(args, name) {
            Err(format!("{name} 缺参（后面要跟一个数）"))
        } else {
            Ok(None)
        };
    };
    if raw.starts_with("--") {
        return Err(format!("{name} 缺参（后面跟的是 {raw}）"));
    }
    let v = raw
        .parse::<f64>()
        .map_err(|_| format!("{name} {raw:?} 不是数字（要一个 dB 数，例：--spl-target 70）"))?;
    if !v.is_finite() {
        return Err(format!("{name} {raw:?} 不是有限数"));
    }
    Ok(Some(v))
}

/// 解析 `--auto-gain` / `--gain-db` / `--spl-target` / `--noise-spl`，并在**读 WAV 之前**
/// 判掉用法错误（退出码 2）：
///
/// * `--auto-gain` 与 `--gain-db` **互斥**——一个是反解值、一个是手算值，同时给等于让
///   程序猜听谁的；这正是三次事故的土壤，宁可报错；
/// * 给了 `--spl-target` / `--noise-spl` 却没开 `--auto-gain` ⇒ 也是 2：静默忽略
///   等于骗人（参数看起来生效了，实际没有）。
fn parse_gain_args(args: &[String]) -> Result<GainArgs, i32> {
    let auto_on = flag(args, "--auto-gain");
    let gain_given = opt(args, "--gain-db").is_some();
    let spl_target = match opt_f64_strict(args, "--spl-target") {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return Err(2);
        }
    };
    let noise = match opt_f64_strict(args, "--noise-spl") {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return Err(2);
        }
    };
    if auto_on && gain_given {
        eprintln!(
            "--auto-gain 与 --gain-db 互斥：前者按目标声压反解，后者是手算值，同时给无法判断听谁的。"
        );
        eprintln!(
            "       二选一：--auto-gain（可配 --spl-target / --noise-spl），或 --gain-db <dB>。"
        );
        return Err(2);
    }
    if !auto_on {
        if spl_target.is_some() || noise.is_some() {
            eprintln!("--spl-target / --noise-spl 只在 --auto-gain 下生效；补上 --auto-gain（或去掉它们）。");
            return Err(2);
        }
        return Ok(GainArgs {
            gain_db: opt_f64(args, "--gain-db", 0.0),
            auto: None,
        });
    }
    Ok(GainArgs {
        gain_db: 0.0,
        auto: Some(AutoGainRequest {
            spl_target_db: spl_target.unwrap_or(DEFAULT_SPL_TARGET_DB),
            noise_spl_db: noise,
        }),
    })
}

/// 标定隐含的「文件数字峰值 → 麦克风数字峰值」链路增益（dB）。
///
/// 由两个常数反推：文件 dBFS + CHAIN_GAIN_DB = 麦克风 dB SPL，而麦克风
/// dBFS + SPL_OFFSET_DB + SensFactor = dB SPL，所以链路数字增益
/// = 131.9 - 112.2 + 0.011 = 19.7 dB。2026-12-12 那次「比预测低 20 dB」正是
/// 这个数没兑现：文件峰值 -62.0 dBFS，麦克风只录到 -62.59 dBFS ⇒ 实测 -0.6 dB。
/// 两个数分开打印，20 dB 到底差在「文件没放」还是「链路变了」一眼能看见。
const CALIB_CHAIN_DIGITAL_DB: f64 = CHAIN_GAIN_DB - SPL_OFFSET_DB - UMIK_SENS_FACTOR_DB;

/// 录音窗口（秒）：lead + 播放时长 + tail + margin，再交给 arecord 取整。
///
/// 平台无关的纯数学，单测覆盖取整边界（见 record_window_covers_playback 系列）。
fn record_window_s(lead_s: f64, play_s: f64, tail_s: f64, margin_s: f64) -> f64 {
    let sum = lead_s.max(0.0) + play_s.max(0.0) + tail_s.max(0.0) + margin_s.max(0.0);
    if sum.is_finite() {
        sum
    } else {
        0.0
    }
}

/// arecord 的 -d 只吃整数秒（45.00 会被拒）：向上取整，且至少 1 秒。
fn arecord_duration_s(window_s: f64) -> u64 {
    let s = if window_s.is_finite() { window_s } else { 0.0 };
    (s.ceil() as u64).max(1)
}

/// 播放必须被录到的时长（秒）：lead + 播放时长 + tail（不含 REC_MARGIN_S）。
fn required_capture_s(lead_s: f64, play_s: f64, tail_s: f64) -> f64 {
    let sum = lead_s.max(0.0) + play_s.max(0.0) + tail_s.max(0.0);
    if sum.is_finite() {
        sum
    } else {
        0.0
    }
}

/// 裸 24 bit 小端交错样本的字节数（-t raw 落盘的大小）。
fn raw_bytes(samples_s: f64, channels: u32, bits: u32) -> u64 {
    let bytes_per_sample = u64::from(bits.div_ceil(8));
    let frames = (samples_s.max(0.0) * f64::from(MEASURE_RATE_HZ)).round() as u64;
    frames
        .saturating_mul(u64::from(channels))
        .saturating_mul(bytes_per_sample)
}

/// 录到的字节数是否覆盖「必须录到」的时长。
///
/// 只允许 period 粒度的尾部差异（CAPTURE_TOL_S）；短了就是短了——旧代码只看
/// arecord 的退出码，被提前结束（或根本没录到测量段）也可能 rc=0。
fn capture_covers(bytes: u64, required_s: f64, channels: u32, bits: u32) -> bool {
    let need_s = (required_s - CAPTURE_TOL_S).max(0.0);
    bytes >= raw_bytes(need_s, channels, bits)
}

/// 解析 --segment start:dur（秒）。只写 start 时，时长返回 NaN 由调用方按文件长度补。
fn parse_segment(spec: &str) -> Result<(f64, f64), String> {
    let (s0, dur) = match spec.split_once(':') {
        Some((a, b)) => (a.trim(), Some(b.trim())),
        None => (spec.trim(), None),
    };
    let start: f64 = s0.parse().map_err(|_| format!("{s0} 不是秒数"))?;
    if !start.is_finite() || start < 0.0 {
        return Err(format!("起点 {start} 不合法（必须大于等于 0）"));
    }
    match dur {
        None => Ok((start, f64::NAN)),
        Some(d) => {
            let dur: f64 = d.parse().map_err(|_| format!("{d} 不是秒数"))?;
            if !dur.is_finite() || dur <= 0.0 {
                return Err(format!("时长 {dur} 不合法（必须大于 0）"));
            }
            Ok((start, dur))
        }
    }
}

/// 从 JSON 文本里取一个数字字段（只认 "key": 12.5 这种扁平写法）。
///
/// 为什么手写而不引 serde：本 crate 只依赖 khaen-sound-lab，为了读三个数字
/// 引一个 JSON 库不值得；解析失败一律当「没有」，绝不猜。
fn json_number(text: &str, key: &str) -> Option<f64> {
    let pat = format!("\"{key}\"");
    let at = text.find(&pat)?;
    let rest = text[at + pat.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E')))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// 从 stim.json 文本里推测量段窗口。
///
/// 只认 seq 的凭据是 sweep_len；allsum 文件的测量段从 start_s（6+3 s）起，
/// 这里推不出来也不猜——宁可只报全文件口径，也不给一个错的口径。
///
/// **测量段起点（2026-12-14，T359）**：seq前导修订 起 seq 文件默认带 6 s 唤醒前导，测量段不再自
/// 0 s 起；stim.json 用 measure_offset_s 写明起点，这里优先读它。旧账本（没有该字段）按
/// 0 s——那是 2026-12-14 之前的布局。`--measure-offset-s` 可以覆盖（人工确认过偏移时用），
/// 覆盖值必须是不小于 0 的有限秒数。
///
/// 起点 + 长度落在文件外时返回 None：那说明账本与文件对不上，不猜。
fn stim_segment_from_json(
    text: &str,
    file_s: f64,
    offset_override: Option<f64>,
) -> Option<(f64, f64, String)> {
    let fs = json_number(text, "fs").filter(|v| *v > 0.0)?;
    let sweep_len = json_number(text, "sweep_len").filter(|v| *v > 0.0)?;
    let (start, start_src) = match offset_override {
        Some(v) if v.is_finite() && v >= 0.0 => (v, format!("--measure-offset-s {v:.3} s")),
        _ => match json_number(text, "measure_offset_s") {
            Some(v) if v.is_finite() && v >= 0.0 => {
                (v, format!("stim.json 的 measure_offset_s {v:.3} s"))
            }
            _ => (0.0, "无 measure_offset_s（旧账本，0 s 起）".to_string()),
        },
    };
    let dur = sweep_len / fs;
    if dur <= 0.0 || start + dur > file_s + 1e-6 {
        return None;
    }
    Some((
        start,
        dur,
        format!(
            "stim.json: sweep_len {sweep_len:.0} / fs {fs:.0} Hz（seq 布局，测量段自 {start_src} 起）"
        ),
    ))
}

/// 同目录 stim.json 提供的测量段（只认 lane 开头的 seq 命名）。
/// `offset_override` 来自 `--measure-offset-s`，覆盖 stim.json 里的 measure_offset_s。
fn stim_segment(
    wav_path: &str,
    w: &wav::WavInfo,
    offset_override: Option<f64>,
) -> Option<(f64, f64, String)> {
    let path = std::path::Path::new(wav_path);
    let name = path.file_name()?.to_str()?;
    if !name.starts_with("lane") {
        return None;
    }
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let text = std::fs::read_to_string(dir.join("stim.json")).ok()?;
    stim_segment_from_json(&text, w.duration_s(), offset_override)
}

/// 解析 `--measure-offset-s`（秒）。不合法就报错而不是静默回退 0：
/// 偏移错了会把 6 s 唤醒前导当成测量段，预测声压跟着错——宁可拒绝。
fn parse_measure_offset(spec: &str) -> Result<f64, String> {
    let v: f64 = spec
        .trim()
        .parse()
        .map_err(|_| format!("{spec} 不是秒数"))?;
    if !v.is_finite() || v < 0.0 {
        return Err(format!("偏移 {v} 不合法（必须是不小于 0 的有限秒数）"));
    }
    Ok(v)
}

/// 把子进程 stderr 压成一行摘要（取最后一条非空行）。
fn summarize(stderr: &str) -> String {
    let last = stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("");
    last.chars().take(240).collect::<String>()
}

/// JSON 字符串体里的净化：引号/反斜杠换成同形安全字符，花括号换成空格。
///
/// 不转义而是替换：一是输出里绝不能出现裸的 { 否则 measure-tool 的
/// json_tail（从第一个 { 切到结尾）会切错位置；二是摘要仍然人可读。
fn json_text(s: &str) -> String {
    s.chars()
        .take(240)
        .map(|c| match c {
            '"' => '\'',
            '\\' => '/',
            '{' | '}' => ' ',
            c if (c as u32) < 0x20 => ' ',
            c => c,
        })
        .collect()
}

fn usage() {
    eprintln!(
        "khaen-sound —— 设备出声唯一入口（受时间窗、连续时长、日配额、预测声压四重限制）

用法:
  khaen-sound gate                             检查现在能不能出声（不出声，退出码 0/3）
  khaen-sound inspect <WAV>                    看文件响多久、最长连续几秒（不播放）
  khaen-sound status                           看今日已用配额
  khaen-sound play <WAV> [--device DEV] [--dry-run] [--allow-loud]
                                 [--auto-gain [--spl-target 70] [--noise-spl DB]]
  khaen-sound measure --wav <WAV> --out <DIR> --tag <NAME>
                      [--lead 2.5] [--tail 3.5] [--segment A:B]
                      [--gain-db 0 | --auto-gain [--spl-target 70] [--noise-spl DB]]
                      [--measure-offset-s S] [--dry-run] [--allow-loud]
  khaen-sound campaign [--wav-dir DIR] [--out DIR] [--schemes a,b,c]
                       [--gain-db 0] [--pause 3] [--runsheet JSON]
                       （一次跑完整套方案：逐条 measure + 末尾自动 bench-compare）
  khaen-sound log [--since YYYY-MM-DD] [--last N]

规则（编译进二进制，无法用环境变量放宽）:
  时段  工作日 09:00-11:00、15:00-17:00（UTC+8）；周末全天禁止
  连续  单次播放最长连续有声 {:.0} 秒（按包络判定，不是文件时长）
  日额  每天累计 {:.0} 秒
  声压  预测麦克风峰值 ≤ {:.0} dB SPL（数字峰值 + --gain-db + 链路 {:.1} dB）；
        超过即拒绝（退出码 6），只有显式 --allow-loud 能越权，且会写进输出与审计
  增益  --auto-gain 按目标声压反解播放增益：gain = 目标 − 链路 {:.1} dB − 峰值；
        默认目标 {:.0} dB SPL，硬上限仍是 {:.0} dB SPL（算出超过就同样退出 6）；
        给了 --noise-spl（上一次 measure 的 mic_noise_spl）且 预测 − 底噪 < {:.0} dB 时
        先抬高，但不许把预测抬过上限；与 --gain-db 互斥（同时给退出 2）
审计  $KHAEN_SOUND_AUDIT，默认 /var/lib/khaen-sound/audit.jsonl",
        gate::MAX_CONTINUOUS_S,
        gate::DAILY_BUDGET_S,
        SPL_CEILING_DB,
        CHAIN_GAIN_DB,
        CHAIN_GAIN_DB,
        DEFAULT_SPL_TARGET_DB,
        SPL_CEILING_DB,
        MIN_STIMULUS_SNR_DB
    );
}

fn execute(args: &[String]) -> i32 {
    let Some(cmd) = args.first().map(String::as_str) else {
        usage();
        return 2;
    };
    match cmd {
        "gate" => cmd_gate(),
        "inspect" => cmd_inspect(&args[1..]),
        "status" => cmd_status(),
        "log" => cmd_log(&args[1..]),
        "play" => cmd_play(&args[1..]),
        "measure" => cmd_measure(&args[1..]),
        "campaign" => cmd_campaign(&args[1..]),
        "music" => cmd_music(&args[1..]),
        "decay" => cmd_decay(&args[1..]),
        "banddecay" => cmd_banddecay(&args[1..]),
        "abkick" => cmd_abkick(&args[1..]),
        "modelerr" => cmd_modelerr(&args[1..]),
        "music-ab" => cmd_music_ab(&args[1..]),
        "lab" => khaen_sound_lab::run(&args[1..]),
        "-h" | "--help" | "help" => {
            usage();
            0
        }
        _ => {
            eprintln!("未知子命令: {cmd}");
            usage();
            2
        }
    }
}

fn opt_f64_opt(args: &[String], name: &str) -> Option<f64> {
    opt(args, name).and_then(|v| v.parse::<f64>().ok())
}

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn positional(args: &[String]) -> Vec<&str> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with("--") {
            // 无值开关只占一个位置，否则会把后面的参数一起吃掉
            let takes_value = !matches!(a, "--dry-run" | "--allow-loud" | "--auto-gain");
            i += if takes_value { 2 } else { 1 };
            continue;
        }
        out.push(a);
        i += 1;
    }
    out
}

fn opt_f64(args: &[String], name: &str, default: f64) -> f64 {
    opt(args, name)
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// 打印判定结论。返回 0 允许 / 3 拒绝。
fn cmd_gate() -> i32 {
    let now = gate::now_epoch();
    let audit = Audit::from_env();
    let used = audit.used_today_s();
    let head = format!(
        "现在 {}，今日已用 {:.0}/{:.0} 秒",
        gate::fmt_local(now),
        used,
        gate::DAILY_BUDGET_S
    );
    match gate::check_window(now) {
        Ok(()) => {
            outln!("ALLOW  {head}");
            let _ = audit.append("gate", "-", &extra("allowed", "-", 0.0, ""));
            0
        }
        Err(d) => {
            outln!("DENY   {head}");
            outln!("       原因: {d}");
            let _ = audit.append("gate", "-", &extra("denied", "-", 0.0, &d.to_string()));
            3
        }
    }
}

/// 只读分析：不播放、不录音，因此不过闸门，随时可跑。
fn cmd_inspect(args: &[String]) -> i32 {
    let pos = positional(args);
    let Some(path) = pos.first() else {
        eprintln!("用法: khaen-sound inspect <WAV>");
        return 2;
    };
    let w = match wav::read(std::path::Path::new(path)) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let run_s = w.longest_run_s_rel(ENV_WINDOW_S, ENV_THRESHOLD_REL_DB);
    outln!("文件        {path}");
    outln!(
        "格式        {} 声道 / {} bit / {} Hz",
        w.channels,
        w.bits,
        w.sample_rate
    );
    outln!("文件时长    {:.2} s", w.duration_s());
    outln!(
        "预测声压    峰值 {:.1} dB SPL   （数字峰值 {:.1} dBFS + 链路 {:.1} dB；±5 dB）",
        predict_spl(20.0 * (w.peak_abs() as f64).max(1e-12).log10()),
        20.0 * (w.peak_abs() as f64).max(1e-12).log10(),
        CHAIN_GAIN_DB
    );
    outln!(
        "最长连续    {:.2} s   （{:.0} ms RMS 包络 / 门限 峰值{:.0} dB / 上限 {:.0} s）",
        run_s,
        ENV_WINDOW_S * 1000.0,
        ENV_THRESHOLD_REL_DB,
        gate::MAX_CONTINUOUS_S
    );
    if run_s > gate::MAX_CONTINUOUS_S {
        outln!("判定        不合规：连续发声太长");
        3
    } else {
        outln!("判定        时长合规（还要看时间窗与日配额）");
        0
    }
}

fn cmd_status() -> i32 {
    let now = gate::now_epoch();
    let audit = Audit::from_env();
    let used = audit.used_today_s();
    outln!("日期      {}", gate::local_day_key(now));
    outln!("当前时间  {}", gate::fmt_local(now));
    outln!("今日已用  {:.0} / {:.0} 秒", used, gate::DAILY_BUDGET_S);
    outln!("剩余额度  {:.0} 秒", (gate::DAILY_BUDGET_S - used).max(0.0));
    outln!("审计日志  {}", audit.path().display());
    match gate::check_window(now) {
        Ok(()) => outln!("时间窗    开"),
        Err(d) => outln!("时间窗    关（{d}）"),
    }
    0
}

fn cmd_log(args: &[String]) -> i32 {
    let audit = Audit::from_env();
    let Ok(text) = std::fs::read_to_string(audit.path()) else {
        eprintln!("还没有审计日志: {}", audit.path().display());
        return 0;
    };
    let since = opt(args, "--since");
    let last: Option<usize> = opt(args, "--last").and_then(|v| v.parse().ok());
    let mut lines: Vec<&str> = text
        .lines()
        .filter(|l| match since {
            Some(s) => l.contains(s),
            None => true,
        })
        .collect();
    if let Some(n) = last {
        if lines.len() > n {
            lines = lines[lines.len() - n..].to_vec();
        }
    }
    for l in lines {
        outln!("{l}");
    }
    0
}

fn extra(status: &str, reason: &str, planned_s: f64, note: &str) -> String {
    let now = gate::now_epoch();
    let mut s = format!(
        ",\"status\":\"{status}\",\"day\":\"{}\",\"planned_s\":{planned_s:.3}",
        gate::local_day_key(now)
    );
    if !reason.is_empty() && reason != "-" {
        s.push_str(&format!(",\"reason\":\"{}\"", esc(reason)));
    }
    if !note.is_empty() {
        s.push_str(&format!(",\"note\":\"{}\"", esc(note)));
    }
    s
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn deny(target: &str, d: &Deny) -> i32 {
    let audit = Audit::from_env();
    let _ = audit.append("play", target, &extra("denied", "-", 0.0, &d.to_string()));
    eprintln!("REFUSED  {d}");
    eprintln!("         目标: {target}");
    eprintln!("         没有绕过开关：这个限制编译在二进制里。");
    3
}

fn cmd_play(args: &[String]) -> i32 {
    play_inner(args, gate::now_epoch())
}

/// `play` 的实现：`now` 显式传入。
///
/// 为什么时钟是参数（2026-12-14，声压闸门）：闸门判定要能用**固定时刻**做单测，否则
/// 「同一份文件在窗口内放行」这类断言会随跑测试的钟点漂移。生产入口 [`cmd_play`]
/// 永远传 [`gate::now_epoch`]；没有任何环境变量或参数能改它——时钟只注入到测试里。
fn play_inner(args: &[String], now: i64) -> i32 {
    let pos = positional(args);
    let Some(path) = pos.first().copied() else {
        eprintln!(
            "用法: khaen-sound play <WAV> [--device DEV] [--dry-run] [--allow-loud]
       [--auto-gain [--spl-target 70] [--noise-spl DB]]
       越权与自动增益二选一都行，但 --auto-gain 与 --gain-db 互斥（退出码 2）"
        );
        return 2;
    };
    let dev = opt(args, "--device").unwrap_or(DEFAULT_OUT_DEV);
    let dry = flag(args, "--dry-run");
    // 增益参数（2026-12-14，分段增益口径修订）：互斥与缺参在**读文件、开设备之前**判掉（退出码 2）。
    // play 从 v1 起就没有 --gain-db（它不衰减输入文件），所以这里只用 .auto；
    // 「--gain-db 单独给」的历史行为（被忽略）不改，只有和 --auto-gain 同给才按互斥报 2。
    let gain_args = match parse_gain_args(args) {
        Ok(v) => v,
        Err(rc) => return rc,
    };

    let w = match wav::read(std::path::Path::new(path)) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let run_s = w.longest_run_s_rel(ENV_WINDOW_S, ENV_THRESHOLD_REL_DB);
    let peak_db = 20.0 * (w.peak_abs() as f64).log10();
    let audit = Audit::from_env();
    let used = audit.used_today_s();

    outln!(
        "文件 {} ：{} 声道 / {} bit / {} Hz / 时长 {:.2} s / 最长连续有声 {:.2} s / 峰值 {:.1} dBFS",
        path,
        w.channels,
        w.bits,
        w.sample_rate,
        w.duration_s(),
        run_s,
        peak_db
    );
    if peak_db > MAX_PEAK_DBFS {
        let msg = format!(
            "电平 {peak_db:.1} dBFS 超过上限 {MAX_PEAK_DBFS:.0} dBFS（重新渲染到 -24 或更低）"
        );
        if dry {
            outln!("DRY-RUN 真的跑的话会被拒绝: {msg}");
            return 3;
        }
        let _ = audit.append("play", path, &extra("denied", "-", 0.0, &msg));
        eprintln!("REFUSED  {msg}");
        return 3;
    }

    // ── 自动增益（2026-12-14，分段增益口径修订）──────────────────────────────────────────
    // play 的口径从 v1 起就是全文件峰值（没有 --segment / stim.json 切段），
    // 所以反解用的也是全文件峰值，账本标签写「文件」，与 measure 的账本同一格式。
    let mut gain_db = 0.0;
    let auto_gain = match &gain_args.auto {
        None => None,
        Some(req) => {
            let ctx = AutoGainCtx {
                peak_dbfs: peak_db,
                peak_label: "文件",
                action: "play",
                target_name: path,
                allow_loud: flag(args, "--allow-loud"),
                dry,
            };
            match ctx.resolve(req) {
                Ok(a) => {
                    gain_db = a.gain_db;
                    Some(a)
                }
                Err(rc) => return rc,
            }
        }
    };
    if auto_gain.is_some() && gain_db.abs() > 1e-9 {
        outln!("播放增益 {gain_db:+.2} dB（--auto-gain 反解；播的是临时副本，原文件不动）");
    }

    // ── 声压闸门（2026-12-14，声压闸门）──────────────────────────────────────────
    // MAX_PEAK_DBFS 只防削顶：−24 dBFS 的文件在这条链路上仍是 107.9 dB SPL。
    // 增益默认 0（play 没有 --gain-db），--auto-gain 会把它解成目标声压对应的衰减值；
    // 没有自动增益时要直接播放更响的文件，只能先按建议增益重新渲染。
    // 判定发生在 dry / 真跑分叉之前——同一处代码、同一个答案。
    let spl = spl_gate(peak_db, gain_db);
    if !spl_within_ceiling(spl.predicted_spl) {
        let msg = spl_refusal_text(
            "全文件",
            peak_db,
            gain_db,
            &spl,
            "（不想重新渲染就用 --auto-gain：它按目标声压自己算增益，播的是临时副本）",
        );
        if flag(args, "--allow-loud") {
            let note = format!("用户显式越权（--allow-loud）：{msg}");
            outln!("WARN  {note}");
            let _ = audit.append("play", path, &extra("overridden", "-", 0.0, &note));
        } else if dry {
            outln!("DRY-RUN 真的跑的话会被拒绝: {msg}");
            return EXIT_SPL_CEILING;
        } else {
            return deny_loud("play", path, &msg);
        }
    } else if spl.predicted_spl.is_finite() {
        outln!(
            "声压闸门 通过：预测 {:.1} ≤ 上限 {:.1} dB SPL",
            spl.predicted_spl,
            SPL_CEILING_DB
        );
    }

    let verdict = gate::check(now, run_s, used);
    // --dry-run 只做评估、不碰设备，所以不因窗口提前退出：它要把"会不会被拒"也报出来。
    if dry {
        let _ = audit.append("play", path, &extra("dry_run", "-", 0.0, "dry-run"));
        return match &verdict {
            Ok(()) => {
                outln!("DRY-RUN 全部检查通过，未播放（不出声）");
                0
            }
            Err(d) => {
                outln!("DRY-RUN 真的跑的话会被拒绝: {d}");
                3
            }
        };
    }
    if let Err(d) = verdict {
        return deny(path, &d);
    }

    let _ = audit.append(
        "play",
        path,
        &format!(
            ",\"status\":\"allowed\",\"day\":\"{}\",\"planned_s\":{:.3}",
            gate::local_day_key(now),
            run_s
        ),
    );
    // 带增益播放（分段增益口径修订）：play 从不改输入文件，衰减只能落在临时副本上
    // （measure 用 --out 目录下的 .gain_*.wav，这里没有输出目录，落到系统临时目录并在播完删掉）。
    let mut tmp_play: Option<std::path::PathBuf> = None;
    let play_src: String = if gain_db.abs() > 1e-9 {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = std::env::temp_dir().join(format!(
            "khaen-play-gain-{}-{stamp}.wav",
            std::process::id()
        ));
        if let Err(e) = w.write_with_gain(&tmp, gain_db) {
            eprintln!("写不了带增益的播放文件: {e}");
            let _ = audit.append("play", path, &extra("failed", "-", 0.0, &e.to_string()));
            return 2;
        }
        tmp_play = Some(tmp.clone());
        tmp.display().to_string()
    } else {
        path.to_string()
    };
    outln!("播放中 -> {dev}");
    let st = Command::new("aplay")
        .arg("-D")
        .arg(dev)
        .arg(&play_src)
        .status();
    if let Some(tmp) = &tmp_play {
        let _ = std::fs::remove_file(tmp);
    }
    match st {
        Ok(s) if s.success() => {
            let _ = audit.append("play", path, &extra("done", "-", run_s, "ok"));
            outln!("完成");
            0
        }
        Ok(s) => {
            let _ = audit.append(
                "play",
                path,
                &extra(
                    "failed",
                    "-",
                    0.0,
                    &format!("aplay rc={}", s.code().unwrap_or(-1)),
                ),
            );
            eprintln!("aplay 退出码 {:?}", s.code());
            1
        }
        Err(e) => {
            let _ = audit.append("play", path, &extra("failed", "-", 0.0, &e.to_string()));
            eprintln!("起不了 aplay: {e}");
            1
        }
    }
}

fn cmd_measure(args: &[String]) -> i32 {
    measure_inner(args, gate::now_epoch())
}

/// `measure` 的实现：`now` 显式传入（理由同 [`play_inner`]：闸门判定要能用固定时刻做单测）。
fn measure_inner(args: &[String], now: i64) -> i32 {
    let Some(wavp) = opt(args, "--wav") else {
        eprintln!(
            "用法: khaen-sound measure --wav <WAV> --out <DIR> --tag <NAME> [--segment A:B | --measure-offset-s S]\n       [--gain-db G | --auto-gain [--spl-target 70] [--noise-spl DB]] [--dry-run] [--allow-loud]"
        );
        return 2;
    };
    let Some(outdir) = opt(args, "--out") else {
        eprintln!("缺 --out");
        return 2;
    };
    let Some(tag) = opt(args, "--tag") else {
        eprintln!("缺 --tag");
        return 2;
    };
    // 增益参数（2026-12-14，分段增益口径修订）：--auto-gain 按目标声压反解、--gain-db 是手算值，
    // 两者互斥；缺参/非法/静默忽略一律在**读 WAV 之前**以退出码 2 拒掉（不开设备）。
    // 增益仍算在二进制里、不交给外部脚本——2026-12-12 用 Python 改文件既算错过也进不了审计。
    let gain_args = match parse_gain_args(args) {
        Ok(v) => v,
        Err(rc) => return rc,
    };
    let lead = opt_f64(args, "--lead", 2.5);
    let tail = opt_f64(args, "--tail", 3.5);
    let dry = flag(args, "--dry-run");
    let out_dev = opt(args, "--device").unwrap_or(DEFAULT_OUT_DEV);
    let mic_dev = opt(args, "--mic").unwrap_or(DEFAULT_MIC_DEV);
    // 测量段（可选）：给了就按它报"测量段预测声压"；没给就从同目录 stim.json 推。
    let segment_spec = match opt(args, "--segment") {
        Some(spec) => match parse_segment(spec) {
            Ok(v) => Some(v),
            Err(e) => {
                eprintln!("--segment {spec:?} 不合法：{e}（格式 start:dur，单位秒）");
                return 2;
            }
        },
        None => None,
    };
    // 测量段起点覆盖（可选）：stim.json 的 measure_offset_s（唤醒前导长度）默认生效——
    // seq前导修订 起 seq 文件开头有 6 s 前导，按 0 s 切会把前导当测量段。给了 --segment 就整体以它为准。
    let measure_offset_override = match opt(args, "--measure-offset-s") {
        Some(spec) => match parse_measure_offset(spec) {
            Ok(v) => Some(v),
            Err(e) => {
                eprintln!("--measure-offset-s {spec:?} 不合法：{e}");
                return 2;
            }
        },
        None => None,
    };

    let w = match wav::read(std::path::Path::new(wavp)) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let run_s = w.longest_run_s_rel(ENV_WINDOW_S, ENV_THRESHOLD_REL_DB);
    let audit = Audit::from_env();
    let used = audit.used_today_s();
    let verdict = gate::check(now, run_s, used);
    let play_s = w.duration_s();
    let total = required_capture_s(lead, play_s, tail);
    let window_s = record_window_s(lead, play_s, tail, REC_MARGIN_S);
    let rec_s = arecord_duration_s(window_s);
    outln!(
        "measure tag={tag} 文件 {play_s:.2} s 最长连续 {run_s:.2} s 播放窗口 {total:.2} s 录音窗口 {rec_s} s（含 {REC_MARGIN_S:.1} s 余量）"
    );
    if w.sample_rate != MEASURE_RATE_HZ || w.bits != 24 || w.channels != 22 {
        eprintln!(
            "WARN  aplay 命令行写死 22 ch / 24 bit / {MEASURE_RATE_HZ} Hz，文件是 {} ch / {} bit / {} Hz——通道或格式对不上时 aplay 会重排/降级，预测与实测都会失真",
            w.channels, w.bits, w.sample_rate
        );
    }
    let peak_abs_db = 20.0 * (w.peak_abs() as f64).max(1e-12).log10();
    // 测量段口径（2026-12-13）：全文件峰值可能落在唤醒前导 / 滤波尾巴上，拿它当测量段
    // 电平会把预测系统性抬高。能定位测量段就再报一行，并把两个口径的差写出来。
    //
    // 分段增益口径修订 起「先定段、再定增益」：--auto-gain 必须按**真正被听见的那一段**反解，
    // 否则前导/尾巴越响、解出来的增益越低（账本与闸门口径也会不一致）。
    let seg = match segment_spec {
        Some((s0, dur)) => Some((s0, dur, "--segment 显式指定".to_string())),
        None => stim_segment(wavp, &w, measure_offset_override),
    };
    // 声压闸门用的峰值与口径：能定位测量段就用测量段（那才是真正被听见的那段）；
    // 推不出来就退到全文件峰值——全文件峰值只会更高，所以这个回退只会更严，不会漏。
    let mut seg_peak_db: Option<f64> = None;
    let mut gate_peak_db = peak_abs_db;
    let mut gate_scope = "全文件";
    if let Some((s0, dur, _)) = &seg {
        let dur = if dur.is_finite() { *dur } else { play_s - s0 };
        let pdb = 20.0 * (w.peak_run(*s0, dur) as f64).max(1e-12).log10();
        seg_peak_db = Some(pdb);
        gate_peak_db = pdb;
        gate_scope = "测量段";
    }
    let gain_peak_label = if seg.is_some() { "测量段" } else { "文件" };

    // ── 增益：手算 --gain-db，或 --auto-gain 按目标声压反解（2026-12-14，分段增益口径修订）──
    let allow_loud = flag(args, "--allow-loud");
    let mut gain_db = gain_args.gain_db;
    let auto_gain = match &gain_args.auto {
        None => None,
        Some(req) => {
            let ctx = AutoGainCtx {
                peak_dbfs: gate_peak_db,
                peak_label: gain_peak_label,
                action: "measure",
                target_name: tag,
                allow_loud,
                dry,
            };
            match ctx.resolve(req) {
                Ok(a) => {
                    gain_db = a.gain_db;
                    Some(a)
                }
                Err(rc) => return rc,
            }
        }
    };

    let eff_peak_dbfs = peak_abs_db + gain_db;
    outln!(
        "  播放增益 {gain_db:+.2} dB{}",
        if auto_gain.is_some() {
            "（--auto-gain 反解）"
        } else {
            ""
        }
    );
    outln!(
        "  预测声压 全文件峰值 {:.1} dB SPL（口径=全文件峰值 {peak_abs_db:.2} dBFS + 增益 {gain_db:+.2} dB + 链路 {CHAIN_GAIN_DB:.1} dB；正负 5 dB）",
        predict_spl(eff_peak_dbfs)
    );
    // 自动增益按测量段反解时，全文件峰值可能更高：前导/尾巴那一段的实际声压不由目标管。
    // 这不是闸门口径的漏洞（声压闸门 起闸门也按测量段判），但文件本身若已在 80 dB SPL 之上，
    // 播出去就是超口径——必须当场说清楚，别让人以为「目标 70」等于整段都 70。
    if auto_gain.is_some() && peak_abs_db > gate_peak_db + 1e-9 {
        let file_pred = predict_spl(eff_peak_dbfs);
        if !spl_within_ceiling(file_pred) {
            eprintln!(
                "WARN  全文件峰值比测量段高 {:.1} dB：按测量段算的目标只管测量段，前导/尾巴那一段预测 {file_pred:.1} dB SPL 超过上限——这个文件要重新渲染到峰值 ≤ {:.1} dBFS",
                peak_abs_db - gate_peak_db,
                SPL_CEILING_DB - CHAIN_GAIN_DB
            );
        }
    }
    let mut seg_pred_spl: Option<f64> = None;
    match (&seg, seg_peak_db) {
        (Some((s0, dur, src)), Some(pdb)) => {
            let dur = if dur.is_finite() { *dur } else { play_s - s0 };
            let pred = predict_spl(pdb + gain_db);
            seg_pred_spl = Some(pred);
            outln!(
                "  预测声压 测量段 [{s0:.2}-{:.2} s] {pred:.1} dB SPL（口径={src}；数字峰值 {:.2} dBFS，比全文件峰值低 {:.1} dB）",
                s0 + dur,
                pdb + gain_db,
                peak_abs_db - pdb
            );
            if peak_abs_db - pdb > 3.0 {
                eprintln!(
                    "WARN  全文件峰值比测量段高 {:.1} dB：全文件口径会把预测抬高同样的量，请看「测量段」那行",
                    peak_abs_db - pdb
                );
            }
        }
        _ => outln!(
            "  预测声压 测量段 未知（没有 --segment，同目录也没有可用的 stim.json）→ 上面那行就是全文件口径；文件若含比测量段更响的前导/尾巴，预测会偏高"
        ),
    }
    // ── 声压闸门（2026-12-14，声压闸门）──────────────────────────────────────────
    // 事故：--gain-db 默认 0.0 + CHAIN_GAIN_DB 131.9 ⇒ −24.5 dBFS 文件预测 107.4 dB SPL，
    // 而两个 15:00 窗口脚本都漏了这个参数。判定放在 dry / 真跑分叉**之前**，
    // 所以 --dry-run 与真跑给出的必然是同一个答案（退出码 6 / 放行）。
    // --auto-gain 已保证预测 ≤ 目标 ≤ 80，但闸门**照旧执行**：安全上限只有这一个执行点，
    // 不因为「新参数算过一遍」就少一道（两道闸门是同一条判定，不是互相替代）。
    let spl = spl_gate(gate_peak_db, gain_db);
    if !spl_within_ceiling(spl.predicted_spl) {
        let msg = spl_refusal_text(gate_scope, gate_peak_db, gain_db, &spl, "");
        if allow_loud {
            let note = format!("用户显式越权（--allow-loud）：{msg}");
            outln!("WARN  {note}");
            let _ = audit.append("measure", tag, &extra("overridden", "-", 0.0, &note));
        } else if dry {
            outln!("DRY-RUN 真的跑的话会被拒绝: {msg}");
            return EXIT_SPL_CEILING;
        } else {
            return deny_loud("measure", tag, &msg);
        }
    } else {
        outln!(
            "  声压闸门 通过：预测 {:.1} ≤ 上限 {:.1} dB SPL（口径={gate_scope}）",
            spl.predicted_spl,
            SPL_CEILING_DB
        );
    }
    if dry {
        // dry-run 也要把声压口径报全：真实运行前就能核对「增益 / 测量段 / 预测」是否一致。
        let _ = audit.append("measure", tag, &extra("dry_run", "-", 0.0, "dry-run"));
        return match &verdict {
            Ok(()) => {
                outln!("DRY-RUN 检查通过，未录音未播放");
                0
            }
            Err(d) => {
                outln!("DRY-RUN 真的跑的话会被拒绝: {d}");
                3
            }
        };
    }
    if let Err(d) = verdict {
        return deny(wavp, &d);
    }
    let _ = std::fs::create_dir_all(outdir);
    let tmp_play = std::path::Path::new(outdir).join(format!(".gain_{tag}.wav"));
    let play_path: String = if gain_db.abs() > 1e-9 {
        if let Err(e) = w.write_with_gain(&tmp_play, gain_db) {
            eprintln!("写不了带增益的播放文件: {e}");
            return 2;
        }
        tmp_play.display().to_string()
    } else {
        wavp.to_string()
    };
    let mic_path = std::path::Path::new(outdir).join(format!("{tag}_umik.raw"));
    let out_path = std::path::Path::new(outdir).join(format!("{tag}_motu.raw"));

    let _ = audit.append(
        "measure",
        tag,
        &format!(
            ",\"status\":\"allowed\",\"day\":\"{}\",\"planned_s\":{:.3}",
            gate::local_day_key(now),
            run_s
        ),
    );

    // 录音窗口从 recorder 启动时刻算起，而 aplay 要等 lead 秒后才启动、还要加设备
    // 打开延迟 —— 窗口必须覆盖 lead + 播放 + tail + REC_MARGIN_S（见常量注释）。
    let rec_s_arg = rec_s.to_string();
    let rate_arg = MEASURE_RATE_HZ.to_string();
    let mut recs: Vec<(String, std::process::Child, std::path::PathBuf, u32)> = Vec::new();
    for (name, dev, ch, path) in [
        ("mic", mic_dev, 2u32, &mic_path),
        ("out", out_dev, 20u32, &out_path),
    ] {
        let args = vec![
            "-D".to_string(),
            dev.to_string(),
            "-f".to_string(),
            "S24_3LE".to_string(),
            "-c".to_string(),
            ch.to_string(),
            "-r".to_string(),
            rate_arg.clone(),
            "-t".to_string(),
            "raw".to_string(),
            "-d".to_string(),
            rec_s_arg.clone(),
            path.display().to_string(),
        ];
        let r = Command::new("arecord")
            .args(&args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn();
        match r {
            Ok(child) => recs.push((name.to_string(), child, path.clone(), ch)),
            Err(e) => {
                eprintln!("起不了 arecord({name}): {e}");
                for (_, mut c, _, _) in recs.drain(..) {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                let _ = audit.append("measure", tag, &extra("failed", "-", 0.0, "arecord"));
                return 1;
            }
        }
    }
    // 设备忙 / 参数不被接受时 arecord 会立刻死：先探一次，别让它悄悄退化成「没录到」。
    std::thread::sleep(std::time::Duration::from_millis(250));
    let mut died: Option<String> = None;
    for (name, child, _, _) in recs.iter_mut() {
        if let Ok(Some(status)) = child.try_wait() {
            let mut detail = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                use std::io::Read as _;
                let _ = pipe.read_to_string(&mut detail);
            }
            died = Some(format!(
                "arecord({name}) 启动即失败 rc={:?}: {}",
                status.code(),
                summarize(&detail)
            ));
            break;
        }
    }
    if let Some(msg) = died {
        for (_, mut c, _, _) in recs.drain(..) {
            let _ = c.kill();
            let _ = c.wait();
        }
        eprintln!("FAIL  {msg}");
        let _ = audit.append("measure", tag, &extra("failed", "-", 0.0, &msg));
        return 1;
    }
    std::thread::sleep(std::time::Duration::from_secs_f64((lead - 0.25).max(0.0)));
    let play_args = vec![
        "-D".to_string(),
        out_dev.to_string(),
        "-f".to_string(),
        "S24_3LE".to_string(),
        "-c".to_string(),
        "22".to_string(),
        "-r".to_string(),
        rate_arg.clone(),
        play_path.clone(),
    ];
    let play = Command::new("aplay").args(&play_args).output();
    let play_rc = match &play {
        Ok(o) => o.status.code().unwrap_or(-1),
        Err(_) => -1,
    };
    let play_ok = matches!(&play, Ok(o) if o.status.success());
    let play_detail = match &play {
        Ok(o) => summarize(&String::from_utf8_lossy(&o.stderr)),
        Err(e) => e.to_string(),
    };
    // 失败原因逐条列出来：旧代码只 AND 三个退出码，失败时只剩一个 ok=false，
    // 分不清是「设备忙」「格式被拒」还是「录音窗口没盖住播放」（2026-12-12 的现场）。
    let mut failures: Vec<String> = Vec::new();
    if !play_ok {
        failures.push(if play_rc >= 0 {
            format!("aplay rc={play_rc}: {play_detail}")
        } else {
            format!("起不了 aplay: {play_detail}")
        });
    }
    // (name, path, channels, rc, bytes, stderr 摘要)
    let mut rec_report: Vec<(String, std::path::PathBuf, u32, i32, u64, String)> = Vec::new();
    for (name, child, path, ch) in recs {
        // wait_with_output 会同时排空 stdout/stderr，避免管道写满把 arecord 卡住。
        let (rc, detail) = match child.wait_with_output() {
            Ok(o) => (
                o.status.code().unwrap_or(-1),
                summarize(&String::from_utf8_lossy(&o.stderr)),
            ),
            Err(e) => (-1, e.to_string()),
        };
        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if rc != 0 {
            failures.push(format!("arecord({name}) rc={rc}: {detail}"));
        }
        if !capture_covers(bytes, total, ch, 24) {
            failures.push(format!(
                "arecord({name}) 只落盘 {bytes} B，覆盖不到 {total:.2} s（需要至少 {} B）",
                raw_bytes((total - CAPTURE_TOL_S).max(0.0), ch, 24)
            ));
        }
        rec_report.push((name, path, ch, rc, bytes, detail));
    }
    outln!(
        "  aplay rc={play_rc}{}",
        if play_ok {
            String::new()
        } else {
            format!("  stderr: {play_detail}")
        }
    );
    for (name, _, ch, rc, bytes, _) in &rec_report {
        outln!(
            "  录音 {name} rc={rc} {bytes} B（需至少 {} B / {ch} ch）",
            raw_bytes((total - CAPTURE_TOL_S).max(0.0), *ch, 24)
        );
    }

    // 实测 vs 预测：两个口径都写出来，别让「差 20 dB」再变成猜谜。
    let mic_stats = raw_stats(&mic_path, lead).ok();
    let mut chain_gain_observed: Option<f64> = None;
    let mut stimulus_snr: Option<f64> = None;
    let predicted_ref = seg_pred_spl.unwrap_or_else(|| predict_spl(eff_peak_dbfs));
    if let Some((peak, _clip, noise, lead_peak)) = &mic_stats {
        let pk = norm_to_dbfs(*peak);
        let spl = dbfs_to_spl(pk);
        chain_gain_observed = Some(pk - eff_peak_dbfs);
        let noise_spl = dbfs_to_spl(norm_to_dbfs(*noise));
        // 2026-12-18：nominal 预测比实测低 >15 dB 不必然是「没出声」——先看录音里
        // 有没有明显高于前导噪声峰值的信号（否则有效的高电平测量会被判失败）。
        let noise_peak_spl = dbfs_to_spl(norm_to_dbfs(*lead_peak));
        match classify_stimulus_presence(spl, predicted_ref, noise_peak_spl) {
            StimulusPresence::AsPredicted => {}
            StimulusPresence::SignalPresentChainBelow {
                delta_db,
                over_noise_peak_db,
            } => {
                eprintln!(
                    "WARN  链路增益偏离标定（不是没出声）：实测麦克风峰值 {spl:.1} dB SPL 比 nominal 预测 {predicted_ref:.1} dB SPL 低 {delta_db:.1} dB，但整段峰值比前导噪声峰值 {noise_peak_spl:.1} dB SPL 高 {over_noise_peak_db:.1} dB（≥{SIGNAL_OVER_NOISE_PEAK_DB:.0} dB 判为录到激励）——以实测为准，本次仍记为有效录音"
                );
            }
            StimulusPresence::NoStimulus {
                delta_db,
                over_noise_peak_db,
            } => {
                failures.push(format!(
                    "没出声：实测麦克风峰值 {spl:.1} dB SPL 比预测 {predicted_ref:.1} dB SPL 低 {delta_db:.1} dB（判据 {NO_STIMULUS_DB:.0} dB），且只比前导噪声峰值 {noise_peak_spl:.1} dB SPL 高 {over_noise_peak_db:.1} dB（判据 ≥{SIGNAL_OVER_NOISE_PEAK_DB:.0} dB 才算录到激励）"
                ));
            }
        }
        // 反方向的那一半（2026-12-14，SNR闸门）：预测本身就贴着底噪时，实测只会录到底噪，
        // 上面那条「比预测低 15 dB」永远不会触发（实测反而更高）。这种录音不可能评出
        // 衰减尾巴，必须当场判失败并点名增益——否则下游会把它当成一次成功的测量。
        let snr = stimulus_snr_db(predicted_ref, noise_spl);
        stimulus_snr = Some(snr);
        if !stimulus_snr_ok(snr) {
            failures.push(format!(
                "信噪比不足：预测 {predicted_ref:.1} dB SPL 只比录音前导底噪 {noise_spl:.1} dB SPL 高 {snr:.1} dB（判据 {MIN_STIMULUS_SNR_DB:.0} dB）——本次增益 {gain_db:+.1} dB 把激励压到了底噪附近，反卷积只会得到噪声；先把 --gain-db 调回到能听见再测"
            ));
        }
    }
    let ok = failures.is_empty();
    for f in &failures {
        eprintln!("FAIL  {f}");
    }
    outln!("{{");
    outln!("  \"tag\": \"{tag}\",");
    outln!("  \"ok\": {ok},");
    outln!(
        "  \"play\": {{\"rc\": {play_rc}, \"stderr\": \"{}\"}},",
        json_text(&play_detail)
    );
    for (name, p, ch, rc, bytes, detail) in &rec_report {
        match raw_peak(p) {
            Ok((peak, clip)) => outln!(
                "  \"{name}\": {{\"path\": \"{}\", \"peak\": {peak:.5}, \"clipped\": {clip}, \"channels\": {ch}, \"rc\": {rc}, \"bytes\": {bytes}, \"stderr\": \"{}\"}},",
                p.display(),
                json_text(detail)
            ),
            Err(e) => outln!(
                "  \"{name}\": {{\"path\": \"{}\", \"error\": \"{}\", \"channels\": {ch}, \"rc\": {rc}, \"bytes\": {bytes}}},",
                p.display(),
                json_text(&e)
            ),
        }
    }
    outln!("  \"gain_db\": {gain_db},");
    // 自动增益账本（分段增益口径修订）：字段与 stdout 那行 auto-gain 是同一组数、同样精度。
    // 没开 --auto-gain 时给 null 而不是省略：JSON 的键集合不该随参数变（下游按字段名取值）。
    match &auto_gain {
        Some(a) => outln!("  \"auto_gain\": {},", auto_gain_json(a)),
        None => outln!("  \"auto_gain\": null,"),
    }
    outln!("  \"spl_ceiling_db\": {SPL_CEILING_DB:.1},");
    outln!("  \"allow_loud\": {allow_loud},");
    outln!("  \"record_s\": {rec_s},");
    outln!("  \"need_s\": {total:.3},");
    outln!("  \"pred_spl_file\": {:.1},", predict_spl(eff_peak_dbfs));
    if let Some(p) = seg_pred_spl {
        outln!("  \"pred_spl_segment\": {p:.1},");
    }
    if let Some((peak, _clip, noise, lead_peak)) = &mic_stats {
        let pk = norm_to_dbfs(*peak);
        outln!("  \"mic_peak_dbfs\": {pk:.2},");
        outln!("  \"mic_peak_spl\": {:.1},", dbfs_to_spl(pk));
        outln!(
            "  \"mic_noise_spl\": {:.1},",
            dbfs_to_spl(norm_to_dbfs(*noise))
        );
        let noise_peak_spl = dbfs_to_spl(norm_to_dbfs(*lead_peak));
        outln!("  \"mic_noise_peak_spl\": {noise_peak_spl:.1},");
        outln!(
            "  \"signal_over_noise_peak_db\": {:.1},",
            dbfs_to_spl(pk) - noise_peak_spl
        );
        if let Some(snr) = stimulus_snr {
            outln!("  \"stimulus_snr_db\": {snr:.1},");
        }
        if let Some(g) = chain_gain_observed {
            outln!("  \"chain_gain_observed_db\": {g:.2},");
        }
        outln!("  \"chain_gain_calibrated_db\": {CALIB_CHAIN_DIGITAL_DB:.2},");
        outln!(
            "  \"mic_minus_pred_db\": {:.1},",
            dbfs_to_spl(pk) - predicted_ref
        );
    }
    let failed_json: Vec<String> = failures
        .iter()
        .map(|f| format!("\"{}\"", json_text(f)))
        .collect();
    outln!("  \"failures\": [{}],", failed_json.join(", "));
    outln!("  \"planned_s\": {run_s:.3}");
    outln!("}}");
    if gain_db.abs() > 1e-9 {
        let _ = std::fs::remove_file(&tmp_play);
    }
    let _ = audit.append(
        "measure",
        tag,
        &extra(if ok { "done" } else { "failed" }, "-", run_s, "measure"),
    );
    if ok {
        0
    } else {
        2
    }
}

/// 用户要的那个实验，一条命令跑完：立体声渲染两版 → 放 + 录 → 逐带逐 kick 对比。
///
/// 为什么要合成一条（2026-12-12）：上午用 Bash 循环 + Python 做同样的事，
/// 变量名写错连错 7 次、衰减算错一档。整条流程必须在二进制里，失败要明确报错。
fn cmd_music_ab(args: &[String]) -> i32 {
    let Some(inp) = opt(args, "--in") else {
        eprintln!(
            "用法: khaen-sound music-ab --in <立体声WAV> [--plants DIR] [--out DIR]
       [--start 60] [--dur 60] [--peak-dbfs -52] [--drop 20] [--free-device]"
        );
        return 2;
    };
    let plants = opt(args, "--plants")
        .unwrap_or("/var/lib/khaen-sound/lab/v1-linear-look100/plants")
        .to_string();
    let out = opt(args, "--out")
        .unwrap_or("/tmp/khaen-music-ab")
        .to_string();
    let start_s = opt_f64(args, "--start", 60.0);
    let dur_s = opt_f64(args, "--dur", 60.0);
    let peak_dbfs = opt_f64(args, "--peak-dbfs", -52.0);
    let drop_db = opt_f64(args, "--drop", 20.0);
    let free_device = flag(args, "--free-device");
    let _ = std::fs::create_dir_all(std::path::Path::new(&out).join("rec"));

    let mut files = Vec::new();
    let mut ref_band: Option<f64> = None;
    for support in [false, true] {
        let tag = if support { "on" } else { "off" };
        let wav = format!("{out}/music_{tag}.wav");
        // 支援版对齐到不支援版的**预测带内电平**：处理完音量不能明显变大变小。
        let target = if support { ref_band } else { None };
        match khaen_sound_lab::music::render(
            std::path::Path::new(inp),
            std::path::Path::new(&plants),
            support,
            start_s,
            dur_s,
            peak_dbfs,
            100.0,
            target,
            std::path::Path::new(&wav),
        ) {
            Ok(r) => {
                outln!(
                    "渲染 {}: {:.1} s，峰值 {:.1} dBFS，预测带内电平 {:.1} dBFS",
                    tag,
                    r.seconds,
                    r.peak_dbfs,
                    r.pred_band_rms_dbfs
                );
                if !support {
                    ref_band = Some(r.pred_band_rms_dbfs);
                }
            }
            Err(e) => {
                eprintln!("渲染 {tag} 失败: {e}");
                return 1;
            }
        }
        files.push((tag.to_string(), wav));
    }

    if free_device {
        outln!("停 khaen-daemon / khaen-rt-host 让出 MOTU");
        let _ = Command::new("systemctl")
            .args(["stop", "khaen-daemon", "khaen-rt-host"])
            .status();
        std::thread::sleep(std::time::Duration::from_secs(2));
    }

    let mut ok = true;
    for (tag, wav) in &files {
        outln!("播放+录音 {tag}");
        let sub: Vec<String> = vec![
            "--wav".into(),
            wav.clone(),
            "--out".into(),
            format!("{out}/rec"),
            "--tag".into(),
            format!("music-{tag}"),
            "--lead".into(),
            "1.0".into(),
            "--tail".into(),
            "4.0".into(),
        ];
        if cmd_measure(&sub) != 0 {
            ok = false;
        }
        std::thread::sleep(std::time::Duration::from_secs(3));
    }

    if free_device {
        let _ = Command::new("systemctl")
            .args(["start", "khaen-rt-host", "khaen-daemon"])
            .status();
    }

    // 逐带对比：同一个 kick 在 OFF/ON 下的尾巴
    let mut per: Vec<(String, Vec<khaen_sound_lab::bands::BandRow>)> = Vec::new();
    for (tag, _) in &files {
        let raw = format!("{out}/rec/music-{tag}_umik.raw");
        match raw_mono(std::path::Path::new(&raw)) {
            Ok(x) => per.push((
                tag.clone(),
                khaen_sound_lab::bands::analyse(&x, 48_000.0, drop_db),
            )),
            Err(e) => {
                eprintln!("读不了 {raw}: {e}");
                ok = false;
            }
        }
    }
    if per.len() == 2 {
        outln!(
            "
带Hz    OFF掉{:.0}dB   ON掉{:.0}dB    差(ms)   OFF事件/ON事件",
            drop_db,
            drop_db
        );
        for (a, b) in per[0].1.iter().zip(per[1].1.iter()) {
            outln!(
                "{:>6.0}  {:>10.0}  {:>9.0}  {:>8.0}   {}/{}",
                a.center_hz,
                a.t20_ms,
                b.t20_ms,
                a.t20_ms - b.t20_ms,
                a.events,
                b.events
            );
        }
        outln!(
            "
差为负 = 支援开后尾巴更短（鼓点更干净）"
        );
        // 按原音频校正：源文件自己在这个带里衰减本来就要多久，多出来的才是房间拖的。
        if let Ok(chs) = khaen_sound_lab::io::read_wav24_multi(std::path::Path::new(inp)) {
            let n = chs.first().map(|c| c.len()).unwrap_or(0);
            let skip = ((start_s * 48_000.0) as usize).min(n);
            let want = ((dur_s * 48_000.0) as usize).min(n.saturating_sub(skip));
            let mix: Vec<f64> = (skip..skip + want)
                .map(|i| chs.iter().map(|c| c[i]).sum::<f64>() / chs.len().max(1) as f64)
                .collect();
            let rr = khaen_sound_lab::bands::analyse(&mix, 48_000.0, drop_db);
            outln!(
                "
带Hz    源文件t20   OFF房间拖尾   ON房间拖尾"
            );
            for ((a, b), s) in per[0].1.iter().zip(per[1].1.iter()).zip(rr.iter()) {
                outln!(
                    "{:>6.0}  {:>8.0} ms {:>9.0} ms {:>10.0} ms",
                    s.center_hz,
                    s.t20_ms,
                    a.t20_ms - s.t20_ms,
                    b.t20_ms - s.t20_ms
                );
            }
            outln!(
                "
拖尾 = 录音 t20 − 源文件 t20；越接近 0 越好"
            );
        }
    }
    if ok {
        0
    } else {
        2
    }
}

/// 模型误差：实测录音 vs 按 plant 预测的麦克风信号，逐带给增益/相位/相干（只读文件）。
///
/// 2026-12-13 重做：先用包络互相关自动对齐（写入偏移与置信度）、再拟合全局复数
/// 增益 g（实测 ≈ g·预测），逐带误差报的是「除掉对齐与 g 之后」的残留；SNR 距本底
/// 不足 --min-snr 的带标不可用、不进结论，也不参与 g 的拟合。
fn cmd_modelerr(args: &[String]) -> i32 {
    let (Some(wav), Some(rec), Some(plants)) = (
        opt(args, "--wav"),
        opt(args, "--rec"),
        opt(args, "--plants"),
    ) else {
        eprintln!("用法: khaen-sound modelerr --wav <22ch播放文件> --rec <umik.raw> --plants <DIR> [--rec-skip 1.0] [--max-lag 0.25] [--min-snr 20]");
        return 2;
    };
    let skip = opt_f64(args, "--rec-skip", 1.0);
    let cfg = khaen_sound_lab::bands::ModelErrConfig {
        fs: 48_000.0,
        max_lag_s: opt_f64(args, "--max-lag", 0.25),
        min_snr_db: opt_f64(args, "--min-snr", 20.0),
    };
    let chs = match khaen_sound_lab::io::read_wav24_multi(std::path::Path::new(wav)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读不了 {wav}: {e}");
            return 2;
        }
    };
    let lanes = [0usize, 1, 2, 3, 7];
    let drives: Vec<Vec<f64>> = lanes.iter().filter_map(|c| chs.get(*c).cloned()).collect();
    if drives.len() != 5 {
        eprintln!("播放文件缺 lane 通道（需要 ch0/1/2/3/7）");
        return 2;
    }
    let mut ps = Vec::new();
    for j in 0..5 {
        let cand = [
            format!("{plants}/plants/plant_{j}.f64"),
            format!("{plants}/plant_{j}.f64"),
        ];
        let p = cand
            .iter()
            .map(std::path::PathBuf::from)
            .find(|p| p.exists());
        match p.and_then(|p| khaen_sound_lab::io::read_f64(&p).ok()) {
            Some(v) => ps.push(v),
            None => {
                eprintln!("读不到 plant_{j}");
                return 2;
            }
        }
    }
    let mut r = match raw_mono(std::path::Path::new(rec)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读不了 {rec}: {e}");
            return 2;
        }
    };
    let sk = ((skip * 48_000.0) as usize).min(r.len());
    r = r[sk..].to_vec();
    let rep = khaen_sound_lab::bands::model_error(&drives, &ps, &r, &cfg);
    if rep.rows.is_empty() {
        eprintln!(
            "录音只剩 {} 采样，做不了模型误差（至少需要两倍分析窗 {:.0} ms）",
            r.len(),
            khaen_sound_lab::bands::MODEL_WIN_S * 1e3
        );
        return 3;
    }
    outln!(
        "对齐: 偏移 {:+.0} 样本 ({:+.2} ms)  粗相关 {:.2}  次峰/主峰 {:.2}",
        rep.lag_samples,
        rep.lag_ms,
        rep.lag_corr,
        rep.lag_ambiguity
    );
    if rep.lag_ambiguity > 0.9 {
        outln!(
            "  注意: 次峰/主峰 {:.2} 接近 1，偏移可能有歧义（周期性内容/录音太短/SNR 不够），先确认对齐再看误差",
            rep.lag_ambiguity
        );
    }
    outln!(
        "全局增益: g = {:+.2} dB（相位 {:+.1}°）—— 已从逐带误差里除掉；g 只由可用带拟合",
        rep.gain_db,
        rep.gain_phase_deg
    );
    match rep.noise_source {
        khaen_sound_lab::bands::NoiseFloorSource::PredSilence => outln!(
            "本底: 预测静音段 {} 帧（起播前 lead 与乐句间隙）",
            rep.noise_frames
        ),
        khaen_sound_lab::bands::NoiseFloorSource::QuietDecile => outln!(
            "本底: 预测静音段不足（{} 帧），退化到实测最低十分位——偏保守",
            rep.noise_frames
        ),
    }
    outln!(
        "{:>7} {:>10} {:>10} {:>8} {:>12} {:>11} {:>7} {:>5}",
        "带Hz",
        "实测dB",
        "本底dB",
        "SNRdB",
        "增益误差dB",
        "相位误差°",
        "相干",
        "可用"
    );
    for x in &rep.rows {
        outln!(
            "{:>7.1} {:>10.1} {:>10.1} {:>8.1} {:>12.2} {:>11.1} {:>7.2} {:>5}",
            x.center_hz,
            x.level_db,
            x.noise_db,
            x.snr_db,
            x.gain_err_db,
            x.phase_err_deg,
            x.coherence,
            if x.usable { "是" } else { "否" }
        );
    }
    let usable = rep.rows.iter().filter(|x| x.usable).count();
    let bad: Vec<String> = rep
        .rows
        .iter()
        .filter(|x| !x.usable)
        .map(|x| format!("{:.0} Hz(SNR {:.1} dB)", x.center_hz, x.snr_db))
        .collect();
    outln!(
        "可用 {usable}/{} 带；SNR 门限 {:.0} dB",
        rep.rows.len(),
        cfg.min_snr_db
    );
    if !bad.is_empty() {
        outln!("不可用: {} —— 本底太近，这些带不参与结论", bad.join(", "));
    }
    outln!("增益误差>0 = 除掉 g 后实测仍比预测响；相位误差大 = 抵消会变成反相加能量；相干低 = 模型结构不对");
    0
}

/// 源文件触发的 A/B 拖尾对比：同一批 kick 在 OFF/ON 两版录音里的衰减（只读文件）。
fn cmd_abkick(args: &[String]) -> i32 {
    let (Some(src), Some(off), Some(on)) =
        (opt(args, "--src"), opt(args, "--off"), opt(args, "--on"))
    else {
        eprintln!("用法: khaen-sound abkick --src <源WAV> --off <off录音.raw> --on <on录音.raw> [--drop 20]");
        return 2;
    };
    let drop = opt_f64(args, "--drop", 20.0);
    let mk_src = |p: &str| -> Result<Vec<f64>, String> {
        let chs = khaen_sound_lab::io::read_wav24_multi(std::path::Path::new(p))
            .map_err(|e| e.to_string())?;
        let n = chs.first().map(|c| c.len()).unwrap_or(0);
        Ok((0..n)
            .map(|i| chs.iter().map(|c| c[i]).sum::<f64>() / chs.len().max(1) as f64)
            .collect())
    };
    let s = match mk_src(src) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读不了 {src}: {e}");
            return 2;
        }
    };
    let (a, b) = match (
        raw_mono(std::path::Path::new(off)),
        raw_mono(std::path::Path::new(on)),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => {
            eprintln!("读不了录音");
            return 2;
        }
    };
    let rows = khaen_sound_lab::bands::triggered(&s, &a, &b, 48_000.0, drop);
    outln!(
        "{:>6} {:>6} {:>9} {:>9} {:>9} {:>11} {:>11} {:>9}",
        "带Hz",
        "kick",
        "源t20",
        "OFF t20",
        "ON t20",
        "OFFΔ(配对)",
        "ONΔ(配对)",
        "ON优势"
    );
    for r in rows {
        outln!(
            "{:>6.0} {:>6} {:>6.0}ms {:>6.0}ms {:>6.0}ms {:>8.0}ms {:>8.0}ms {:>6.0}ms",
            r.center_hz,
            r.events,
            r.src_ms,
            r.off_ms,
            r.on_ms,
            r.d_off_ms,
            r.d_on_ms,
            r.d_off_ms - r.d_on_ms
        );
    }
    outln!(
        "Δ(配对) = 同一次 kick 的「录音 t20 − 源 t20」中位数；ON优势 >0 表示支援后房间少拖了这么多"
    );
    0
}

/// 逐频带、逐次 kick 的衰减时间：支援开没开，鼓点尾巴差多少（只读文件，不出声）。
fn cmd_banddecay(args: &[String]) -> i32 {
    let Some(raw) = opt(args, "--raw") else {
        eprintln!("用法: khaen-sound banddecay --raw <录音.raw> [--drop 20]");
        return 2;
    };
    let drop = opt_f64(args, "--drop", 20.0);
    let x = match raw_mono(std::path::Path::new(raw)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读不了 {raw}: {e}");
            return 2;
        }
    };
    let rows = khaen_sound_lab::bands::analyse(&x, 48_000.0, drop);
    // --ref 原音频：同一个 kick 在源文件里本来就衰减了多久，
    // 录音里多出来的那部分才是房间拖的尾巴（用户 2026-12-12 的口径）。
    let ref_rows = opt(args, "--ref").and_then(|p| {
        khaen_sound_lab::io::read_wav24_multi(std::path::Path::new(p))
            .ok()
            .map(|chs| {
                let n = chs.first().map(|c| c.len()).unwrap_or(0);
                let skip = ((opt_f64(args, "--ref-start", 0.0) * 48_000.0) as usize).min(n);
                let mix: Vec<f64> = (skip..n)
                    .map(|i| chs.iter().map(|c| c[i]).sum::<f64>() / chs.len().max(1) as f64)
                    .collect();
                khaen_sound_lab::bands::analyse(&mix, 48_000.0, drop)
            })
    });
    match &ref_rows {
        None => {
            outln!(
                "{:>7} {:>6} {:>12} {:>12} {:>14}",
                "带Hz",
                "事件数",
                "峰值dB SPL",
                "中位电平",
                "掉20dB用时"
            );
            for r in rows {
                outln!(
                    "{:>7.0} {:>6} {:>12.1} {:>12.1} {:>11.0} ms",
                    r.center_hz,
                    r.events,
                    r.peak_spl,
                    r.level_spl,
                    r.t20_ms
                );
            }
        }
        Some(rr) => {
            outln!(
                "{:>7} {:>12} {:>12} {:>13}",
                "带Hz",
                "录音t20",
                "源文件t20",
                "房间拖尾"
            );
            for (a, b) in rows.iter().zip(rr.iter()) {
                outln!(
                    "{:>7.0} {:>9.0} ms {:>9.0} ms {:>10.0} ms",
                    a.center_hz,
                    a.t20_ms,
                    b.t20_ms,
                    a.t20_ms - b.t20_ms
                );
            }
        }
    }
    0
}

/// 录音的带内余振衰减：停止发声后房间到底被按住了多少（只读文件，不出声）。
fn cmd_decay(args: &[String]) -> i32 {
    let Some(raw) = opt(args, "--raw") else {
        eprintln!(
            "用法: khaen-sound decay --raw <录音.raw> [--at <秒>] [--band 50 200] [--target-db 30]"
        );
        return 2;
    };
    let at = opt_f64(args, "--at", 0.0);
    let band = (opt_f64(args, "--lo", 50.0), opt_f64(args, "--hi", 200.0));
    let target = opt_f64(args, "--target-db", 30.0);
    let x = match raw_mono(std::path::Path::new(raw)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("读不了 {raw}: {e}");
            return 2;
        }
    };
    let x: Vec<f64> = if at > 0.0 {
        let i0 = ((at * 48_000.0) as usize).min(x.len().saturating_sub(1));
        x[i0..].to_vec()
    } else {
        x
    };
    if flag(args, "--profile") {
        // 每 50 ms 一个窗，打印带内 RMS（dB SPL），用来看"声音到底在哪一刻停的、余振多长"。
        let win = (0.05 * 48_000.0) as usize;
        let bl = khaen_sound_lab::decay::band_limit_pub(&x, 48_000.0, band);
        let mut i = 0;
        while i + win <= bl.len() {
            let rms = (bl[i..i + win].iter().map(|v| v * v).sum::<f64>() / win as f64).sqrt();
            outln!(
                "{:7.2} s  {:7.1} dB SPL",
                i as f64 / 48_000.0,
                20.0 * rms.max(1e-300).log10() + 112.2 - 0.011
            );
            i += win;
        }
        return 0;
    }
    let r = khaen_sound_lab::decay::analyse(&x, 48_000.0, 0.0, band, target);
    outln!(
        "带内 {:.0}–{:.0} Hz：EDC50 {:+.2} dB，EDT {:.1} ms，掉 {} dB 用时 {:.3} s，带内电平 {:.1} dB SPL",
        r.band.0, r.band.1, r.edc50_db, r.edt_s * 1e3, target, r.t_30db_s, r.band_spl_db
    );
    0
}

/// 24 bit 小端裸录音 → 第 0 声道（单声道）。
fn raw_mono(path: &std::path::Path) -> Result<Vec<f64>, String> {
    let b = std::fs::read(path).map_err(|e| e.to_string())?;
    let n = b.len() / 6;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let o = i * 6;
        let u = (b[o] as u32) | ((b[o + 1] as u32) << 8) | ((b[o + 2] as u32) << 16);
        let s = if u & 0x0080_0000 != 0 {
            (u | 0xFF00_0000) as i32
        } else {
            u as i32
        };
        out.push(f64::from(s) / 8_388_608.0);
    }
    Ok(out)
}

/// 立体声音乐 → MIMO 五路 → 22 声道播放文件（只写文件，不出声）。
fn cmd_music(args: &[String]) -> i32 {
    let Some(inp) = opt(args, "--in") else {
        eprintln!(
            "用法: khaen-sound music --in <立体声WAV> [--plants DIR] [--support on|off]
       [--start 0] [--dur 60] [--peak-dbfs -52] [--lookahead 100] [--out <WAV>]"
        );
        return 2;
    };
    let plants = opt(args, "--plants")
        .unwrap_or("/var/lib/khaen-sound/lab/v1-linear-look100/plants")
        .to_string();
    let support =
        !matches!(opt(args, "--support"), Some(v) if v.trim().eq_ignore_ascii_case("off"));
    let start_s = opt_f64(args, "--start", 0.0);
    let dur_s = opt_f64(args, "--dur", 60.0);
    let peak_dbfs = opt_f64(args, "--peak-dbfs", -52.0);
    let lookahead = opt_f64(args, "--lookahead", 100.0);
    let tag = if support { "support-on" } else { "support-off" };
    let out = opt(args, "--out")
        .map(String::from)
        .unwrap_or_else(|| format!("music_{tag}.wav"));
    match khaen_sound_lab::music::render(
        std::path::Path::new(inp),
        std::path::Path::new(&plants),
        support,
        start_s,
        dur_s,
        peak_dbfs,
        lookahead,
        opt_f64_opt(args, "--match-band-rms"),
        std::path::Path::new(&out),
    ) {
        Ok(r) => {
            outln!(
                "music: {} 秒，峰值 {:.1} dBFS（目标 {:.1}），support={}",
                r.seconds,
                r.peak_dbfs,
                peak_dbfs,
                tag
            );
            outln!(
                "  滤波器长度 {} 抽头 / 前视 {} ms",
                r.filter_len,
                r.lookahead_ms
            );
            for (j, pk) in r.lane_peak_dbfs.iter().enumerate() {
                outln!("  路 {j}: 峰值 {pk:.1} dBFS");
            }
            outln!("  写出 {}", r.out);
            0
        }
        Err(e) => {
            eprintln!("music 失败: {e}");
            1
        }
    }
}

/// 一次跑完整套方案：逐条 measure，末尾自动 bench-compare。
///
/// 存在理由（2026-12-12）：窗口里靠 Bash 循环调 measure，变量名写错（`$s_q27`）
/// 就连错 7 次、一条录音都没落地；而脚本失败时看起来像"跑过了"。
/// 整条测量链放进二进制：方案列表、增益、间隔、汇总和对比表都由 Rust 负责。
fn cmd_campaign(args: &[String]) -> i32 {
    let wav_dir = opt(args, "--wav-dir").unwrap_or("/var/lib/khaen/lab");
    let out = opt(args, "--out").unwrap_or("/var/lib/khaen/lab/rec");
    let gain_db = opt_f64(args, "--gain-db", 0.0);
    let pause = opt_f64(args, "--pause", 3.0);
    let default_order =
        "baseline-nosupport,joint-pl-100,joint-global-100,joint-pl-200,joint-pl-partial,joint-pl-4lane,joint-pl-64";
    let schemes: Vec<String> = opt(args, "--schemes")
        .unwrap_or(default_order)
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let runsheet = opt(args, "--runsheet")
        .map(String::from)
        .unwrap_or_else(|| format!("{wav_dir}/runsheet.json"));

    outln!(
        "campaign: {} 个方案，增益 {gain_db:+.2} dB，录音 → {out}",
        schemes.len()
    );
    let mut rows: Vec<(String, f64, f64, f64)> = Vec::new();
    let mut failed = 0;
    for (i, s) in schemes.iter().enumerate() {
        let wav = format!("{wav_dir}/play_{s}.wav");
        if !std::path::Path::new(&wav).exists() {
            eprintln!("  [{}/{}] {s}: 缺文件 {wav}", i + 1, schemes.len());
            failed += 1;
            continue;
        }
        outln!("  [{}/{}] {s}", i + 1, schemes.len());
        let sub: Vec<String> = vec![
            "--wav".into(),
            wav,
            "--out".into(),
            out.to_string(),
            "--tag".into(),
            s.clone(),
            "--gain-db".into(),
            format!("{gain_db}"),
        ];
        if cmd_measure(&sub) != 0 {
            failed += 1;
            continue;
        }
        let mic = std::path::Path::new(out).join(format!("{s}_umik.raw"));
        if let Ok((peak, _c, noise, _lead_peak)) = raw_stats(&mic, 2.4) {
            rows.push((
                s.clone(),
                norm_to_dbfs(peak),
                norm_to_dbfs(noise),
                peak as f64,
            ));
        }
        if (i + 1) < schemes.len() && pause > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(pause));
        }
    }
    outln!("\n方案                       麦克风峰值     峰值 SPL    底噪 SPL");
    for (s, pk, ns, _) in &rows {
        outln!(
            "{s:26} {pk:9.1} dBFS {:.1} dB {:.1} dB",
            dbfs_to_spl(*pk),
            dbfs_to_spl(*ns)
        );
    }
    // 末尾给对比表：缺录音的步骤会标 NOT_RUN，不猜不插值。
    let cmp_args: Vec<String> = vec![
        "bench-compare".into(),
        "--runsheet".into(),
        runsheet,
        "--dir".into(),
        out.to_string(),
    ];
    let rc = khaen_sound_lab::run(&cmp_args);
    if failed > 0 {
        eprintln!("{failed} 个方案没跑成");
        return 2;
    }
    rc
}

/// 声压级口径：SPL = dBFS + 112.2 + SensFactor（同 khaen-calibration::measure，
/// 本机 UMIK SensFactor = −0.011；两处常数改动必须同步）。
const SPL_OFFSET_DB: f64 = 112.2;
const UMIK_SENS_FACTOR_DB: f64 = -0.011;

fn dbfs_to_spl(dbfs: f64) -> f64 {
    dbfs + SPL_OFFSET_DB + UMIK_SENS_FACTOR_DB
}

fn norm_to_dbfs(v: f32) -> f64 {
    20.0 * (v.max(1e-20) as f64).log10()
}

/// 裸 24bit 小端（2 声道）的峰值、是否削顶、前导静音段 RMS 与前导峰值。
///
/// 底噪是判断"这个电平下 EDC 还能不能测"的唯一依据：
/// 2026-12-12 用 Python 算过一次，用户要求这类统计也留在 Rust 里。
/// 前导峰值用于区分「链路比 nominal 低 >15 dB 但仍有明确激励」与真的「没出声」
/// （2026-12-18：L/R 96 dB 的 final2 被 nominal 判 ok=false，实测噪声峰值余量 45–46 dB）。
fn raw_stats(path: &std::path::Path, lead_s: f64) -> Result<(f32, bool, f32, f32), String> {
    let b = std::fs::read(path).map_err(|e| e.to_string())?;
    let n = b.len() / 3 * 3;
    let lead_bytes = ((lead_s * 48_000.0) as usize * 2 * 3).min(n);
    let mut peak: i32 = 0;
    let mut lead_peak: i32 = 0;
    let mut clip = 0usize;
    let mut acc = 0f64;
    let mut cnt = 0usize;
    let mut i = 0;
    while i < n {
        let raw = (b[i] as i32) | ((b[i + 1] as i32) << 8) | ((b[i + 2] as i32) << 16);
        let v = if raw & 0x80_0000 != 0 {
            raw - (1 << 24)
        } else {
            raw
        };
        let a = v.abs();
        if a > peak {
            peak = a;
        }
        if a >= 8_380_000 {
            clip += 1;
        }
        if i < lead_bytes {
            if a > lead_peak {
                lead_peak = a;
            }
            let x = v as f64 / 8_388_608.0;
            acc += x * x;
            cnt += 1;
        }
        i += 3;
    }
    let rms = if cnt > 0 {
        (acc / cnt as f64).sqrt()
    } else {
        0.0
    };
    Ok((
        peak as f32 / 8_388_608.0,
        clip > 0,
        rms as f32,
        lead_peak as f32 / 8_388_608.0,
    ))
}

/// 裸 24bit 小端的峰值与是否削顶（只用于 measure 的快速自检）。
fn raw_peak(path: &std::path::Path) -> Result<(f32, bool), String> {
    let b = std::fs::read(path).map_err(|e| e.to_string())?;
    let n = b.len() / 3 * 3;
    let mut peak: i32 = 0;
    let mut clip = 0usize;
    let mut i = 0;
    while i < n {
        let raw = (b[i] as i32) | ((b[i + 1] as i32) << 8) | ((b[i + 2] as i32) << 16);
        let v = if raw & 0x80_0000 != 0 {
            raw - (1 << 24)
        } else {
            raw
        };
        let a = v.abs();
        if a > peak {
            peak = a;
        }
        if a >= 8_380_000 {
            clip += 1;
        }
        i += 3;
    }
    Ok((peak as f32 / 8_388_608.0, clip > 0))
}

#[cfg(test)]
mod tests {
    //! measure 的时长口径、失败可见性、声压口径三条线的纯逻辑单测。
    //!
    //! 为什么这些必须是单测（2026-12-12 现场）：ok=false 与「比预测低 20 dB」都出在
    //! 纯算术上——录音窗口按 ceil(lead+文件+tail) 取整、预测按**全文件**峰值算、
    //! 三个子进程的退出码被 AND 成一个布尔。这些都不需要设备，边界值必须钉死。
    use super::*;

    /// 13.2 s 激励文件 + lead 1.0 + tail 1.5：旧口径 16 s，只比播放结束多 1.8 s。
    /// 2026-12-14 15:05 那次：`campaign --gain-db -66` 把 −24.50 dBFS 的渲染压到
    /// −90.50 dBFS 才播 ⇒ 预测 41.4 dB SPL，而录音前导底噪按实测 −70.48 dBFS 折成
    /// 41.7 dB SPL。旧的单边判据（只查「实测比预测低 15 dB」）放过它：实测（底噪）
    /// 反而比预测高。新判据必须拒绝。
    #[test]
    fn snr_gate_rejects_the_20261214_overattenuation() {
        // 渲染峰值 −24.50 dBFS + 播放增益 −66 dB = −90.50 dBFS
        let pred = predict_spl(-24.5 - 66.0);
        assert!(
            (pred - 41.4).abs() < 0.05,
            "预测应约 41.4 dB SPL，实际 {pred}"
        );
        // rec-full/joint-global-100_motu 那次实测的左声道前导 RMS
        let noise_spl = dbfs_to_spl(-70.48);
        let snr = stimulus_snr_db(pred, noise_spl);
        assert!(
            snr < 0.0,
            "这次 SNR 应是负的（预测还不如底噪），实际 {snr:.2} dB"
        );
        assert!(!stimulus_snr_ok(snr), "−66 dB 那次必须被判为信噪比不足");
        // 为什么旧判据失效：实测比预测**高**，不是低
        assert!(noise_spl > pred, "底噪应高于预测（这正是旧判据的盲区）");
    }

    /// 闸门不能把正常测量拦掉：2026-12-14 15:00 的真机 plant 采集（gain −37）——
    /// 预测 70.4 dB SPL、左声道前导底噪 −69.57 dBFS ≈ 42.6 dB SPL ⇒ 27.8 dB。
    #[test]
    fn snr_gate_passes_a_real_capture() {
        let pred = predict_spl(-24.5 - 37.0);
        let noise_spl = dbfs_to_spl(-69.57);
        let snr = stimulus_snr_db(pred, noise_spl);
        assert!(snr > 25.0, "现场信噪比应 >25 dB，实际 {snr:.1}");
        assert!(stimulus_snr_ok(snr));
        // 边界：恰好在判据上放行，差一点就拒绝，NaN 一律拒绝
        assert!(stimulus_snr_ok(MIN_STIMULUS_SNR_DB));
        assert!(!stimulus_snr_ok(MIN_STIMULUS_SNR_DB - 0.01));
        assert!(!stimulus_snr_ok(f64::NAN));
    }

    /// 2026-12-18：L/R 96 dB final2 真实数字。nominal 预测 112.5 / 111.0 dB SPL，实测 95.87 / 95.91；
    /// 前导噪声峰值约 49.5 / 50.2 dB SPL。旧判据因差 15.1–16.6 dB 判「没出声」/ok=false；
    /// 但实际峰值比前导噪声峰值高 45–46 dB（远 ≥6 dB），是明确有激励，应只 WARN 链路偏离。
    #[test]
    fn chain_below_nominal_with_clear_signal_is_not_no_stimulus() {
        let lead_peak_l = dbfs_to_spl(-62.69);
        let lead_peak_r = dbfs_to_spl(-61.97);
        match classify_stimulus_presence(95.87, 112.5, lead_peak_l) {
            StimulusPresence::SignalPresentChainBelow {
                delta_db,
                over_noise_peak_db,
            } => {
                assert!((delta_db - 16.63).abs() < 0.02, "delta {delta_db}");
                assert!(
                    over_noise_peak_db >= 45.0,
                    "over noise peak {over_noise_peak_db}"
                );
            }
            other => panic!("L 95.87 应判有激励而非没出声：{other:?}"),
        }
        assert!(matches!(
            classify_stimulus_presence(95.91, 111.0, lead_peak_r),
            StimulusPresence::SignalPresentChainBelow { .. }
        ));
        // 边界：恰好低 15 dB 仍 AsPredicted；低 15.01 dB 才进入信号/噪声判定。
        assert_eq!(
            classify_stimulus_presence(55.0, 70.0, 30.0),
            StimulusPresence::AsPredicted
        );
        // 高 6.00 dB 判有激励；高 5.99 dB 判没出声（fail-closed）。
        assert!(matches!(
            classify_stimulus_presence(80.0, 100.0, 74.0),
            StimulusPresence::SignalPresentChainBelow { .. }
        ));
        assert!(matches!(
            classify_stimulus_presence(80.0, 100.0, 74.01),
            StimulusPresence::NoStimulus { .. }
        ));
        // 2026-12-12 事故（实测 49.6、预测 69.9、前导噪声峰值 48）：仍必须判没出声。
        assert!(matches!(
            classify_stimulus_presence(49.6, 69.9, 48.0),
            StimulusPresence::NoStimulus { .. }
        ));
        // NaN 实测峰值 fail-closed。
        assert!(matches!(
            classify_stimulus_presence(f64::NAN, 100.0, 30.0),
            StimulusPresence::NoStimulus { .. }
        ));
    }

    #[test]
    fn raw_stats_separates_full_peak_from_lead_noise_peak() {
        let path =
            std::env::temp_dir().join(format!("khaen-sound-raw-stats-{}.raw", std::process::id()));
        let mut bytes = Vec::new();
        let mut push = |value: i32| {
            let raw = value.to_le_bytes();
            bytes.extend_from_slice(&raw[0..3]);
        };
        // 2 ch, 2400 frames：前 1200 帧（投影 lead 0.025 s）ch0=100/ch1=200；后 1200 帧 ch0=1_000_000/ch1=0。
        for frame in 0..2400 {
            if frame < 1200 {
                push(100);
                push(200);
            } else {
                push(1_000_000);
                push(0);
            }
        }
        std::fs::write(&path, &bytes).unwrap();
        let stats = raw_stats(&path, 0.025);
        let _ = std::fs::remove_file(&path);
        let (peak, clip, rms, lead_peak) = stats.unwrap();
        assert!(
            (peak - 1_000_000.0 / 8_388_608.0).abs() < 1e-6,
            "peak {peak}"
        );
        assert!(
            (lead_peak - 200.0 / 8_388_608.0).abs() < 1e-6,
            "lead_peak {lead_peak}"
        );
        assert!(!clip);
        assert!(rms > 0.0);
    }

    #[test]
    fn record_window_covers_playback_plus_tail_plus_margin() {
        let (lead, play, tail) = (1.0, 13.2, 1.5);
        let required = required_capture_s(lead, play, tail);
        assert!((required - 15.7).abs() < 1e-9, "播放必须被录到 {required}");

        // 旧算法：ceil(15.7) = 16 s。它只在算术上「够」，没给 aplay 启动延迟留余量。
        let old = (lead + play + tail).ceil() as u64;
        assert_eq!(old, 16);

        let window = record_window_s(lead, play, tail, REC_MARGIN_S);
        assert!((window - 17.7).abs() < 1e-9, "窗口应 15.7 + 2.0 = 17.7");
        let new = arecord_duration_s(window);
        assert_eq!(new, 18, "向上取整后应录 18 s");

        // 三条必须同时成立，否则就是「录音先于播放结束」那条失败路径回来了。
        assert!(new as f64 >= required, "录音必须覆盖整段播放");
        assert!(
            new as f64 >= required + REC_MARGIN_S - 1e-9,
            "必须在播放 + tail 之外再多 {REC_MARGIN_S} s"
        );
        // 播放真正结束的时刻是 lead + 播放时长；录音到这个时刻之后还剩 tail + margin。
        let slack = new as f64 - (lead + play);
        assert!(
            slack >= tail + REC_MARGIN_S - 1e-9,
            "录音结束要比播放结束晚至少 tail+margin，实际 {slack}"
        );
    }

    #[test]
    fn arecord_duration_rounds_up_and_is_never_zero() {
        assert_eq!(arecord_duration_s(0.0), 1, "-d 0 会被 arecord 拒掉");
        assert_eq!(arecord_duration_s(-3.0), 1);
        assert_eq!(arecord_duration_s(f64::NAN), 1);
        assert_eq!(arecord_duration_s(f64::INFINITY), 1);
        assert_eq!(arecord_duration_s(15.7), 16);
        assert_eq!(arecord_duration_s(16.000_001), 17);
        assert_eq!(arecord_duration_s(17.7), 18);
        assert_eq!(arecord_duration_s(45.0), 45);
    }

    #[test]
    fn capture_must_cover_the_required_span() {
        // 2 ch / 24 bit / 48 kHz：1 s = 288000 B。
        assert_eq!(raw_bytes(1.0, 2, 24), 288_000);
        assert_eq!(raw_bytes(1.0, 20, 24), 2_880_000);

        let required = 15.7;
        let need = raw_bytes(required - CAPTURE_TOL_S, 2, 24);
        assert!(capture_covers(need, required, 2, 24), "刚好够要判够");
        assert!(
            capture_covers(raw_bytes(18.0, 2, 24), required, 2, 24),
            "录得更长也判够"
        );
        assert!(
            !capture_covers(raw_bytes(12.0, 2, 24), required, 2, 24),
            "被提前结束的录音必须判不够（旧代码只看 rc，可能 rc=0）"
        );
        // 容差只吸收 period 粒度，不吸收整秒。
        assert!(
            !capture_covers(raw_bytes(required - 0.2, 2, 24), required, 2, 24),
            "差 0.2 s 已经超出容差"
        );
    }

    #[test]
    fn segment_spec_parses_and_rejects_garbage() {
        assert_eq!(parse_segment("9:4.2").ok(), Some((9.0, 4.2)));
        let (s0, dur) = parse_segment("9").expect("只有起点也要能解析");
        assert_eq!(s0, 9.0);
        assert!(dur.is_nan(), "只给起点时时长由文件长度补");
        assert!(parse_segment("-1:2").is_err(), "负起点必须拒");
        assert!(parse_segment("9:0").is_err(), "零长测量段必须拒");
        assert!(parse_segment("9:abc").is_err());
        assert!(parse_segment("x:1").is_err());
    }

    #[test]
    fn stim_json_gives_the_seq_measurement_segment() {
        // 真实 seq 文件：6 s sweep @ 48 kHz，文件 6.612 s（含滤波尾巴）。
        let text = r#"{
  "schema": "khaen-sound-lab/stim/v1",
  "fs": 48000,
  "channels": 22,
  "sweep_s": 6,
  "sweep_len": 288000,
  "segment_s": 6.612
}"#;
        let (start, dur, src) = stim_segment_from_json(text, 6.612, None).expect("应推出测量段");
        assert_eq!(start, 0.0);
        assert!((dur - 6.0).abs() < 1e-9, "测量段 = 288000 / 48000 = 6 s");
        assert!(src.contains("stim.json"), "口径来源必须写进输出：{src}");

        let long = r#"{"fs": 48000, "sweep_len": 576000}"#;
        let (_, dur, _) = stim_segment_from_json(long, 13.2, None).expect("12 s 扫频");
        assert!((dur - 12.0).abs() < 1e-9);

        // 推导出的段比文件还长 / 缺字段：一律当「不知道」，绝不猜。
        assert!(stim_segment_from_json(text, 3.0, None).is_none());
        assert!(stim_segment_from_json(r#"{"fs": 48000}"#, 6.6, None).is_none());
        assert!(stim_segment_from_json(r#"{"sweep_len": 288000}"#, 6.6, None).is_none());
        assert!(stim_segment_from_json("not json", 6.6, None).is_none());
    }

    // ------------------------------------- 测量段偏移（2026-12-14，T359）

    fn temp_case_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("khaen_sound_t359_{}_{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        dir
    }

    /// 写一个 24 bit / 单声道 WAV（测试用）：只为走 wav::read 的真实解码路径。
    fn write_wav24_mono(path: &std::path::Path, samples: &[f64], rate: u32) {
        let data_len = samples.len() * 3;
        let mut v = Vec::with_capacity(44 + data_len);
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // PCM
        v.extend_from_slice(&1u16.to_le_bytes()); // mono
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * 3).to_le_bytes());
        v.extend_from_slice(&3u16.to_le_bytes());
        v.extend_from_slice(&24u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data_len as u32).to_le_bytes());
        for s in samples {
            let q = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
            let u = (q & 0xFF_FFFF) as u32;
            v.push((u & 0xFF) as u8);
            v.push(((u >> 8) & 0xFF) as u8);
            v.push(((u >> 16) & 0xFF) as u8);
        }
        std::fs::write(path, &v).expect("写测试 WAV 失败");
    }

    /// 从 WAV 第 0 声道取 [start, start+n) 的样本（归一化到 ±1）。
    fn wav_mono_take(w: &wav::WavInfo, start: usize, n: usize) -> Vec<f64> {
        let ch = w.channels as usize;
        let mut out = Vec::with_capacity(n);
        for i in start..(start + n).min(w.frames as usize) {
            let off = w.data_offset + i * ch * 3;
            let b = [w.bytes[off], w.bytes[off + 1], w.bytes[off + 2]];
            let raw = (b[0] as i32) | ((b[1] as i32) << 8) | ((b[2] as i32) << 16);
            let raw = if raw & 0x80_0000 != 0 {
                raw - (1 << 24)
            } else {
                raw
            };
            out.push(raw as f64 / 8_388_608.0);
        }
        out
    }

    /// 归一化互相关峰值（零均值），用来判断一段录音样本与目标扫频是否对齐。
    fn corr(a: &[f64], b: &[f64]) -> f64 {
        let n = a.len().min(b.len());
        assert!(n > 1, "相关需要至少两个样本");
        let ma = a[..n].iter().sum::<f64>() / n as f64;
        let mb = b[..n].iter().sum::<f64>() / n as f64;
        let mut num = 0.0;
        let mut da = 0.0;
        let mut db = 0.0;
        for i in 0..n {
            let x = a[i] - ma;
            let y = b[i] - mb;
            num += x * y;
            da += x * x;
            db += y * y;
        }
        num / (da.sqrt() * db.sqrt())
    }

    /// 验收（T359）：带 6 s 唤醒前导的 seq 文件必须按 stim.json 的 measure_offset_s 切段——
    /// 切出的样本与目标扫频相关 >0.99；忽略偏移（按 0 s 切）拿到的是前导，相关明显低。
    #[test]
    fn measure_segment_honours_stim_json_measure_offset() {
        use std::f64::consts::PI;
        let rate = 48_000u32;
        let fs = rate as f64;
        let n = 6 * rate as usize;
        let sweep = khaen_sound_lab::cli::make_sweep(fs, 40.0, 1100.0, 6.0, 10.0);
        assert_eq!(sweep.len(), n);
        // 6 s 唤醒前导（45 Hz、比测量段低 30 dB，与 lab stim 同形）+ 6 s 目标扫频。
        let mut sig = Vec::with_capacity(2 * n);
        for i in 0..n {
            let t = i as f64 / fs;
            sig.push(0.3 * (2.0 * PI * 45.0 * t).sin());
        }
        sig.extend_from_slice(&sweep);
        let dir = temp_case_dir("cut");
        let wavp = dir.join("lane0.wav");
        write_wav24_mono(&wavp, &sig, rate);
        std::fs::write(
            dir.join("stim.json"),
            r#"{
  "schema": "khaen-sound-lab/stim/v1",
  "fs": 48000,
  "channels": 22,
  "sweep_s": 6,
  "sweep_len": 288000,
  "segment_s": 6.612,
  "measure_offset_s": 6.0
}"#,
        )
        .expect("写 stim.json 失败");
        let w = wav::read(&wavp).expect("读测试 WAV 失败");
        let path = wavp.to_str().expect("路径不是 UTF-8");
        let (start, dur, src) = stim_segment(path, &w, None).expect("应推出测量段");
        assert!(
            (start - 6.0).abs() < 1e-12,
            "测量段应自 6 s 起（实际 {start}）——按 0 s 切会切到唤醒前导"
        );
        assert!((dur - 6.0).abs() < 1e-9);
        assert!(src.contains("measure_offset_s"), "口径来源要写清：{src}");
        let want_n = (dur * fs) as usize;
        let got = wav_mono_take(&w, (start * fs) as usize, want_n);
        let c_good = corr(&got, &sweep);
        assert!(
            c_good > 0.99,
            "按 measure_offset_s 切出的段必须与目标扫频对齐（相关 {c_good:.4}）"
        );
        // 反向对照：忽略偏移（旧行为自 0 s 起）切到的是 45 Hz 前导 ⇒ 明显错位。
        let text = std::fs::read_to_string(dir.join("stim.json")).expect("读 stim.json 失败");
        let (s0, _, src0) =
            stim_segment_from_json(&text, 12.0, Some(0.0)).expect("覆盖偏移也应给出测量段");
        assert_eq!(s0, 0.0);
        assert!(src0.contains("--measure-offset-s"), "{src0}");
        let wrong = wav_mono_take(&w, 0, want_n);
        let c_wrong = corr(&wrong, &sweep);
        assert!(c_wrong < 0.5, "按 0 s 切应明显错位（相关 {c_wrong:.4}）");
        assert!(
            c_good - c_wrong > 0.5,
            "偏移必须让对齐变好（{c_wrong:.3} -> {c_good:.3}）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// --measure-offset-s 覆盖 stim.json；非法值必须拒（不许静默回退 0——那会切到前导）。
    #[test]
    fn measure_offset_override_wins_and_rejects_garbage() {
        assert_eq!(parse_measure_offset("6").ok(), Some(6.0));
        assert_eq!(parse_measure_offset(" 2.5 ").ok(), Some(2.5));
        assert_eq!(parse_measure_offset("0").ok(), Some(0.0));
        assert!(parse_measure_offset("-1").is_err(), "负偏移必须拒");
        assert!(parse_measure_offset("abc").is_err());
        assert!(parse_measure_offset("NaN").is_err());
        assert!(parse_measure_offset("inf").is_err());

        let text = r#"{"fs": 48000, "sweep_len": 288000, "measure_offset_s": 6.0}"#;
        // 没有覆盖 ⇒ 用 stim.json 的 6 s
        assert_eq!(stim_segment_from_json(text, 12.6, None).unwrap().0, 6.0);
        // 覆盖优先
        let (s, _, src) = stim_segment_from_json(text, 12.6, Some(2.0)).unwrap();
        assert_eq!(s, 2.0);
        assert!(src.contains("--measure-offset-s"), "{src}");
        // 旧账本（没有 measure_offset_s）+ 覆盖
        let old = r#"{"fs": 48000, "sweep_len": 288000}"#;
        assert_eq!(stim_segment_from_json(old, 12.6, None).unwrap().0, 0.0);
        assert_eq!(stim_segment_from_json(old, 12.6, Some(6.0)).unwrap().0, 6.0);
        // 起点 + 段长超出文件：拒绝而不是猜
        assert!(stim_segment_from_json(text, 11.0, None).is_none());
    }

    /// 两个打印口径必须是同一个声压刻度。
    ///
    /// 2026-12-12 的「比预测低 20 dB」有一半来自这里：预测用 CHAIN_GAIN_DB（文件 dBFS→SPL），
    /// 实测用 SPL_OFFSET_DB（麦克风 dBFS→SPL），两者差一个 19.7 dB 的链路数字增益。
    /// 只要这个恒等式成立，两条线就在同一刻度上，差多少就是真差多少。
    #[test]
    fn prediction_and_measurement_share_one_spl_scale() {
        assert!(
            (CALIB_CHAIN_DIGITAL_DB - 19.711).abs() < 0.01,
            "链路数字增益应为 19.7 dB，实际 {CALIB_CHAIN_DIGITAL_DB}"
        );
        for file_dbfs in [-52.0, -24.5, -62.0] {
            let mic_dbfs = file_dbfs + CALIB_CHAIN_DIGITAL_DB;
            assert!(
                (predict_spl(file_dbfs) - dbfs_to_spl(mic_dbfs)).abs() < 1e-6,
                "同一电平的两条换算路径必须相等：{file_dbfs} dBFS"
            );
        }
        // 现场数字：文件峰值 -24.5 dBFS、--gain-db -37.5 ⇒ 播放峰值 -62.0 dBFS，
        // 预测 69.9 dB SPL；麦克风实测 -62.59 dBFS ⇒ 49.6 dB SPL（低 20.3 dB）。
        // 用链路口径看，实测链路增益只有 -0.59 dB（标定 19.71）——差在链路，不在口径。
        let played = -24.5 + -37.5;
        assert!((predict_spl(played) - 69.9).abs() < 0.1);
        let measured_mic = -62.59;
        assert!((dbfs_to_spl(measured_mic) - 49.6).abs() < 0.1);
        let observed_chain = measured_mic - played;
        assert!(
            (observed_chain - -0.59).abs() < 0.01,
            "实测链路增益 {observed_chain} dB 与标定 {CALIB_CHAIN_DIGITAL_DB} dB 差 20 dB"
        );
        assert!(CALIB_CHAIN_DIGITAL_DB - observed_chain > NO_STIMULUS_DB);
    }

    #[test]
    fn process_stderr_is_summarized_and_json_safe() {
        assert_eq!(
            summarize("arecord: main:831: audio open error: Device or resource busy\n"),
            "arecord: main:831: audio open error: Device or resource busy"
        );
        assert_eq!(summarize("\n\n  first  \n\nsecond line  \n"), "second line");
        assert_eq!(summarize(""), "");

        // 花括号必须被清掉：measure-tool 从第一个 { 切 JSON，摘要里带 { 就会切错。
        let dirty = concat!("aplay: \"x\" {oops} ", "\\", " done");
        let clean = json_text(dirty);
        assert!(!clean.contains('{') && !clean.contains('}'), "{clean}");
        assert!(!clean.contains('"'), "{clean}");
        assert!(!clean.contains('\\'), "{clean}");
        assert!(clean.contains("done"), "{clean}");
        // 控制字符与超长摘要也要是真 JSON 字符串体。
        assert_eq!(json_text("a\u{0007}b").len(), 3);
        assert_eq!(json_text(&"x".repeat(500)).chars().count(), 240);
    }

    // ──────────────────────────── 声压闸门（2026-12-14，声压闸门）
    //
    // 事故：−24.5 dBFS 的文件 + `--gain-db` 默认 0.0 ⇒ 预测 107.4 dB SPL（现场实测 102），
    // 用户口径是「最大 80 dB」。这组用例把「拒绝 / 放行 / 边界 / 越权留痕 / 干跑一致」
    // 全部钉在数字上：任何一条回归都会红，不必再靠人对着 inspect 的输出肉眼看。

    /// 固定时刻：2026-12-14（周一）10:00:00 +08:00 —— 落在 09:00-11:00 窗口内。
    ///
    /// 闸门判定用**注入的时刻**，所以这些用例的退出码只反映声压闸门，
    /// 不会随「跑测试的钟点」漂移（否则 12:30 跑一遍红、15:30 跑一遍绿）。
    fn in_window_epoch() -> i64 {
        let t = 1_797_213_600i64;
        let (_, _, _, wd, h, mi, _) = gate::local_parts(t);
        assert_eq!(
            (wd, h, mi),
            (1, 10, 0),
            "固定时刻必须是周一 10:00（窗口内）"
        );
        t
    }

    /// 把审计日志指到临时目录：measure/play 会写审计，测试绝不能落到默认的
    /// `/var/lib/khaen-sound/audit.jsonl`（Windows 上会变成 `C:\var\...`）。
    ///
    /// 环境变量是进程全局的，所以用一把锁把这些用例串起来（cargo test 默认多线程）。
    fn with_audit<T>(dir: &std::path::Path, f: impl FnOnce() -> T) -> T {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("KHAEN_SOUND_AUDIT", dir.join("audit.jsonl"));
        let value = f();
        std::env::remove_var("KHAEN_SOUND_AUDIT");
        value
    }

    /// 写一个峰值**恰好**等于 `peak_dbfs` 的 24 bit WAV（±A 交替采样，峰值就是 A）。
    ///
    /// 不用正弦：正弦的采样点很难正好压在峰上，差 0.01 dB 就会让「建议增益 −27.4」
    /// 这种断言变脆。先取整成 24 bit 能表示的幅度，误差 < 0.001 dB。
    fn write_peak_wav(path: &std::path::Path, peak_dbfs: f64) {
        let amp = 10f64.powf(peak_dbfs / 20.0);
        let a = (amp * 8_388_608.0).round() / 8_388_608.0;
        let samples: Vec<f64> = (0..4_800)
            .map(|i| if i % 2 == 0 { a } else { -a })
            .collect();
        write_wav24_mono(path, &samples, 48_000);
    }

    fn measure_args(wav: &std::path::Path, out: &std::path::Path, tail: &[&str]) -> Vec<String> {
        let mut a = vec![
            "measure".to_string(),
            "--wav".to_string(),
            wav.display().to_string(),
            "--out".to_string(),
            out.display().to_string(),
            "--tag".to_string(),
            "t379-spl".to_string(),
        ];
        a.extend(tail.iter().map(|s| (*s).to_string()));
        a
    }

    /// `play_inner` 收的是子命令之后的参数（与 `execute` 的 `&args[1..]` 一致）。
    fn play_args(wav: &std::path::Path, tail: &[&str]) -> Vec<String> {
        let mut a = vec![wav.display().to_string()];
        a.extend(tail.iter().map(|s| (*s).to_string()));
        a
    }

    /// 边界：预测**恰好 80.0 dB SPL 放行**，80.01 拒绝，79.99 放行。
    #[test]
    fn spl_ceiling_boundary_is_exactly_80() {
        assert!(spl_within_ceiling(SPL_CEILING_DB), "恰好 80.0 必须放行");
        assert!(!spl_within_ceiling(SPL_CEILING_DB + 0.01), "80.01 必须拒绝");
        assert!(spl_within_ceiling(SPL_CEILING_DB - 0.01), "79.99 必须放行");
        // 用「峰值 + 链路 = 80.0」反推峰值：往返换算不能把边界判错。
        let peak_at_ceiling = SPL_CEILING_DB - CHAIN_GAIN_DB;
        let p = spl_gate(peak_at_ceiling, 0.0);
        assert_eq!(p.predicted_spl, SPL_CEILING_DB, "反推峰值应正好落在 80.0");
        assert!(spl_within_ceiling(p.predicted_spl));
        let over = spl_gate(peak_at_ceiling + 0.01, 0.0).predicted_spl;
        assert!(!spl_within_ceiling(over), "抬高 0.01 dB 就必须拒绝：{over}");
    }

    /// 事故数字：−24.5 dBFS + 默认增益 0 ⇒ 预测 107.4 dB SPL，建议 `--gain-db -27.4`；
    /// 同一个文件加 −37 dB ⇒ 70.4 dB SPL，放行。
    #[test]
    fn spl_gate_predicts_the_incident_and_suggests_the_gain() {
        let loud = spl_gate(-24.5, 0.0);
        assert!(
            (loud.predicted_spl - 107.4).abs() < 1e-6,
            "−24.5 dBFS / 0 dB 增益应预测 107.4 dB SPL，实际 {}",
            loud.predicted_spl
        );
        assert!(
            (loud.suggested_gain_db - -27.4).abs() < 1e-6,
            "建议增益应 −27.4 dB，实际 {}",
            loud.suggested_gain_db
        );
        // 建议值必须真的够用（不是凑出来的数）：按它播，预测正好回到上限。
        let fixed = spl_gate(-24.5, loud.suggested_gain_db);
        assert!((fixed.predicted_spl - SPL_CEILING_DB).abs() < 1e-9);
        assert!(spl_within_ceiling(fixed.predicted_spl));
        assert!(!spl_within_ceiling(loud.predicted_spl));

        let quiet = spl_gate(-24.5, -37.0);
        assert!(
            (quiet.predicted_spl - 70.4).abs() < 1e-6,
            "−24.5 dBFS + (−37 dB) 应预测 70.4 dB SPL，实际 {}",
            quiet.predicted_spl
        );
        assert!(spl_within_ceiling(quiet.predicted_spl));
    }

    /// 拒绝文案必须一次说清四件事：预测值、上限、该填的 `--gain-db`、越权开关。
    #[test]
    fn spl_refusal_text_names_prediction_ceiling_gain_and_override() {
        let p = spl_gate(-24.5, 0.0);
        let msg = spl_refusal_text("全文件", -24.5, 0.0, &p, "");
        for needle in [
            "107.4",
            "80.0",
            "--gain-db -27.4",
            "--allow-loud",
            "用户显式越权",
        ] {
            assert!(msg.contains(needle), "拒绝文案缺 {needle}：{msg}");
        }

        // 边界上的文案不能自相矛盾：只超 0.01 dB 时，两边都印 80.0 就变成
        // 「80.0 超过 80.0」、建议增益变成「-0.0」。这里要求改成 0.01 dB 精度。
        let edge = spl_gate(-51.89, 0.0); // 预测 80.01 dB SPL
        assert!(edge.predicted_spl > SPL_CEILING_DB);
        let msg = spl_refusal_text("全文件", -51.89, 0.0, &edge, "");
        assert!(msg.contains("80.01"), "边界要以 0.01 dB 精度打印：{msg}");
        assert!(
            msg.contains("--gain-db -0.01"),
            "建议增益不能是 -0.0：{msg}"
        );
        // 建议值必须真的够用：按它降，预测回到上限之内。
        assert!(
            spl_within_ceiling(spl_gate(-51.89, edge.suggested_gain_db).predicted_spl),
            "按建议增益仍超上限：{}",
            spl_gate(-51.89, edge.suggested_gain_db).predicted_spl
        );
    }

    /// 事故复现（真跑，不 `--dry-run`）：−24.5 dBFS + 默认/显式 0 dB ⇒ 退出码 6。
    ///
    /// 也断言「不是 3、不是 4」：3 是时间窗/配额拒绝，4 是「未实现」——声压拒绝必须与两者区分开。
    ///
    /// 安全：声压闸门在 spawn arecord/aplay **之前**返回，所以这条用例不碰设备、不出声。
    #[test]
    fn measure_refuses_the_incident_file_with_exit_code_6() {
        let dir = temp_case_dir("spl-deny");
        let wav = dir.join("incident.wav");
        write_peak_wav(&wav, -24.5);
        let out = dir.join("out");

        for tail in [&[][..], &["--gain-db", "0"][..]] {
            let args = measure_args(&wav, &out, tail);
            let code = with_audit(&dir, || measure_inner(&args, in_window_epoch()));
            assert_eq!(
                code, EXIT_SPL_CEILING,
                "预测 107.4 dB SPL 必须拒绝（退出码 6），参数 {tail:?} 实际 {code}"
            );
            assert_ne!(code, 3, "不是时间窗/配额拒绝（3）");
            assert_ne!(code, 4, "不是「未实现」（4）——声压拒绝是实现了但拒绝执行");
        }
        assert!(!out.exists(), "被拒绝时不该建输出目录：{}", out.display());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一个文件 + `--gain-db -37` ⇒ 70.4 dB SPL，干跑放行（退出码 0）。
    #[test]
    fn measure_accepts_the_same_file_at_minus_37() {
        let dir = temp_case_dir("spl-pass");
        let wav = dir.join("incident.wav");
        write_peak_wav(&wav, -24.5);
        let out = dir.join("out");
        let args = measure_args(&wav, &out, &["--gain-db", "-37", "--dry-run"]);
        let code = with_audit(&dir, || measure_inner(&args, in_window_epoch()));
        assert_eq!(code, 0, "70.4 dB SPL ≤ 80.0，应放行，实际 {code}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--allow-loud` 放行，而且必须留痕：审计里有「用户显式越权」和当时的预测值。
    #[test]
    fn allow_loud_overrides_and_is_recorded_in_the_audit() {
        let dir = temp_case_dir("spl-override");
        let wav = dir.join("incident.wav");
        write_peak_wav(&wav, -24.5);
        let out = dir.join("out");
        let args = measure_args(&wav, &out, &["--allow-loud", "--dry-run"]);
        let code = with_audit(&dir, || measure_inner(&args, in_window_epoch()));
        assert_eq!(code, 0, "--allow-loud 必须放行，实际 {code}");
        let log = std::fs::read_to_string(dir.join("audit.jsonl")).expect("越权必须写进审计");
        assert!(
            log.contains("用户显式越权") && log.contains("\"status\":\"overridden\""),
            "审计里要写明越权：{log}"
        );
        assert!(log.contains("107.4"), "审计要留下当时的预测值：{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 干跑与真跑同一判定：同一个文件两边都给 4；合规文件干跑给 0。
    ///
    /// 判定在 dry / 真跑分叉**之前**，只有一处 [`spl_gate`] 调用点，
    /// 所以「干跑说能跑、真跑拒绝」这种分裂不可能出现。
    #[test]
    fn dry_run_and_real_run_reach_the_same_verdict() {
        let dir = temp_case_dir("spl-same");
        let wav = dir.join("incident.wav");
        write_peak_wav(&wav, -24.5);
        let out = dir.join("out");
        let dry = measure_args(&wav, &out, &["--gain-db", "0", "--dry-run"]);
        let real = measure_args(&wav, &out, &["--gain-db", "0"]);
        let dry_code = with_audit(&dir, || measure_inner(&dry, in_window_epoch()));
        let real_code = with_audit(&dir, || measure_inner(&real, in_window_epoch()));
        assert_eq!(
            dry_code, EXIT_SPL_CEILING,
            "干跑必须报「真跑会被拒」（退出码 6）"
        );
        assert_eq!(real_code, dry_code, "干跑与真跑必须是同一个答案");

        // 合规文件（−52 dBFS ⇒ 79.9 dB SPL）：干跑 0。
        // 真跑的放行分支要开设备，本机 NOT_RUN；判定本身与上面是同一行代码。
        let quiet = dir.join("quiet.wav");
        write_peak_wav(&quiet, -52.0);
        let ok = measure_args(&quiet, &out, &["--dry-run"]);
        let ok_code = with_audit(&dir, || measure_inner(&ok, in_window_epoch()));
        assert_eq!(ok_code, 0, "79.9 dB SPL 应放行，实际 {ok_code}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `play` 与 `khaen dev sound play` 走同一条实现：107.4 dB SPL 真跑/干跑都拒绝。
    ///
    /// 安全：拒绝发生在 spawn aplay 之前；合规文件只跑 `--dry-run`。
    #[test]
    fn play_refuses_loud_and_allows_quiet() {
        let dir = temp_case_dir("spl-play");
        let loud = dir.join("loud.wav");
        write_peak_wav(&loud, -24.5);
        let loud_real = with_audit(&dir, || {
            play_inner(&play_args(&loud, &[]), in_window_epoch())
        });
        assert_eq!(
            loud_real, EXIT_SPL_CEILING,
            "107.4 dB SPL 必须拒绝（真跑也不许开 aplay；退出码 6）"
        );
        let loud_dry = with_audit(&dir, || {
            play_inner(&play_args(&loud, &["--dry-run"]), in_window_epoch())
        });
        assert_eq!(loud_dry, EXIT_SPL_CEILING, "干跑必须给出同一判定");

        let quiet = dir.join("quiet.wav");
        write_peak_wav(&quiet, -52.0); // 79.9 dB SPL
        let quiet_dry = with_audit(&dir, || {
            play_inner(&play_args(&quiet, &["--dry-run"]), in_window_epoch())
        });
        assert_eq!(quiet_dry, 0, "79.9 dB SPL 应放行，实际 {quiet_dry}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--allow-loud` 是开关：不能把它后面的 WAV 路径当成它的值吃掉。
    #[test]
    fn allow_loud_flag_does_not_swallow_the_wav_path() {
        let before = vec!["--allow-loud".to_string(), "f.wav".to_string()];
        assert_eq!(positional(&before), vec!["f.wav"]);
        let after = vec!["f.wav".to_string(), "--allow-loud".to_string()];
        assert_eq!(positional(&after), vec!["f.wav"]);
    }

    // ──────────────────────────── 自动增益（2026-12-14，分段增益口径修订）
    //
    // 需求来源就是同一天三次手算事故：−66 dB（播成 −90.5 dBFS、只录到噪底）、
    // 漏给增益（预测 107.4 dB SPL）、以及事后手算出来的 −40（预测 67.4）。
    // 这组用例把「公式 / 账本 / 硬上限 / 与 --gain-db 互斥 / SNR 联动」全部钉在数字上。

    /// 默认目标 70、底噪不可得：−24.5 dBFS 的事故文件 ⇒ gain −37.40、预测 70.0、放行。
    ///
    /// 账本行与 JSON 必须给同一组数：两者都从 AutoGain 取数，这条断言就是防「两个真相源」。
    #[test]
    fn auto_gain_solves_the_incident_file_to_70() {
        let req = AutoGainRequest {
            spl_target_db: DEFAULT_SPL_TARGET_DB,
            noise_spl_db: None,
        };
        let a = solve_auto_gain(&req, -24.5);
        assert!(
            (a.gain_db - -37.4).abs() < 1e-6,
            "−24.5 dBFS 打目标 70 ⇒ gain 应 −37.40，实际 {}",
            a.gain_db
        );
        assert!(
            (a.predicted_spl_db - 70.0).abs() < 1e-6,
            "预测应 70.0 dB SPL，实际 {}",
            a.predicted_spl_db
        );
        assert!(spl_within_ceiling(a.predicted_spl_db), "70 dB SPL 必须放行");
        assert_eq!(a.snr_lift_db, 0.0, "底噪不可得时不许乱抬 SNR");
        assert_eq!(a.noise_spl_db, None);

        // 账本行逐字钉死：它就是「这次到底播多响」的可复核证据。
        assert_eq!(
            auto_gain_ledger(&a, "文件", -24.5),
            "auto-gain: 文件峰值 -24.50 dBFS + gain -37.40 dB => 预测 70.0 dB SPL（目标 70.0）"
        );
        // JSON 里的数与账本同精度、同数值。
        let json = auto_gain_json(&a);
        for needle in [
            "\"spl_target_db\": 70.0",
            "\"gain_db\": -37.40",
            "\"predicted_spl_db\": 70.0",
            "\"snr_lift_db\": 0.00",
            "\"noise_spl_db\": null",
            "\"snr_ok\": null",
        ] {
            assert!(json.contains(needle), "auto_gain JSON 缺 {needle}：{json}");
        }
        // 底噪不可得时输出必须注明「跳过了 SNR 这一步」，不许装成做过。
        assert!(auto_gain_snr_note(&a).contains("跳过 SNR 抬高"));
    }

    /// 边界：目标 80 ⇒ 预测正好 80.0，放行（用户口径是 ≤ 80）；目标 81 ⇒ 超上限，按 6 拒绝。
    #[test]
    fn auto_gain_target_boundary_is_exactly_the_ceiling() {
        let at80 = solve_auto_gain(
            &AutoGainRequest {
                spl_target_db: 80.0,
                noise_spl_db: None,
            },
            -24.5,
        );
        assert!(
            (at80.gain_db - -27.4).abs() < 1e-6,
            "目标 80 ⇒ gain 应 −27.40（与 声压闸门 的建议值同一个数），实际 {}",
            at80.gain_db
        );
        assert!(
            (at80.predicted_spl_db - SPL_CEILING_DB).abs() < 1e-9,
            "预测应正好 80.0，实际 {}",
            at80.predicted_spl_db
        );
        assert!(
            spl_within_ceiling(at80.predicted_spl_db),
            "恰好 80.0 必须放行"
        );

        let at81 = solve_auto_gain(
            &AutoGainRequest {
                spl_target_db: 81.0,
                noise_spl_db: None,
            },
            -24.5,
        );
        assert!(
            !spl_within_ceiling(at81.predicted_spl_db),
            "81 dB SPL 必须拒绝"
        );
        // 拒绝文案要能直接照着改：目标值、上限、该填的 --spl-target、越权开关。
        let msg = auto_gain_ceiling_text(&at81, "文件", -24.5);
        for needle in [
            "81.00",
            "80.0",
            "--spl-target 80.0",
            "--allow-loud",
            "用户显式越权",
        ] {
            assert!(msg.contains(needle), "拒绝说明缺 {needle}：{msg}");
        }
    }

    /// SNR闸门 联动：底噪高时按 SNR 抬高 gain，但绝不许把预测抬过 80；抬不动就如实说「仍不够」。
    #[test]
    fn auto_gain_lifts_for_snr_without_crossing_the_ceiling() {
        // −52 dBFS + 目标 70 ⇒ gain −9.90、预测 70.0；底噪 62.0 ⇒ SNR 8.0 < 判据 12
        let a = solve_auto_gain(
            &AutoGainRequest {
                spl_target_db: 70.0,
                noise_spl_db: Some(62.0),
            },
            -52.0,
        );
        assert!(
            (a.snr_need_db - 4.0).abs() < 1e-6,
            "SNR 差 4 dB，实际 {}",
            a.snr_need_db
        );
        assert!(
            (a.snr_lift_db - 4.0).abs() < 1e-6,
            "应抬高 4 dB，实际 {}",
            a.snr_lift_db
        );
        assert!(
            (a.gain_db - -5.9).abs() < 1e-6,
            "gain 应 −9.90 + 4 = −5.90，实际 {}",
            a.gain_db
        );
        assert!(
            (a.predicted_spl_db - 74.0).abs() < 1e-6,
            "抬高后预测应 74.0，实际 {}",
            a.predicted_spl_db
        );
        assert!(
            a.predicted_spl_db <= SPL_CEILING_DB + SPL_EPS_DB,
            "抬高后必须仍 ≤ 80",
        );
        assert!(a.snr_ok, "抬 4 dB 后 SNR 应达标");
        let note = auto_gain_snr_note(&a);
        assert!(note.contains("为 SNR 抬高 4.00 dB"), "{note}");
        assert!(auto_gain_json(&a).contains("\"snr_lift_db\": 4.00"));

        // 底噪 74 ⇒ 要抬 16 dB，但离上限只剩 10 dB ⇒ 只抬 10、停在 80.0，SNR 仍差 6 dB
        let c = solve_auto_gain(
            &AutoGainRequest {
                spl_target_db: 70.0,
                noise_spl_db: Some(74.0),
            },
            -52.0,
        );
        assert!(
            (c.snr_need_db - 16.0).abs() < 1e-6,
            "要抬 16 dB，实际 {}",
            c.snr_need_db
        );
        assert!(
            (c.snr_lift_db - 10.0).abs() < 1e-6,
            "只能抬 10 dB，实际 {}",
            c.snr_lift_db
        );
        assert!(
            (c.predicted_spl_db - SPL_CEILING_DB).abs() < 1e-9,
            "抬高必须停在上限 80.0 上，实际 {}",
            c.predicted_spl_db
        );
        assert!(!c.snr_ok, "抬到顶仍不达标必须如实报 false");
        let note = auto_gain_snr_note(&c);
        assert!(note.contains("仍 <"), "抬不动时必须说清还差多少：{note}");

        // 底噪低到不用抬：不许无端抬高（那会白送 dB）
        let ok = solve_auto_gain(
            &AutoGainRequest {
                spl_target_db: 70.0,
                noise_spl_db: Some(41.5),
            },
            -52.0,
        );
        assert_eq!(ok.snr_lift_db, 0.0);
        assert!(ok.snr_ok);
        assert!((ok.gain_db - -9.9).abs() < 1e-6);
    }

    /// 用法错误一律退出码 2：互斥、缺参、非法、以及「给了 --spl-target 却没开 --auto-gain」。
    #[test]
    fn auto_gain_usage_errors_are_exit_code_2() {
        let v = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<String>>();
        // 互斥：--auto-gain 与 --gain-db 谁先谁后都是 2
        assert_eq!(
            parse_gain_args(&v(&["--auto-gain", "--gain-db", "-37"])).unwrap_err(),
            2
        );
        assert_eq!(
            parse_gain_args(&v(&["--gain-db", "-37", "--auto-gain"])).unwrap_err(),
            2
        );
        // --spl-target 缺参 / 非法 / 非有限
        assert_eq!(
            parse_gain_args(&v(&["--auto-gain", "--spl-target"])).unwrap_err(),
            2
        );
        assert_eq!(
            parse_gain_args(&v(&["--auto-gain", "--spl-target", "7O"])).unwrap_err(),
            2,
            "字母 O 必须报错，不许静默按 70 跑"
        );
        assert_eq!(
            parse_gain_args(&v(&["--auto-gain", "--spl-target", "nan"])).unwrap_err(),
            2
        );
        assert_eq!(
            parse_gain_args(&v(&["--auto-gain", "--spl-target", "--dry-run"])).unwrap_err(),
            2,
            "--spl-target 后面跟另一个开关也算缺参"
        );
        // 没开 --auto-gain 却给了它的参数：静默忽略等于骗人
        assert_eq!(parse_gain_args(&v(&["--spl-target", "70"])).unwrap_err(), 2);
        assert_eq!(parse_gain_args(&v(&["--noise-spl", "45"])).unwrap_err(), 2);
        assert_eq!(
            parse_gain_args(&v(&["--auto-gain", "--noise-spl", "abc"])).unwrap_err(),
            2
        );

        // 合法：默认目标 70、底噪缺省 None；显式值原样带出；--gain-db 单独给仍然照旧。
        let def = parse_gain_args(&v(&["--auto-gain"])).unwrap();
        let req = def.auto.expect("--auto-gain 必须给出求解请求");
        assert_eq!(req.spl_target_db, DEFAULT_SPL_TARGET_DB);
        assert_eq!(req.noise_spl_db, None);

        let explicit = parse_gain_args(&v(&[
            "--auto-gain",
            "--spl-target",
            "75",
            "--noise-spl",
            "41.5",
        ]))
        .unwrap();
        let req = explicit.auto.unwrap();
        assert_eq!(req.spl_target_db, 75.0);
        assert_eq!(req.noise_spl_db, Some(41.5));

        let manual = parse_gain_args(&v(&["--gain-db", "-37"])).unwrap();
        assert_eq!(manual.auto, None);
        assert!((manual.gain_db - -37.0).abs() < 1e-12);
    }

    /// measure 的退出码级验收：目标 70 / 80 放行、目标 81 拒绝（6）、互斥（2）、缺参（2）。
    ///
    /// 安全：全部走 --dry-run（真跑的放行分支要开设备，本机 NOT_RUN）；被拒的两条在
    /// spawn arecord/aplay **之前**就返回，所以不碰设备、不出声。
    #[test]
    fn measure_auto_gain_exit_codes() {
        let dir = temp_case_dir("t395-auto-gain");
        let wav = dir.join("incident.wav");
        write_peak_wav(&wav, -24.5);
        let out = dir.join("out");

        // 默认目标 70：−24.5 dBFS ⇒ gain −37.40 ⇒ 预测 70.0 ⇒ 放行
        let args = measure_args(&wav, &out, &["--auto-gain", "--dry-run"]);
        let code = with_audit(&dir, || measure_inner(&args, in_window_epoch()));
        assert_eq!(
            code, 0,
            "自动增益应放行（gain −37.4 / 预测 70.0），实际 {code}"
        );

        // 边界：目标 80 ⇒ 预测 80.0 ⇒ 放行
        let args = measure_args(
            &wav,
            &out,
            &["--auto-gain", "--spl-target", "80", "--dry-run"],
        );
        let code = with_audit(&dir, || measure_inner(&args, in_window_epoch()));
        assert_eq!(code, 0, "目标 80.0 必须放行，实际 {code}");

        // 超上限：目标 81 ⇒ 6，干跑与真跑同一判定（真跑也拒在开设备之前）
        for tail in [
            &["--auto-gain", "--spl-target", "81", "--dry-run"][..],
            &["--auto-gain", "--spl-target", "81"][..],
        ] {
            let args = measure_args(&wav, &out, tail);
            let code = with_audit(&dir, || measure_inner(&args, in_window_epoch()));
            assert_eq!(
                code, EXIT_SPL_CEILING,
                "目标 81 必须退出 6（{tail:?}），实际 {code}"
            );
        }

        // 互斥 ⇒ 2；--spl-target 缺参/非法 ⇒ 2（都不该读文件、更不该开设备）
        for tail in [
            &["--auto-gain", "--gain-db", "-37"][..],
            &["--auto-gain", "--spl-target"][..],
            &["--auto-gain", "--spl-target", "abc"][..],
            &["--spl-target", "70"][..],
        ] {
            let args = measure_args(&wav, &out, tail);
            let code = with_audit(&dir, || measure_inner(&args, in_window_epoch()));
            assert_eq!(code, 2, "用法错误必须退出 2（{tail:?}），实际 {code}");
        }

        // 底噪高：−52 dBFS + --noise-spl 62 ⇒ 为 SNR 抬 4 dB（预测 74.0）⇒ 仍放行
        let quiet = dir.join("quiet.wav");
        write_peak_wav(&quiet, -52.0);
        let args = measure_args(
            &quiet,
            &out,
            &["--auto-gain", "--noise-spl", "62", "--dry-run"],
        );
        let code = with_audit(&dir, || measure_inner(&args, in_window_epoch()));
        assert_eq!(code, 0, "抬高后 74.0 ≤ 80 必须放行，实际 {code}");

        assert!(
            !out.exists(),
            "被拒/干跑都不该建输出目录：{}",
            out.display()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// play 也支持 --auto-gain：−52 dBFS + 目标 70 ⇒ gain −9.90、预测 70.0、干跑放行；
    /// 目标 81 ⇒ 6；与 --gain-db 同给 ⇒ 2。
    #[test]
    fn play_auto_gain_dry_run_and_mutual_exclusion() {
        let dir = temp_case_dir("t395-auto-gain-play");
        let wav = dir.join("quiet.wav");
        write_peak_wav(&wav, -52.0);

        let code = with_audit(&dir, || {
            play_inner(
                &play_args(&wav, &["--auto-gain", "--dry-run"]),
                in_window_epoch(),
            )
        });
        assert_eq!(
            code, 0,
            "−52 dBFS + 目标 70 ⇒ 预测 70.0，应放行，实际 {code}"
        );

        let code = with_audit(&dir, || {
            play_inner(
                &play_args(&wav, &["--auto-gain", "--spl-target", "81", "--dry-run"]),
                in_window_epoch(),
            )
        });
        assert_eq!(code, EXIT_SPL_CEILING, "目标 81 必须退出 6，实际 {code}");

        let code = with_audit(&dir, || {
            play_inner(
                &play_args(&wav, &["--auto-gain", "--gain-db", "-9"]),
                in_window_epoch(),
            )
        });
        assert_eq!(code, 2, "互斥必须退出 2，实际 {code}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// --auto-gain 是开关：不能把它后面的 WAV 路径当成它的值吃掉（play 的 WAV 是位置参数）。
    #[test]
    fn auto_gain_flag_does_not_swallow_the_wav_path() {
        let before = vec!["--auto-gain".to_string(), "f.wav".to_string()];
        assert_eq!(positional(&before), vec!["f.wav"]);
        let after = vec!["f.wav".to_string(), "--auto-gain".to_string()];
        assert_eq!(positional(&after), vec!["f.wav"]);
    }
}
