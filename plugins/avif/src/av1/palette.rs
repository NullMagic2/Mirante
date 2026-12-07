//! Module: mirante_format_avif::av1::palette
//! Purpose: Reads palette colours and colour indices, keeping the palettes of
//! the above and left neighbours that seed each block's colour cache.
//! Created: 2026-12-06
//! Architecture: Ported from dav1d's recon_tmpl.c (read_pal_plane/uv,
//! copy_pal_block) and decode.c (read_pal_indices), BSD-2-Clause. Positions
//! are frame coordinates in 4x4 luma units; chroma palettes use luma
//! positions too (aomedia bug 2183). Indices feed predict::predict_palette.

use super::cdf_tables::ModeCdf;
use super::msac::Msac;

/// Most colours a palette holds.
pub const MAX_PALETTE: usize = 8;
const MIN_PALETTE: usize = 2;
/// Left context rows: one 128-sample superblock in 4x4 units.
const LEFT_ROWS: usize = 32;
/// The above palette is not reused across 64-sample row boundaries.
const ABOVE_REUSE_ROW_MASK: usize = 15;
const LUMA: usize = 0;
const CHROMA_U: usize = 1;
const CHROMA_V: usize = 2;

/// One plane's palette; `size` 0 means the block has none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Palette {
    pub size: usize,
    pub colours: [u16; MAX_PALETTE],
}

impl Palette {
    pub fn colours(&self) -> &[u16] {
        &self.colours[..self.size]
    }
}

/// A finished block's palettes, as handed to PaletteState::finish_block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockPalette {
    pub y: Palette,
    pub u: Palette,
    pub v: Palette,
}

/// Sizes of the index map in 4-sample units of its plane: the coded block
/// and the part of it inside the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexArea {
    pub block_w4: usize,
    pub block_h4: usize,
    pub visible_w4: usize,
    pub visible_h4: usize,
}

/// What one 4x4 column or row remembers: palette sizes and colours per plane.
#[derive(Clone, Copy, Debug, Default)]
struct NeighbourPalette {
    y_size: usize,
    uv_size: usize,
    colours: [[u16; MAX_PALETTE]; 3],
}

/// dav1d's al_pal, a/l pal_sz and pal_sz_uv for one tile.
pub struct PaletteState {
    column_start: usize,
    bit_depth: u32,
    above: Vec<NeighbourPalette>,
    left: [NeighbourPalette; LEFT_ROWS],
}

impl PaletteState {
    /// Fresh state for the tile spanning 4x4 columns column_start..column_end.
    pub fn new(column_start: usize, column_end: usize, bit_depth: u8) -> Self {
        let width = column_end.saturating_sub(column_start);
        Self {
            column_start,
            bit_depth: u32::from(bit_depth),
            above: vec![NeighbourPalette::default(); width],
            left: [NeighbourPalette::default(); LEFT_ROWS],
        }
    }

    /// Forgets the left neighbours, as dav1d does at each superblock row.
    pub fn start_superblock_row(&mut self) {
        self.left = [NeighbourPalette::default(); LEFT_ROWS];
    }

    /// Context of the use_y_palette flag: how many of above/left have one.
    pub fn y_context(&self, bx: usize, by: usize) -> usize {
        usize::from(self.above(bx).y_size > 0) + usize::from(self.left(by).y_size > 0)
    }

    /// dav1d_read_pal_plane for luma.
    pub fn read_y(
        &self,
        msac: &mut Msac,
        cdf: &mut ModeCdf,
        size_context: usize,
        bx: usize,
        by: usize,
    ) -> Palette {
        self.read_plane(msac, cdf, LUMA, size_context, bx, by)
    }

    /// dav1d_read_pal_uv: the U palette (cached like luma), then V coded
    /// on its own with the same size. `bx`/`by` are the block's luma position.
    pub fn read_uv(
        &self,
        msac: &mut Msac,
        cdf: &mut ModeCdf,
        size_context: usize,
        bx: usize,
        by: usize,
    ) -> [Palette; 2] {
        let u = self.read_plane(msac, cdf, CHROMA_U, size_context, bx, by);
        let mut v = Palette { size: u.size, colours: [0; MAX_PALETTE] };
        let bits = self.bit_depth;
        let max = (1 << bits) - 1;
        if msac.bool_equi() {
            let delta_bits = bits - 4 + msac.bools(2);
            let mut previous = msac.bools(bits) as i32;
            v.colours[0] = previous as u16;
            for colour in &mut v.colours[1..v.size] {
                let mut delta = msac.bools(delta_bits) as i32;
                if delta != 0 && msac.bool_equi() {
                    delta = -delta;
                }
                previous = (previous + delta) & max;
                *colour = previous as u16;
            }
        } else {
            for colour in &mut v.colours[..v.size] {
                *colour = msac.bools(bits) as u16;
            }
        }
        [u, v]
    }

