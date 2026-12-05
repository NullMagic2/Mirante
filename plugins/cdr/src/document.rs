//! Module: mirante_format_cdr::document
//! Purpose: Turns the chunk tree into pages of drawable objects.
//! Created: 2026-12-05
//! Architecture: Two passes, like libcdr: the first gathers styles, text,
//! bitmaps and page sizes; the second walks pages and objects (`loda`
//! geometry, `trfd` transforms, fill and outline ids). Objects are stored
//! front to back, so each page's list is reversed for drawing.

use crate::bitmaps::{self, Pattern, Raster};
use crate::cursor::Cursor;
use crate::riff::Chunk;
use crate::shapes::{self, PolygonRepeat};
use crate::styles::{FillStyle, LineStyle, Styles};
use crate::text::{self, Run, Texts};
use mirante_vector::{Path, Transform};
use std::collections::HashMap;

/// US Letter, CorelDRAW's page size when a file names none.
const DEFAULT_PAGE: (f64, f64) = (8.5, 11.0);
/// Page flag bits marking master and other non-printing pages.
const HIDDEN_PAGE_BITS: u32 = 0x00FF_0000;

const ARG_COORDINATES: u32 = 0x1E;
const ARG_FILL: u32 = 0x14;
const ARG_OUTLINE: u32 = 0x0A;
const ARG_STYLE: u32 = 0xC8;
const ARG_POLYGON: u32 = 0x2AF8;
const ARG_OPACITY: u32 = 0x1F40;
/// A PowerClip container: the id of the `clpt` group drawn inside it.
const ARG_POWERCLIP: u32 = 0x1F45;
const ARG_PAGE_SIZE: u32 = 0x4ABA;

#[derive(Clone, Debug)]
pub enum Content {
    Shape(Path),
    Image {
        image: u32,
        corners: (f64, f64, f64, f64),
    },
    /// Text whose first baseline starts at the origin; lines grow downwards.
    ArtisticText {
        paragraphs: Vec<Vec<Run>>,
    },
    /// Text flowed into a frame whose top-left corner is the origin.
    ParagraphText {
        width: f64,
        paragraphs: Vec<Vec<Run>>,
    },
}

#[derive(Clone, Debug)]
pub struct Object {
    pub content: Content,
    /// From the object's coordinates to the page's (inches, origin at the centre, y up).
    pub transform: Transform,
    pub fill: Option<FillStyle>,
    pub line: Option<LineStyle>,
    pub opacity: f64,
    /// PowerClip contents, drawn clipped to this object's outline.
    pub contents: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct Page {
    pub width: f64,
    pub height: f64,
    pub objects: Vec<Object>,
}

pub struct Document {
    pub pages: Vec<Page>,
    pub styles: Styles,
    pub bitmaps: HashMap<u32, Raster>,
    pub patterns: HashMap<u32, Pattern>,
    /// PowerClip contents by group id, in drawing order.
    pub clips: HashMap<u32, Vec<Object>>,
}

/// The arguments of a `loda` record: geometry type and (type, offset) pairs.
struct Loda<'a> {
    kind: u32,
    args: Vec<(u32, usize)>,
    cursor: Cursor<'a>,
}

fn loda(data: &[u8], version: u32) -> Option<Loda<'_>> {
    let mut cursor = Cursor::new(data, version);
    let _length = cursor.unsigned()?;
    let count = cursor.unsigned()? as usize;
    let args_at = cursor.unsigned()? as usize;
    let types_at = cursor.unsigned()? as usize;
    let kind = cursor.unsigned()?;
    let count = count.min(data.len() / 4);
    cursor.seek(args_at);
    let offsets = (0..count).map(|_| cursor.unsigned()).collect::<Option<Vec<_>>>()?;
    cursor.seek(types_at);
    let mut types = (0..count).map(|_| cursor.unsigned()).collect::<Option<Vec<_>>>()?;
    // Types are stored in reverse order of the offsets.
    types.reverse();
    let args = types.into_iter().zip(offsets.into_iter().map(|o| o as usize)).collect();
    Some(Loda { kind, args, cursor })
}

impl Document {
    /// `cmyk_profile` is a package's CMYK profile; an `iccd` record can also give one.
    pub fn read(chunks: &[Chunk], version: u32, cmyk_profile: Option<&[u8]>) -> Self {
        let mut gather = Gather { version, ..Gather::default() };
        gather.styles.colours.cmyk =
            cmyk_profile.and_then(|bytes| mirante_color::CmykProfile::parse(bytes).ok());
        gather.walk(chunks);
        let mut builder = Builder {
            version,
            styles: &gather.styles,
            texts: &gather.texts,
            sizes: &gather.pages,
            pages: Vec::new(),
            page: None,
            hidden: false,
            awaiting_flags: false,
            in_pattern: 0,
            clip_group: None,
            clips: HashMap::new(),
            object: None,
        };
        builder.walk(chunks);
        let Builder { pages, mut clips, .. } = builder;
        clips.values_mut().for_each(|objects| objects.reverse());
        Self {
            pages,
            styles: gather.styles,
            bitmaps: gather.bitmaps,
            patterns: gather.patterns,
            clips,
        }
    }

