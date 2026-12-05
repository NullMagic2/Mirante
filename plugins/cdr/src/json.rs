//! Module: mirante_format_cdr::json
//! Purpose: A minimal JSON reader for the style strings of CorelDRAW X6+.
//! Created: 2026-12-05
//! Architecture: Recursive descent over objects, arrays, strings, numbers,
//! booleans and null; nesting is bounded so hostile input cannot overflow.

use std::collections::HashMap;

const MAX_DEPTH: u32 = 64;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(HashMap<String, Json>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Object(map) => map.get(key),
            _ => None,
        }
    }

    pub fn path(&self, keys: &[&str]) -> Option<&Json> {
        keys.iter().try_fold(self, |node, key| node.get(key))
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    /// Numbers, and numbers written as strings, which CorelDRAW also uses.
    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            Self::String(s) => s.trim().parse().ok(),
            Self::Bool(b) => Some(f64::from(u8::from(*b))),
            _ => None,
        }
    }
}

pub fn parse(text: &str) -> Option<Json> {
    let mut chars = text.trim_start_matches('\u{feff}').chars().peekable();
    value(&mut chars, 0)
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

fn skip_space(chars: &mut Chars) {
    while chars.next_if(|c| c.is_whitespace()).is_some() {}
}

fn value(chars: &mut Chars, depth: u32) -> Option<Json> {
    if depth > MAX_DEPTH {
        return None;
    }
    skip_space(chars);
    match *chars.peek()? {
        '{' => {
            chars.next();
            let mut map = HashMap::new();
            loop {
                skip_space(chars);
                if chars.next_if_eq(&'}').is_some() {
                    return Some(Json::Object(map));
                }
                chars.next_if_eq(&'"')?;
                let key = string(chars)?;
                skip_space(chars);
                chars.next_if_eq(&':')?;
                map.insert(key, value(chars, depth + 1)?);
                skip_space(chars);
                if chars.next_if_eq(&',').is_none() {
                    skip_space(chars);
                    chars.next_if_eq(&'}')?;
                    return Some(Json::Object(map));
                }
            }
        }
        '[' => {
            chars.next();
            let mut items = Vec::new();
            loop {
                skip_space(chars);
                if chars.next_if_eq(&']').is_some() {
                    return Some(Json::Array(items));
                }
                items.push(value(chars, depth + 1)?);
                skip_space(chars);
                if chars.next_if_eq(&',').is_none() {
                    skip_space(chars);
                    chars.next_if_eq(&']')?;
                    return Some(Json::Array(items));
                }
            }
        }
        '"' => {
            chars.next();
            string(chars).map(Json::String)
        }
        't' | 'f' | 'n' => {
            let word: String =
                std::iter::from_fn(|| chars.next_if(|c| c.is_ascii_alphabetic())).collect();
            match word.as_str() {
                "true" => Some(Json::Bool(true)),
                "false" => Some(Json::Bool(false)),
                "null" => Some(Json::Null),
                _ => None,
            }
        }
        _ => {
            let number: String = std::iter::from_fn(|| {
                chars.next_if(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E'))
            })
            .collect();
            number.parse().ok().map(Json::Number)
        }
    }
}

/// The rest of a string after its opening quote.
fn string(chars: &mut Chars) -> Option<String> {
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'u' => {
                    let hex: String = (0..4).filter_map(|_| chars.next()).collect();
                    let unit = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(unit).unwrap_or('\u{fffd}'));
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_nested_style_strings() {
        let json = parse(
            r#"{"character":{"latin":{"font":"Arial","size":"304800"}},"paragraph":{"justify":2}}"#,
        )
        .unwrap();
        assert_eq!(
            json.path(&["character", "latin", "font"]).and_then(Json::as_str),
            Some("Arial")
        );
        assert_eq!(
            json.path(&["character", "latin", "size"]).and_then(Json::as_number),
            Some(304_800.0)
        );
        assert_eq!(json.path(&["paragraph", "justify"]).and_then(Json::as_number), Some(2.0));
    }
}
