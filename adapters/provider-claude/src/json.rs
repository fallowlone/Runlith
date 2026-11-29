//! Minimal bounded JSON parser for Claude CLI result objects
//! (TASK-0046, G5).
//!
//! The repository carries no `serde` dependency (and the task forbids new
//! dependencies without evidence), so the adapter parses the small,
//! known-shape `--output-format json` result with a purpose-built
//! recursive-descent parser instead of a general data-binding framework.
//!
//! Contract: total, non-panicking, forward-compatible. Unknown fields are
//! preserved in the value tree and ignored by field extractors; malformed
//! input returns a typed error (never a panic, never partial trust).
//! Depth is capped (32), input size is capped by the caller (capture
//! bound), and invalid `\u` escapes decode lossily to U+FFFD rather than
//! failing the whole document.

/// Maximum object/array nesting depth.
const MAX_DEPTH: usize = 32;

/// A JSON value. Objects keep insertion order as pairs (no hashing
/// needed for a handful of known fields).
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    /// JSON null.
    Null,
    /// JSON boolean.
    Bool(bool),
    /// Exact whole-number value, when representable.
    Num(Option<i128>),
    /// JSON string (unescaped).
    Str(String),
    /// JSON array.
    Arr(Vec<Json>),
    /// JSON object.
    Obj(Vec<(String, Json)>),
}

impl Json {
    /// Looks up `key` in an object. `None` for non-objects and absent keys.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Borrows the string value, if this is one.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Reads the boolean value, if this is one.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Reads an unsigned integer value, if this is a finite non-negative
    /// whole number that fits. Token counts arrive as plain integers.
    #[must_use]
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Num(Some(n)) => u64::try_from(*n).ok(),
            _ => None,
        }
    }

    /// Reads a signed integer value when it is finite, integral, and fits.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Num(Some(n)) => i64::try_from(*n).ok(),
            _ => None,
        }
    }

    /// Borrows an array value.
    #[must_use]
    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Self::Arr(values) => Some(values),
            _ => None,
        }
    }

    /// Borrows an object value as insertion-ordered key/value pairs.
    #[must_use]
    pub fn as_object(&self) -> Option<&[(String, Json)]> {
        match self {
            Self::Obj(values) => Some(values),
            _ => None,
        }
    }
}

/// Parser failure: input is not usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonError(String);

impl JsonError {
    fn at(message: impl Into<String>, position: usize) -> Self {
        Self(format!("{} at byte {position}", message.into()))
    }
}

impl std::fmt::Display for JsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid JSON: {}", self.0)
    }
}

impl std::error::Error for JsonError {}