    /// Records the block's palettes for its neighbours; call it for every
    /// block of the tile, with size-0 palettes when it has none.
    pub fn finish_block(
        &mut self,
        bx: usize,
        by: usize,
        bw4: usize,
        bh4: usize,
        palettes: &BlockPalette,
    ) {
        let record = |entry: &mut NeighbourPalette| {
            entry.y_size = palettes.y.size;
            entry.uv_size = palettes.u.size;
            if palettes.y.size > 0 {
                entry.colours[LUMA] = palettes.y.colours;
            }
            if palettes.u.size > 0 {
                entry.colours[CHROMA_U] = palettes.u.colours;
                entry.colours[CHROMA_V] = palettes.v.colours;
            }
        };
        // Columns past the tile are never read, so blocks overhanging the
        // frame edge are clipped.
        let first = bx - self.column_start;
        let last = (first + bw4).min(self.above.len());
        self.above[first..last].iter_mut().for_each(record);
        let row = by % LEFT_ROWS;
        self.left[row..row + bh4].iter_mut().for_each(record);
    }

    fn above(&self, bx: usize) -> &NeighbourPalette {
        &self.above[bx - self.column_start]
    }

    fn left(&self, by: usize) -> &NeighbourPalette {
        &self.left[by % LEFT_ROWS]
    }

    fn read_plane(
        &self,
        msac: &mut Msac,
        cdf: &mut ModeCdf,
        plane: usize,
        size_context: usize,
        bx: usize,
        by: usize,
    ) -> Palette {
        let size = msac.symbol(&mut cdf.pal_sz[plane][size_context], 6) + MIN_PALETTE;
        let (cache, cache_len) = self.neighbour_cache(plane, bx, by);
        let mut used = [0u16; MAX_PALETTE];
        let mut used_len = 0;
        for &colour in &cache[..cache_len] {
            if used_len >= size {
                break;
            }
            if msac.bool_equi() {
                used[used_len] = colour;
                used_len += 1;
            }
        }

        let mut palette = Palette { size, colours: [0; MAX_PALETTE] };
        if used_len == size {
            palette.colours = used;
            return palette;
        }
        let fresh = self.read_new_colours(msac, plane, size - used_len);
        let (mut from_cache, mut from_fresh) = (0, 0);
        for colour in &mut palette.colours[..size] {
            let take_cache = from_cache < used_len
                && (from_fresh >= fresh.len() || used[from_cache] <= fresh[from_fresh]);
            if take_cache {
                *colour = used[from_cache];
                from_cache += 1;
            } else {
                *colour = fresh[from_fresh];
                from_fresh += 1;
            }
        }
        palette
    }

    /// Ascending colours coded as deltas; luma deltas are at least one.
    fn read_new_colours(&self, msac: &mut Msac, plane: usize, count: usize) -> Vec<u16> {
        let bits = self.bit_depth;
        let max = (1 << bits) - 1;
        let minimum_step = i32::from(plane == LUMA);
        let mut previous = msac.bools(bits) as i32;
        let mut colours = vec![previous as u16];
        if count > 1 {
            let mut delta_bits = bits - 3 + msac.bools(2);
            while colours.len() < count {
                let delta = msac.bools(delta_bits) as i32;
                previous = (previous + delta + minimum_step).min(max);
                colours.push(previous as u16);
                if previous + minimum_step >= max {
                    colours.resize(count, max as u16);
                    break;
                }
                let room = (max - previous - minimum_step) as u32;
                delta_bits = delta_bits.min(1 + room.ilog2());
            }
        }
        colours
    }

