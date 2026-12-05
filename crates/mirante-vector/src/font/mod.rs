//! Module: mirante_vector::font
//! Purpose: System fonts as outlines, so documents can show their text.
//! Created: 2026-12-05
//! Architecture: sfnt reads one face (TrueType or CFF outlines), database
//! finds faces by family, and text.rs lays characters out along a line.

mod cff;
mod database;
mod sfnt;

pub use database::FontDatabase;
pub use sfnt::{Font, face_count};