    /// The first page with something on it, as a viewer shows a document.
    pub fn first_page(&self) -> Option<&Page> {
        self.pages.iter().find(|p| !p.objects.is_empty()).or_else(|| self.pages.first())
    }
}

/// First pass: everything objects refer to.
#[derive(Default)]
struct Gather {
    version: u32,
    styles: Styles,
    texts: Texts,
    bitmaps: HashMap<u32, Raster>,
    patterns: HashMap<u32, Pattern>,
    current_size: Option<(f64, f64)>,
    pages: Vec<(f64, f64)>,
}

impl Gather {
    fn walk(&mut self, chunks: &[Chunk]) {
        for chunk in chunks {
            match chunk {
                Chunk::List { kind, children } => {
                    if kind == b"page" {
                        self.pages.push(self.current_size.unwrap_or(DEFAULT_PAGE));
                    }
                    self.walk(children);
                }
                Chunk::Record { id, data } => self.record(id, data),
            }
        }
    }

    fn set_page_size(&mut self, size: (f64, f64)) {
        if size.0 <= 0.0 || size.1 <= 0.0 {
            return;
        }
        match self.pages.last_mut() {
            Some(last) => *last = size,
            None => self.current_size = Some(size),
        }
    }

    fn record(&mut self, id: &[u8; 4], data: &[u8]) {
        let mut cursor = Cursor::new(data, self.version);
        let styles = &mut self.styles;
        match id {
            b"arrw" => {
                let _ = styles.read_arrow(&mut cursor);
            }
            b"font" => {
                let _ = styles.read_font(&mut cursor);
            }
            b"fild" | b"fill" => {
                let _ = styles.read_fill(&mut cursor);
            }
            b"outl" => {
                let _ = styles.read_outline(&mut cursor);
            }
            b"stlt" => {
                let _ = styles.read_style_table(&mut cursor);
            }
            b"uidr" => {
                let _ = styles.read_palette_entry(&mut cursor);
            }
            b"txsm" => {
                let _ = text::read(&mut cursor, &self.styles, &mut self.texts);
            }
            b"bmp " => {
                if let Some((id, raster)) = bitmaps::read_bitmap(&mut cursor, &self.styles.colours)
                {
                    self.bitmaps.insert(id, raster);
                }
            }
            b"bmpf" => {
                if let Some((id, pattern)) = bitmaps::read_pattern(&mut cursor, data.len()) {
                    self.patterns.insert(id, pattern);
                }
            }
            b"iccd" => {
                if let Ok(profile) = mirante_color::CmykProfile::parse(data) {
                    self.styles.colours.cmyk = Some(profile);
                }
            }
            b"mcfg" => {
                if let Some(size) = page_config(&mut cursor) {
                    self.set_page_size(size);
                }
            }
            b"loda" | b"lobj" => {
                let Some(mut record) = loda(data, self.version) else { return };
                if let Some(&(_, offset)) =
                    record.args.iter().find(|(kind, _)| *kind == ARG_PAGE_SIZE)
                {
                    record.cursor.seek(offset);
                    if let (Some(w), Some(h)) =
                        (record.cursor.coordinate(), record.cursor.coordinate())
                    {
                        self.set_page_size((w, h));
                    }
                }
            }
            _ => {}
        }
    }
}

fn page_config(cursor: &mut Cursor) -> Option<(f64, f64)> {
    let version = cursor.version;
    cursor.skip(match version {
        1300.. => 12,
        900.. => 4,
        600..700 => 0x1C,
        _ => 0,
    });
    if version < 400 {
        cursor.skip(2);
        let (x0, y0, x1, y1) = (
            cursor.coordinate()?,
            cursor.coordinate()?,
            cursor.coordinate()?,
            cursor.coordinate()?,
        );
        return Some(((x1 - x0).abs(), (y1 - y0).abs()));
    }
    Some((cursor.coordinate()?, cursor.coordinate()?))
}

/// What an object accumulates until its list ends.
#[derive(Default)]
struct ObjectState {
    content: Option<Content>,
    transform: Option<Transform>,
    fill: Option<u32>,
    outline: Option<u32>,
    style: Option<u32>,
    opacity: Option<f64>,
    polygon: Option<PolygonRepeat>,
    frame_id: Option<u32>,
    contents: Option<u32>,
}

