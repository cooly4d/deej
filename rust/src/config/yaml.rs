//! Reads YAML with the same meaning as Go's viper 1.7 and yaml.v2, which follow YAML 1.1
//! (`yes`, `on`, `010`), so that existing config files keep working.

use std::collections::{BTreeMap, HashMap};
use std::str::Chars;

use anyhow::{anyhow, bail, ensure, Context, Result};
use yaml_rust2::parser::{Event, Parser, Tag};
use yaml_rust2::scanner::{ScanError, TScalarStyle};

/// Keys are lowercase strings on every level, as in viper.
pub type Map = BTreeMap<String, Value>;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<Value>),
    Map(Map),
}

/// The conversions of Go's `cast` package. What can't be converted becomes the zero value.
impl Value {
    pub fn to_str(&self) -> String {
        match self {
            Value::Str(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Float(f) if f.is_infinite() => if *f > 0.0 { "+Inf" } else { "-Inf" }.into(),
            Value::Float(f) => f.to_string(),
            Value::Null | Value::List(_) | Value::Map(_) => String::new(),
        }
    }

    pub fn to_int(&self) -> i64 {
        match self {
            Value::Int(i) => *i,
            // Go on x86-64 turns anything out of range into the smallest integer.
            Value::Float(f) if f.abs() < i64::MAX as f64 => *f as i64,
            Value::Float(_) => i64::MIN,
            Value::Bool(b) => (*b).into(),
            Value::Str(s) => parse_int(s).unwrap_or(0),
            Value::Null | Value::List(_) | Value::Map(_) => 0,
        }
    }

    pub fn to_bool(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Int(i) => *i != 0,
            Value::Str(s) => matches!(s.as_str(), "1" | "t" | "T" | "true" | "TRUE" | "True"),
            _ => false,
        }
    }
}

/// Finds `key`, or for `a.b` also `b` inside of `a`. A null counts as missing.
pub fn find<'a>(map: &'a Map, key: &str) -> Option<&'a Value> {
    if let Some(value) = map.get(key) {
        return Some(value).filter(|v| **v != Value::Null);
    }
    let (parent, child) = key.split_once('.')?;
    match map.get(parent)? {
        Value::Map(map) => find(map, child),
        _ => None,
    }
}

/// What yaml.v2 accepts and this parser doesn't: a tab after `key:`, a comment right behind a
/// quoted value, and continued `[a,` lists that are not indented. A space at the error position
/// fixes each of them without changing the meaning.
const FIXED_BY_A_SPACE: [&str; 4] = [
    "':' must be followed by a valid YAML whitespace",
    "comments must be separated from other tokens by whitespace",
    "invalid indentation",
    "invalid indentation in flow construct",
];

/// Parses the first document, which must be a mapping or empty.
pub fn parse(bytes: &[u8]) -> Result<Map> {
    let mut text = decode(bytes)?;
    // Bounded in case a space ever fails to help.
    let mut retries = 0..1000;
    loop {
        let error = match parse_text(&text) {
            Ok(map) => return Ok(map),
            Err(e) => e,
        };
        match error.downcast_ref::<ScanError>() {
            Some(e) if FIXED_BY_A_SPACE.contains(&e.info()) && retries.next().is_some() => {
                let position = text.char_indices().nth(e.marker().index());
                text.insert(position.map_or(text.len(), |(i, _)| i), ' ');
            }
            _ => return Err(error),
        }
    }
}

fn parse_text(text: &str) -> Result<Map> {
    let mut loader = Loader {
        parser: Parser::new_from_str(text),
        anchors: HashMap::new(),
    };
    loop {
        match loader.next()? {
            Event::StreamStart | Event::DocumentStart => {}
            Event::StreamEnd => return Ok(Map::new()),
            event => match loader.value(event)? {
                Value::Map(map) => return Ok(map),
                Value::Null => return Ok(Map::new()),
                _ => bail!("yaml: the top level is not a mapping"),
            },
        }
    }
}

/// UTF-8 with or without a byte order mark, or UTF-16 with one (Notepad's "Unicode").
fn decode(bytes: &[u8]) -> Result<String> {
    let utf16 = |to_unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes[2..]
            .as_chunks()
            .0
            .iter()
            .map(|b| to_unit(*b))
            .collect();
        String::from_utf16(&units).map_err(|e| anyhow!("yaml: {e}"))
    };
    let text = match bytes {
        [0xff, 0xfe, ..] => utf16(u16::from_le_bytes)?,
        [0xfe, 0xff, ..] => utf16(u16::from_be_bytes)?,
        _ => {
            let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
            std::str::from_utf8(bytes)
                .map_err(|e| anyhow!("yaml: {e}"))?
                .to_owned()
        }
    };
    ensure!(
        !text.contains(|c: char| c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\u{85}')),
        "yaml: control characters are not allowed"
    );
    Ok(text)
}

struct Loader<'a> {
    parser: Parser<Chars<'a>>,
    anchors: HashMap<usize, Value>,
}

