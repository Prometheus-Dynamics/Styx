//! Minimal strict TOML-to-JSON translator for Styx configuration and tuning files.
//!
//! Avoids pulling `toml::de` (`ValueDeserializer`), `toml_parser`, `winnow`, and `toml_datetime`
//! (~517 KiB of `.text`) into `styx` and `styx-service`, reusing the `serde_json` dependency
//! already present in both binaries.

use std::fmt::Write as _;

/// Converts a TOML document into canonical JSON.
pub fn toml_to_json(input: &str) -> Result<String, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut parser = Parser {
        src: input,
        bytes: input.as_bytes(),
        pos: 0,
    };
    let doc = parser.parse_document()?;
    let mut out = String::with_capacity(input.len());
    write_table(&doc, &mut out);
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TableKind {
    Explicit,
    Implicit,
    Dotted,
    Inline,
}

/// Small insertion-ordered key-value map backed by a `Vec`, avoiding `BTreeMap<String, Value>`
/// monomorphizations in `styx` and `styx-service`.
#[derive(Default)]
struct EntryMap(Vec<(String, Value)>);

impl EntryMap {
    fn contains_key(&self, key: &str) -> bool {
        self.0.iter().any(|(k, _)| k == key)
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.0.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn insert(&mut self, key: String, val: Value) {
        if let Some((_, slot)) = self.0.iter_mut().find(|(k, _)| k == &key) {
            *slot = val;
        } else {
            self.0.push((key, val));
        }
    }

    fn iter(&self) -> impl Iterator<Item = &(String, Value)> {
        self.0.iter()
    }
}

struct Table {
    kind: TableKind,
    entries: EntryMap,
}

impl Table {
    fn new(kind: TableKind) -> Self {
        Self {
            kind,
            entries: EntryMap::default(),
        }
    }
}

enum Value {
    Str(String),
    Bool(bool),
    Int(i128),
    Float(String),
    Array(Vec<Value>),
    ArrayOfTables(Vec<Table>),
    Table(Table),
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn err(&self, msg: impl Into<String>) -> String {
        let line = self.bytes[..self.pos].iter().filter(|&&b| b == b'\n').count() + 1;
        format!("line {line}: {}", msg.into())
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_ws_comment_nl(&mut self) -> Result<(), String> {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\n') => self.pos += 1,
                Some(b'\r') => {
                    if self.peek_at(1) != Some(b'\n') {
                        return Err(self.err("bare CR is not allowed in TOML"));
                    }
                    self.pos += 2;
                }
                Some(b'#') => self.skip_comment()?,
                _ => return Ok(()),
            }
        }
    }

    fn skip_comment(&mut self) -> Result<(), String> {
        // Consume '#'.
        self.pos += 1;
        while let Some(b) = self.peek() {
            if b == b'\n' || b == b'\r' {
                break;
            }
            if (b < 0x20 && b != b'\t') || b == 0x7f {
                return Err(self.err("control character in comment"));
            }
            self.pos += 1;
        }
        Ok(())
    }