/// Second pass: pages and their objects.
struct Builder<'a> {
    version: u32,
    styles: &'a Styles,
    texts: &'a Texts,
    sizes: &'a [(f64, f64)],
    pages: Vec<Page>,
    page: Option<Page>,
    hidden: bool,
    awaiting_flags: bool,
    in_pattern: u32,
    /// While reading a `clpt` group: where its objects go.
    clip_group: Option<u32>,
    clips: HashMap<u32, Vec<Object>>,
    object: Option<ObjectState>,
}

impl Builder<'_> {
    fn walk(&mut self, chunks: &[Chunk]) {
        for chunk in chunks {
            match chunk {
                Chunk::List { kind, children } => match kind {
                    b"page" => {
                        let (width, height) =
                            self.sizes.get(self.pages.len()).copied().unwrap_or(DEFAULT_PAGE);
                        self.page = Some(Page { width, height, objects: Vec::new() });
                        self.hidden = false;
                        self.awaiting_flags = true;
                        self.walk(children);
                        self.finish_object();
                        let mut page = self.page.take().unwrap_or_default();
                        if self.hidden {
                            page.objects.clear();
                        }
                        page.objects.reverse();
                        self.pages.push(page);
                    }
                    // Vector patterns are not drawn on the page.
                    b"vect" => {
                        self.in_pattern += 1;
                        self.walk(children);
                        self.in_pattern -= 1;
                    }
                    b"clpt" => self.clip_groups(children),
                    b"obj " => {
                        self.finish_object();
                        self.object = Some(ObjectState::default());
                        self.walk(children);
                        self.finish_object();
                    }
                    _ => self.walk(children),
                },
                Chunk::Record { id, data } => self.record(id, data),
            }
        }
    }

    fn record(&mut self, id: &[u8; 4], data: &[u8]) {
        let version = self.version;
        let mut cursor = Cursor::new(data, version);
        if id == b"flgs" && self.awaiting_flags {
            self.awaiting_flags = false;
            let flags = cursor.u32().unwrap_or(0);
            self.hidden = flags & HIDDEN_PAGE_BITS != 0 && version >= 400;
            return;
        }
        let Some(object) = self.object.as_mut() else { return };
        match id {
            b"loda" | b"lobj" => {
                if let Some(record) = loda(data, version) {
                    read_object(object, record);
                }
            }
            b"trfd" => {
                if let Some(transform) = transforms(&mut cursor) {
                    object.transform = Some(transform);
                }
            }
            b"spnd" => object.frame_id = cursor.unsigned(),
            _ => {}
        }
    }

    /// PowerClip contents: each group is keyed by its `spnd` id.
    fn clip_groups(&mut self, groups: &[Chunk]) {
        let outer = self.clip_group;
        for group in groups {
            let Chunk::List { children, .. } = group else { continue };
            let id = children.iter().find_map(|chunk| match chunk {
                Chunk::Record { id, data } if &id[..] == b"spnd" => {
                    Cursor::new(data, self.version).unsigned()
                }
                _ => None,
            });
            let Some(id) = id else { continue };
            self.clip_group = Some(id);
            self.finish_object();
            self.walk(std::slice::from_ref(group));
            self.finish_object();
        }
        self.clip_group = outer;
    }

    fn finish_object(&mut self) {
        let Some(state) = self.object.take() else { return };
        if self.in_pattern > 0 || (self.hidden && self.clip_group.is_none()) {
            return;
        }
        let Some(mut content) = state.content else { return };
        let paragraphs =
            || state.frame_id.and_then(|id| self.texts.get(&id)).cloned().unwrap_or_default();
        match &mut content {
            Content::Shape(path) => {
                if let Some(polygon) = state.polygon {
                    *path = polygon.apply(path);
                }
            }
            Content::ArtisticText { paragraphs: list, .. }
            | Content::ParagraphText { paragraphs: list, .. } => {
                *list = paragraphs();
                if list.is_empty() {
                    return;
                }
            }
            Content::Image { .. } => {}
        }
        let resolved = state.style.map(|id| self.styles.resolved(id));
        let fill = match state.fill.and_then(|id| self.styles.fills.get(&id)) {
            Some(fill) => Some(fill.clone()),
            None => resolved.as_ref().and_then(|s| s.fill.clone()),
        };
        let line = match state.outline.and_then(|id| self.styles.lines.get(&id)) {
            Some(line) => Some(line.clone()),
            None => resolved.as_ref().and_then(|s| s.line.clone()),
        };
        let object = Object {
            content,
            transform: state.transform.unwrap_or_default(),
            fill,
            line,
            opacity: state.opacity.unwrap_or(1.0),
            contents: state.contents,
        };
        match (self.clip_group, self.page.as_mut()) {
            (Some(group), _) => self.clips.entry(group).or_default().push(object),
            (None, Some(page)) => page.objects.push(object),
            (None, None) => {}
        }
    }
}

