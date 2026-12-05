//! Module: mirante_vector::font::database
//! Purpose: Finds installed fonts by family, weight and style, the way a
//! document names them, with sensible stand-ins for missing families.
//! Created: 2026-12-05
//! Architecture: Scans the standard font folders reading only each face's
//! `name`, `OS/2` and `head` tables; faces are loaded fully on first use.
//! Common Windows and generic CSS families map to metric-compatible fonts.

use super::sfnt::{Font, face_count, i16_at, table_directory, u16_at};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};

/// Folder depth searched below each font root.
const MAX_FOLDER_DEPTH: usize = 6;
/// Bytes read from the start of each file to find its tables.
const HEADER_BYTES: u64 = 64 * 1024;
const NORMAL_WEIGHT: u16 = 400;

/// Stand-ins tried in order for generic families, following Ubuntu's and
/// Debian's fontconfig defaults, then metric-compatible replacements.
const SANS: &[&str] = &["Noto Sans", "DejaVu Sans", "Liberation Sans", "Ubuntu", "Cantarell"];
const SERIF: &[&str] = &["Noto Serif", "DejaVu Serif", "Liberation Serif"];
const MONO: &[&str] = &["DejaVu Sans Mono", "Noto Sans Mono", "Liberation Mono", "Ubuntu Mono"];
const HELVETICA: &[&str] = &["Nimbus Sans", "Liberation Sans", "Arimo"];
const TIMES: &[&str] = &["Nimbus Roman", "Liberation Serif", "Tinos"];
const COURIER: &[&str] = &["Nimbus Mono PS", "Liberation Mono", "Cousine"];
/// Fonts with wide character coverage, for characters the chosen font lacks.
const FALLBACKS: &[&str] =
    &["DejaVu Sans", "Noto Sans", "Noto Sans CJK SC", "Noto Sans Symbols", "FreeSans"];

#[derive(Clone, Debug)]
struct Face {
    path: PathBuf,
    index: u32,
    family: String,
    weight: u16,
    italic: bool,
}

/// Faces loaded so far, by file and index; None marks a file that failed to parse.
type Loaded = HashMap<(PathBuf, u32), Option<Arc<Font>>>;

pub struct FontDatabase {
    faces: Vec<Face>,
    loaded: Mutex<Loaded>,
}

impl FontDatabase {
    /// Every font installed for this user and for the system.
    pub fn system() -> Self {
        let mut roots =
            vec![PathBuf::from("/usr/share/fonts"), PathBuf::from("/usr/local/share/fonts")];
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let data = std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local/share"));
            roots.push(data.join("fonts"));
            roots.push(home.join(".fonts"));
        }
        let mut files = Vec::new();
        for root in &roots {
            collect_files(root, 0, &mut files);
        }
        let faces = files.iter().flat_map(|path| read_faces(path)).collect();
        Self { faces, loaded: Mutex::new(HashMap::new()) }
    }

    /// Fonts from files the caller supplies, such as fonts embedded in a document.
    pub fn from_faces(fonts: Vec<(String, Arc<Font>)>) -> Self {
        let mut loaded = HashMap::new();
        let faces = fonts
            .into_iter()
            .enumerate()
            .map(|(i, (family, font))| {
                let path = PathBuf::from(format!("embedded:{i}"));
                loaded.insert((path.clone(), 0), Some(font));
                Face { path, index: 0, family, weight: NORMAL_WEIGHT, italic: false }
            })
            .collect();
        Self { faces, loaded: Mutex::new(loaded) }
    }

    /// The best installed face for a list of families, CSS style; never None
    /// unless no font is installed at all.
    pub fn select(&self, families: &[&str], weight: u16, italic: bool) -> Option<Arc<Font>> {
        let mut candidates: Vec<&str> = Vec::new();
        for family in families {
            let family = family.trim().trim_matches(['"', '\'']);
            candidates.push(family);
            candidates.extend(stand_ins(family));
        }
        candidates.extend(SANS);
        for family in candidates {
            if let Some(face) = self.best_face(family, weight, italic)
                && let Some(font) = self.load(face)
            {
                return Some(font);
            }
        }
        self.faces.iter().find_map(|face| self.load(face))
    }

    /// A face that has `ch`, for characters missing from the selected font.
    pub fn fallback(&self, ch: char, weight: u16, italic: bool) -> Option<Arc<Font>> {
        FALLBACKS.iter().find_map(|family| {
            let font = self.load(self.best_face(family, weight, italic)?)?;
            font.glyph(ch).is_some().then_some(font)
        })
    }

    fn best_face(&self, family: &str, weight: u16, italic: bool) -> Option<&Face> {
        self.faces.iter().filter(|f| f.family.eq_ignore_ascii_case(family)).min_by_key(|f| {
            let style = u32::from(f.italic != italic) * 10_000;
            style + u32::from(f.weight.abs_diff(weight))
        })
    }

    fn load(&self, face: &Face) -> Option<Arc<Font>> {
        let key = (face.path.clone(), face.index);
        let mut loaded = self.loaded.lock().ok()?;
        loaded
            .entry(key)
            .or_insert_with(|| {
                let data = std::fs::read(&face.path).ok()?;
                Font::parse(Arc::new(data), face.index).map(Arc::new)
            })
            .clone()
    }
}

