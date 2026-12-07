<!--
Module: mirante.documentation.architecture
Purpose: Subsystem boundaries, data flow and implementation status.
Created: 2026-11-16
Architecture: STYLE_GUIDE.md owns coding rules; this file owns structure.
-->

# Mirante architecture

Mirante is a GTK 3 image viewer for Ubuntu, Debian and Linux Mint, written in
Rust 2024. It opens BMP, PNG, JPEG, TIFF, PSD, HEIC, AVIF, WebP, camera RAW, SVG
and CorelDRAW files, crops and colour-corrects them non-destructively, and manages
colour with ICC profiles end to end. Apart from `gtk`, every line (codecs,
compression, colour, vector drawing and font reading) is ours.

## Workspace

```
crates/
  mirante-core    Image, ColorSpace, Decoder/Encoder traits, PluginRegistry, parallel helper
  mirante-codec   shared primitives: ByteReader, inflate/deflate, gzip, ZIP, CRC/Adler,
                  PackBits, TIFF IFDs, ISO-BMFF boxes, YCbCr/CMYK conversion
  mirante-color   ICC parser (matrix/TRC, CMYK lookup tables), curves, Lab,
                  working/display/export transforms
  mirante-vector  vector drawing: paths, strokes, gradients, patterns, masks,
                  filter effects, and system fonts (TrueType/CFF) laid out as text
  mirante-edit    Edits { crop, adjustments }, crop, area-average downscale
  mirante-raw     shared RAW parts: sensor planes, CFA patterns, demosaicing, camera
                  colour table, and `develop` (NativeRaw → linear Rec. 2020)
  mirante-plugin  plugin processes: MIRI pipe protocol, manifests, install/remove,
                  default-viewer claiming, and the mirante-plugin-admin helper
  mirante-app     the `mirante` binary: GTK window, settings, i18n, theme, rendering
plugins/
  bmp png jpeg tiff psd heic raw   one crate per format: a library (`register`) and
  svg cdr avif webp                a `mirante-plugin-<id>` executable
  raw/makers/<maker>               canon fuji nikon olympus panasonic pentax sony:
                                   one library per camera maker, each `decode → NativeRaw`
packaging/        .desktop template, icon, polkit policy, Debian control and scripts
assets/flags/     language flags for the title-bar menu
```

Dependencies point one way: `core` ← `codec` ← plugins; `core` ← `color`, `edit`,
`plugin`; everything ← `app`. The app links only the PNG library (for its flag
icons); every format reaches it through a plugin process. A plugin may use another plugin's public functions (RAW and
HEIC call `mirante_format_jpeg`; TIFF calls it for JPEG compression; SVG calls PNG
and JPEG for embedded images; AVIF runs inside HEIC's HEIF pipeline). SVG and CorelDRAW draw with `mirante-vector`.

## Plugins

Each format is a separate executable, `mirante-plugin-<id>`, whose `main` is one
call to `mirante_plugin::serve(register)`. Rust has no stable ABI and the
workspace forbids `unsafe`, so loading `.so` files is not an option. Processes
also mean a decoder that crashes on a hostile file only fails that file.

- **Protocol.** `<exe> decode` reads the file on stdin and writes a MIRI image
  on stdout: a 20-byte header, the ICC profile, then RGBA samples as u16 for
  encoded colour or f32 for linear data. `<exe> encode` does the reverse;
  formats that trade size for fidelity also take `lossless` or a quality
  `0`–`100` (`Quality` in mirante-core). Errors go to stderr as
  `unsupported: …` or `corrupt: …` with a non-zero exit.
- **Manifest.** `<exe> manifest` prints `plugin.ini`: id, name, version,
  executable, extensions, MIME types, magic bytes (`offset:hex`), whether it
  writes and whether it takes a quality. The build generates it, so it always matches the code. The viewer
  matches magic itself and starts a process only to decode or save.
