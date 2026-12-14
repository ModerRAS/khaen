//! out.rs —— lab 全部 stdout 输出的**唯一**出口：写失败（EPIPE）优雅退出（T373/T376）。
//!
//! 为什么要这个模块：agent/CI 里几乎总会用 `| head` / `| tail` 截断输出。读端一关，
//! `println!` / `print!` 就对写失败 unwrap，panic 成退出码 101，把一次正常调用变成
//! 失败，还在 stderr 留一段 panic（2026-12-14 实测：`khaen-sound lab bench … | head -6`
//! 打印 6 行后 panic）。T373 先在 `crates/sound-tool/src/cli.rs` 与 `sound-lab::bench`
//! 各自收口；T376 把实现提到这里，crate 内**只留这一份**，bench / cli / 其它子命令共用。
//! 复制第二份是明确禁止的：两份宏迟早各走各的退出码，收口就名存实亡。
//!
//! 收口规则（与 T373 的 bench 实现逐字节一致）：
//!
//!   * 写失败且 `kind == BrokenPipe` ⇒ 立即 `std::process::exit(0)`：读端已经拿到它要的
//!     前几行，等价 Unix 上 SIGPIPE 的效果（但不安装/依赖信号，Windows 同样成立；
//!     Windows 的 os error 232/109 都被 std 映射成 BrokenPipe）；
//!   * 其它写失败 ⇒ stderr 一行 + `exit(1)`，同样不 panic、也不假装成功。
//!
//! 有意**不装** `std::panic::set_hook`：hook 会把别的真 panic 一起吞掉。这里只收口
//! 「读端关闭」这一种，其它 panic 照旧暴露，不掩盖。
//!
//! 输出字节与 `println!` / `print!` **逐字节一致**（`outln!` 补一个 `\n`，`out!` 不补），
//! 所以换用它不改变任何命令的输出文本；stderr（`eprintln!`）不归这里管，保持原样。

use std::fmt;
use std::io::Write;

/// 一次 stdout 写失败该怎么收场。
///
/// 单独抽出来是为了**可测**：真正决定退出码的那一步是平台无关的纯判断，
/// 能把「返回 BrokenPipe 的 writer」注入进单测，断言走 exit(0) 分支，
/// 不必等一个真管道（Windows 本机跑不了 `| head`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteFailure {
    /// 读端关了（`| head` / 进程早退）：等价 Unix SIGPIPE，退出码 0。
    BrokenPipe,
    /// 别的写失败（ENOSPC、EBADF …）：stderr 一行 + 退出码 1，不假装成功。
    Other,
}

impl WriteFailure {
    /// 按 io 错误的 kind 分类。**只看 kind**，不看平台错误码：
    /// std 已经把 Windows 的 ERROR_BROKEN_PIPE(109) / ERROR_NO_DATA(232)
    /// 和 Unix 的 EPIPE 都映射成 `ErrorKind::BrokenPipe`。
    pub(crate) fn of(e: &std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            Self::BrokenPipe
        } else {
            Self::Other
        }
    }

    /// 对应的进程退出码：BrokenPipe ⇒ 0（读端要的东西已经拿到了）；
    /// 其它 ⇒ 1（真失败，不能退出码 0）。panic 会是 101，这里永远不走那条路。
    pub(crate) fn exit_code(self) -> i32 {
        match self {
            Self::BrokenPipe => 0,
            Self::Other => 1,
        }
    }
}

/// 把 args 写进任意 writer，newline 决定是否补换行。
///
/// 这是 `outln!` / `out!` 的共同实现体；抽成泛型 writer 是为了单测能注入
/// 「返回 BrokenPipe 的 sink」，断言错误原样冒出来（分类与退出码在
/// [`WriteFailure`] / [`stdout_failed`]）。
pub(crate) fn write_fmt_to<W: Write>(
    w: &mut W,
    args: fmt::Arguments<'_>,
    newline: bool,
) -> std::io::Result<()> {
    w.write_fmt(args)?;
    if newline {
        w.write_all(b"\n")?;
    }
    Ok(())
}

/// 写失败统一收场：不 panic、不装 panic hook、不吞别的 panic。
///
/// BrokenPipe 什么都不打印（读端没了，stderr 也常一起被丢，别制造噪音）；
/// 其它失败打一行 stderr 再说清退出码。
pub(crate) fn stdout_failed(e: std::io::Error) -> ! {
    let failure = WriteFailure::of(&e);
    if failure == WriteFailure::Other {
        eprintln!("写 stdout 失败: {e}");
    }
    std::process::exit(failure.exit_code());
}

/// 写一行到 stdout（`outln!` 的实现体；输出与 `println!` 逐字节一致）。
pub(crate) fn stdout_line(args: fmt::Arguments<'_>) {
    let mut out = std::io::stdout().lock();
    if let Err(e) = write_fmt_to(&mut out, args, true) {
        stdout_failed(e);
    }
}

/// 写一段不换行的 stdout 片段（`out!` 的实现体；输出与 `print!` 逐字节一致）。
pub(crate) fn stdout_fragment(args: fmt::Arguments<'_>) {
    let mut out = std::io::stdout().lock();
    if let Err(e) = write_fmt_to(&mut out, args, false) {
        stdout_failed(e);
    }
}

/// 替代 `println!` 的唯一 stdout 输出宏（`()` 等价 `println!()`，只出一个换行）。
macro_rules! outln {
    () => { $crate::out::stdout_line(::std::format_args!("")) };
    ($($arg:tt)*) => { $crate::out::stdout_line(::std::format_args!($($arg)*)) };
}

