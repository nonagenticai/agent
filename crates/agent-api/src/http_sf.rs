//! RFC 8941 Structured Field Values — the subset the site channel needs (port of the
//! `structured-headers` library chat-bridge used): dictionaries, inner lists, items, parameters and
//! their serialization for RFC 9421 signature bases. The parser keeps member/parameter order and
//! refuses duplicate names (the strict reading `http-message-sig` applies to Signature fields).
//!
//! Values are a small tagged enum instead of `serde_json` because RFC 8941 distinguishes tokens from
//! strings, integers from decimals and byte sequences from base64 strings; signature verification
//! re-serializes what it parsed, so that distinction is load-bearing.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

#[derive(Debug, Clone, PartialEq)]
pub enum Bare {
    Integer(i64),
    Decimal(f64),
    String(String),
    Token(String),
    Bytes(Vec<u8>),
    Bool(bool),
    Date(i64),
    Display(String),
}

impl Bare {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Bare::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Bare::Integer(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Bare::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Bare::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub value: Bare,
    pub params: Vec<(String, Bare)>,
}

impl Item {
    pub fn new(value: Bare) -> Self {
        Self {
            value,
            params: Vec::new(),
        }
    }

    pub fn param(&self, name: &str) -> Option<&Bare> {
        self.params.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Member {
    Item(Item),
    InnerList {
        items: Vec<Item>,
        params: Vec<(String, Bare)>,
    },
}

impl Member {
    pub fn value(&self) -> Option<&Bare> {
        match self {
            Member::Item(item) => Some(&item.value),
            Member::InnerList { .. } => None,
        }
    }

    pub fn params(&self) -> &[(String, Bare)] {
        match self {
            Member::Item(item) => &item.params,
            Member::InnerList { params, .. } => params,
        }
    }

    pub fn param(&self, name: &str) -> Option<&Bare> {
        self.params()
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Dictionary(pub Vec<(String, Member)>);

impl Dictionary {
    pub fn get(&self, name: &str) -> Option<&Member> {
        self.0.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    pub fn iter(&self) -> impl Iterator<Item = &(String, Member)> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input: input.as_bytes(),
            pos: 0,
        }
    }

    fn eof(&self) -> bool {
        self.pos >= self.input.len()
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn expect(&mut self, c: u8) -> Result<(), String> {
        if self.peek() == Some(c) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("expected '{}' at offset {}", c as char, self.pos))
        }
    }

    fn skip_ws(&mut self) {
        while self.peek() == Some(b' ') {
            self.pos += 1;
        }
    }

    fn skip_ows(&mut self) {
        while matches!(self.peek(), Some(b' ') | Some(b'\t')) {
            self.pos += 1;
        }
    }

    fn check_trail(&mut self) -> Result<(), String> {
        self.skip_ws();
        if self.eof() {
            Ok(())
        } else {
            Err(format!("unexpected characters at offset {}", self.pos))
        }
    }

    fn parse_dictionary(&mut self) -> Result<Dictionary, String> {
        self.skip_ws();
        let mut out = Dictionary::default();
        while !self.eof() {
            let key = self.parse_key()?;
            if out.get(&key).is_some() {
                return Err(format!("duplicate dictionary key {key}"));
            }
            let member = if self.peek() == Some(b'=') {
                self.pos += 1;
                self.parse_item_or_inner_list()?
            } else {
                Member::Item(Item {
                    value: Bare::Bool(true),
                    params: self.parse_parameters()?,
                })
            };
            out.0.push((key, member));
            self.skip_ows();
            if self.eof() {
                return Ok(out);
            }
            self.expect(b',')?;
            self.skip_ows();
            if self.eof() {
                return Err("dictionary contained a trailing comma".into());
            }
        }
        Ok(out)
    }

    fn parse_item_or_inner_list(&mut self) -> Result<Member, String> {
        if self.peek() == Some(b'(') {
            self.parse_inner_list()
        } else {
            Ok(Member::Item(self.parse_item(false)?))
        }
    }

    fn parse_inner_list(&mut self) -> Result<Member, String> {
        self.expect(b'(')?;
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b')') {
                self.pos += 1;
                let params = self.parse_parameters()?;
                return Ok(Member::InnerList { items, params });
            }
            if self.eof() {
                return Err("unterminated inner list".into());
            }
            items.push(self.parse_item(false)?);
            if !matches!(self.peek(), Some(b' ') | Some(b')')) {
                return Err(format!(
                    "expected whitespace or ) after inner-list item at offset {}",
                    self.pos
                ));
            }
        }
    }