    fn expect_eol_or_eof(&mut self) -> Result<(), String> {
        self.skip_ws();
        match self.peek() {
            None => Ok(()),
            Some(b'#') => {
                self.skip_comment()?;
                match self.peek() {
                    None => Ok(()),
                    Some(b'\n') => {
                        self.pos += 1;
                        Ok(())
                    }
                    Some(b'\r') if self.peek_at(1) == Some(b'\n') => {
                        self.pos += 2;
                        Ok(())
                    }
                    _ => Err(self.err("unexpected trailing character after comment")),
                }
            }
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') if self.peek_at(1) == Some(b'\n') => {
                self.pos += 2;
                Ok(())
            }
            Some(_) => Err(self.err("expected end of line")),
        }
    }

    fn parse_document(&mut self) -> Result<Table, String> {
        let mut root = Table::new(TableKind::Explicit);
        let mut current_path: Vec<String> = Vec::new();

        loop {
            self.skip_ws_comment_nl()?;
            match self.peek() {
                None => break,
                Some(b'[') => {
                    let is_array = self.peek_at(1) == Some(b'[');
                    if is_array {
                        self.pos += 2;
                        let path = self.parse_key_path()?;
                        self.skip_ws();
                        if self.bump() != Some(b']') || self.bump() != Some(b']') {
                            return Err(self.err("expected `]]`"));
                        }
                        self.expect_eol_or_eof()?;
                        self.open_array_table(&mut root, &path)?;
                        current_path = path;
                    } else {
                        self.pos += 1;
                        let path = self.parse_key_path()?;
                        self.skip_ws();
                        if self.bump() != Some(b']') {
                            return Err(self.err("expected `]`"));
                        }
                        self.expect_eol_or_eof()?;
                        self.open_table(&mut root, &path)?;
                        current_path = path;
                    }
                }
                Some(_) => {
                    let key_path = self.parse_key_path()?;
                    self.skip_ws();
                    if self.bump() != Some(b'=') {
                        return Err(self.err("expected `=`"));
                    }
                    self.skip_ws();
                    let val = self.parse_value()?;
                    self.expect_eol_or_eof()?;
                    let target = self.resolve_current_table(&mut root, &current_path)?;
                    insert_dotted(target, &key_path, val)
                        .map_err(|m| self.err(m))?;
                }
            }
        }
        Ok(root)
    }

    fn open_table(&self, root: &mut Table, path: &[String]) -> Result<(), String> {
        let (last, parents) = path
            .split_last()
            .ok_or_else(|| self.err("empty table name"))?;
        let mut cur = root;
        for seg in parents {
            cur = descend_table(cur, seg).map_err(|m| self.err(m))?;
        }
        match cur.entries.get_mut(last) {
            None => {
                cur.entries
                    .insert(last.clone(), Value::Table(Table::new(TableKind::Explicit)));
                Ok(())
            }
            Some(Value::Table(t)) if t.kind == TableKind::Implicit => {
                t.kind = TableKind::Explicit;
                Ok(())
            }
            Some(_) => Err(self.err(format!("cannot redefine table `{last}`"))),
        }
    }

    fn open_array_table(&self, root: &mut Table, path: &[String]) -> Result<(), String> {
        let (last, parents) = path
            .split_last()
            .ok_or_else(|| self.err("empty array-of-tables name"))?;
        let mut cur = root;
        for seg in parents {
            cur = descend_table(cur, seg).map_err(|m| self.err(m))?;
        }
        match cur.entries.get_mut(last) {
            None => {
                cur.entries.insert(
                    last.clone(),
                    Value::ArrayOfTables(vec![Table::new(TableKind::Explicit)]),
                );
                Ok(())
            }
            Some(Value::ArrayOfTables(list)) => {
                list.push(Table::new(TableKind::Explicit));
                Ok(())
            }
            Some(_) => Err(self.err(format!("cannot redefine `{last}` as array of tables"))),
        }
    }

    fn resolve_current_table<'t>(
        &self,
        root: &'t mut Table,
        path: &[String],
    ) -> Result<&'t mut Table, String> {
        let mut cur = root;
        for seg in path {
            cur = match cur.entries.get_mut(seg) {
                Some(Value::Table(t)) => t,
                Some(Value::ArrayOfTables(list)) => list
                    .last_mut()
                    .ok_or_else(|| self.err(format!("empty array of tables `{seg}`")))?,
                _ => return Err(self.err(format!("internal error resolving table `{seg}`"))),
            };
        }
        Ok(cur)
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>, String> {
        let mut path = Vec::new();
        loop {
            self.skip_ws();
            path.push(self.parse_key()?);
            self.skip_ws();
            if self.peek() == Some(b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(path)
    }

    fn parse_key(&mut self) -> Result<String, String> {
        match self.peek() {
            Some(b'"') => self.parse_basic_string(false),
            Some(b'\'') => self.parse_literal_string(false),
            Some(b) if is_bare_key_byte(b) => {
                let start = self.pos;
                while matches!(self.peek(), Some(b) if is_bare_key_byte(b)) {
                    self.pos += 1;
                }
                Ok(self.src[start..self.pos].to_owned())
            }
            _ => Err(self.err("expected key")),
        }
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        match self.peek() {
            Some(b'"') => {
                let multi = self.peek_at(1) == Some(b'"') && self.peek_at(2) == Some(b'"');
                Ok(Value::Str(self.parse_basic_string(multi)?))
            }
            Some(b'\'') => {
                let multi = self.peek_at(1) == Some(b'\'') && self.peek_at(2) == Some(b'\'');
                Ok(Value::Str(self.parse_literal_string(multi)?))
            }
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_inline_table(),
            Some(b't') if self.src[self.pos..].starts_with("true") && self.is_val_boundary(4) => {
                self.pos += 4;
                Ok(Value::Bool(true))
            }
            Some(b'f') if self.src[self.pos..].starts_with("false") && self.is_val_boundary(5) => {
                self.pos += 5;
                Ok(Value::Bool(false))
            }
            Some(b'+' | b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(self.err("expected value")),
        }
    }

    fn is_val_boundary(&self, len: usize) -> bool {
        matches!(
            self.peek_at(len),
            None | Some(b' ' | b'\t' | b'\n' | b'\r' | b'#' | b',' | b']' | b'}')
        )
    }

    fn parse_basic_string(&mut self, multiline: bool) -> Result<String, String> {
        let mut out = String::new();
        if multiline {
            self.pos += 3;
            // Trim single immediately following newline.
            if self.peek() == Some(b'\n') {
                self.pos += 1;
            } else if self.peek() == Some(b'\r') && self.peek_at(1) == Some(b'\n') {
                self.pos += 2;
            }
        } else {
            self.pos += 1;
        }
        loop {
            match self.bump() {
                None => return Err(self.err("unterminated basic string")),
                Some(b'\\') => {
                    if multiline && self.skip_line_ending_backslash() {
                        continue;
                    }
                    out.push(self.parse_escape()?);
                }
                Some(b'"') if !multiline => return Ok(out),
                Some(b'"') if multiline => {
                    let mut quotes = 1;
                    while self.peek() == Some(b'"') {
                        self.pos += 1;
                        quotes += 1;
                    }
                    if quotes >= 3 {
                        if quotes > 5 {
                            return Err(self.err("too many consecutive quotes in multiline string"));
                        }
                        for _ in 0..(quotes - 3) {
                            out.push('"');
                        }
                        return Ok(out);
                    }
                    for _ in 0..quotes {
                        out.push('"');
                    }
                }
                Some(b'\n') if multiline => out.push('\n'),
                Some(b'\r') if multiline && self.peek() == Some(b'\n') => {
                    self.pos += 1;
                    out.push('\n');
                }
                Some(b) if b < 0x20 && b != b'\t' || b == 0x7f => {
                    return Err(self.err("control character in string"));
                }
                Some(b) if b < 0x80 => out.push(b as char),
                Some(_) => {
                    // Back up one byte and read full UTF-8 char.
                    let start = self.pos - 1;
                    let ch = self.src[start..]
                        .chars()
                        .next()
                        .ok_or_else(|| self.err("invalid UTF-8 in string"))?;
                    self.pos = start + ch.len_utf8();
                    out.push(ch);
                }
            }
        }
    }

    fn skip_line_ending_backslash(&mut self) -> bool {
        let saved = self.pos;
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
        let saw_nl = match self.peek() {
            Some(b'\n') => {
                self.pos += 1;
                true
            }
            Some(b'\r') if self.peek_at(1) == Some(b'\n') => {
                self.pos += 2;
                true
            }
            _ => false,
        };
        if !saw_nl {
            self.pos = saved;
            return false;
        }
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            if self.peek() == Some(b'\r') && self.peek_at(1) != Some(b'\n') {
                break;
            }
            self.pos += 1;
        }
        true
    }

    fn parse_escape(&mut self) -> Result<char, String> {
        match self.bump() {
            Some(b'b') => Ok('\u{0008}'),
            Some(b't') => Ok('\t'),
            Some(b'n') => Ok('\n'),
            Some(b'f') => Ok('\u{000c}'),
            Some(b'r') => Ok('\r'),
            Some(b'"') => Ok('"'),
            Some(b'\\') => Ok('\\'),
            Some(b'u') => self.parse_unicode_escape(4),
            Some(b'U') => self.parse_unicode_escape(8),
            _ => Err(self.err("invalid escape sequence")),
        }
    }

    fn parse_unicode_escape(&mut self, digits: usize) -> Result<char, String> {
        let start = self.pos;
        if self.pos + digits > self.bytes.len() {
            return Err(self.err("short unicode escape"));
        }
        let hex = &self.src[start..start + digits];
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(self.err("invalid unicode escape"));
        }
        self.pos += digits;
        let code = u32::from_str_radix(hex, 16).map_err(|_| self.err("invalid unicode escape"))?;
        char::from_u32(code).ok_or_else(|| self.err("invalid unicode scalar value"))
    }

    fn parse_literal_string(&mut self, multiline: bool) -> Result<String, String> {
        if multiline {
            self.pos += 3;
            if self.peek() == Some(b'\n') {
                self.pos += 1;
            } else if self.peek() == Some(b'\r') && self.peek_at(1) == Some(b'\n') {
                self.pos += 2;
            }
        } else {
            self.pos += 1;
        }
        let start = self.pos;
        loop {
            match self.bump() {
                None => return Err(self.err("unterminated literal string")),
                Some(b'\'') if !multiline => {
                    return Ok(self.src[start..self.pos - 1].to_owned());
                }
                Some(b'\'') if multiline => {
                    let end = self.pos - 1;
                    let mut quotes = 1;
                    while self.peek() == Some(b'\'') {
                        self.pos += 1;
                        quotes += 1;
                    }
                    if quotes >= 3 {
                        if quotes > 5 {
                            return Err(self.err("too many consecutive quotes in multiline string"));
                        }
                        let mut s = self.src[start..end].to_owned();
                        for _ in 0..(quotes - 3) {
                            s.push('\'');
                        }
                        return Ok(s);
                    }
                }
                Some(b'\n') if multiline => {}
                Some(b'\r') if multiline && self.peek() == Some(b'\n') => {
                    self.pos += 1;
                }
                Some(b) if (b < 0x20 && b != b'\t') || b == 0x7f => {
                    return Err(self.err("control character in literal string"));
                }
                _ => {}
            }
        }
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws_comment_nl()?;
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(Value::Array(items));
            }
            items.push(self.parse_value()?);
            self.skip_ws_comment_nl()?;
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.err("expected `,` or `]` in array")),
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<Value, String> {
        self.pos += 1; // '{'
        let mut table = Table::new(TableKind::Inline);
        self.skip_ws_comment_nl()?;
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Table(table));
        }
        loop {
            self.skip_ws_comment_nl()?;
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(Value::Table(table));
            }
            let key_path = self.parse_key_path()?;
            self.skip_ws();
            if self.bump() != Some(b'=') {
                return Err(self.err("expected `=` in inline table"));
            }
            self.skip_ws();
            let val = self.parse_value()?;
            insert_dotted(&mut table, &key_path, val).map_err(|m| self.err(m))?;
            self.skip_ws_comment_nl()?;
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Table(table));
                }
                _ => return Err(self.err("expected `,` or `}` in inline table")),
            }
        }
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        while matches!(
            self.peek(),
            Some(b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'.' | b'+' | b'-')
        ) {
            self.pos += 1;
        }
        let raw = &self.src[start..self.pos];
        if raw.is_empty() {
            return Err(self.err("expected number"));
        }
        // Reject TOML datetimes / times explicitly if encountered.
        if self.peek() == Some(b':') {
            return Err(self.err("dates and times are not supported"));
        }
        parse_toml_number(raw).map_err(|m| self.err(m))
    }
}