- **Choosing a decoder.** A decoder whose magic **and** extension both match
  wins, then magic alone, then extension alone. This is how a `.nef` (TIFF
  magic) reaches the RAW plugin while a `.tif` reaches TIFF.
- **Where plugins live,** searched in order (the first copy of an id wins):
  `~/.local/share/mirante/plugins` (for me), `/usr/local/lib/mirante/plugins`
  (installed for everyone), `/usr/lib/mirante/plugins` (shipped in the package),
  plus `MIRANTE_PLUGIN_PATH` for development. Each plugin is a `<id>/` folder.
- **Bundles.** A `.mirante-plugin` file is a ustar archive of that folder,
  made by `mirante-plugin-admin pack` (and readable by `tar`).
- **Settings → Plugins.** *Install…* asks "Just me" or "Everyone". *Remove* on
  a personal plugin deletes it; on a shared plugin it asks again: "Just me"
  turns it off in the user's settings, "Everyone" runs
  `pkexec /usr/lib/mirante/mirante-plugin-admin remove <id>`. That deletes a
  `/usr/local` plugin, or lists a packaged one in `/etc/mirante/disabled-plugins`,
  because dpkg owns those files. *Restore* undoes either. The viewer never runs
  as root; the polkit policy names only the helper.
- **File associations follow plugins.** After every system change the helper
  rewrites the .desktop entry (in `/usr/local/share/applications` when it
  differs from the package's) and claims the new MIME types as defaults. For
  personal plugins, the viewer writes `~/.local/share/applications` and
  `~/.config/mimeapps.list`, without overriding a choice the user already made.

Decoders return pixels in the file's own colour space, tagged with `ColorSpace`
(`Srgb`, `LinearSrgb`, `LinearRec2020` or the embedded `Icc` bytes). They apply
EXIF/TIFF orientation with `Image::oriented`. Encoders receive sRGB in 0..1.

| Format | Read | Write | Notes |
|---|---|---|---|
| BMP | core, v3–v5 headers, 1–32 bit, RLE4/8, bitfields, v5 ICC | — | |
| PNG | all colour types/depths, tRNS, Adam7, iCCP | 16-bit, sRGB chunk | own inflate/deflate |
| JPEG | baseline, progressive, any subsampling, CMYK/YCCK, ICC, EXIF orientation | baseline 4:2:0, q92 | lossless SOF3 for DNG |
| TIFF | strips/tiles, LZW, Deflate, PackBits, JPEG, predictors, float | 16-bit Deflate | BigTIFF unsupported |
| PSD | merged composite, 8/16/32-bit, RGB/grey/CMYK/indexed | — | layers not composited |
| HEIC | HEIF container (grid, alpha, irot/imir/clap, ICC/nclx) with our HEVC intra decoder; JPEG items | — | Main/Main 10/Main Still Picture, 4:0:0–4:4:4, up to 12-bit |
| AVIF | HEIF container shared with HEIC, with our AV1 decoder for `av01` items | — | still images (key/intra frames), 8–12-bit, 4:0:0–4:4:4 |
| WebP | lossy (VP8) and lossless (VP8L), ALPH alpha, ICC, EXIF orientation | lossy at a chosen quality with ALPH alpha, or lossless | animations show their first frame |
| RAW | DNG: full pipeline; others: largest embedded JPEG preview | — | see below |
| SVG | SVG 1.1 and .svgz: shapes, paths, CSS, gradients, patterns, clipping, masks, markers, text, filters, embedded images | — | see Vector |
| CorelDRAW | CDR 6 to 2017+, RIFF and ZIP packages: first page | — | see Vector |

### RAW

The RAW plugin is a thin dispatcher (`plugins/raw/src/decode.rs`). DNG files
go to `dng.rs`. Every other format goes to its maker crate, chosen by the TIFF
Make tag, or by container for RAF and CR3. A maker crate only decodes the
file into a `NativeRaw` (`crates/mirante-raw/src/frame.rs`): photosites, CFA
pattern, visible area, black and white levels, as-shot white balance, camera
name and orientation. It never demosaics or converts colour.

`mirante_raw::develop` does the rest for every maker. It normalises, demosaics
(Malvar–He–Cutler for Bayer, a dedicated X-Trans path for Fujifilm), applies
white balance, converts with the camera's matrix to linear Rec. 2020, and clips
highlights to neutral. The camera matrix comes from a table generated from
dcraw's `adobe_coeff` (`tools/camera_table.py`). Cameras newer than the table
get a matrix fitted against their own embedded preview. DNG uses the same
steps with the matrices stored in the file.

If a maker decoder fails or meets a variant it doesn't handle, the viewer
shows the embedded full-size JPEG preview instead, so a file always opens.

Shared pieces live in `mirante-raw`: `bits` (MSB-first bit reader, Huffman
tables, the two-column predictor), `tiff_raw` (raw IFD, strips, CFA pattern,
maker note, names), `unpack` (packed samples), `levels`, `demosaic`, `color`,
`camera` + `camera_table` and `fit`. Maker crates only hold what is specific to
their format.

Every sample below decodes **bit-exactly** like LibRaw 0.21; white balance,
levels and CFA phase match too. Samples are CC0 files from raw.pixls.us, used
for verification only and not in the repository.

| Maker | Formats | Verified on |
|---|---|---|
| Canon | CR2 (Bayer and sRAW/mRAW, lossless JPEG slices), CR3 (CRX lossless "RAW" and lossy "CRAW") | 5D Mark III Bayer and sRAW, 80D sRAW, R6 RAW and CRAW |
| Nikon | NEF (uncompressed, lossy and lossless Huffman, 12/14-bit) | D750 ×3, Z 6 |
| Pentax | PEF (Pentax Huffman, uncompressed) | K-1 |
| Sony | ARW (ARW2 compressed, uncompressed; SR2 decryption) | A7 III ×2 |
| Olympus | ORF (Olympus compression, 12-bit packed) | E-M10 Mark III |
| Panasonic | RW2 (RawFormat 4) | G9 |
| Fujifilm | RAF (lossless compressed X-Trans/Bayer, uncompressed) | X-T3, X100F ×2 |

Colour: 571 cameras come from the dcraw table and land within 0.3–2.3 chroma
units of LibRaw. Newer cameras (R6, X-T3, Z 6 among the samples) get a matrix
fitted to their smallest adequate preview, and match those previews more
closely than LibRaw does. Decode plus develop takes 0.12–0.45 s per file, and
about 1 s for the 26 MP X-Trans X-T3 (release build).

Known gaps, each falling back to the preview:
- CRAW with several tiles (R5-class sensors).
- Lossless-JPEG ARW and ARW1.
- RW2 RawFormat 5 and later.
- Lossy compressed RAF and SuperCCD.
- Older Nikons whose white balance is only in the encrypted block (these
  develop, but without the camera's white balance).

X-Trans demosaicing still shows faint purple specks on fine bright detail.

### HEIC

`plugins/heic/src/hevc/` is our HEVC intra decoder. It covers NAL and
parameter-set parsing, CABAC, the coding tree, intra prediction, the inverse
transforms with scaling lists, deblocking and SAO, including tiles, wavefront,
slices, dependent slices, PCM and lossless coding. HEIC stills are intra-only,
so P/B slices are rejected.

Output is bit-exact with ffmpeg and libde265 on:
- 75 of 77 x265 streams (the other two match libde265);
- about 500 hand-made streams covering tiles, slices and PCM;
- all 1102 HEVC items of 20 iPhone photos.

Grids of HEVC tiles (iPhones use 512x512) are decoded in parallel and stitched
as YCbCr planes before a single conversion to RGB, so chroma upsampling crosses
tile seams. A whole photo then matches an independent reference within
0.002/255. A 12 MP photo takes 0.2–0.4 s.

Range-extension tools that no local encoder produces are implemented but not
reference-checked.

### AVIF

AVIF is HEIF with AV1-coded items, so the AVIF plugin passes an `ItemCodec`
for `av01` items (configured by `av1C`) to `mirante_format_heic::decode_with`.
The HEIF side then handles grids, alpha, colour and geometry exactly as for
HEIC. Without a `colr` box, the colour description in the AV1 sequence header
is used.

`plugins/avif/src/av1/` is our AV1 decoder for still images, ported from dav1d
(BSD-2-Clause). It decodes key and intra-only frames:
- `obu.rs` and `bits.rs` parse the headers, `msac.rs` is the symbol decoder,
  and `cdf_tables.rs` holds dav1d's default probabilities (generated).
- `block.rs` parses partitions and blocks and reconstructs each one:
  `predict.rs` (intra, filter intra, CfL), `palette.rs`, `intrabc.rs` (block
  copy), `residual.rs` with `scan.rs` and `quant.rs`, and `transform.rs`.
- `frame.rs` decodes every tile, then runs `deblock.rs`, `cdef.rs` and
  `restoration.rs` over the whole frame.

Super-resolution, film grain and frames split over several tile groups are
not supported (none of them appear in AVIF stills from common encoders).

Output is bit-exact with libdav1d on streams from libaom, rav1e and SVT-AV1:
8, 10 and 12 bits; 4:2:0, 4:2:2, 4:4:4 and monochrome; lossless; quantizer
matrices; delta q; segmentation; tiles; 128x128 superblocks; screen content
(palettes and block copy). A 4K image takes about 0.5 s.

### WebP

`plugins/webp` decodes WebP with our own code, ported from libwebp
(BSD-3-Clause):
- `container.rs` walks the RIFF chunks (`VP8 `, `VP8L`, `VP8X`, `ALPH`,
  `ICCP`, `EXIF`, `ANMF`). An animation shows its first frame on a
  transparent canvas, as libwebp's animation decoder starts.
- `vp8/` decodes lossy keyframes: `bool_decoder.rs`, the default
  probabilities in `tables.rs` (generated), `predict.rs` (intra prediction and
  inverse transforms) and `filter.rs` (simple and normal loop filters, run
  over the finished frame).
- `yuv.rs` converts to RGB with libwebp's default "fancy" chroma upsampling
  and fixed-point BT.601 maths, so colours match libwebp exactly.
- `lossless/` decodes VP8L: Huffman codes, LZ77 with the colour cache, and
  the predictor, cross-colour, subtract-green and colour-indexing transforms.
- `alpha.rs` decodes the ALPH plane of lossy images (raw or VP8L-coded,
  with its spatial filters).

Output is bit-exact with libwebp on 3317 files from its encoder (through
Pillow, ffmpeg and its own API): every quality and method, segments, simple
and normal loop filters, 1 to 8 token partitions, lossless images with
palettes of every size, all alpha filters, odd sizes down to 1x1, and
animations. Alpha dithering, an optional libwebp output setting, is not done. A
12 MP lossy photo decodes in about 0.4 s.

Encoding is ours too, following libwebp's defaults (`encode.rs` writes the
container):
- `vp8/encode/` is libwebp's method 4: `analysis.rs` sorts macroblocks into
  four segments by detail so smooth areas get finer quantizers; each
  macroblock then tries every 16x16, 4x4 and chroma mode and keeps the lowest
  rate-distortion score (`cost.rs`, `quant.rs`, `transform.rs`), with chroma
  DC error diffusion below quality 99. Macroblocks are rebuilt with the
  decoder's own code, and token probabilities are fitted before writing.
  Quality maps to quantizers as in libwebp, so files come out within about 1%
  of libwebp's size and PSNR at the same quality. An 8 MP photo takes about
  1.4 s.
- `lossless/encode/` writes VP8L like libwebp's method 4: palette or
  predictor, cross-colour and subtract-green transforms chosen by entropy,
  hash-chain LZ77 with a cost-based reparse, a colour cache and per-tile
  prefix codes. Files are 0.93-1.02x libwebp's size; a 12 MP photo takes
  about 3 s. `alpha.rs` writes the ALPH plane of lossy files with it.
- `yuv.rs` converts RGBA to Y'CbCr 4:2:0 with alpha-weighted chroma and, like
  libwebp, flattens wholly transparent areas, whose colour nobody sees.

### Vector

`mirante-vector` turns paths into pixels without any library. Curves are
flattened to polylines, strokes become small polygons wound the same way, and
a 16-sample scanline rasterizer computes anti-aliased coverage that a `Paint`
(colour, linear or radial gradient, or bitmap pattern) colours on a
premultiplied `Canvas`. Clipping uses coverage masks; group opacity, masks and
filters draw into layers. Text uses installed fonts, read directly from their
TrueType or CFF outlines; generic and Windows family names map to the fonts
fontconfig would pick on Ubuntu and Debian.

Vector art is drawn at its natural size, enlarged so the longer side is at
least 2048 pixels and reduced if over 8192, so it stays sharp when zoomed.

The SVG plugin parses XML (with DTD entities) and CSS itself, cascades
presentation attributes, style sheets and `style`, and follows SVG 1.1
painting rules. Filters cover blur, offset, flood, composite, merge, blend,
colour matrix, component transfer and morphology, in linear RGB unless the
filter asks for sRGB. Against librsvg, 293 of 310 system SVGs match closely;
the rest differ in font choice or small details. Linked (non-embedded) images
cannot be shown, because a plugin only receives the file's own bytes.

The CorelDRAW plugin's record layouts are ported from libcdr (MPL-2.0). It
reads the chunk tree (including compressed `cmpr` lists and the X6+ split
data files), styles, fills, outlines, transforms, text and bitmaps, and draws
the first page. It goes beyond libcdr in drawing PowerClip contents, bold and
italic text and multi-run text styles. CMYK colours use the file's embedded
CMYK profile, or else CorelDRAW's own preview formula. Not drawn: text on a
path, effects such as blends, contours, lenses and fountain transparency,
vector pattern fills, and embedded OLE objects. Checked by eye against the
previews CorelDRAW stores in 66 files from versions 10 to 2017.

## Colour pipeline

```
file pixels ──(source profile)──▶ linear Rec. 2020 working image ──(edits)──▶
    ├─▶ monitor profile ─▶ premultiplied ARGB32 ─▶ Cairo      (preview)
    └─▶ sRGB 0..1 ─▶ encoder                                  (Export)
```

`mirante-color` parses matrix/TRC ICC profiles (v2 and v4: XYZ colorants,
`curv` and `para` curves, grey `kTRC`). That covers sRGB, Adobe RGB, Display P3,
ProPhoto, camera profiles and most monitor profiles. LUT-only and CMYK profiles
are reported as unsupported and treated as sRGB (CMYK decoders convert naively).
Each conversion is curve → one 3x3 matrix through D50 XYZ → inverse curve, with
curves flattened to 4096-entry tables and work split across cores.

Linear Rec. 2020 keeps wide-gamut colours (RAW, P3 photos) intact while editing;
clipping only happens on the way to the monitor or the file.

The display profile is chosen in Settings (`display_profile::Choice`):
- **Current monitor** (the default): colord over D-Bus for the monitor the
  window is on, or sRGB if it has none. It is looked up again when the window
  moves to another monitor.
- **A preset** from `mirante_color::Preset`: sRGB, Display P3, Adobe RGB (1998)
  or Rec. 2020 (BT.1886 gamma).
- **A custom ICC file** loaded with *Load…*. It then appears in the list by its
  file name; if it becomes unreadable, the monitor's profile is used.

## Editing

`Edits` is a small `Copy` value with three parts:
- an `Orientation`: 0–3 clockwise quarter turns after an optional mirror,
  which covers every rotation and flip;
- an optional `CropRect`, in displayed pixels, so a crop follows the picture
  when it is rotated or flipped (`Edits::reorient` moves it);
- `Adjustments`: exposure in EV; contrast, saturation, temperature and tint in
  -1..1.

The source image is never modified. `Edits::apply` works in this order:
1. maps the crop back to source pixels and crops;
2. optionally downscales (area averaging in linear light);
3. turns and mirrors the image with `Image::oriented`;
4. adjusts.

Turning after cropping and shrinking keeps previews cheap. The same function
serves the preview and the full-resolution export.

Editing is non-destructive for every format; no image file is ever written over.
- `edit_store.rs` keeps each image's edits as `key=value` lines
  (`Edits::to_text`) in `$XDG_DATA_HOME/mirante/edits/<key>.edits`.
- The key is a 64-bit FNV-1a hash of the file's size and its first and last
  64 KiB. It follows the content, so edits survive renaming or moving a photo.
- Edits are saved 400 ms after the last change, when switching images and on
  closing, and they come back when the file is opened again.
- *Revert to Original* removes them.
- *Export…* writes a new file with the edits applied. Its default name is
  `<name>-edited.<ext>`, and exporting over the original is refused. The
  dialog offers one filter per writable format (PNG, JPEG, TIFF, WebP);
  choosing a filter changes the name's extension, and a name without a
  writable extension gets the chosen one. A format that takes a quality
  (WebP) then asks for one, 0–100 or lossless, and remembers the answer.

## Application

- `window.rs` owns the `Document` (path, shared working image, edits, store key).
  The title bar holds only the file name, the language flag and Settings.
- `toolbar.rs` is the bottom bar of large flat buttons, in three groups:
  Open/Close/Previous/Next; Rotate/Flip, Crop, Adjust; Zoom out/Fit/Zoom in,
  Revert, Export. While cropping it swaps to Cancel and Apply.
- Ctrl+R rotates right and Ctrl+Shift+R rotates left. Rotating and flipping act
  on the picture as displayed and are paused while cropping.
- `style.rs` adds the dark photo canvas, the toolbar's padding and rounded
  tool buttons on top of Yaru. Each tool group has its own colour (`Tint`),
  used for its icons and a faint hover or checked background: blue browse,
  purple rotate/flip, orange crop, teal zoom, red revert, green export. Adjust
  shows a drawn red/green/blue additive triad. The bar stays visible with no
  image loaded, so Open is always at hand; the empty canvas shows only an icon.
- Images with transparent parts (SVG art, PNG) are shown over a light
  checkerboard, so dark artwork stays visible on the dark canvas.
- Cropping:
  - The selection starts as the whole image (or the current crop), with
    handles on its corners and edges.
  - Dragging a handle resizes it, dragging inside moves it, and dragging
    outside draws a new one. The cursor shows which.
  - A bar under the image offers Cancel and Apply (also Escape and Enter).
    Applying the whole image removes the crop.
  - `crop_tool.rs` holds this geometry as plain, tested maths; `viewer.rs`
    draws the frame, the rule-of-thirds overlay and the handles.
- Zoom:
  - The mouse wheel zooms around the pointer; zooming out past the window
    returns to fit.
  - Ctrl+plus / Ctrl+minus zoom around the centre; Ctrl+0 fits; Ctrl+1 is 100%.
    The plain keys work too.
  - A zoomed image pans by dragging, or with Shift+wheel.
- `render.rs` renders off the main loop. One render runs at a time and only the
  newest request waits, so slider drags never queue work. A render is skipped
  when image, edits, size and display profile are unchanged (lazy rendering).
- `adjust_panel.rs` is the colour popover; `document.rs` loads, exports and
  finds folder neighbours without GTK.
- `settings_dialog.rs` holds the display profile choice and the plugin
  manager. It is not modal: a modal parent makes GTK 3 file choosers opened
  from it ignore every click.
- `plugins.rs` keeps the live registry and reloads it after changes.
- `dialogs.rs` is the shared file-chooser, question and error code, built from
  GTK's own modal dialogs.
- `i18n.rs` is the title-bar language menu used in our previous projects (flag
  button, popover with native names, per-user choice, live re-translation).
  Languages: Português (Brasil), English, Ελληνικά, Español. `translations.rs`
  stores each string with all three translations, so a missing one fails the build.
- `theme.rs` applies Yaru (or Yaru-dark, following the desktop) unless the
  desktop already uses a Yaru variant, which keeps its accent colour.
- `settings.rs` stores `language`, `display-profile` and `disabled-plugins` in
  `$XDG_CONFIG_HOME/mirante/settings`.

## Distribution

Targets: Ubuntu 22.04, 24.04 and 26.04+, Linux Mint 21 and 22, Debian 12 and 13
(LMDE 6 and 7), all of which ship GTK 3.24 and Yaru. The binaries need glibc 2.34; the
newer `pidfd_*` functions Rust's standard library uses are weak references,
so a build on a newer system still runs there.

`./build.sh` uses rustup's stable toolchain, checks formatting, clippy and
tests, then builds once and packages once per line of
`packaging/debian/targets`. It writes `dist/mirante_<version>+<distro>_<arch>.deb`
with that system's package names (`libgtk-3-0` or `libgtk-3-0t64`, `pkexec` or
`policykit-1`). Users need no Rust.

