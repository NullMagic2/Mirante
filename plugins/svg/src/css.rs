//! Module: mirante_format_svg::css
//! Purpose: The part of CSS that SVG files use: `<style>` rule sets with
//! type, class, id and universal selectors, descendant and child combinators,
//! and `style` attribute declarations.
//! Created: 2026-12-05
//! Architecture: Rules with selectors we do not understand (pseudo-classes,
//! attribute selectors) are dropped rather than guessed at; at-rules too.

use crate::xml::Element;

#[derive(Clone, Debug, Default, PartialEq)]
struct Compound {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Combinator {
    Descendant,
    Child,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    /// Compounds from left to right; each but the first has the combinator before it.
    parts: Vec<(Combinator, Compound)>,
    pub specificity: u32,
    pub declarations: Vec<(String, String)>,
}

/// `name: value` pairs from a declaration block or `style` attribute.
pub fn declarations(text: &str) -> Vec<(String, String)> {
    text.split(';')
        .filter_map(|declaration| {
            let (name, value) = declaration.split_once(':')?;
            let value = value.trim().trim_end_matches("!important").trim();
            let name = name.trim().to_ascii_lowercase();
            (!name.is_empty() && !value.is_empty()).then(|| (name, value.to_owned()))
        })
        .collect()
}

fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        rest = rest[start + 2..].split_once("*/").map_or("", |(_, after)| after);
    }
    out.push_str(rest);
    out
}

/// Rule sets in source order.
pub fn stylesheet(text: &str) -> Vec<Rule> {
    let text = strip_comments(text);
    let mut rules = Vec::new();
    let mut rest = text.as_str();
    while let Some(open) = rest.find('{') {
        let prelude = rest[..open].trim();
        let body_start = open + 1;
        // Find the matching brace, so nested at-rule blocks are skipped whole.
        let mut depth = 1;
        let mut end = rest.len();
        for (i, c) in rest[body_start..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = body_start + i;
                        break;
                    }
                }
                _ => {}
            }
        }
        let body = &rest[body_start..end.min(rest.len())];
        if !prelude.starts_with('@') {
            let declarations = declarations(body);
            for selector in prelude.split(',') {
                if let Some((parts, specificity)) = parse_selector(selector) {
                    rules.push(Rule { parts, specificity, declarations: declarations.clone() });
                }
            }
        }
        rest = rest.get(end + 1..).unwrap_or("");
    }
    rules
}

fn parse_selector(text: &str) -> Option<(Vec<(Combinator, Compound)>, u32)> {
    let mut parts = Vec::new();
    let mut combinator = Combinator::Descendant;
    let mut specificity = 0;
    for token in text.replace('>', " > ").split_whitespace() {
        if token == ">" {
            combinator = Combinator::Child;
            continue;
        }
        let compound = parse_compound(token)?;
        specificity += 100 * u32::from(compound.id.is_some())
            + 10 * compound.classes.len() as u32
            + u32::from(compound.tag.is_some());
        parts.push((combinator, compound));
        combinator = Combinator::Descendant;
    }
    (!parts.is_empty()).then_some((parts, specificity))
}

fn parse_compound(token: &str) -> Option<Compound> {
    if token.contains([':', '[', '+', '~']) {
        return None;
    }
    let mut compound = Compound::default();
    let mut rest = token;
    let tag_end = rest.find(['.', '#']).unwrap_or(rest.len());
    let tag = &rest[..tag_end];
    if !tag.is_empty() && tag != "*" {
        compound.tag = Some(tag.to_owned());
    }
    rest = &rest[tag_end..];
    while !rest.is_empty() {
        let marker = rest.as_bytes()[0];
        let end = rest[1..].find(['.', '#']).map_or(rest.len(), |i| i + 1);
        let name = rest[1..end].to_owned();
        if name.is_empty() {
            return None;
        }
        if marker == b'#' {
            compound.id = Some(name);
        } else {
            compound.classes.push(name);
        }
        rest = &rest[end..];
    }
    Some(compound)
}

fn compound_matches(compound: &Compound, element: &Element) -> bool {
    if compound.tag.as_deref().is_some_and(|tag| tag != element.name) {
        return false;
    }
    if compound.id.as_deref().is_some_and(|id| element.attribute("id") != Some(id)) {
        return false;
    }
    let classes = element.attribute("class").unwrap_or("");
    compound.classes.iter().all(|c| classes.split_whitespace().any(|own| own == c))
}

impl Rule {
    /// Whether the rule applies to the last element of `lineage` (root first).
    pub fn matches(&self, lineage: &[&Element]) -> bool {
        let Some((element, ancestors)) = lineage.split_last() else { return false };
        let Some(((_, last), earlier)) = self.parts.split_last() else { return false };
        compound_matches(last, element)
            && matches_before(earlier, self.parts.last().map(|p| p.0), ancestors)
    }
}

/// Matches the remaining compounds against ancestors, right to left.
fn matches_before(
    parts: &[(Combinator, Compound)],
    link: Option<Combinator>,
    ancestors: &[&Element],
) -> bool {
    let Some(((combinator, compound), earlier)) = parts.split_last() else { return true };
    let link = link.unwrap_or(Combinator::Descendant);
    match link {
        Combinator::Child => {
            let Some((parent, rest)) = ancestors.split_last() else { return false };
            compound_matches(compound, parent) && matches_before(earlier, Some(*combinator), rest)
        }
        Combinator::Descendant => (0..ancestors.len()).rev().any(|i| {
            compound_matches(compound, ancestors[i])
                && matches_before(earlier, Some(*combinator), &ancestors[..i])
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(name: &str, class: &str) -> Element {
        Element {
            name: name.to_owned(),
            attributes: vec![("class".to_owned(), class.to_owned())],
            children: Vec::new(),
        }
    }

    #[test]
    fn matches_classes_and_combinators() {
        let rules =
            stylesheet("/* c */ g > rect.a { fill: red } .x .a{stroke:blue} a:hover{fill:green}");
        assert_eq!(rules.len(), 2);
        let (g, rect) = (element("g", "x"), element("rect", "a b"));
        assert!(rules[0].matches(&[&g, &rect]));
        assert!(rules[1].matches(&[&g, &element("svg", ""), &rect]));
        assert!(!rules[0].matches(&[&g, &element("svg", ""), &rect]));
        assert_eq!(rules[0].declarations, vec![("fill".to_owned(), "red".to_owned())]);
    }
}