fn is_bare_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn validate_underscores(s: &str, is_digit: impl Fn(u8) -> bool) -> Result<String, String> {
    if s.is_empty() {
        return Err("empty number segment".to_owned());
    }
    let bytes = s.as_bytes();
    if bytes[0] == b'_' || bytes[bytes.len() - 1] == b'_' {
        return Err(format!("invalid underscore placement in number `{s}`"));
    }
    let mut out = String::with_capacity(s.len());
    let mut prev_underscore = false;
    for &b in bytes {
        if b == b'_' {
            if prev_underscore {
                return Err(format!("consecutive underscores in number `{s}`"));
            }
            prev_underscore = true;
        } else if is_digit(b) {
            prev_underscore = false;
            out.push(b as char);
        } else {
            return Err(format!("invalid digit in number `{s}`"));
        }
    }
    Ok(out)
}

fn parse_toml_number(raw: &str) -> Result<Value, String> {
    if let Some(rest) = raw.strip_prefix("0x") {
        let digits = validate_underscores(rest, |b| b.is_ascii_hexdigit())?;
        let v = i128::from_str_radix(&digits, 16)
            .map_err(|_| format!("integer out of range `{raw}`"))?;
        return check_int_range(v, raw);
    }
    if let Some(rest) = raw.strip_prefix("0o") {
        let digits = validate_underscores(rest, |b| (b'0'..=b'7').contains(&b))?;
        let v = i128::from_str_radix(&digits, 8)
            .map_err(|_| format!("integer out of range `{raw}`"))?;
        return check_int_range(v, raw);
    }
    if let Some(rest) = raw.strip_prefix("0b") {
        let digits = validate_underscores(rest, |b| b == b'0' || b == b'1')?;
        let v = i128::from_str_radix(&digits, 2)
            .map_err(|_| format!("integer out of range `{raw}`"))?;
        return check_int_range(v, raw);
    }

    let (neg, body) = if let Some(r) = raw.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = raw.strip_prefix('+') {
        (false, r)
    } else {
        (false, raw)
    };

    let is_float = body.contains('.') || body.contains('e') || body.contains('E');
    if !is_float {
        let digits = validate_underscores(body, |b| b.is_ascii_digit())?;
        if digits.len() > 1 && digits.starts_with('0') {
            return Err(format!("leading zeros are not allowed in `{raw}`"));
        }
        let mag: i128 = digits
            .parse()
            .map_err(|_| format!("integer out of range `{raw}`"))?;
        let v = if neg { -mag } else { mag };
        return check_int_range(v, raw);
    }

    // Float: `<int>[.<frac>][<eE>[+-]<exp>]`
    let (mantissa, exp_part) = if let Some(i) = body.find(['e', 'E']) {
        (&body[..i], Some(&body[i + 1..]))
    } else {
        (body, None)
    };
    let (int_s, frac_s) = match mantissa.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (mantissa, None),
    };
    let int_d = validate_underscores(int_s, |b| b.is_ascii_digit())?;
    if int_d.len() > 1 && int_d.starts_with('0') {
        return Err(format!("leading zeros are not allowed in `{raw}`"));
    }
    let mut json = String::with_capacity(raw.len());
    if neg {
        json.push('-');
    }
    json.push_str(&int_d);
    if let Some(frac) = frac_s {
        let frac_d = validate_underscores(frac, |b| b.is_ascii_digit())?;
        json.push('.');
        json.push_str(&frac_d);
    }
    if let Some(exp) = exp_part {
        let (exp_sign, exp_body) = if let Some(r) = exp.strip_prefix('-') {
            ("-", r)
        } else if let Some(r) = exp.strip_prefix('+') {
            ("", r)
        } else {
            ("", exp)
        };
        let exp_d = validate_underscores(exp_body, |b| b.is_ascii_digit())?;
        json.push('e');
        json.push_str(exp_sign);
        json.push_str(&exp_d);
    }
    Ok(Value::Float(json))
}