impl Loader<'_> {
    fn next(&mut self) -> Result<Event> {
        let (event, _) = self.parser.next_token().context("yaml")?;
        Ok(event)
    }

    /// Builds the value that starts with `event`.
    fn value(&mut self, event: Event) -> Result<Value> {
        let (anchor, value) = match event {
            Event::Alias(id) => {
                let value = self.anchors.get(&id).cloned();
                return value.ok_or_else(|| anyhow!("yaml: anchor value contains itself"));
            }
            Event::Scalar(text, style, anchor, tag) => (anchor, scalar(text, style, tag)?),
            Event::SequenceStart(anchor, _) => {
                let mut list = Vec::new();
                loop {
                    match self.next()? {
                        Event::SequenceEnd => break (anchor, Value::List(list)),
                        event => list.push(self.value(event)?),
                    }
                }
            }
            Event::MappingStart(anchor, _) => (anchor, Value::Map(self.mapping()?)),
            event => bail!("yaml: unexpected {event:?}"),
        };
        if anchor != 0 {
            self.anchors.insert(anchor, value.clone());
        }
        Ok(value)
    }

    /// Of duplicate keys the last one wins, merged ones included.
    fn mapping(&mut self) -> Result<Map> {
        let mut map = Map::new();
        loop {
            let key = match self.next()? {
                Event::MappingEnd => return Ok(map),
                Event::Scalar(text, TScalarStyle::Plain, _, None) if text == "<<" => {
                    let event = self.next()?;
                    match self.value(event)? {
                        Value::Map(merged) => map.extend(merged),
                        Value::List(items) => {
                            // Earlier items take precedence.
                            for item in items.into_iter().rev() {
                                let Value::Map(merged) = item else {
                                    bail!(MERGE_ERROR)
                                };
                                map.extend(merged);
                            }
                        }
                        _ => bail!(MERGE_ERROR),
                    }
                    continue;
                }
                event => match self.value(event)? {
                    Value::List(_) | Value::Map(_) => bail!("yaml: invalid map key"),
                    key => key.to_str().to_lowercase(),
                },
            };
            let event = self.next()?;
            let value = self.value(event)?;
            map.insert(key, value);
        }
    }
}

const MERGE_ERROR: &str = "yaml: map merge requires map or sequence of maps as the value";

fn scalar(text: String, style: TScalarStyle, tag: Option<Tag>) -> Result<Value> {
    let Some(tag) = tag else {
        return Ok(if style == TScalarStyle::Plain {
            resolve(text)
        } else {
            Value::Str(text)
        });
    };
    let tag = tag.handle + &tag.suffix;
    let wanted = match tag.strip_prefix("tag:yaml.org,2002:") {
        Some(name @ ("bool" | "int" | "float" | "null")) => name,
        _ => return Ok(Value::Str(text)),
    };
    Ok(match (wanted, resolve(text)) {
        ("float", Value::Int(i)) => Value::Float(i as f64),
        ("bool", v @ Value::Bool(_))
        | ("int", v @ Value::Int(_))
        | ("float", v @ Value::Float(_))
        | ("null", v @ Value::Null) => v,
        (_, v) => bail!("yaml: cannot decode `{}` as a !!{wanted}", v.to_str()),
    })
}

/// The type of an unquoted scalar.
fn resolve(text: String) -> Value {
    match text.as_str() {
        "" | "~" | "null" | "Null" | "NULL" => return Value::Null,
        "y" | "Y" | "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on" | "On" | "ON" => {
            return Value::Bool(true)
        }
        "n" | "N" | "no" | "No" | "NO" | "false" | "False" | "FALSE" | "off" | "Off" | "OFF" => {
            return Value::Bool(false)
        }
        ".nan" | ".NaN" | ".NAN" => return Value::Float(f64::NAN),
        ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" => {
            return Value::Float(f64::INFINITY)
        }
        "-.inf" | "-.Inf" | "-.INF" => return Value::Float(f64::NEG_INFINITY),
        _ => {}
    }
    if text.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '+' | '-' | '.')) {
        if let Some(i) = parse_int(&text) {
            return Value::Int(i);
        }
        let plain = text.replace('_', "");
        // The filter keeps out the words that Rust accepts, like "inf".
        if plain
            .bytes()
            .all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
        {
            if let Some(f) = plain.parse().ok().filter(|f: &f64| f.is_finite()) {
                return Value::Float(f);
            }
        }
    }
    Value::Str(text)
}

/// Go's `strconv.ParseInt` with base 0: `0x`, `0o`, `0b`, octal with a leading zero, and `_`.
fn parse_int(text: &str) -> Option<i64> {
    let plain = text.replace('_', "").to_ascii_lowercase();
    let (sign, digits) = match plain.strip_prefix(['+', '-']) {
        Some(digits) => (&plain[..1], digits),
        None => ("", plain.as_str()),
    };
    let (radix, digits) = match digits.as_bytes() {
        [b'0', b'x', ..] => (16, &digits[2..]),
        [b'0', b'o', ..] => (8, &digits[2..]),
        [b'0', b'b', ..] => (2, &digits[2..]),
        [b'0', _, ..] => (8, &digits[1..]),
        _ => (10, digits),
    };
    if digits.starts_with(['+', '-']) {
        return None;
    }
    i64::from_str_radix(&format!("{sign}{digits}"), radix).ok()
}