/// Look-alike families for generic and well-known names.
fn stand_ins(family: &str) -> &'static [&'static str] {
    match family.to_ascii_lowercase().as_str() {
        "sans-serif" | "sans" | "system-ui" | "tahoma" | "segoe ui" | "verdana" => SANS,
        "serif" | "georgia" | "cambria" | "garamond" => SERIF,
        "monospace" | "mono" | "consolas" | "lucida console" | "menlo" => MONO,
        "helvetica" | "arial" | "helvetica neue" => HELVETICA,
        "times" | "times new roman" => TIMES,
        "courier" | "courier new" => COURIER,
        "calibri" => &["Carlito"],
        _ => &[],
    }
}

fn collect_files(folder: &FsPath, depth: usize, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() && depth < MAX_FOLDER_DEPTH {
            collect_files(&path, depth + 1, files);
        } else if kind.is_file() || kind.is_symlink() {
            let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
            if ["ttf", "otf", "ttc", "otc"].iter().any(|e| e.eq_ignore_ascii_case(extension)) {
                files.push(path);
            }
        }
    }
}

/// Reads just enough of a font file to describe each face in it.
fn read_faces(path: &FsPath) -> Vec<Face> {
    let Ok(mut file) = File::open(path) else { return Vec::new() };
    let mut header = Vec::new();
    if file.by_ref().take(HEADER_BYTES).read_to_end(&mut header).is_err() {
        return Vec::new();
    }
    let mut faces = Vec::new();
    for index in 0..face_count(&header).min(64) {
        let Some(tables) = table_directory(&header, index) else { continue };
        let mut read_table = |tag: &[u8; 4]| -> Option<Vec<u8>> {
            let &(_, offset, length) = tables.iter().find(|(t, ..)| t == tag)?;
            let mut bytes = vec![0; length.min(1 << 20)];
            file.seek(SeekFrom::Start(offset as u64)).ok()?;
            file.read_exact(&mut bytes).ok()?;
            Some(bytes)
        };
        let Some(family) = read_table(b"name").and_then(|name| family_name(&name)) else {
            continue;
        };
        let os2 = read_table(b"OS/2");
        let weight = os2.as_deref().and_then(|t| u16_at(t, 4)).unwrap_or(NORMAL_WEIGHT);
        let selection = os2.as_deref().and_then(|t| u16_at(t, 62)).unwrap_or(0);
        let mac_style = read_table(b"head").as_deref().and_then(|t| i16_at(t, 44)).unwrap_or(0);
        let italic = selection & 0x0201 != 0 || mac_style & 0x0002 != 0;
        faces.push(Face { path: path.to_path_buf(), index, family, weight, italic });
    }
    faces
}

/// The typographic family name (ID 16), else the legacy family name (ID 1).
fn family_name(name: &[u8]) -> Option<String> {
    let count = usize::from(u16_at(name, 2)?);
    let strings = usize::from(u16_at(name, 4)?);
    let mut best: Option<(u16, String)> = None;
    for i in 0..count {
        let record = 6 + i * 12;
        let platform = u16_at(name, record)?;
        let language = u16_at(name, record + 4)?;
        let id = u16_at(name, record + 6)?;
        let length = usize::from(u16_at(name, record + 8)?);
        let offset = strings + usize::from(u16_at(name, record + 10)?);
        let Some(bytes) = name.get(offset..offset + length) else { continue };
        if id != 1 && id != 16 {
            continue;
        }
        let text = match platform {
            0 | 3 => String::from_utf16_lossy(
                &bytes
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect::<Vec<_>>(),
            ),
            1 => bytes.iter().map(|&b| char::from(b)).collect(),
            _ => continue,
        };
        // Prefer ID 16, then English (US) names.
        let rank = u16::from(id == 16) * 2 + u16::from(language == 0x0409 || platform == 1);
        if best.as_ref().is_none_or(|(r, _)| rank > *r) {
            best = Some((rank, text));
        }
    }
    best.map(|(_, text)| text)
}
