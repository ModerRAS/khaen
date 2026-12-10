//! 极简 JSON（零依赖）：解析 + 序列化。
//!
//! 为什么自己写：本 crate 的约束是「零外部依赖，能直接交叉编译到 N150」，而需要 JSON
//! 的地方只有三处——读 CueMix 快照（客户端脚本写出的 JSON）、读 --config 计划覆盖、
//! 写失败清单/元数据报告。为这三处引 serde_json 会让交叉编译多一个 crate 依赖，
//! 违背「和 sound-tool 一样零依赖」的前提。
//!
//! 边界：只支持标准 JSON（RFC 8259），不保留数字原始文本（一律 f64），对象保序。
//! 不接受尾随逗号、注释、NaN/Infinity——这些都是「宽松解析」，会让坏输入静默通过。

use std::fmt::Write as _;

/// 一个 JSON 值。
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    /// null
    Null,
    /// true / false
    Bool(bool),
    /// 数字（一律按 f64 保存）
    Num(f64),
    /// 字符串
    Str(String),
    /// 数组
    Arr(Vec<Json>),
    /// 对象（保插入顺序）
    Obj(Vec<(String, Json)>),
}

/// JSON 解析错误。
#[derive(Clone, Debug, PartialEq)]
pub struct JsonError {
    /// 出错字节偏移
    pub offset: usize,
    /// 原因
    pub message: String,
}

impl std::fmt::Display for JsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JSON 解析失败 @{}: {}", self.offset, self.message)
    }
}

impl std::error::Error for JsonError {}