    /// Sorted, deduplicated merge of the left and (within a 64-row band)
    /// above palettes.
    fn neighbour_cache(
        &self,
        plane: usize,
        bx: usize,
        by: usize,
    ) -> ([u16; 2 * MAX_PALETTE], usize) {
        let size_of = |entry: &NeighbourPalette| {
            if plane == LUMA { entry.y_size } else { entry.uv_size }
        };
        let left = self.left(by);
        let left_colours = &left.colours[plane][..size_of(left)];
        let above_colours: &[u16] = if by & ABOVE_REUSE_ROW_MASK != 0 {
            let above = self.above(bx);
            &above.colours[plane][..size_of(above)]
        } else {
            &[]
        };

        let mut cache = [0u16; 2 * MAX_PALETTE];
        let mut len = 0;
        let mut push = |colour: u16| {
            if len == 0 || cache[len - 1] != colour {
                cache[len] = colour;
                len += 1;
            }
        };
        let (mut l, mut a) = (0, 0);
        while l < left_colours.len() && a < above_colours.len() {
            if left_colours[l] < above_colours[a] {
                push(left_colours[l]);
                l += 1;
            } else {
                if above_colours[a] == left_colours[l] {
                    l += 1;
                }
                push(above_colours[a]);
                a += 1;
            }
        }
        left_colours[l..].iter().chain(&above_colours[a..]).for_each(|&c| push(c));
        (cache, len)
    }
}

/// dav1d's read_pal_indices: one index per sample of the coded block, row
/// by row, with columns and rows outside the frame copied from the last
/// visible ones. `plane` is 0 for luma and 1 for chroma.
pub fn read_indices(
    msac: &mut Msac,
    cdf: &mut ModeCdf,
    plane: usize,
    palette_size: usize,
    area: IndexArea,
) -> Vec<u8> {
    let stride = area.block_w4 * 4;
    let (width, height) = (area.visible_w4 * 4, area.visible_h4 * 4);
    let mut indices = vec![0u8; stride * area.block_h4 * 4];
    indices[0] = msac.uniform(palette_size as u32) as u8;
    let cdfs = &mut cdf.color_map[plane][palette_size - MIN_PALETTE];

    // Wavefront order: anti-diagonals from the top-left corner.
    for diagonal in 1..width + height - 1 {
        let first = diagonal.min(width - 1);
        let last = (diagonal + 1).saturating_sub(height);
        for x in (last..=first).rev() {
            let y = diagonal - x;
            let at = |dx: usize, dy: usize| indices[(y - dy) * stride + x - dx];
            let neighbours = match (x > 0, y > 0) {
                (false, _) => Neighbours::One(at(0, 1)),
                (true, false) => Neighbours::One(at(1, 0)),
                (true, true) => {
                    Neighbours::Three { left: at(1, 0), top: at(0, 1), top_left: at(1, 1) }
                }
            };
            indices[y * stride + x] = if palette_size == MIN_PALETTE {
                read_binary_index(msac, cdfs, neighbours)
            } else {
                read_index(msac, cdfs, palette_size, neighbours)
            };
        }
    }
    replicate_invisible(&mut indices, stride, width, height);
    indices
}

#[derive(Clone, Copy)]
enum Neighbours {
    One(u8),
    Three { left: u8, top: u8, top_left: u8 },
}

/// Two colours: dav1d's shortcut where the index is a bit flipping the
/// most likely colour.
fn read_binary_index(msac: &mut Msac, cdfs: &mut [[u16; 8]; 5], neighbours: Neighbours) -> u8 {
    let (context, likely) = match neighbours {
        Neighbours::One(colour) => (0, colour),
        Neighbours::Three { left, top, top_left } => {
            let same_top_left = top == left;
            let same_top_corner = top == top_left;
            let context =
                2 + usize::from(same_top_left) + usize::from(same_top_left && same_top_corner);
            (context, if same_top_left { top } else { top_left })
        }
    };
    u8::from(msac.bool_adapt(&mut cdfs[context])) ^ likely
}

fn read_index(
    msac: &mut Msac,
    cdfs: &mut [[u16; 8]; 5],
    palette_size: usize,
    neighbours: Neighbours,
) -> u8 {
    let (context, priority): (usize, &[u8]) = match neighbours {
        Neighbours::One(colour) => (0, &[colour]),
        Neighbours::Three { left, top, top_left } => {
            if top == left && top == top_left {
                (4, &[top])
            } else if top == left {
                (3, &[top, top_left])
            } else if top == top_left || left == top_left {
                (2, &[top_left, if top == top_left { left } else { top }])
            } else {
                (1, &[top.min(left), top.max(left), top_left])
            }
        }
    };
    let rank = msac.symbol(&mut cdfs[context], palette_size - 1);
    resolve_colour(rank, priority)
}

