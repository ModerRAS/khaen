//! 最小 JSON 解析器（零依赖）。
//!
//! 为什么自己写而不是拉 serde_json：
//! 1. 输入格式是我们自己定的（见 `plan.rs` 的 schema），只需要 object /
//!    array / number / string / bool / null，用不到 serde 的派生与流式 API；
//! 2. 仓库对工具 crate 的惯例是「纯 std、零外部依赖」（motu-cuemix、rt-check、sound-tool
//!    都是这样），加依赖会改动 `Cargo.lock`——那是 lead 名下的文件，不在本次写范围内；
//! 3. 解析失败要能说清"第几行第几列、期望什么"，手写反而更容易做到。
//!
//! 明确不做（有意的边界，不是遗漏）：注释、尾随逗号、NaN/Infinity 字面量、多文档、
//! 超过一个 UTF-16 代理对区间的 \u 转义。读到这些一律报错，不猜。

use std::fmt;
use std::path::Path;

/// 解析后的 JSON 值。
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    /// 取对象成员。重复键取最后一个（和多数解析器一致，也便于"后写的覆盖前面的"）。
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(kv) => kv.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(x) => Some(*x),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_arr(&self) -> Option<&[Json]> {
        match self {
            Json::Arr(v) => Some(v),
            _ => None,
        }
    }

    /// 类型名，只用于错误信息（"期望对象，实际是数组"这种）。
    pub fn kind(&self) -> &'static str {
        match self {
            Json::Null => "null",
            Json::Bool(_) => "布尔值",
            Json::Num(_) => "数值",
            Json::Str(_) => "字符串",
            Json::Arr(_) => "数组",
            Json::Obj(_) => "对象",
        }
    }
}

impl fmt::Display for Json {
    /// 只在错误信息里用：字符串带引号，其余直接显示类型名，避免把 24 万个数打印出来。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Json::Str(s) if s.len() <= 40 => write!(f, "\"{s}\""),
            Json::Num(x) => write!(f, "{x}"),
            other => write!(f, "<{}>", other.kind()),
        }
    }
}

/// 解析一段 JSON 文本。失败信息带行列号与期望内容。
pub fn parse(src: &str) -> Result<Json, String> {
    // Windows 上编辑器很容易塞 UTF-8 BOM；不吞掉它会让"文件看起来正常但解析报错"。
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut p = Parser {
        src,
        b: src.as_bytes(),
        i: 0,
    };
    p.skip_ws();
    if p.peek().is_none() {
        return Err("JSON 为空".to_string());
    }
    let v = p.value()?;
    p.skip_ws();
    if p.i != p.b.len() {
        return Err(p.err("值的后面还有多余内容（本解析器只接受单个 JSON 文档）"));
    }
    Ok(v)
}

/// 读文件并解析（UTF-8）。
pub fn parse_file(path: &Path) -> Result<Json, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("读不了 {}：{e}", path.display()))?;
    parse(&text).map_err(|e| format!("{}：{e}", path.display()))
}

struct Parser<'a> {
    src: &'a str,
    b: &'a [u8],
    i: usize,
}

/// 把字节位置换算成 1 起的行列号，报错时能直接定位。
fn line_col(src: &str, offset: usize) -> (usize, usize) {
    let upto = &src[..offset.min(src.len())];
    let line = upto.matches('\n').count() + 1;
    let col = match upto.rfind('\n') {
        Some(p) => upto.len() - p,
        None => upto.len() + 1,
    };
    (line, col)
}

