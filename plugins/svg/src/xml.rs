//! Module: mirante_format_svg::xml
//! Purpose: A small XML parser producing an element tree with text.
//! Created: 2026-12-05
//! Architecture: Handles declarations, comments, CDATA, character and
//! predefined references, and entities declared in an internal DTD subset
//! (Illustrator uses them for namespaces). Never fetches external resources.

use mirante_core::DecodeError;
use std::collections::HashMap;

/// Elements nested deeper than this are rejected, bounding recursion.
const MAX_DEPTH: usize = 512;
/// Entity expansions may not grow the document beyond this many bytes.
const MAX_EXPANDED: usize = 64 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Element(Element),
    Text(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Element {
    /// Local name, without any namespace prefix.
    pub name: String,
    pub attributes: Vec<(String, String)>,
    pub children: Vec<Node>,
}

impl Element {
    /// An attribute by its name as written, prefix included (`xlink:href`).
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    pub fn elements(&self) -> impl Iterator<Item = &Element> {
        self.children.iter().filter_map(|node| match node {
            Node::Element(element) => Some(element),
            Node::Text(_) => None,
        })
    }

    /// All text inside this element, in document order.
    pub fn text(&self) -> String {
        let mut text = String::new();
        for child in &self.children {
            match child {
                Node::Text(t) => text.push_str(t),
                Node::Element(e) => text.push_str(&e.text()),
            }
        }
        text
    }
}

fn corrupt(reason: &str) -> DecodeError {
    DecodeError::corrupt(format!("XML: {reason}"))
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    entities: HashMap<String, String>,
    expanded: usize,
}

pub fn parse(text: &str) -> Result<Element, DecodeError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut parser = Parser { text, at: 0, entities: HashMap::new(), expanded: 0 };
    parser.prolog()?;
    if !parser.rest().starts_with('<') {
        return Err(corrupt("no root element"));
    }
    parser.element(0)
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn skip_spaces(&mut self) {
        let rest = self.rest();
        self.at += rest.len() - rest.trim_start().len();
    }

    fn skip_past(&mut self, end: &str) -> Result<(), DecodeError> {
        let found = self.rest().find(end).ok_or_else(|| corrupt("unterminated markup"))?;
        self.at += found + end.len();
        Ok(())
    }

    /// Skips everything before the root element, reading DTD entities on the way.
    fn prolog(&mut self) -> Result<(), DecodeError> {
        loop {
            self.skip_spaces();
            let rest = self.rest();
            if rest.starts_with("<?") {
                self.skip_past("?>")?;
            } else if rest.starts_with("<!--") {
                self.skip_past("-->")?;
            } else if rest.starts_with("<!DOCTYPE") {
                self.doctype()?;
            } else {
                return Ok(());
            }
        }
    }

    fn doctype(&mut self) -> Result<(), DecodeError> {
        let rest = self.rest();
        let open = rest.find('[');
        let close = rest.find('>').ok_or_else(|| corrupt("unterminated DOCTYPE"))?;
        let Some(open) = open.filter(|&o| o < close) else {
            self.at += close + 1;
            return Ok(());
        };
        let subset_end = rest.find("]>").ok_or_else(|| corrupt("unterminated DOCTYPE"))?;
        let subset = &rest[open + 1..subset_end];
        let mut search = subset;
        while let Some(start) = search.find("<!ENTITY") {
            let declaration = &search[start + 8..];
            let end = declaration.find('>').unwrap_or(declaration.len());
            let body = declaration[..end].trim();
            if let Some((name, value)) = body.split_once(char::is_whitespace) {
                let value = value.trim();
                let quote = value.chars().next();
                if matches!(quote, Some('"' | '\'')) && !name.starts_with('%') {
                    let inner = value[1..].split(quote.unwrap_or('"')).next().unwrap_or("");
                    self.entities.insert(name.to_owned(), inner.to_owned());
                }
            }
            search = &declaration[end..];
        }
        self.at += subset_end + 2;
        Ok(())
    }

    fn name(&mut self) -> Result<&'a str, DecodeError> {
        let rest = self.rest();
        let length = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '>' | '/' | '=' | '<'))
            .unwrap_or(rest.len());
        if length == 0 {
            return Err(corrupt("missing name"));
        }
        self.at += length;
        Ok(&self.text[self.at - length..self.at])
    }

    fn element(&mut self, depth: usize) -> Result<Element, DecodeError> {
        if depth > MAX_DEPTH {
            return Err(DecodeError::unsupported("SVG nested too deeply"));
        }
        self.at += 1;
        let qualified = self.name()?.to_owned();
        let name = qualified.rsplit(':').next().unwrap_or(&qualified).to_owned();
        let mut element = Element { name, ..Element::default() };
        loop {
            self.skip_spaces();
            let rest = self.rest();
            if rest.starts_with("/>") {
                self.at += 2;
                return Ok(element);
            }
            if rest.starts_with('>') {
                self.at += 1;
                break;
            }
            if rest.is_empty() {
                return Err(corrupt("unterminated tag"));
            }
            let attribute = self.name()?.to_owned();
            self.skip_spaces();
            if !self.rest().starts_with('=') {
                return Err(corrupt("attribute without value"));
            }
            self.at += 1;
            self.skip_spaces();
            let quote = self.rest().chars().next().filter(|c| matches!(c, '"' | '\''));
            let quote = quote.ok_or_else(|| corrupt("unquoted attribute"))?;
            self.at += 1;
            let end = self.rest().find(quote).ok_or_else(|| corrupt("unterminated attribute"))?;
            let raw = &self.text[self.at..self.at + end];
            self.at += end + 1;
            let value = self.unescape(raw)?;
            element.attributes.push((attribute, value));
        }
        self.content(&mut element, &qualified, depth)?;
        Ok(element)
    }

    fn content(
        &mut self,
        element: &mut Element,
        qualified: &str,
        depth: usize,
    ) -> Result<(), DecodeError> {
        loop {
            let rest = self.rest();
            let Some(markup) = rest.find('<') else {
                return Err(corrupt("missing end tag"));
            };
            if markup > 0 {
                let text = self.unescape(&rest[..markup])?;
                element.children.push(Node::Text(text));
                self.at += markup;
            }
            let rest = self.rest();
            if rest.starts_with("</") {
                self.at += 2;
                let closing = self.name()?;
                if closing != qualified {
                    return Err(corrupt("mismatched end tag"));
                }
                self.skip_past(">")?;
                return Ok(());
            } else if rest.starts_with("<!--") {
                self.skip_past("-->")?;
            } else if let Some(data) = rest.strip_prefix("<![CDATA[") {
                let end = data.find("]]>").ok_or_else(|| corrupt("unterminated CDATA"))?;
                element.children.push(Node::Text(data[..end].to_owned()));
                self.at += 9 + end + 3;
            } else if rest.starts_with("<?") || rest.starts_with("<!") {
                self.skip_past(">")?;
            } else {
                let child = self.element(depth + 1)?;
                element.children.push(Node::Element(child));
            }
        }
    }

    /// Replaces character and entity references.
    fn unescape(&mut self, raw: &str) -> Result<String, DecodeError> {
        if !raw.contains('&') {
            return Ok(raw.to_owned());
        }
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some(amp) = rest.find('&') {
            out.push_str(&rest[..amp]);
            rest = &rest[amp + 1..];
            let Some(end) = rest.find(';') else {
                out.push('&');
                continue;
            };
            let reference = &rest[..end];
            let replacement = match reference {
                "lt" => Some("<".to_owned()),
                "gt" => Some(">".to_owned()),
                "amp" => Some("&".to_owned()),
                "quot" => Some("\"".to_owned()),
                "apos" => Some("'".to_owned()),
                _ if reference.starts_with('#') => {
                    let code =
                        match reference.strip_prefix("#x").or_else(|| reference.strip_prefix("#X"))
                        {
                            Some(hex) => u32::from_str_radix(hex, 16).ok(),
                            None => reference[1..].parse().ok(),
                        };
                    code.and_then(char::from_u32).map(String::from)
                }
                _ => self.entities.get(reference).cloned(),
            };
            match replacement {
                Some(text) => {
                    self.expanded += text.len();
                    if self.expanded > MAX_EXPANDED {
                        return Err(DecodeError::unsupported("XML entities expand too far"));
                    }
                    out.push_str(&text);
                    rest = &rest[end + 1..];
                }
                None => out.push('&'),
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_elements_and_entities() {
        let source = r#"<?xml version="1.0"?>
            <!DOCTYPE svg [ <!ENTITY ns "http://example.org/"> ]>
            <svg xmlns:x="&ns;"><!-- note --><g id="a"><text>A &amp; B&#x21;</text></g></svg>"#;
        let root = parse(source).unwrap();
        assert_eq!(root.name, "svg");
        assert_eq!(root.attribute("xmlns:x"), Some("http://example.org/"));
        let g = root.elements().next().unwrap();
        assert_eq!(g.attribute("id"), Some("a"));
        assert_eq!(g.text(), "A & B!");
    }

    #[test]
    fn rejects_mismatched_tags() {
        assert!(parse("<svg><g></svg>").is_err());
    }
}