/// 构造对象值（键可以是 &str 或 String）。
pub fn obj<K: Into<String>>(pairs: Vec<(K, Json)>) -> Json {
    Json::Obj(
        pairs
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

impl Json {
    /// 字符串值。
    pub fn s(value: impl Into<String>) -> Json {
        Json::Str(value.into())
    }

    /// 取对象字段。
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// 取对象字段（数值）。
    pub fn get_f64(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(Json::as_f64)
    }

    /// 取对象字段（字符串）。
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Json::as_str)
    }

    /// 取对象字段（数组）。
    pub fn get_arr(&self, key: &str) -> Option<&Vec<Json>> {
        self.get(key).and_then(Json::as_arr)
    }

    /// 当 f64 读。
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(value) => Some(*value),
            _ => None,
        }
    }

    /// 当 &str 读。
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(value) => Some(value.as_str()),
            _ => None,
        }
    }

    /// 当 bool 读。
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// 当数组读。
    pub fn as_arr(&self) -> Option<&Vec<Json>> {
        match self {
            Json::Arr(items) => Some(items),
            _ => None,
        }
    }

    /// 当对象读。
    pub fn as_obj(&self) -> Option<&Vec<(String, Json)>> {
        match self {
            Json::Obj(pairs) => Some(pairs),
            _ => None,
        }
    }

    /// 解析一段 JSON 文本。
    pub fn parse(text: &str) -> Result<Json, JsonError> {
        let bytes = text.as_bytes();
        let mut parser = Parser {
            bytes,
            pos: 0,
            depth: 0,
        };
        parser.skip_ws();
        let value = parser.value()?;
        parser.skip_ws();
        if parser.pos != bytes.len() {
            return Err(parser.error("文档结束后还有多余内容"));
        }
        Ok(value)
    }

    /// 紧凑序列化（一行）。
    pub fn to_compact(&self) -> String {
        let mut out = String::new();
        self.write_compact(&mut out);
        out
    }

    /// 缩进序列化（indent 个空格一级）。
    pub fn to_pretty(&self, indent: usize) -> String {
        let mut out = String::new();
        self.write_pretty(&mut out, indent, 0);
        out
    }

    fn write_compact(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(true) => out.push_str("true"),
            Json::Bool(false) => out.push_str("false"),
            Json::Num(value) => write_number(out, *value),
            Json::Str(value) => write_string(out, value),
            Json::Arr(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.write_compact(out);
                }
                out.push(']');
            }
            Json::Obj(pairs) => {
                out.push('{');
                for (index, (key, value)) in pairs.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_string(out, key);
                    out.push(':');
                    value.write_compact(out);
                }
                out.push('}');
            }
        }
    }

    fn write_pretty(&self, out: &mut String, indent: usize, level: usize) {
        match self {
            Json::Arr(items) if !items.is_empty() => {
                out.push_str("[\n");
                for (index, item) in items.iter().enumerate() {
                    push_indent(out, indent, level + 1);
                    item.write_pretty(out, indent, level + 1);
                    if index + 1 < items.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                push_indent(out, indent, level);
                out.push(']');
            }
            Json::Obj(pairs) if !pairs.is_empty() => {
                out.push_str("{\n");
                for (index, (key, value)) in pairs.iter().enumerate() {
                    push_indent(out, indent, level + 1);
                    write_string(out, key);
                    out.push_str(": ");
                    value.write_pretty(out, indent, level + 1);
                    if index + 1 < pairs.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                push_indent(out, indent, level);
                out.push('}');
            }
            other => other.write_compact(out),
        }
    }
}

fn push_indent(out: &mut String, indent: usize, level: usize) {
    for _ in 0..indent * level {
        out.push(' ');
    }
}

fn write_number(out: &mut String, value: f64) {
    if value.is_finite() {
        // Rust 的 f64 显示是「最短可往返」形式，且整数会写成 "3"（合法 JSON 数字）。
        let text = format!("{value}");
        out.push_str(&text);
    } else {
        // JSON 没有 NaN/Infinity；写成 null 而不是伪造数字（调用方应保证不出现）。
        out.push_str("null");
    }
}

fn write_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

const MAX_DEPTH: usize = 64;

impl Parser<'_> {
    fn error(&self, message: &str) -> JsonError {
        JsonError {
            offset: self.pos,
            message: message.to_string(),
        }
    }

    fn skip_ws(&mut self) {
        while let Some(byte) = self.bytes.get(self.pos) {
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, byte: u8) -> Result<(), JsonError> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.error(&format!("期望 '{}'", byte as char)))
        }
    }

    fn value(&mut self) -> Result<Json, JsonError> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error("嵌套过深"));
        }
        match self.peek().ok_or_else(|| self.error("输入意外结束"))? {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Ok(Json::Str(self.string()?)),
            b't' => {
                self.literal("true")?;
                Ok(Json::Bool(true))
            }
            b'f' => {
                self.literal("false")?;
                Ok(Json::Bool(false))
            }
            b'n' => {
                self.literal("null")?;
                Ok(Json::Null)
            }
            _ => self.number(),
        }
    }

    fn literal(&mut self, text: &str) -> Result<(), JsonError> {
        if self.bytes[self.pos..].starts_with(text.as_bytes()) {
            self.pos += text.len();
            Ok(())
        } else {
            Err(self.error(&format!("期望字面量 {text}")))
        }
    }

    fn object(&mut self) -> Result<Json, JsonError> {
        self.expect(b'{')?;
        self.depth += 1;
        let mut pairs = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Json::Obj(pairs));
        }
        loop {
            self.skip_ws();
            let key = self.string()?;
            self.skip_ws();
            self.expect(b':')?;
            self.skip_ws();
            let value = self.value()?;
            pairs.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(self.error("对象里期望 ',' 或 '}'")),
            }
        }
        self.depth -= 1;
        Ok(Json::Obj(pairs))
    }

    fn array(&mut self) -> Result<Json, JsonError> {
        self.expect(b'[')?;
        self.depth += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Json::Arr(items));
        }
        loop {
            self.skip_ws();
            items.push(self.value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(self.error("数组里期望 ',' 或 ']'")),
            }
        }
        self.depth -= 1;
        Ok(Json::Arr(items))
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let byte = self.peek().ok_or_else(|| self.error("字符串未闭合"))?;
            match byte {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| self.error("转义未完成"))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.hex4()?;
                            // 代理对：只有高位/低位成对才拼成完整码点，否则用替换字符。
                            if (0xD800..0xDC00).contains(&code) {
                                if self.bytes[self.pos..].starts_with(b"\\u") {
                                    self.pos += 2;
                                    let low = self.hex4()?;
                                    if (0xDC00..0xE000).contains(&low) {
                                        let c = 0x1_0000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                        out.push(char::from_u32(c).unwrap_or('\u{fffd}'));
                                    } else {
                                        out.push('\u{fffd}');
                                        out.push(char::from_u32(low).unwrap_or('\u{fffd}'));
                                    }
                                } else {
                                    out.push('\u{fffd}');
                                }
                            } else {
                                out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                            }
                        }
                        other => {
                            return Err(self.error(&format!("非法转义 \\{}", other as char)));
                        }
                    }
                }
                b if b < 0x20 => return Err(self.error("字符串里有未转义控制字符")),
                _ => {
                    // 直接按 UTF-8 复制一个字符（多字节序列整体前进）。
                    let rest = std::str::from_utf8(&self.bytes[self.pos..])
                        .map_err(|_| self.error("非法 UTF-8"))?;
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or_else(|| self.error("字符串未闭合"))?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, JsonError> {
        if self.pos + 4 > self.bytes.len() {
            return Err(self.error("\\u 转义不完整"));
        }
        let mut value = 0u32;
        for index in 0..4 {
            let byte = self.bytes[self.pos + index];
            let digit = match byte {
                b'0'..=b'9' => (byte - b'0') as u32,
                b'a'..=b'f' => (byte - b'a' + 10) as u32,
                b'A'..=b'F' => (byte - b'A' + 10) as u32,
                _ => return Err(self.error("\\u 里有非十六进制字符")),
            };
            value = value * 16 + digit;
        }
        self.pos += 4;
        Ok(value)
    }

    fn number(&mut self) -> Result<Json, JsonError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        // 前导零（"01"）不是合法 JSON 数字：拒绝，避免把宽松输入当成数据。
        if self.peek() == Some(b'0') {
            self.pos += 1;
            if matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("数字不能有前导零"));
            }
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if self.pos == start {
            return Err(self.error("期望一个值"));
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| self.error("数字不是 UTF-8"))?;
        text.parse::<f64>()
            .map(Json::Num)
            .map_err(|_| self.error("数字格式非法"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cuemix_like_snapshot() {
        let text = r#"{"values": {"kSampleRate": 48000, "kMuteEnable": 1, "k48V": 0},
                       "unit": "pct", "ok": true, "name": "MOTU \u4e2d\u6587"}"#;
        let value = Json::parse(text).expect("parse");
        let values = value.get("values").expect("values");
        assert_eq!(values.get_f64("kSampleRate"), Some(48000.0));
        assert_eq!(values.get_f64("kMuteEnable"), Some(1.0));
        assert_eq!(value.get("unit").and_then(Json::as_str), Some("pct"));
        assert_eq!(value.get("ok").and_then(Json::as_bool), Some(true));
        assert_eq!(value.get("name").and_then(Json::as_str), Some("MOTU 中文"));
    }

    #[test]
    fn round_trips_through_compact_and_pretty() {
        let value = obj(vec![
            ("a", Json::Num(1.5)),
            (
                "b",
                Json::Arr(vec![Json::s("x"), Json::Null, Json::Bool(false)]),
            ),
            ("c", obj(vec![("d", Json::Num(-2.0))])),
        ]);
        let compact = value.to_compact();
        assert_eq!(Json::parse(&compact).expect("compact"), value);
        let pretty = value.to_pretty(2);
        assert_eq!(Json::parse(&pretty).expect("pretty"), value);
        assert!(pretty.contains("\n  \"a\": 1.5"));
    }

    #[test]
    fn escapes_and_control_chars_round_trip() {
        let value = Json::s("quote\" backslash\\ newline\n tab\t");
        let text = value.to_compact();
        assert!(text.starts_with('"') && text.ends_with('"'));
        assert_eq!(Json::parse(&text).expect("parse"), value);
        // 控制字符必须写成 \u00XX，不能直接塞进 JSON
        let control = Json::s("\u{1}");
        assert_eq!(control.to_compact(), "\"\\u0001\"");
        assert_eq!(Json::parse(&control.to_compact()).expect("parse"), control);
    }

    #[test]
    fn rejects_malformed_input() {
        for bad in [
            "",
            "{",
            "{\"a\":}",
            "{\"a\": 1,}",
            "[1,]",
            "{\"a\" 1}",
            "nul",
            "true false",
            "\"unterminated",
            "01",
            "\\",
        ] {
            assert!(Json::parse(bad).is_err(), "应当拒绝非法 JSON: {bad:?}");
        }
    }

    #[test]
    fn rejects_deep_nesting_instead_of_overflowing_the_stack() {
        let deep = "[".repeat(200) + &"]".repeat(200);
        let error = Json::parse(&deep).expect_err("must reject");
        assert!(error.message.contains("嵌套过深"), "{error}");
    }

    #[test]
    fn non_finite_numbers_become_null() {
        assert_eq!(Json::Num(f64::NAN).to_compact(), "null");
        assert_eq!(Json::Num(f64::INFINITY).to_compact(), "null");
    }
}