/// Reads an object's `loda` arguments into its state.
fn read_object(object: &mut ObjectState, record: Loda) {
    let Loda { kind, args, mut cursor } = record;
    let version = cursor.version;
    // Before version 4 the geometry types were numbered one lower.
    let kind = if version < 400 { kind + 1 } else { kind };
    for (arg, offset) in args {
        cursor.seek(offset);
        match arg {
            ARG_COORDINATES => {
                let content = match kind {
                    1 => shapes::rectangle(&mut cursor).map(Content::Shape),
                    2 => shapes::ellipse(&mut cursor).map(Content::Shape),
                    3 => shapes::line_and_curve(&mut cursor).map(Content::Shape),
                    0x25 => shapes::path(&mut cursor).map(Content::Shape),
                    0x14 => shapes::polygon_points(&mut cursor).map(Content::Shape),
                    4 => artistic_text(&mut cursor),
                    5 => shapes::bitmap(&mut cursor)
                        .map(|frame| Content::Image { image: frame.image, corners: frame.corners }),
                    6 => paragraph_text(&mut cursor),
                    _ => None,
                };
                if content.is_some() {
                    object.content = content;
                }
            }
            ARG_FILL if version >= 400 => object.fill = cursor.u32().filter(|&id| id != 0),
            ARG_OUTLINE if version >= 400 => object.outline = cursor.u32().filter(|&id| id != 0),
            ARG_STYLE => object.style = cursor.unsigned().filter(|&id| id != 0),
            ARG_POLYGON => object.polygon = shapes::polygon_repeat(&mut cursor),
            ARG_POWERCLIP => object.contents = cursor.u32().filter(|&id| id != 0),
            ARG_OPACITY => {
                cursor.skip(if version < 1300 { 10 } else { 14 });
                // The same argument also links other effects; only 0..=1000 is an opacity.
                object.opacity = cursor.u16().filter(|&v| v <= 1000).map(|v| f64::from(v) / 1000.0);
            }
            _ => {}
        }
    }
}

/// The point stored with artistic text is not its position (libcdr ignores it
/// too): the text starts at the object's origin, placed by its transform.
fn artistic_text(_cursor: &mut Cursor) -> Option<Content> {
    Some(Content::ArtisticText { paragraphs: Vec::new() })
}

fn paragraph_text(cursor: &mut Cursor) -> Option<Content> {
    cursor.skip(4);
    let width = cursor.coordinate()?;
    let _height = cursor.coordinate()?;
    Some(Content::ParagraphText { width, paragraphs: Vec::new() })
}

/// A `trfd` record: the chain of affine transforms, applied in order.
fn transforms(cursor: &mut Cursor) -> Option<Transform> {
    let version = cursor.version;
    let start = cursor.position();
    let _length = cursor.unsigned()?;
    let count = cursor.unsigned()? as usize;
    let args_at = cursor.unsigned()? as usize;
    cursor.seek(start + args_at);
    let count = count.min(cursor.remaining() / 4);
    let offsets = (0..count).map(|_| cursor.unsigned()).collect::<Option<Vec<_>>>()?;
    let units = cursor.translation_units();
    let mut result: Option<Transform> = None;
    for offset in offsets {
        cursor.seek(start + offset as usize);
        if version >= 1300 {
            cursor.skip(8);
        }
        if cursor.u16()? != 0x08 {
            continue;
        }
        if version >= 600 {
            cursor.skip(6);
        }
        let values = if version >= 500 {
            let v = [
                cursor.f64()?,
                cursor.f64()?,
                cursor.f64()?,
                cursor.f64()?,
                cursor.f64()?,
                cursor.f64()?,
            ];
            [v[0], v[1], v[2] / units, v[3], v[4], v[5] / units]
        } else {
            let fixed = |c: &mut Cursor| c.i32().map(|v| f64::from(v) / 65536.0);
            let v0 = fixed(cursor)?;
            let v1 = fixed(cursor)?;
            let x0 = f64::from(cursor.i32()?) / 1000.0;
            let v3 = fixed(cursor)?;
            let v4 = fixed(cursor)?;
            let y0 = f64::from(cursor.i32()?) / 1000.0;
            [v0, v1, x0, v3, v4, y0]
        };
        let step = shapes::transform(values);
        result = Some(result.map_or(step, |r| r.then(&step)));
    }
    result
}
