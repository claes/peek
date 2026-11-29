# Image rendering

peek displays bitmap views through `ratatui-image` when your terminal supports Kitty, Sixel, or
iTerm2. Other terminals, print output, plain mode, and multiplexer sessions use glyph rendering.
This document describes native output and the glyph algorithm.

## Native graphics

The screen layer owns protocol detection, encoding, and cleanup. File-type modes return immutable
RGBA pixels and a destination cell rectangle through `Window` or `PagedRender`. The session caches
that result. The screen retains the active encoded image. Replaced Kitty uploads remain visible
until the new frame is drawn, then peek deletes them inside a synchronized terminal update. A guard
ends the update on drawing errors and unwinding. Status updates reuse both caches.

For bitmap sources, the renderer uses the existing fit and zoom geometry to crop a source pixel
region, then resizes that crop to the pixel dimensions of the viewport. Native PDF views instead ask
Pdfium to render directly into that viewport. Each output axis is capped at 4096 pixels, with aspect
preserved. Margins, background composition, grayscale, and reduced palettes apply before encoding.
Input budgets and decoder allocation limits still apply independently.

This path serves static and animated raster images, static and animated SVG, PDF, CBZ,
EPS/PostScript, audio covers, Keynote previews, font specimens, and EPUB cover-style chapters. PDF
text overlays use glyphs until you turn the overlay off.

The default `--image-mode auto` selects the detected protocol. You can request `kitty`, `sixel`, or
`iterm2`. An unavailable request produces a warning and falls back to `full`. Explicit glyph modes
continue to work. The library's Kitty placeholders support at most 297 cells on each axis. Larger
Kitty viewports produce a warning and fall back to glyphs. Native graphics do not change `--print`
or redirected output. Native SVG preparation uses actual terminal cell pixels and reuses a parsed
tree for the initial animation frame. Transparency finishing blends concrete RGBA buffers in place,
avoiding intermediate RGB images. SVG animation caches retain finished viewport pixels within a 128
MiB budget. See [SVG animation performance](svg-anim-perf.md) for measurements.

Kitty uploads use lossless zlib compression when the terminal acknowledges both graphics and
compression support. The compressed probe shares the existing bounded capability exchange. Missing
or negative replies keep uploads uncompressed. Encoding stays in the screen layer, so compression
does not change pixels, geometry, source caches, or other protocols. Moving within a retained band
and redrawing status text do not compress or upload pixels again.

The library uses its fast compression setting. Compression adds CPU work on both sides in exchange
for fewer bytes. Photographic content can have little latency benefit even when uploads become
smaller. Debug builds optimize `flate2` and its `zlib-rs` backend, as they do the image processing
dependencies, to keep interactive encoding responsive. These profiles do not change release
settings.

## Native viewport preparation

Native sources use a contiguous buffer of the visible source region before Lanczos3 resizing. RGB8
and RGBA8 sources copy their pixels directly. Other representations, including 16-bit, grayscale,
and floating-point pixels, convert the visible region once to RGBA8. This preserves the generic
path's conversion-before-filtering behavior while avoiding repeated conversion for each filter
sample. Original source pixels retain their precision for later views and extraction.

The temporary region is limited to 64 MiB, using a conservative four bytes per pixel. Larger regions
retain the borrowed generic path. The buffer can include the whole source when the whole image is
visible, but it never includes pixels outside the selected source region. Conversion creates only
the RGBA8 region, without an additional copy at the source bit depth. This shared preparation
applies across file formats and terminal graphics protocols.

RGB output is opaque by construction. Source formats without alpha also guarantee opaque output
after resizing and quarter-turn rotation. Native bitmap rendering carries that guarantee to
finishing without inspecting pixels. For RGBA output without a renderer guarantee, peek checks the
alpha values in the resized viewport. Fully opaque output skips background analysis and compositing.
RGBA storage alone does not establish opacity. Transparent output retains the existing
background-selection and blending path. Finishing consumes owned buffers, so opaque RGBA pixels do
not need an intermediate RGB buffer or a replacement RGBA allocation. Final shared-buffer packaging
and protocol encoding still have their own allocations.

The `truecolor` mode also skips the identity color-processing pass. Grayscale and reduced palettes
still use the shared color policy. Lanczos3, source geometry, zoom, pan, margins, and output pixel
limits remain unchanged. Tests compare output bytes with the previous preparation algorithm across
pixel formats, backgrounds, and color modes.

For first-display measurements of static images, use the existing Unix Kitty harness:

```sh
python3 scripts/benchmark-svg.py target/debug/peek test-images/heron-10bit.avif \
  --first-frame-only --columns 100 --rows 40 --kitty-compression
```