The packages depend on `libc6 (>= 2.34)`, GTK 3, `yaru-theme-gtk`,
`yaru-theme-icon` and `pkexec`. It
ships the seven plugins in `/usr/lib/mirante/plugins`, the bundles are also
written to `dist/plugins/`, and installing it makes Mirante the default image
viewer: `postinst` runs `mirante-plugin-admin refresh`. That writes every
plugin MIME type to `/etc/xdg/mimeapps.list` and to any desktop-specific
`/etc/xdg/*-mimeapps.list`, which outrank the distribution defaults in
`/usr/share` on GNOME, Cinnamon, MATE and Xfce. The previous values are saved in
`/var/lib/mirante/previous-defaults`. `prerm` runs `release-defaults`, which
restores them unless an administrator changed them since. A user's own choice
in `~/.config/mimeapps.list` is never overridden. Purging also removes
admin-installed plugins and `/etc/mirante`.

To run from the source tree after `./build.sh`:
`MIRANTE_PLUGIN_PATH=target/plugins target/release/mirante`.

## Status

| Area | State |
|---|---|
| Core, registry, colour engine, edits | Done, unit-tested |
| PNG, JPEG, TIFF, BMP, PSD codecs | Done, checked against PIL |
| DNG, RAW previews, HEIF container | Done, synthetic tests |
| Native maker RAW decoders | Done; bit-exact with LibRaw on 17 CC0 samples |
| HEVC intra decoder (HEIC) | Done; bit-exact against ffmpeg/libde265 |
| AV1 intra decoder (AVIF) | Done; bit-exact against libdav1d on libaom, rav1e and SVT-AV1 streams |
| WebP (VP8, VP8L, alpha) | Done; decoder bit-exact against libwebp, encoders checked with it |
| SVG | Done; compared with librsvg on 310 system files |
| CorelDRAW | First page drawn; checked against CorelDRAW's previews, effects missing |
| Window, crop, adjust, zoom, language, Yaru | Done; smoke-tested under Xvfb, needs hands-on use |
| Plugin processes, install/remove, Settings | Done; store and defaults unit-tested, UI smoke-tested |
| .deb with default viewer and polkit helper | Builds; not yet installed on a test machine |
