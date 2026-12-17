//! 离线测量 CLI 的公共部分：参数解析、退出码、JSON 写出。
//!
//! 为什么单独一个模块：khaen-cal-metrics / khaen-cal-plant / khaen-level-ramp 三条
//! CLI 都要「逐项读参数、必填项缺失报 E_USAGE、退出码 0/1/2」这套东西。复制三份会
//! 让「未知参数」的处理慢慢分叉（已经有 crate 因为这种事出现过 0 退出码的静默忽略）。
//!
//! 退出码沿用本仓库既有约定（khaen-band-levels / khaen-sweep）：
//! 0 = 成功、2 = 输入/用法错误、1 = 写输出失败；
//! 另加 3 = 结果未通过判据（plant 自检失败 / 爬坡未收敛）——这不是用法错误，
//! 也不能当成功，必须能被脚本区分出来。

use std::io::Write;
use std::path::{Path, PathBuf};

/// 退出码：成功。
pub const EXIT_OK: u8 = 0;
/// 退出码：写输出失败。
pub const EXIT_WRITE: u8 = 1;
/// 退出码：输入/用法错误。
pub const EXIT_INPUT: u8 = 2;
/// 退出码：跑完了但判据未通过（自检失败 / 未收敛）。
pub const EXIT_REJECTED: u8 = 3;

/// CLI 错误（带稳定码）。
#[derive(Clone, Debug, PartialEq)]
pub struct CliError {
    code: &'static str,
    message: String,
}

impl CliError {
    /// 构造。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        CliError {
            code,
            message: message.into(),
        }
    }

    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// 人读消息。
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 退出码。
    pub fn exit_code(&self) -> u8 {
        match self.code {
            "E_WRITE" => EXIT_WRITE,
            _ => EXIT_INPUT,
        }
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

/// 极简参数迭代器（`--flag value` 形式）。
pub struct Args {
    items: Vec<String>,
    index: usize,
}

impl Args {
    /// 从进程参数构造（跳过 argv[0]）。
    pub fn from_env() -> Self {
        Args {
            // 由 `khaen dev cal-tools` 在进程内调用时，`crate::cli::argv()` 返回分派后的子工具参数；
            // 旧 bin 直接调用时它回落到 `std::env::args().skip(1)`。
            items: crate::cli::argv(),
            index: 0,
        }
    }

    /// 从给定列表构造（测试用）。
    pub fn from_vec(items: Vec<String>) -> Self {
        Args { items, index: 0 }
    }

    /// 取下一个原始参数。
    pub fn next_raw(&mut self) -> Option<String> {
        let value = self.items.get(self.index).cloned();
        if value.is_some() {
            self.index += 1;
        }
        value
    }

    /// 取一个 flag 的值。
    pub fn value(&mut self, flag: &str) -> Result<String, CliError> {
        self.next_raw()
            .ok_or_else(|| CliError::new("E_USAGE", format!("{flag} needs a value")))
    }

    /// 取一个路径。
    pub fn path(&mut self, flag: &str) -> Result<PathBuf, CliError> {
        Ok(PathBuf::from(self.value(flag)?))
    }

    /// 取一个浮点数。
    pub fn f64(&mut self, flag: &str) -> Result<f64, CliError> {
        let raw = self.value(flag)?;
        raw.parse::<f64>()
            .map_err(|_| CliError::new("E_USAGE", format!("{flag} needs a number, got {raw:?}")))
    }

    /// 取一个无符号整数。
    pub fn usize(&mut self, flag: &str) -> Result<usize, CliError> {
        let raw = self.value(flag)?;
        raw.parse::<usize>()
            .map_err(|_| CliError::new("E_USAGE", format!("{flag} needs an integer, got {raw:?}")))
    }

    /// 取一个逗号分隔的浮点列表。
    pub fn f64_list(&mut self, flag: &str) -> Result<Vec<f64>, CliError> {
        let raw = self.value(flag)?;
        parse_f64_list(flag, &raw)
    }
}

/// 解析逗号分隔浮点列表。
pub fn parse_f64_list(flag: &str, raw: &str) -> Result<Vec<f64>, CliError> {
    let mut values = Vec::new();
    for item in raw.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err(CliError::new(
                "E_USAGE",
                format!("{flag} contains an empty item"),
            ));
        }
        let value = item.parse::<f64>().map_err(|_| {
            CliError::new("E_USAGE", format!("{flag} item {item:?} is not a number"))
        })?;
        values.push(value);
    }
    Ok(values)
}

