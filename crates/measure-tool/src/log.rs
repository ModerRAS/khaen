//! 运行日志：同时打到 stdout 与 outdir/run_log.txt（与 run_p5.py 的 Log 同形）。
//!
//! 为什么要先写日志再做测量：整轮测量是 10+ 分钟量级的不可重跑操作（要发声、受时段限制），
//! 事后能回答"哪一组什么时候响的、响了多久"比什么都重要。因此每一行都带相对启动的秒数。

use std::io::Write as _;
use std::path::Path;
use std::time::Instant;

/// 日志器。
pub struct Log {
    file: Option<std::fs::File>,
    lines: Vec<String>,
    start: Instant,
    echo: bool,
}

impl Log {
    /// 只在内存里收集（测试用；不写文件、不打印）。
    pub fn memory() -> Log {
        Log {
            file: None,
            lines: Vec::new(),
            start: Instant::now(),
            echo: false,
        }
    }

    /// 写文件 + stdout。
    pub fn to_file(path: &Path) -> std::io::Result<Log> {
        let file = std::fs::File::create(path)?;
        Ok(Log {
            file: Some(file),
            lines: Vec::new(),
            start: Instant::now(),
            echo: true,
        })
    }

    /// 追加一行（自动加 "[  12.34s] " 前缀）。
    pub fn line(&mut self, message: &str) {
        let elapsed = self.start.elapsed().as_secs_f64();
        let text = format!("[{elapsed:7.2}s] {message}");
        if self.echo {
            println!("{text}");
        }
        if let Some(file) = self.file.as_mut() {
            // 日志写不进去不能让测量流程继续藏着：上面的 println 已经把它打出来了。
            let _ = writeln!(file, "{text}");
            let _ = file.flush();
        }
        self.lines.push(text);
    }

    /// 空行。
    pub fn blank(&mut self) {
        self.line("");
    }

    /// 目前收集到的全部行（含空行）。
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// 全部行拼成文本。
    pub fn text(&self) -> String {
        let mut out = self.lines.join("\n");
        out.push('\n');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_log_collects_prefixed_lines() {
        let mut log = Log::memory();
        log.line("第一行");
        log.blank();
        log.line("第二行");
        assert_eq!(log.lines().len(), 3);
        assert!(log.lines()[0].contains("第一行"));
        // 前缀形如 [   0.00s]
        assert!(log.lines()[0].starts_with('['));
        assert!(log.lines()[0].ends_with("第一行"));
        // 空行的"消息部分"必须是空的（只剩 "[   0.00s] " 前缀）
        assert!(log.lines()[1].ends_with("] "), "{:?}", log.lines()[1]);
        assert!(log.text().ends_with('\n'));
    }

    #[test]
    fn file_log_writes_flushed_lines() {
        let dir = std::env::temp_dir().join(format!(
            "khaen-measure-log-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("run_log.txt");
        {
            let mut log = Log::to_file(&path).expect("log");
            log.line("hello");
        }
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("hello"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