/// Parses one complete JSON document. Trailing garbage after the first
/// value is an error (a result object must be exactly one value).
pub fn parse_json(input: &str) -> Result<Json, JsonError> {
    let mut parser = Parser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    let value = parser.value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(JsonError::at("trailing data after JSON value", parser.pos));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn value(&mut self, depth: usize) -> Result<Json, JsonError> {
        if depth > MAX_DEPTH {
            return Err(JsonError::at("nesting exceeds bound", self.pos));
        }
        match self.peek() {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => Ok(Json::Str(self.string()?)),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'n') => self.literal("null", Json::Null),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            _ => Err(JsonError::at("unexpected character", self.pos)),
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Result<Json, JsonError> {
        if self.bytes[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(value)
        } else {
            Err(JsonError::at("invalid literal", self.pos))
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, JsonError> {
        self.pos += 1; // '{'
        let mut pairs = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Obj(pairs));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(JsonError::at("object key must be a string", self.pos));
            }
            let key = self.string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(JsonError::at("object key without ':'", self.pos));
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.value(depth + 1)?;
            pairs.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Obj(pairs));
                }
                _ => return Err(JsonError::at("expected ',' or '}'", self.pos)),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, JsonError> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Arr(items));
        }
        loop {
            self.skip_ws();
            items.push(self.value(depth + 1)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Arr(items));
                }
                _ => return Err(JsonError::at("expected ',' or ']'", self.pos)),
            }
        }
    }

    fn number(&mut self) -> Result<Json, JsonError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let int_start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == int_start {
            return Err(JsonError::at("invalid number", start));
        }
        if self.bytes[int_start] == b'0' && self.pos - int_start > 1 {
            return Err(JsonError::at("leading zeros are not valid JSON", start));
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err(JsonError::at("invalid number fraction", start));
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err(JsonError::at("invalid number exponent", start));
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| JsonError::at("invalid number encoding", start))?;
        Ok(Json::Num(exact_integer(text)))
    }

    fn string(&mut self) -> Result<String, JsonError> {
        debug_assert_eq!(self.peek(), Some(b'"'));
        self.pos += 1;
        let mut out = String::new();
        loop {
            let byte = match self.bytes.get(self.pos) {
                Some(b) => *b,
                None => return Err(JsonError::at("unterminated string", self.pos)),
            };
            match byte {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    self.escape_into(&mut out)?;
                }
                0x00..=0x1F => {
                    return Err(JsonError::at("unescaped control character", self.pos));
                }
                _ => {
                    // Copy one full UTF-8 sequence through verbatim,
                    // decoding only its own bytes (TASK-0049 H2:
                    // validating the whole remaining input per char is
                    // quadratic — 512 KiB of two-byte text took ~45 s).
                    let ch = decode_first_char(&self.bytes[self.pos..])
                        .ok_or_else(|| JsonError::at("invalid UTF-8 in string", self.pos))?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn escape_into(&mut self, out: &mut String) -> Result<(), JsonError> {
        let byte = self
            .bytes
            .get(self.pos)
            .copied()
            .ok_or_else(|| JsonError::at("unterminated escape", self.pos))?;
        self.pos += 1;
        match byte {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\u{0008}'),
            b'f' => out.push('\u{000C}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let high = self.hex4()?;
                if (0xD800..0xDC00).contains(&high) {
                    // Surrogate pair: must be followed by a low surrogate.
                    if self.bytes.get(self.pos) == Some(&b'\\')
                        && self.bytes.get(self.pos + 1) == Some(&b'u')
                    {
                        let next_escape = self.pos;
                        self.pos += 2;
                        let low = self.hex4()?;
                        if (0xDC00..0xE000).contains(&low) {
                            let scalar = 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
                            out.push(char::from_u32(scalar).unwrap_or('\u{FFFD}'));
                        } else {
                            self.pos = next_escape;
                            out.push('\u{FFFD}');
                        }
                    } else {
                        out.push('\u{FFFD}');
                    }
                } else if (0xDC00..0xE000).contains(&high) {
                    out.push('\u{FFFD}');
                } else {
                    out.push(char::from_u32(high).unwrap_or('\u{FFFD}'));
                }
            }
            _ => return Err(JsonError::at("invalid escape", self.pos)),
        }
        Ok(())
    }

    fn hex4(&mut self) -> Result<u32, JsonError> {
        if self.pos + 4 > self.bytes.len() {
            return Err(JsonError::at("truncated \\u escape", self.pos));
        }
        let text = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| JsonError::at("invalid \\u escape", self.pos))?;
        if !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(JsonError::at("invalid \\u escape", self.pos));
        }
        let value = u32::from_str_radix(text, 16)
            .map_err(|_| JsonError::at("invalid \\u escape", self.pos))?;
        self.pos += 4;
        Ok(value)
    }
}