fn check_int_range(v: i128, raw: &str) -> Result<Value, String> {
    if v >= i128::from(i64::MIN) && v <= i128::from(u64::MAX) {
        Ok(Value::Int(v))
    } else {
        Err(format!("integer out of range `{raw}`"))
    }
}

fn descend_table<'t>(cur: &'t mut Table, seg: &str) -> Result<&'t mut Table, String> {
    if !cur.entries.contains_key(seg) {
        cur.entries
            .insert(seg.to_owned(), Value::Table(Table::new(TableKind::Implicit)));
    }
    match cur.entries.get_mut(seg) {
        Some(Value::Table(t)) if t.kind != TableKind::Inline => Ok(t),
        Some(Value::ArrayOfTables(list)) => list
            .last_mut()
            .ok_or_else(|| format!("empty array of tables `{seg}`")),
        _ => Err(format!("`{seg}` is not a table")),
    }
}

fn insert_dotted(table: &mut Table, path: &[String], val: Value) -> Result<(), String> {
    let (last, parents) = path.split_last().ok_or("empty key")?;
    let mut cur = table;
    for seg in parents {
        if !cur.entries.contains_key(seg) {
            cur.entries
                .insert(seg.clone(), Value::Table(Table::new(TableKind::Dotted)));
        }
        cur = match cur.entries.get_mut(seg) {
            Some(Value::Table(t)) if t.kind == TableKind::Dotted => t,
            _ => return Err(format!("cannot extend `{seg}` with dotted key")),
        };
    }
    if cur.entries.contains_key(last) {
        return Err(format!("duplicate key `{last}`"));
    }
    cur.entries.insert(last.clone(), val);
    Ok(())
}

