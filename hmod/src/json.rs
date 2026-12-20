//! Zero-dependency strict JSON object parser for density function configs.
//!
//! Extracts top-level string fields while validating and skipping any other
//! valid JSON values (numbers, booleans, null, nested arrays/objects).

use std::collections::BTreeMap;

/// Parse a JSON object and return all top-level fields whose values are strings.
pub fn parse_object_strings(input: &str) -> Result<BTreeMap<String, String>, String> {
    let mut parser = Parser::new(input);
    parser.skip_ws();
    parser.expect_byte(b'{')?;
    parser.skip_ws();

    let mut fields = BTreeMap::new();
    if parser.peek() == Some(b'}') {
        parser.pos += 1;
        parser.skip_ws();
        parser.expect_eof()?;
        return Ok(fields);
    }

    loop {
        parser.skip_ws();
        let key = parser.parse_string()?;
        parser.skip_ws();
        parser.expect_byte(b':')?;
        parser.skip_ws();
        if parser.peek() == Some(b'"') {
            let value = parser.parse_string()?;
            fields.insert(key, value);
        } else {
            parser.skip_value(0)?;
        }
        parser.skip_ws();
        match parser.peek() {
            Some(b',') => {
                parser.pos += 1;
            }
            Some(b'}') => {
                parser.pos += 1;
                break;
            }
            _ => {
                return Err(format!("JSON: expected ',' or '}}' at byte {}", parser.pos));
            }
        }
    }

    parser.skip_ws();
    parser.expect_eof()?;
    Ok(fields)
}

const MAX_DEPTH: usize = 64;

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            _ => Err(format!(
                "JSON: expected '{}' at byte {}",
                expected as char, self.pos
            )),
        }
    }

    fn expect_eof(&self) -> Result<(), String> {
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err(format!("JSON: trailing data at byte {}", self.pos))
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self
                        .peek()
                        .ok_or_else(|| "JSON: unexpected EOF in escape".to_string())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                // UTF-16 surrogate pair
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(format!(
                                        "JSON: missing low surrogate at byte {}",
                                        self.pos
                                    ));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(format!(
                                        "JSON: invalid low surrogate at byte {}",
                                        self.pos
                                    ));
                                }
                                let cp = 0x10000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                let ch = char::from_u32(cp)
                                    .ok_or_else(|| "JSON: invalid unicode scalar".to_string())?;
                                out.push(ch);
                            } else {
                                let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
                                    format!("JSON: invalid unicode escape at byte {}", self.pos)
                                })?;
                                out.push(ch);
                            }
                        }
                        _ => {
                            return Err(format!(
                                "JSON: invalid escape '\\{}' at byte {}",
                                esc as char, self.pos
                            ));
                        }
                    }
                }
                0x00..=0x1F => {
                    return Err(format!(
                        "JSON: unescaped control byte 0x{b:02x} at byte {}",
                        self.pos
                    ));
                }
                _ => {
                    // Valid UTF-8 slice because `input` is `&str` and ASCII delimiters split cleanly.
                    let start = self.pos;
                    while self.pos < self.bytes.len()
                        && !matches!(self.bytes[self.pos], b'"' | b'\\' | 0x00..=0x1F)
                    {
                        self.pos += 1;
                    }
                    let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| "JSON: invalid UTF-8".to_string())?;
                    out.push_str(slice);
                }
            }
        }
        Err("JSON: unterminated string".to_string())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("JSON: truncated \\uXXXX escape".to_string());
        }
        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "JSON: invalid \\uXXXX".to_string())?;
        self.pos += 4;
        u16::from_str_radix(hex, 16).map_err(|_| format!("JSON: invalid hex escape '\\u{hex}'"))
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("JSON: nesting too deep".to_string());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b'{') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_ws();
                    let _ = self.parse_string()?;
                    self.skip_ws();
                    self.expect_byte(b':')?;
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(format!("JSON: invalid object at byte {}", self.pos)),
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(format!("JSON: invalid array at byte {}", self.pos)),
                    }
                }
            }
            Some(b't') => self.expect_literal(b"true"),
            Some(b'f') => self.expect_literal(b"false"),
            Some(b'n') => self.expect_literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.skip_number(),
            _ => Err(format!("JSON: unexpected token at byte {}", self.pos)),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("JSON: invalid literal at byte {}", self.pos))
        }
    }

    fn skip_number(&mut self) -> Result<(), String> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("JSON: invalid number at byte {}", self.pos)),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("JSON: invalid fraction at byte {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("JSON: invalid exponent at byte {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_object_strings;

    #[test]
    fn parses_fields_and_skips_non_strings() {
        let json = r#"{
            "type": "litospherity:field",
            "field": "continents",
            "mode": "gameplay",
            "version": "v1-dev-w",
            "extra_num": -12.5e2,
            "extra_bool": true,
            "extra_null": null,
            "extra_arr": [1, {"nested": "ignored"}, false],
            "escaped": "a\"b\\c\u002F"
        }"#;
        let map = parse_object_strings(json).unwrap();
        assert_eq!(
            map.get("type").map(String::as_str),
            Some("litospherity:field")
        );
        assert_eq!(map.get("field").map(String::as_str), Some("continents"));
        assert_eq!(map.get("mode").map(String::as_str), Some("gameplay"));
        assert_eq!(map.get("version").map(String::as_str), Some("v1-dev-w"));
        assert_eq!(map.get("escaped").map(String::as_str), Some("a\"b\\c/"));
        assert!(!map.contains_key("extra_num"));
    }

    #[test]
    fn rejects_invalid_json() {
        assert!(parse_object_strings("[]").is_err());
        assert!(parse_object_strings("{\"a\": \"b\",}").is_err());
        assert!(parse_object_strings("{\"a\": 1} trailing").is_err());
        assert!(parse_object_strings("{\"a\": \"unterminated").is_err());
    }
}