Despite the script name, `--first-frame-only` accepts static image fixtures and skips animation
controls. The JSON reports startup and pipeline timings. Navigation timings are empty with null
medians in this mode. Use `--decode-images` to verify uploaded RGBA pixels, or `--pdfium-lib` to
select a compatible local library directory. The `viewport_convert` stage measures conversion of the
visible region, separately from `viewport_resize`. Run debug binaries sequentially without competing
builds. The harness drains terminal bytes without displaying images, so delivery timings do not
measure visible presentation.

### Opaque working-buffer choice

An RGB8 working-buffer experiment used 25% less region storage but slowed preparation of the 10-bit
AVIF in three paired debug runs: median viewport preparation rose from 1.23 to 1.98 seconds. The
conversion loop was slower, and the current image resizing code uses four-channel floating-point
intermediates even for RGB input. Three-channel input does not remove that intermediate work.

Native preparation therefore retains the faster existing RGBA8 conversion and resizing path for
high-depth sources. It uses the source format's opacity guarantee to skip the final alpha scan.
Formats with alpha retain viewport inspection and compositing. Original precision, temporary-region
limits, and protocol pixels remain unchanged.

Three paired debug runs of the retained scan-avoidance change, using the harness configuration that
follows, reduced median preparation from 840 to 734 ms for `heron-10bit.avif`, about 13%. Median
first display fell from 4.00 to 3.89 seconds, about 3%. The removed opacity scan took a median 144
ms in the baseline. Terminal delivery and system variation affect total timings. All ten
first-display upload hashes matched across the paired runs and single monochrome and transparent
fixture comparisons. This change does not reduce working-buffer storage.

### High-depth image measurements

Local measurements on 2026-11-29 used debug binaries, a 100×40-cell content area, 10×20-pixel cells,
truecolor, and Kitty compression. Three before/after pairs per fixture alternated binary order. The
harness decoded each upload and checked its RGBA hash. All 18 uploads matched the corresponding
baseline fixture. The first-display medians include this upload validation.

| Fixture            | Before | After  |
| ------------------ | ------ | ------ |
| `heron.jpg`        | 4.07 s | 3.51 s |
| `heron.avif`       | 3.16 s | 3.25 s |
| `heron-10bit.avif` | 9.15 s | 4.53 s |

For the 10-bit AVIF, the median conversion-plus-resize time fell from 5.92 seconds to 0.81 seconds,
about 7.3 times faster. The new conversion stage took about 207 ms, separately from resizing.
Complete first display improved by about two times. The 8-bit paths retain their existing
preparation code. Their varying measurements illustrate system and terminal-delivery timing noise,
so the JPEG difference is not attributed to this change. These measurements describe this local
debug workload. Release performance and other systems need separate measurement.

The decoded AVIF is 1500×1200 RGB16. Its temporary RGBA8 region occupies about 6.87 MiB when the
whole image is visible. Median process peak resident memory increased from about 66.4 MiB to 72.9
MiB. Source decoding, resizing intermediates, and protocol encoding add memory outside the 64 MiB
temporary-region budget. Zoomed views convert only the selected source region.

A separate single comparison at 2× zoom reduced conversion-plus-resize time from 5.35 seconds to
0.58 seconds. Delivery of that zoomed frame fell from 10.05 seconds to 5.48 seconds. Initial and
zoomed upload hashes matched the baseline. These single samples illustrate the cropped path, with
the same terminal-delivery and system-variation limits as the first-display measurements.

## Quarter-turn rotation

`ImageConfig.rotation` stores a normalized clockwise quarter-turn shared by image views. The
`--rotate` option accepts signed integer multiples of 90. Mode-local `r` and `R` actions change the
angle, reset zoom and pan, and preserve the selected fit mode. Rotation belongs to the current image
view and persists across document pages or animation frames. Preparation and viewport cache keys
include it even at 180°, where dimensions do not change.

Prepared images keep their original source pixels and carry rotation metadata. Grid calculations use
oriented dimensions. Native and zoomed glyph paths map an oriented viewport rectangle back to
original pixel storage, resize that region to the required output dimensions, and rotate the resized
pixels. Quarter-turns swap the resize axes. Base glyph preparation rotates resized pixels before
matching glyphs. No full-resolution rotated source is retained. Static raster cache misses reuse the
previous source when padding is unchanged, avoiding another decode. SVG sampling uses the oriented
grid to select an original-coordinate raster target. Animation playback and extraction remain
unchanged.