/// Ranks first pick the priority colours, then the remaining colours in
/// ascending order (dav1d's resolve_pal_color without its lookup table).
fn resolve_colour(rank: usize, priority: &[u8]) -> u8 {
    if let Some(&colour) = priority.get(rank) {
        return colour;
    }
    (0..MAX_PALETTE as u8)
        .filter(|colour| !priority.contains(colour))
        .nth(rank - priority.len())
        .expect("rank is below the palette size")
}

/// dav1d's pal_idx_finish without the 4-bit packing.
fn replicate_invisible(indices: &mut [u8], stride: usize, width: usize, height: usize) {
    for row in indices.chunks_exact_mut(stride).take(height) {
        let last = row[width - 1];
        row[width..].fill(last);
    }
    let last_row = (height - 1) * stride;
    for y in height..indices.len() / stride {
        indices.copy_within(last_row..last_row + stride, y * stride);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::av1::cdf_tables::DEFAULT_MODE;

    fn palette(colours: &[u16]) -> Palette {
        let mut palette = Palette { size: colours.len(), colours: [0; MAX_PALETTE] };
        palette.colours[..colours.len()].copy_from_slice(colours);
        palette
    }

    #[test]
    fn cache_merges_left_and_above_within_a_band() {
        let mut state = PaletteState::new(0, 16, 8);
        let above = BlockPalette { y: palette(&[2, 5, 10]), ..BlockPalette::default() };
        state.finish_block(4, 0, 4, 4, &above);
        let left = BlockPalette { y: palette(&[1, 5, 9]), ..BlockPalette::default() };
        state.finish_block(0, 4, 4, 4, &left);
        let (cache, len) = state.neighbour_cache(LUMA, 4, 4);
        assert_eq!(&cache[..len], &[1, 2, 5, 9, 10]);
        assert_eq!(state.y_context(4, 4), 2);

        // Row 16 starts a new 64-sample band, so only the left palette counts.
        state.finish_block(0, 16, 4, 4, &left);
        let (cache, len) = state.neighbour_cache(LUMA, 4, 16);
        assert_eq!(&cache[..len], &[1, 5, 9]);
    }

    #[test]
    fn superblock_row_start_forgets_left() {
        let mut state = PaletteState::new(0, 16, 8);
        let block = BlockPalette { y: palette(&[3, 4]), ..BlockPalette::default() };
        state.finish_block(0, 0, 2, 2, &block);
        state.start_superblock_row();
        assert_eq!(state.left(0).y_size, 0);
        assert_eq!(state.above(0).y_size, 2);
    }

    #[test]
    fn ranks_skip_priority_colours() {
        assert_eq!(resolve_colour(0, &[3, 1]), 3);
        assert_eq!(resolve_colour(1, &[3, 1]), 1);
        assert_eq!(resolve_colour(2, &[3, 1]), 0);
        assert_eq!(resolve_colour(3, &[3, 1]), 2);
        assert_eq!(resolve_colour(4, &[3, 1]), 4);
    }

    #[test]
    fn invisible_samples_copy_the_last_visible_ones() {
        let mut indices = vec![0, 1, 9, 9, 2, 3, 9, 9, 9, 9, 9, 9];
        replicate_invisible(&mut indices, 4, 2, 2);
        assert_eq!(indices, vec![0, 1, 1, 1, 2, 3, 3, 3, 2, 3, 3, 3]);
    }

    #[test]
    fn indices_stay_inside_the_palette() {
        let data = [0x5A, 0x13, 0xC7, 0x88, 0x21, 0xF0, 0x3D, 0x96, 0x47, 0xE2];
        for size in MIN_PALETTE..=MAX_PALETTE {
            let mut msac = Msac::new(&data, false);
            let mut cdf = DEFAULT_MODE.clone();
            let area = IndexArea { block_w4: 4, block_h4: 2, visible_w4: 3, visible_h4: 1 };
            let indices = read_indices(&mut msac, &mut cdf, 0, size, area);
            assert_eq!(indices.len(), 16 * 8);
            assert!(indices.iter().all(|&i| usize::from(i) < size));
            assert_eq!(indices[15], indices[11]);
            assert_eq!(indices[7 * 16..], indices[3 * 16..4 * 16]);
        }
    }
}