fn write_table(table: &Table, out: &mut String) {
    out.push('{');
    for (i, (k, v)) in table.entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_json_str(k, out);
        out.push(':');
        write_value(v, out);
    }
    out.push('}');
}

fn write_value(val: &Value, out: &mut String) {
    match val {
        Value::Str(s) => write_json_str(s, out),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(n) => {
            let _ = write!(out, "{n}");
        }
        Value::Float(f) => out.push_str(f),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        Value::ArrayOfTables(tables) => {
            out.push('[');
            for (i, table) in tables.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_table(table, out);
            }
            out.push(']');
        }
        Value::Table(t) => write_table(t, out),
    }
}

fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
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

#[cfg(test)]
mod tests {
    use super::toml_to_json;

    #[test]
    fn matches_toml_crate_on_edge_cases() {
        let doc = r#"
# Top-level comment
title = "hello \"world\" \u0041 \n"
lit = 'c:\raw\path'
multi = """
line 1
line 2 \
   joined"""
mlit = '''
keep \backslashes\
here'''
flag_t = true
flag_f = false
dec_pos = +1_234
dec_neg = -42
hex_id = 0x0098_0900
oct_id = 0o755
bin_id = 0b1010_0101
flt = 1.5e-2
arr = [1, 2, 3,]
inline = { a = 1, b = "two", c.d = true }
dotted.sub.x = 7
dotted.sub.y = 8

[table.sub]
k = "v"

[table]
parent_after = 9

[[items]]
name = "first"
[items.meta]
n = 1

[[items]]
name = "second"
"#;
        let json = toml_to_json(doc).expect("toml_to_json");
        let ours: serde_json::Value = serde_json::from_str(&json).expect("json");
        let ref_val: serde_json::Value = toml::from_str(doc).expect("toml");
        assert_eq!(ours, ref_val);
    }