/// 替代 `print!` 的唯一 stdout 输出宏（**不补换行**，用于把一行分几次拼出来的表格）。
macro_rules! out {
    () => { $crate::out::stdout_fragment(::std::format_args!("")) };
    ($($arg:tt)*) => { $crate::out::stdout_fragment(::std::format_args!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    /// 注入用的假 writer：每次写都返回指定 kind。
    struct FailSink {
        kind: std::io::ErrorKind,
    }

    impl Write for FailSink {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(self.kind.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn broken_pipe_maps_to_exit_zero() {
        let e: std::io::Error = std::io::ErrorKind::BrokenPipe.into();
        assert_eq!(WriteFailure::of(&e), WriteFailure::BrokenPipe);
        // 这一断言就是「读端关闭时不 panic、退出码 0」的核心判据：
        // panic 的退出码是 101，SIGPIPE 是 141，都不是 0 也不是 1。
        assert_eq!(WriteFailure::of(&e).exit_code(), 0);
    }

    #[test]
    fn other_write_errors_map_to_exit_one() {
        // 任意**不是** BrokenPipe 的真失败：ENOSPC / EBADF 这类。
        // 用 stable 的 kind（ErrorKind::Other）+ 一条真实 os 错误（ENOSPC=28）。
        for e in [
            std::io::Error::from(std::io::ErrorKind::Other),
            std::io::Error::from_raw_os_error(28),
        ] {
            assert_ne!(e.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(WriteFailure::of(&e), WriteFailure::Other);
            assert_eq!(WriteFailure::of(&e).exit_code(), 1);
        }
    }

    #[test]
    fn broken_pipe_writer_surfaces_error_instead_of_panicking() {
        // 「注入一个返回 BrokenPipe 的 writer」：错误必须原样冒出来交给分类函数，
        // 不能在 write_fmt_to 里 panic / unwrap。
        let mut sink = FailSink {
            kind: std::io::ErrorKind::BrokenPipe,
        };
        let err = write_fmt_to(&mut sink, format_args!("hello {}", 1), true)
            .expect_err("读端已关，写必须失败");
        assert_eq!(WriteFailure::of(&err), WriteFailure::BrokenPipe);
        assert_eq!(WriteFailure::of(&err).exit_code(), 0);
    }

    #[test]
    fn outln_bytes_match_println() {
        let mut buf: Vec<u8> = Vec::new();
        write_fmt_to(&mut buf, format_args!("a {} c", 1), true).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), format!("a {} c\n", 1));
        // 空参：与 println!() 一样只出一个换行。
        let mut buf: Vec<u8> = Vec::new();
        write_fmt_to(&mut buf, format_args!(""), true).unwrap();
        assert_eq!(buf, b"\n");
    }

    #[test]
    fn out_bytes_match_print_without_newline() {
        // out! 不补换行：print!("{}", table) 的字节必须逐字节一致。
        let mut buf: Vec<u8> = Vec::new();
        write_fmt_to(&mut buf, format_args!("| a | b |"), false).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "| a | b |");
    }

    // ── 真管道端到端（Windows / Linux 都能跑，不依赖 | head） ───────────────
    //
    // 做法：本测试进程再起一个**自己**（同一个测试二进制），让它只跑下面那个
    // flood 测试；父进程读走一行就把读端关掉，子进程后续写 stdout 必然 EPIPE。
    // 子进程要么 exit(0)（收口正确），要么 panic 101 / 走到 exit(9)（收口失效）。
    // 这比 Linux-only 的 sh -c '<bin> … | head -1' 更直接，而且 Windows 本机就能跑。

    const CHILD_ENV: &str = "KHAEN_LAB_EPIPE_CHILD";
    const FLOOD_TEST: &str = "closed_pipe_child_floods_stdout";

    /// 子进程侧：一直写，直到读端关掉让 outln! 退出。
    /// 父进程没设环境变量时它什么也不做（正常 cargo test 里是空跑）。
    #[test]
    fn closed_pipe_child_floods_stdout() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        // 每行约 100 字节：管道缓冲（Windows ~64 KiB）几百行就满，
        // 读端一关第一次写就 EPIPE，20 万行只是兜底上限。
        for i in 0..200_000u32 {
            outln!("line {i} ............................................................ padding");
        }
        // 走到这里说明 20 万行全都写成功 —— 读端根本没关，收口没被测到。
        eprintln!("child: stdout 从未失败，EPIPE 收口没有被触发");
        std::process::exit(9);
    }

    #[test]
    fn closed_pipe_exits_zero_instead_of_panicking() {
        let exe = std::env::current_exe().expect("取当前测试二进制路径");
        let mut child = std::process::Command::new(&exe)
            .arg(FLOOD_TEST)
            .env(CHILD_ENV, "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("起子进程");
        {
            let mut reader = std::io::BufReader::new(child.stdout.take().expect("piped stdout"));
            let mut line = String::new();
            // 先读到 flood 的第一行（libtest 自己也会先打 "running 1 test"）。
            let mut seen = false;
            for _ in 0..64 {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line.starts_with("line 0 ") {
                    seen = true;
                    break;
                }
            }
            assert!(seen, "子进程没写出 flood 的第一行，读到的是 {line:?}");
            // 丢 reader = 关读端：这才是 | head -1 真实发生的事。
        }
        let out = child.wait_with_output().expect("等子进程");
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(0),
            "读端关闭后子进程必须 exit(0)（panic 会是 101），stderr={stderr}"
        );
        assert!(
            !stderr.contains("panicked"),
            "读端关闭不该 panic，stderr={stderr}"
        );
    }
}