    fn parse_item(&mut self, standalone: bool) -> Result<Item, String> {
        if standalone {
            self.skip_ws();
        }
        let value = self.parse_bare()?;
        let params = self.parse_parameters()?;
        if standalone {
            self.check_trail()?;
        }
        Ok(Item { value, params })
    }

    fn parse_bare(&mut self) -> Result<Bare, String> {
        let Some(c) = self.peek() else {
            return Err("unexpected end of input".into());
        };
        match c {
            b'-' | b'0'..=b'9' => self.parse_number(),
            b'"' => self.parse_string(),
            b'A'..=b'Z' | b'a'..=b'z' | b'*' => self.parse_token(),
            b':' => self.parse_bytes(),
            b'?' => self.parse_bool(),
            b'@' => self.parse_date(),
            b'%' => self.parse_display_string(),
            _ => Err(format!("unexpected input at offset {}", self.pos)),
        }
    }

    fn parse_parameters(&mut self) -> Result<Vec<(String, Bare)>, String> {
        let mut out: Vec<(String, Bare)> = Vec::new();
        while self.peek() == Some(b';') {
            self.pos += 1;
            self.skip_ws();
            let key = self.parse_key()?;
            if out.iter().any(|(k, _)| *k == key) {
                return Err(format!("duplicate parameter {key}"));
            }
            let value = if self.peek() == Some(b'=') {
                self.pos += 1;
                self.parse_bare()?
            } else {
                Bare::Bool(true)
            };
            out.push((key, value));
        }
        Ok(out)
    }

