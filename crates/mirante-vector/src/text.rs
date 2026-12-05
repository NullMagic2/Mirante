//! Module: mirante_vector::text
//! Purpose: Lays out a line of text as one outline, ready to fill or stroke.
//! Created: 2026-12-05
//! Architecture: Left-to-right, one glyph per character, with pair kerning
//! from the font and per-character fallback fonts. There is no complex-script
//! shaping; Latin, Greek, Cyrillic and CJK come out right.

use crate::font::{Font, FontDatabase};
use crate::geom::Transform;
use crate::path::Path;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    /// Families in order of preference, as CSS lists them.
    pub families: Vec<String>,
    pub size: f64,
    pub weight: u16,
    pub italic: bool,
    pub letter_spacing: f64,
    pub word_spacing: f64,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            families: Vec::new(),
            size: 16.0,
            weight: 400,
            italic: false,
            letter_spacing: 0.0,
            word_spacing: 0.0,
        }
    }
}

/// A laid-out line: the outline has its baseline on y = 0, starts at x = 0
/// and grows downwards in y, like SVG user space.
pub struct TextLine {
    pub outline: Path,
    pub advance: f64,
    pub ascent: f64,
    pub descent: f64,
}

pub fn layout(fonts: &FontDatabase, text: &str, style: &TextStyle) -> TextLine {
    let families: Vec<&str> = style.families.iter().map(String::as_str).collect();
    let mut outline = Path::new();
    let Some(primary) = fonts.select(&families, style.weight, style.italic) else {
        return TextLine { outline, advance: 0.0, ascent: 0.0, descent: 0.0 };
    };
    let scale_of = |font: &Font| style.size / font.units_per_em();
    let mut pen = 0.0;
    let mut previous: Option<(Arc<Font>, u16)> = None;
    for ch in text.chars().filter(|c| !c.is_control()) {
        let (font, glyph) = match primary.glyph(ch) {
            Some(glyph) => (primary.clone(), glyph),
            None => match fonts.fallback(ch, style.weight, style.italic) {
                Some(font) => {
                    let glyph = font.glyph(ch).unwrap_or(0);
                    (font, glyph)
                }
                None => (primary.clone(), 0),
            },
        };
        let scale = scale_of(&font);
        if let Some((previous_font, previous_glyph)) = &previous
            && Arc::ptr_eq(previous_font, &font)
        {
            pen += font.kerning(*previous_glyph, glyph) * scale;
        }
        if glyph != 0 {
            let place = Transform::new(scale, 0.0, 0.0, -scale, pen, 0.0);
            outline.extend(&font.outline(glyph).transformed(&place));
        }
        pen += font.advance(glyph) * scale + style.letter_spacing;
        if ch == ' ' {
            pen += style.word_spacing;
        }
        previous = Some((font, glyph));
    }
    let scale = scale_of(&primary);
    TextLine {
        outline,
        advance: pen,
        ascent: primary.ascender() * scale,
        descent: -primary.descender() * scale,
    }
}