fn exact_integer(text: &str) -> Option<i128> {
    let (negative, text) = match text.strip_prefix('-') {
        Some(magnitude) => (true, magnitude),
        None => (false, text),
    };
    let (coefficient, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let (whole, fraction) = coefficient.split_once('.').unwrap_or((coefficient, ""));
    let digits = whole.bytes().chain(fraction.bytes());
    let leading_zeroes = digits.clone().take_while(|digit| *digit == b'0').count();
    let digit_count = whole.len() + fraction.len();
    if leading_zeroes == digit_count {
        return Some(0);
    }
    let exponent = exponent.parse::<i64>().ok()?;
    let retained = i64::try_from(whole.len()).ok()?.checked_add(exponent)?;
    let significant = usize::try_from(retained)
        .ok()?
        .checked_sub(leading_zeroes)?;
    if !(1..=20).contains(&significant) {
        return None;
    }
    let mut digits = digits.skip(leading_zeroes);
    let mut magnitude = 0_i128;
    for _ in 0..significant {
        magnitude = magnitude * 10 + i128::from(digits.next().unwrap_or(b'0') - b'0');
    }
    if digits.any(|digit| digit != b'0') {
        return None;
    }
    Some(if negative { -magnitude } else { magnitude })
}

/// Decodes the single UTF-8 char at the start of `bytes` without
/// validating the rest. `None` for an empty slice, a truncated sequence,
/// or bytes that start no valid char (lone continuations, overlong
/// `C0/C1`, out-of-range `F5+`; overlong/surrogate shapes inside the
/// length classes are still rejected by the slice validation).
/// Constant-time (at most the 4 bytes of one char), so long strings
/// scan linearly. Accept/reject behavior matches whole-rest validation:
/// invalid bytes are always an error, only reported when reached.
fn decode_first_char(bytes: &[u8]) -> Option<char> {
    let first = *bytes.first()?;
    let len = match first {
        0x00..=0x7F => 1,
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return None,
    };
    let slice = bytes.get(..len)?;
    std::str::from_utf8(slice).ok()?.chars().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_result_shaped_objects_with_unknown_fields_ignored() {
        let doc = r#"{"type":"result","subtype":"success","is_error":false,
            "result":"did it","session_id":"abc","usage":{"input_tokens":12,"output_tokens":34},
            "future_field":{"nested":[1,2,{"x":null}]},"total_cost_usd":0.001}"#;
        let json = parse_json(doc).unwrap();
        assert_eq!(json.get("type").and_then(|v| v.as_str()), Some("result"));
        assert_eq!(json.get("is_error").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(json.get("result").and_then(|v| v.as_str()), Some("did it"));
        let usage = json.get("usage").unwrap();
        assert_eq!(usage.get("input_tokens").and_then(|v| v.as_u64()), Some(12));
        assert_eq!(
            usage.get("output_tokens").and_then(|v| v.as_u64()),
            Some(34)
        );
        // Unknown future fields parse but are simply never queried.
        assert!(json.get("future_field").is_some());
    }

    #[test]
    fn rejects_malformed_documents_explicitly() {
        for bad in [
            "",
            "   ",
            "{",
            "{\"a\":}",
            "{\"a\":1,}",
            "[1,]",
            "{\"a\" 1}",
            "garbage",
            "{\"a\":\"unterminated}",
            "{\"a\":\"bad \\x escape\"}",
            r#""\u+041""#,
            "{\"a\":01}",
            "{\"a\":1} trailing",
            "{\"a\":\"ctrl\x01char\"}",
        ] {
            assert!(parse_json(bad).is_err(), "{bad:?} must not parse");
        }
    }

    #[test]
    fn string_escapes_decode_including_surrogate_pairs() {
        let json = parse_json(r#"{"a":"x\ny\t\u0041\ud83d\ude00\ud800"}"#).unwrap();
        assert_eq!(json.get("a").and_then(|v| v.as_str()), Some("x\ny\tA😀�"));
    }

    #[test]
    fn unpaired_high_surrogate_preserves_the_following_unicode_escape() {
        for (input, expected) in [
            (r#""\ud800\u0041""#, "\u{FFFD}A"),
            (r#""\ud800\ud83d\ude00""#, "\u{FFFD}\u{1F600}"),
        ] {
            assert_eq!(parse_json(input).unwrap().as_str(), Some(expected));
        }
    }

    #[test]
    fn depth_is_bounded() {
        let deep = "[".repeat(40) + &"]".repeat(40);
        assert!(parse_json(&deep).is_err());
        let shallow = "[".repeat(8) + &"]".repeat(8);
        assert!(parse_json(&shallow).is_ok());
    }

    #[test]
    fn numbers_classify_for_token_counts() {
        let json = parse_json(r#"{"int":12,"neg":-1,"frac":1.5,"exp":1e3,"big":1e30}"#).unwrap();
        assert_eq!(json.get("int").and_then(|v| v.as_u64()), Some(12));
        assert_eq!(json.get("neg").and_then(|v| v.as_u64()), None);
        assert_eq!(json.get("frac").and_then(|v| v.as_u64()), None);
        assert_eq!(json.get("exp").and_then(|v| v.as_u64()), Some(1000));
        assert_eq!(json.get("big").and_then(|v| v.as_u64()), None);
    }

    #[test]
    fn integer_accessors_preserve_precision_and_refuse_overflow() {
        let unsigned = |text| parse_json(text).unwrap().as_u64();
        assert_eq!(unsigned("18446744073709551615"), Some(u64::MAX));
        assert_eq!(unsigned("18446744073709551616"), None);
        assert_eq!(unsigned("9007199254740993"), Some(9_007_199_254_740_993));
        assert_eq!(
            unsigned("9.007199254740993e15"),
            Some(9_007_199_254_740_993)
        );
        assert_eq!(unsigned("9007199254740993.1"), None);
        assert_eq!(
            unsigned("90071992547409930e-1"),
            Some(9_007_199_254_740_993)
        );
        assert_eq!(unsigned("1e-1000"), None);
        let signed = |text| parse_json(text).unwrap().as_i64();
        assert_eq!(signed("9223372036854775807"), Some(i64::MAX));
        assert_eq!(signed("9223372036854775808"), None);
        assert_eq!(signed("-9223372036854775808"), Some(i64::MIN));
        assert_eq!(signed("-9223372036854775809"), None);
    }

    #[test]
    fn unicode_passthrough_and_empty_shapes() {
        let json = parse_json(r#"{"emoji":"héllo 😀","empty_obj":{},"empty_arr":[]}"#).unwrap();
        assert_eq!(json.get("emoji").and_then(|v| v.as_str()), Some("héllo 😀"));
    }

    #[test]
    fn first_char_decoder_covers_all_widths_and_rejects_bad_lead_bytes() {
        // Structural unit test for the linear-scan decoder: valid
        // 1/2/3/4-byte heads decode, truncated sequences and bad lead
        // bytes fail. (Unreachable through `parse_json(&str)`, whose
        // input is always valid UTF-8 — this pins the helper itself.)
        assert_eq!(decode_first_char(b"abc"), Some('a'));
        assert_eq!(decode_first_char("é".as_bytes()), Some('é'));
        assert_eq!(decode_first_char("€".as_bytes()), Some('€'));
        assert_eq!(decode_first_char("😀".as_bytes()), Some('😀'));
        assert_eq!(decode_first_char(b""), None);
        assert_eq!(decode_first_char(&[0xE2]), None);
        assert_eq!(decode_first_char(&[0xE2, 0x82]), None);
        assert_eq!(decode_first_char(&[0x80]), None);
        assert_eq!(decode_first_char(&[0xC0, 0xAF]), None);
        assert_eq!(decode_first_char(&[0xF5, 0x80, 0x80, 0x80]), None);
        assert_eq!(decode_first_char(&[0xFF]), None);
    }

    #[test]
    fn long_strings_scan_linearly() {
        // Regression guard for the quadratic string scan (TASK-0049 H2:
        // 512 KiB of two-byte text took ~45 s before the fix). The bound
        // is deliberately generous (orders of magnitude above the fixed
        // cost, well below the quadratic cost) — it guards the
        // complexity, it does not benchmark the machine.
        let two_byte = "é".repeat(256 * 1024);
        let doc = format!("{{\"big\":\"{two_byte}\"}}");
        let before = std::time::Instant::now();
        let json = parse_json(&doc).expect("large two-byte string must parse");
        let elapsed = before.elapsed();
        assert_eq!(
            json.get("big").and_then(|v| v.as_str()),
            Some(two_byte.as_str())
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "512 KiB two-byte string must parse in linear time, took {elapsed:?}"
        );

        let ascii = "x".repeat(1024 * 1024);
        let doc = format!("{{\"big\":\"{ascii}\"}}");
        let before = std::time::Instant::now();
        let json = parse_json(&doc).expect("1 MiB ascii string must parse");
        let elapsed = before.elapsed();
        assert_eq!(
            json.get("big").and_then(|v| v.as_str()),
            Some(ascii.as_str())
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "1 MiB ascii string must parse in linear time, took {elapsed:?}"
        );
    }
}