    fn parse_key(&mut self) -> Result<String, String> {
        let Some(first) = self.peek() else {
            return Err("expected a key".into());
        };
        if !(first.is_ascii_lowercase() || first == b'*') {
            return Err(format!("invalid key start at offset {}", self.pos));
        }
        let mut s = String::new();
        while let Some(b) = self.peek() {
            if b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(b, b'_' | b'-' | b'.' | b'*')
            {
                s.push(b as char);
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(s)
    }

    fn parse_number(&mut self) -> Result<Bare, String> {
        let start = self.pos;
        let mut negative = false;
        if self.peek() == Some(b'-') {
            negative = true;
            self.pos += 1;
        }
        let digits_start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.pos == digits_start {
            return Err(format!("expected a digit at offset {}", self.pos));
        }
        let mut is_decimal = false;
        if self.peek() == Some(b'.') {
            is_decimal = true;
            self.pos += 1;
            let frac_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            let frac_len = self.pos - frac_start;
            if frac_len == 0 {
                return Err("decimal cannot end on a period".into());
            }
            if frac_len > 3 {
                return Err("decimal has more than 3 fractional digits".into());
            }
        }
        let text = std::str::from_utf8(&self.input[start..self.pos]).unwrap_or("");
        let digits_len =
            text.len() - (if negative { 1 } else { 0 }) - (if is_decimal { 1 } else { 0 });
        if !is_decimal {
            if digits_len > 15 {
                return Err("integer exceeds 15 digits".into());
            }
            let n: i64 = text
                .parse()
                .map_err(|_| format!("invalid integer at offset {start}"))?;
            Ok(Bare::Integer(n))
        } else {
            if digits_len > 16 {
                return Err("decimal too long".into());
            }
            let n: f64 = text
                .parse()
                .map_err(|_| format!("invalid decimal at offset {start}"))?;
            Ok(Bare::Decimal(n))
        }
    }

    fn parse_string(&mut self) -> Result<Bare, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while let Some(b) = self.next() {
            match b {
                b'\\' => {
                    let Some(escaped) = self.next() else {
                        return Err("unexpected end of input in string".into());
                    };
                    if escaped != b'\\' && escaped != b'"' {
                        return Err("backslash must escape a backslash or quote".into());
                    }
                    out.push(escaped as char);
                }
                b'"' => return Ok(Bare::String(out)),
                0x20..=0x7e => out.push(b as char),
                _ => return Err("strings must be ASCII in the visible range".into()),
            }
        }
        Err("unterminated string".into())
    }

    fn parse_token(&mut self) -> Result<Bare, String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b':' | b'/'
                        | b'!'
                        | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
            {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(Bare::Token(
            std::str::from_utf8(&self.input[start..self.pos])
                .unwrap_or("")
                .to_string(),
        ))
    }

    fn parse_bytes(&mut self) -> Result<Bare, String> {
        self.expect(b':')?;
        let start = self.pos;
        let Some(end_rel) = self.input[start..].iter().position(|&b| b == b':') else {
            return Err("unterminated byte sequence".into());
        };
        let end = start + end_rel;
        let b64 = &self.input[start..end];
        if !b64
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        {
            return Err("byte sequence is not valid base64".into());
        }
        self.pos = end + 1;
        let decoded = STANDARD
            .decode(b64)
            .map_err(|_| "byte sequence is not valid base64".to_string())?;
        Ok(Bare::Bytes(decoded))
    }

    fn parse_bool(&mut self) -> Result<Bare, String> {
        self.expect(b'?')?;
        match self.next() {
            Some(b'1') => Ok(Bare::Bool(true)),
            Some(b'0') => Ok(Bare::Bool(false)),
            _ => Err("expected ?1 or ?0".into()),
        }
    }

    fn parse_date(&mut self) -> Result<Bare, String> {
        self.expect(b'@')?;
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.pos == digits_start {
            return Err("expected a digit in date".into());
        }
        let text = std::str::from_utf8(&self.input[start..self.pos]).unwrap_or("");
        if text.trim_start_matches('-').len() > 15 {
            return Err("date value too long".into());
        }
        text.parse::<i64>()
            .map(Bare::Date)
            .map_err(|_| "invalid date value".into())
    }

    fn parse_display_string(&mut self) -> Result<Bare, String> {
        self.expect(b'%')?;
        self.expect(b'"')?;
        let mut bytes = Vec::new();
        while let Some(b) = self.next() {
            if b == b'%' {
                let hi = self.next().ok_or("unterminated display escape")?;
                let lo = self.next().ok_or("unterminated display escape")?;
                let hex = [hi, lo];
                let h = (hex[0] as char)
                    .to_digit(16)
                    .filter(|_| hex[0].is_ascii_hexdigit())
                    .ok_or("invalid display escape")?;
                let l = (hex[1] as char)
                    .to_digit(16)
                    .filter(|_| hex[1].is_ascii_hexdigit())
                    .ok_or("invalid display escape")?;
                bytes.push((h * 16 + l) as u8);
            } else if b == b'"' {
                let s = String::from_utf8(bytes)
                    .map_err(|_| "display string is not valid UTF-8".to_string())?;
                return Ok(Bare::Display(s));
            } else if (0x20..=0x7e).contains(&b) {
                bytes.push(b);
            } else {
                return Err("invalid byte in display string".into());
            }
        }
        Err("unterminated display string".into())
    }
}

/// Parse an RFC 8941 dictionary header value.
pub fn parse_dictionary(input: &str) -> Result<Dictionary, String> {
    Parser::new(input).parse_dictionary()
}

/// Parse a single RFC 8941 item (the legacy `Signature-Agent: "https://…"` form).
pub fn parse_item(input: &str) -> Result<Item, String> {
    Parser::new(input).parse_item(true)
}

fn serialize_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn serialize_decimal(v: f64) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".into()
    } else {
        s.into()
    }
}