    #[test]
    fn rejects_invalid_toml_constructs() {
        for bad in [
            "a = 1\na = 2\n",
            "a.b = 1\n[a]\nc = 2\n",
            "[a]\nx = 1\n[a]\ny = 2\n",
            "a = 01\n",
            "a = 1__2\n",
            "a = _1\n",
            "a = 1_\n",
            "a = 1.\n",
            "a = .5\n",
            "a = \"unterminated",
            "a = 'unterminated",
            "a = true trailing\n",
            "[a\nx = 1\n",
            "[[a]\nx = 1\n",
            "a = 1\n[a]\nx = 2\n",
            "[a]\n[[a]]\n",
            "a = { x = 1, x = 2 }\n",
            "a = { x = 1 }\n[a.b]\ny = 2\n",
        ] {
            assert!(toml_to_json(bad).is_err(), "expected error for: {bad:?}");
        }
    }

    #[test]
    fn matches_toml_crate_on_all_bundled_tunings() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/tuning");
        let mut count = 0;
        for entry in std::fs::read_dir(&dir).expect("read data/tuning") {
            let path = entry.expect("entry").path();
            if path.extension().is_some_and(|e| e == "toml") {
                let text = std::fs::read_to_string(&path).expect("read tuning");
                let json = toml_to_json(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                let ours: serde_json::Value = serde_json::from_str(&json).expect("json");
                let ref_val: serde_json::Value = toml::from_str(&text).expect("toml");
                assert_eq!(ours, ref_val, "mismatch in {}", path.display());
                count += 1;
            }
        }
        assert!(count >= 8, "expected bundled tuning files, saw {count}");
    }
}