impl<'a> Parser<'a> {
    fn err(&self, msg: &str) -> String {
        let (line, col) = line_col(self.src, self.i);
        format!("JSON 第 {line} 行第 {col} 列：{msg}")
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(
            self.peek(),
            Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')
        ) {
            self.i += 1;
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        self.skip_ws();
        match self.peek() {
            None => Err(self.err("内容意外结束，期望一个值")),
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Json::Str(self.string()?)),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'n') => self.literal("null", Json::Null),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            Some(c) => Err(self.err(&format!("不认识的字符 '{}'", c as char))),
        }
    }

    fn literal(&mut self, word: &str, v: Json) -> Result<Json, String> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(v)
        } else {
            Err(self.err(&format!("期望字面量 {word}")))
        }
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        if !matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
            return Err(self.err("数字缺少整数部分"));
        }
        while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
            self.i += 1;
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if !matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                return Err(self.err("小数点后面缺少数字"));
            }
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.i += 1;
            }
            if !matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                return Err(self.err("指数部分缺少数字"));
            }
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        let text = &self.src[start..self.i];
        let v: f64 = text
            .parse()
            .map_err(|_| self.err(&format!("数字解析失败：{text}")))?;
        // 1e999 会解析成 inf：那不是"大数"，是输入写错了，必须拒绝而不是悄悄带进计算。
        if !v.is_finite() {
            return Err(self.err(&format!("数字超出 f64 能表示的范围：{text}")));
        }
        Ok(Json::Num(v))
    }

    fn string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(self.err("期望字符串（缺少开引号）"));
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(self.err("字符串没有结束引号"));
            };
            match c {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.i += 1;
                    let Some(esc) = self.peek() else {
                        return Err(self.err("转义序列没有写完"));
                    };
                    self.i += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => out.push(self.unicode_escape()?),
                        other => {
                            return Err(self.err(&format!("不支持的转义 \\{}", other as char)));
                        }
                    }
                }
                c if c < 0x20 => {
                    return Err(self.err("字符串里有未转义的控制字符（请写成 \\u00XX）"));
                }
                _ => {
                    // 一段连续的安全字节：不含引号/反斜杠/控制符，因此在合法 UTF-8 输入里
                    // 必定正好是若干个完整字符，可以用切片直接拼（避免逐字节判断 UTF-8）。
                    let start = self.i;
                    while let Some(c) = self.peek() {
                        if c == b'"' || c == b'\\' || c < 0x20 {
                            break;
                        }
                        self.i += 1;
                    }
                    out.push_str(&self.src[start..self.i]);
                }
            }
        }
    }

    /// \uXXXX：只支持基本平面，代理对直接报错（本项目的输入里不会出现）。
    fn unicode_escape(&mut self) -> Result<char, String> {
        if self.i + 4 > self.b.len() {
            return Err(self.err("\\u 转义需要 4 位十六进制"));
        }
        let hex = &self.src[self.i..self.i + 4];
        let code = u32::from_str_radix(hex, 16)
            .map_err(|_| self.err(&format!("\\u 转义不是合法十六进制：{hex}")))?;
        self.i += 4;
        char::from_u32(code).ok_or_else(|| {
            self.err(&format!(
                "码位 U+{code:04X} 不是合法字符（代理对不支持，请直接写明文）"
            ))
        })
    }

    fn object(&mut self) -> Result<Json, String> {
        self.i += 1; // 吃掉 '{'
        let mut kv: Vec<(String, Json)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Json::Obj(kv));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("对象的键必须是字符串"));
            }
            let key = self.string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err(&format!("键 \"{key}\" 后面缺少 ':'")));
            }
            self.i += 1;
            let value = self.value()?;
            kv.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Json::Obj(kv));
                }
                _ => return Err(self.err("对象里期望 ',' 或 '}'")),
            }
        }
    }

    fn array(&mut self) -> Result<Json, String> {
        self.i += 1; // 吃掉 '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Json::Arr(items));
        }
        loop {
            items.push(self.value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b']') => {
                    self.i += 1;
                    return Ok(Json::Arr(items));
                }
                _ => return Err(self.err("数组里期望 ',' 或 ']'")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scalars_and_nesting() {
        let v = parse(r#"{"a": 1, "b": [true, false, null], "c": {"d": "x"}}"#).unwrap();
        assert_eq!(v.get("a").and_then(Json::as_f64), Some(1.0));
        let b = v.get("b").and_then(Json::as_arr).unwrap();
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].as_bool(), Some(true));
        assert_eq!(b[2], Json::Null);
        assert_eq!(
            v.get("c").and_then(|c| c.get("d")).and_then(Json::as_str),
            Some("x")
        );
    }

    #[test]
    fn parses_numbers_and_exponents() {
        let v = parse("[-0, 12, -3.5, 1e3, -2.5E-2, 0.0]").unwrap();
        let a = v.as_arr().unwrap();
        let got: Vec<f64> = a.iter().map(|x| x.as_f64().unwrap()).collect();
        assert_eq!(got, vec![0.0, 12.0, -3.5, 1000.0, -0.025, 0.0]);
    }

    #[test]
    fn parses_escapes_and_unicode() {
        let v = parse(r#""a\"b\\c\/d\ne\tf\u4e2d""#).unwrap();
        assert_eq!(v.as_str(), Some("a\"b\\c/d\ne\tf中"));
    }

    #[test]
    fn duplicate_key_takes_last() {
        let v = parse(r#"{"k": 1, "k": 2}"#).unwrap();
        assert_eq!(v.get("k").and_then(Json::as_f64), Some(2.0));
    }

    #[test]
    fn bom_is_ignored() {
        let v = parse("\u{feff}{\"k\": 1}").unwrap();
        assert!(v.has("k"));
        // 没有 BOM 时必须一样
        assert_eq!(parse(r#"{"k": 1}"#).unwrap(), v);
    }

    #[test]
    fn rejects_broken_documents() {
        for bad in [
            "",
            "{",
            "[1,]",
            "{\"a\": 1,}",
            "{\"a\" 1}",
            "{a: 1}",
            "\"unterminated",
            "tru",
            "1e999",
            "[1] 2",
            "\"a\nb\"",
            "\"\\q\"",
        ] {
            let got = parse(bad);
            assert!(got.is_err(), "本应报错但解析成功了：{bad:?} -> {got:?}");
        }
    }

    #[test]
    fn error_says_where() {
        let err = parse("{\n  \"a\": 1,\n  \"b\": tru\n}").unwrap_err();
        assert!(err.contains("第 3 行"), "错误信息里应带行号：{err}");
    }

    #[test]
    fn roundtrips_large_numeric_array() {
        // 扫频/滤波器都是几万到几十万个数字，走一遍确认不丢精度、不变慢。
        let text = format!(
            "[{}]",
            (0..20_000)
                .map(|i| (i as f64 * 0.001).to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        let v = parse(&text).unwrap();
        let a = v.as_arr().unwrap();
        assert_eq!(a.len(), 20_000);
        assert!((a[19_999].as_f64().unwrap() - 19.999).abs() < 1e-9);
    }
}