pub fn serialize_bare(value: &Bare) -> String {
    match value {
        Bare::Integer(n) => n.to_string(),
        Bare::Decimal(v) => serialize_decimal(*v),
        Bare::String(s) => serialize_string(s),
        Bare::Token(t) => t.clone(),
        Bare::Bytes(b) => format!(":{}:", STANDARD.encode(b)),
        Bare::Bool(b) => {
            if *b {
                "?1".into()
            } else {
                "?0".into()
            }
        }
        Bare::Date(secs) => format!("@{secs}"),
        Bare::Display(s) => {
            let mut out = String::from("%\"");
            for b in s.bytes() {
                if b == b'%' || b == b'"' || b <= 0x1f || b >= 0x7f {
                    out.push_str(&format!("%{b:02X}"));
                } else {
                    out.push(b as char);
                }
            }
            out.push('"');
            out
        }
    }
}

pub fn serialize_parameters(params: &[(String, Bare)]) -> String {
    let mut out = String::new();
    for (key, value) in params {
        out.push(';');
        out.push_str(key);
        if !matches!(value, Bare::Bool(true)) {
            out.push('=');
            out.push_str(&serialize_bare(value));
        }
    }
    out
}

pub fn serialize_item(item: &Item) -> String {
    format!(
        "{}{}",
        serialize_bare(&item.value),
        serialize_parameters(&item.params)
    )
}

pub fn serialize_inner_list(items: &[Item], params: &[(String, Bare)]) -> String {
    let body = items
        .iter()
        .map(serialize_item)
        .collect::<Vec<_>>()
        .join(" ");
    format!("({body}){}", serialize_parameters(params))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_signature_input_dictionary_and_round_trips_it() {
        let input = r#"sig1=("@authority" "signature-agent";key="sig1");created=1700000000;expires=1700000300;keyid="abc";alg="ed25519";tag="web-bot-auth""#;
        let d = parse_dictionary(input).unwrap();
        assert_eq!(d.len(), 1);
        let Some(Member::InnerList { items, params }) = d.get("sig1") else {
            panic!("inner list");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].value, Bare::String("@authority".into()));
        assert_eq!(items[1].param("key"), Some(&Bare::String("sig1".into())));
        assert_eq!(
            params
                .iter()
                .find(|(k, _)| k == "created")
                .map(|(_, v)| v.clone()),
            Some(Bare::Integer(1_700_000_000))
        );
        assert_eq!(
            serialize_inner_list(items, params),
            r#"("@authority" "signature-agent";key="sig1");created=1700000000;expires=1700000300;keyid="abc";alg="ed25519";tag="web-bot-auth""#
        );
    }

    #[test]
    fn parses_a_byte_sequence_and_rejects_duplicates() {
        let d = parse_dictionary("sig1=:AQID:").unwrap();
        assert_eq!(
            d.get("sig1").unwrap().value(),
            Some(&Bare::Bytes(vec![1, 2, 3]))
        );
        assert!(parse_dictionary("a=1, a=2").is_err());
        assert!(parse_dictionary(r#"a="x";b=1;b=2"#).is_err());
    }

    #[test]
    fn parses_ucp_agent_and_legacy_signature_agent_items() {
        let d =
            parse_dictionary(r#"profile="https://a.example/p.json";version="2026-08-25""#).unwrap();
        assert_eq!(
            d.get("profile").unwrap().value(),
            Some(&Bare::String("https://a.example/p.json".into()))
        );
        assert_eq!(
            d.get("profile").unwrap().param("version"),
            Some(&Bare::String("2026-08-25".into()))
        );
        let item = parse_item(r#""https://chatgpt.com""#).unwrap();
        assert_eq!(item.value, Bare::String("https://chatgpt.com".into()));
    }
}