/// 写 JSON 文件；拒绝覆盖已存在的文件。
///
/// 为什么拒绝覆盖：这些产物是证据（plant / 指标 / 爬坡记录），
/// 静默覆盖会让「这份数字是哪次测的」无法追溯。要重跑就换个文件名。
pub fn write_json(path: &Path, text: &str) -> Result<(), CliError> {
    if path.exists() {
        return Err(CliError::new(
            "E_WRITE",
            format!(
                "output {} already exists; refusing to overwrite",
                path.display()
            ),
        ));
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|error| {
                CliError::new("E_WRITE", format!("create {}: {error}", parent.display()))
            })?;
        }
    }
    let file = std::fs::File::create(path)
        .map_err(|error| CliError::new("E_WRITE", format!("create {}: {error}", path.display())))?;
    let mut writer = std::io::BufWriter::new(file);
    writer
        .write_all(text.as_bytes())
        .map_err(|error| CliError::new("E_WRITE", format!("write {}: {error}", path.display())))?;
    writer
        .flush()
        .map_err(|error| CliError::new("E_WRITE", format!("flush {}: {error}", path.display())))
}

/// 写 JSON 数字：非有限值写 null（JSON 没有 NaN）。
pub fn json_number(value: f64) -> String {
    if value.is_finite() {
        format!("{value}")
    } else {
        "null".to_string()
    }
}

/// 把一个 f64 切片写成 JSON 数组（不分配中间 Value，plant 的 H 有几十万个数）。
pub fn json_array(values: &[f64]) -> String {
    let mut out = String::with_capacity(values.len() * 12);
    out.push('[');
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&json_number(*value));
    }
    out.push(']');
    out
}

/// 把 usize 切片写成 JSON 数组。
pub fn json_array_usize(values: &[usize]) -> String {
    let mut out = String::with_capacity(values.len() * 4);
    out.push('[');
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&value.to_string());
    }
    out.push(']');
    out
}

/// JSON 字符串转义。
pub fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other if (other as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", other as u32));
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flags_and_rejects_missing_values() {
        let mut args = Args::from_vec(vec![
            "--raw".to_string(),
            "a.raw".to_string(),
            "--taps".to_string(),
            "8193".to_string(),
            "--bands".to_string(),
            "50,63,80".to_string(),
        ]);
        // 用法是「先 next_raw 取 flag，再 value 取它后面的值」——测试也照这个顺序，
        // 否则测的其实是「从当前位置继续读」，很容易误判成参数解析坏了。
        assert_eq!(args.next_raw().expect("flag"), "--raw");
        assert_eq!(args.value("--raw").expect("raw"), "a.raw");
        assert_eq!(args.next_raw().expect("flag"), "--taps");
        assert_eq!(args.usize("--taps").expect("taps"), 8_193);
        assert_eq!(args.next_raw().expect("flag"), "--bands");
        assert_eq!(
            args.f64_list("--bands").expect("bands"),
            vec![50.0, 63.0, 80.0]
        );
        assert!(args.value("--missing").is_err());
    }

    #[test]
    fn error_codes_map_to_exit_codes() {
        assert_eq!(CliError::new("E_WRITE", "x").exit_code(), EXIT_WRITE);
        assert_eq!(CliError::new("E_USAGE", "x").exit_code(), EXIT_INPUT);
        assert_eq!(CliError::new("E_INPUT", "x").exit_code(), EXIT_INPUT);
    }

    #[test]
    fn json_helpers_are_deterministic_and_finite_only() {
        assert_eq!(json_array(&[1.5, -2.0]), "[1.5,-2]");
        assert_eq!(json_array(&[f64::NAN, 1.0]), "[null,1]");
        assert_eq!(json_array_usize(&[1, 2, 3]), "[1,2,3]");
        assert_eq!(json_escape("a\"b"), "a\\\"b");
        assert_eq!(json_number(0.1), "0.1");
    }
}