PDF rotation composes an affine matrix over Pdfium's existing display transform, which already
includes intrinsic page rotation and CropBoxes. Paper clipping stays in destination coordinates,
including custom padding. Smart bounds are cached in the original displayed orientation and
transformed for fitting without repeating detection. Retained Kitty bands use rotated geometry. The
reconstructed-text overlay is suppressed at nonzero angles because terminal text cannot rotate with
the page. Its enabled setting is retained for the upright view.

## PDF page preparation

Native PDF views render the visible page region directly at terminal pixel resolution. An explicit
Pdfium matrix applies scale and pan. Clipping restricts rendering to the visible paper. Each output
axis is capped at 4096 pixels. Logical page geometry remains based on a 4096-pixel reference width,
including margins, so rasterization does not change the fit or scroll bounds. Page rotation,
CropBoxes, and annotations apply. Form data remains off, as in the whole-page renderer.

PDF fit modes include ordinary and smart variants of containment, width, and height fitting. The `f`
key cycles all six. `--fit` selects the initial mode. Other image sources keep three ordinary modes.
Smart fitting detects visible marks in a full-page preview bounded to 1024 pixels per axis, before
color conversion. Pixels with any RGB channel below 250 count as content. Bounds include all such
marks, including figures, annotations, isolated footnotes, and scanned text. Detection adds six PDF
points or two preview pixels of padding per side, whichever is larger, and clips to the page. Blank
previews and rendering errors fall back to the whole page. Colored backgrounds conservatively retain
margins. Near-white marks can be missed. Detection requires neither OCR nor text reflow.

Each PDF caches up to 64 content rectangles within a 4 KiB budget. Only smart modes request the
preview, which is discarded after detection. Native geometry fits the detected rectangle and
translates its origin while retaining the full paper transform. Clipping restricts visible paper to
the fitted rectangle, so custom padding stays transparent for composition and opacity checks. Bands
and viewport caches retain the selected fit in their keys. Glyph and fallback paths crop source
rasters within the existing source cache budget. The text overlay uses the same translated bounds
without copying words. Ordinary modes retain whole-page geometry.

The viewport starts with white paper and transparent outer margins. Pdfium renders into an owned
buffer, which the finishing step reuses for background composition and color conversion. Native PDF
rendering skips whole-page rasterization, crop copies, and Lanczos resizing. Text and vector edges
can differ from the previous output rendered at a higher resolution because Pdfium rasterizes at
display resolution. Clipping bounds the destination bitmap, but Pdfium can still parse off-screen
content or decode an entire embedded image.

When the white-paper rectangle covers the entire PDF bitmap, the rasterizer marks the output as
known opaque. This uses the existing clipped paper bounds and four integer comparisons. It does not
inspect page objects or scan pixels. Clearing remains off during rendering. Pdfium composites page
content and transparency intermediates over the paper, preserving its full alpha. The finishing step
then skips alpha inspection. Exposed margins and other uncertain output retain inspection and
background composition.

Pdfium's
[pixel compositor](https://pdfium.googlesource.com/pdfium/+/refs/heads/main/core/fxge/dib/cfx_scanlinecompositor.cpp)
uses `dest + src - dest * src / 255` to combine alpha, which keeps an opaque destination opaque. The
rendering tests exercise all 16 PDF blend modes, alpha and luminosity masks, masked images, text,
annotations, and isolated and knockout groups. They verify alpha bytes, fractional paper edges, and
agreement with the inspected finishing path.

Kitty vertical scrolling can retain a band of up to two screen heights. Bands keep the original
viewport scale and stay within 4096 pixels per axis, 297 source rows, and 8 MiB of pixel data.
Changing the displayed row offset reuses the same pixel buffer, encoded protocol, and terminal image
ID through `ratatui-image`'s sliced widget. Band boundaries prepare a new upload. The old upload
remains visible until replacement. Horizontal movement selects another band. Preparing extra rows
increases encoding and upload work when opening a page or replacing a band.

Bands require an integer number of output pixels per cell row. Automatic and checkerboard
backgrounds with outer margins use the ordinary viewport path, because their analysis or pattern
phase depends on the visible region. Other protocols keep viewport rendering. Band rendering
failures fall back to ordinary viewport rendering before the whole-page fallback.

Each PDF retains prepared native viewports within 32 MiB. Viewport hits reuse immutable pixel
buffers. Protocol encoding and upload still occur when the screen replaces its active image. Moving
within a retained Kitty band does neither. Successful direct renders do not populate the source
cache.

If direct rendering fails, peek tries the whole-page pipeline. This fallback selects a source width
of 512, 1024, 2048, or 4096 pixels from viewport density and zoom, including a 25% sampling
allowance. Source allocation is limited to 32 million pixels. Recent source rasters share a 128 MiB
cache with glyph output and text overlays. Both pixel caches evict the least recently used entries
and retain at most 64 entries. These budgets bound retained payloads, not Pdfium's internal
allocations or total process memory.

Paged image preparation shares source pixels through `Arc<DynamicImage>`. Zero-margin preparation
does not copy the full page. Padding can require an owned image. PDF glyph output,
reconstructed-text overlays, and printed output retain the 4096-pixel target-width policy, subject
to the source pixel limit. Positioned overlay words retain their existing single-page cache.

### Measure PDF navigation

Use the debug build and a compatible Pdfium library. The Unix benchmark drains an emulated Kitty
terminal at 100 columns with 10 by 20 pixel cells. It measures byte delivery, not visual display
completion. Use a PDF with at least eight pages for the default five repetitions.

```sh
cargo build --workspace --locked
python3 scripts/benchmark-pdf.py target/debug/peek test-books/frankenstein.pdf \
  --pdfium-lib /path/to/pdfium/lib > /tmp/pdf-navigation.json
```

To compare compressed and uncompressed uploads using the same executable, run once with
`--decode-images`, then repeat with `--decode-images --kitty-compression`. The second run emulates a
positive compression response. Decoded-image records include dimensions, compression flags, pixel
checksums, and decode times. Frame timings include Base64 decoding, decompression, and checksum
calculation when requested. Matching checksums verify lossless delivery. The harness does not
simulate Kitty's display or GPU processing, so check responsiveness in your terminal as well.

The script warms navigation before measuring new pages and revisits. It also records pan and zoom
samples. Use `--scroll-zoom 2 --scroll-steps 90 --samples 1` with the Frankenstein fixture to
measure movement across band boundaries. `pan_bytes` distinguishes placeholder updates from pixel
uploads. The harness waits for synchronized frame completion when present. Run comparison binaries
sequentially without competing builds. JSON includes individual samples, medians, frame byte counts,
and stage timings. Debug-only `PEEK_PDF_PROFILE=1` enables stderr timings for document opening,
rasterization, viewport preparation, protocol encoding, and terminal writes. The harness captures
stderr separately so diagnostics do not enter the terminal. Do not enable this variable during
normal interactive use. Stage timings overlap the overall navigation timing and must not be added to
it. Cache hits omit the stages they bypass. Viewport substage labels include `rasterize_viewport`
for direct PDF rasterization and `viewport_copy`, `viewport_resize`, `viewport_opacity`,
`viewport_composite`, `viewport_rgba`, and `viewport_color`. Stages that the selected fast path
skips produce no timing entry.

For a direct comparison of the reference, contiguous-buffer, and combined preparation paths, run the
development benchmark explicitly. It uses alternating order and five samples per path for RGB,
opaque RGBA, and transparent RGBA input. It checks pixel equality before timing.

```sh
cargo test --workspace --locked benchmark_native_preparation -- --ignored --nocapture --test-threads=1
```

These measurements use the selected test profile. Debug timings and emulated terminal writes do not
establish release-build performance or real-terminal display latency.

## Algorithm

For each terminal cell, the renderer runs these steps:

1. **Pixel extraction.** The renderer resizes the source image so that each cell maps to an 8×16
   pixel block. This matches the typical terminal cell, which is about twice as high as it is wide.
2. **Color clustering.** A fast k-means pass (k=2, 2 iterations) clusters the 128 pixels into two
   dominant colors. The result is a binary bitmap that assigns each pixel to one of the two colors.
3. **Glyph matching.** The renderer compares the bitmap against a precomputed atlas by Hamming
   distance, computed as XOR followed by a population count. The inverted match, with foreground and
   background swapped, comes for free. This doubles the number of patterns without extra storage.
4. **ANSI rendering.** The renderer emits the selected glyph with 24-bit truecolor foreground and
   background colors.

The _spatial distribution of color_ drives glyph selection, not brightness alone. A diagonal color
boundary picks `/` or `\`. A cell that is mostly one color at the top picks `▄`.

## Bitmap representation

Each glyph is a `u128`: 8 columns × 16 rows gives 128 bits, stored in row-major order.

- Bit 0 is row 0, column 0.
- Bit 7 is row 0, column 7.
- Bit 8 is row 1, column 0.
- Bit 127 is row 15, column 7.

A set bit is ink (foreground). A clear bit is empty (background).

### Hamming-distance match

```
distance_normal   = popcount(cell_bitmap XOR glyph_bitmap)
distance_inverted = 128 - distance_normal
```

The glyph with the smallest `min(distance_normal, distance_inverted)` wins. If the inverted distance
is the smaller one, the renderer swaps the foreground and background colors.

On x86-64, `popcount(a XOR b)` on a `u128` compiles to two XOR and two POPCNT instructions. This
makes the match loop very fast.

## Color clustering

The renderer uses an optimized k-means variant:

1. Compute the mean color of all 128 pixels.
2. Take the pixel farthest from the mean as the initial centroid B.
3. Take the pixel farthest from centroid B as the initial centroid A.
4. Run two iterations of standard k-means. Each iteration assigns the pixels and then recomputes the
   centroids.

**Fast path for uniform cells.** If the largest pixel distance from the mean is below a threshold,
the renderer draws the cell as a space with the mean color as its background. The threshold is a sum
of squared channel differences below 300. This skips both clustering and glyph matching.

The distance metric is the squared Euclidean distance in RGB (`Δr² + Δg² + Δb²`). A perceptual color
space such as LAB would be more accurate but slower. The visual difference is marginal for this use.

## Rendering modes (`--image-mode`)

### `full` (glyph fallback)

This mode uses the whole glyph atlas:

- All printable ASCII (32–126)
- Latin-1 Supplement (160–255)
- Block and quadrant elements (U+2580–U+259F)
- Box-drawing characters (U+2500–U+257F)
- Geometric shapes (U+25A0–U+25FF)

It gives the most spatial detail. The output can look noisy, because letters and symbols appear in
it.

### `block`

This mode uses these glyphs:

- Block and quadrant elements (▀▄▌▐▖▗▘▝▙▛▜▟█░▒▓)
- A curated subset of ASCII with distinct spatial patterns, such as `/\|-_()[]{}`

The output is cleaner and looks less like text. The quadrants alone give a 2×2 resolution inside
each cell.

### `geo`

This mode uses only the block and quadrant elements and the line-segment ASCII characters (`/\|-_`).

### `ascii`

This mode is the legacy density-ramp renderer. It picks a character for each pixel from its ITU-R
BT.601 luminance and draws it in a foreground color only, with no background colors. It is the
fastest mode, and it works on terminals that lack background colors or Unicode.

## Glyph atlas

The atlas lives in `crates/peek-types/src/types/image/pipeline/glyph_atlas.rs` and has two parts.

### Block elements (hardcoded)

Block elements have exact mathematical geometry, so `const fn` helpers compute their bitmaps at
compile time:

- `full_rows(start, end)` fills complete rows.
- `full_cols(start, end)` fills complete columns.
- `quadrant(tl, tr, bl, br)` fills quadrants of the 2×2 grid.

### Font-rasterized glyphs (generated)

The `gen_glyphs` example tool generates the other glyphs:

```sh
cargo run --example gen_glyphs > crates/peek-types/src/types/image/pipeline/glyph_atlas_data.rs
```

The tool runs these steps:

1. It loads a monospace font. By default it finds one among the system fonts. To use another font,
   set `PEEK_FONT=/path/to/font.ttf`.
2. It rasterizes each character at about 48 pixels with `fontdue`.
3. It places the glyph on a canvas of cell size, using the font metrics for baseline and bearing.
4. It scales the canvas down to 8×16 with area sampling.
5. It thresholds the result at 128 to get a binary bitmap.
6. It writes Rust source with `GlyphBitmap` entries tagged `Curated` or `Extended`.

The glyph categories are:

- `Block`: block elements built in code.
- `Curated`: the ASCII characters with distinct spatial patterns, used in `block` mode.
- `Extended`: all other glyphs, used only in `full` mode.

### Regenerate the atlas

To regenerate the atlas with the system default font, run:

```sh
cargo run --example gen_glyphs > crates/peek-types/src/types/image/pipeline/glyph_atlas_data.rs
```

To use a specific font, run:

```sh
PEEK_FONT=/path/to/MyFont.ttf cargo run --example gen_glyphs > crates/peek-types/src/types/image/pipeline/glyph_atlas_data.rs
```

The generator gets `fontdue` from the root crate's `[dev-dependencies]`.

## ANSI escape format

```
\x1b[38;2;{fg_r};{fg_g};{fg_b}m\x1b[48;2;{bg_r};{bg_g};{bg_b}m{glyph}
```

- `38;2;r;g;b` sets a 24-bit foreground color.
- `48;2;r;g;b` sets a 24-bit background color.
- Each line ends with `\x1b[0m` to reset the colors.

This format needs a terminal with 24-bit truecolor support. Most modern terminals have it.
