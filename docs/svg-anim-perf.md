# SVG animation performance

SVG animation uses the shared image pipeline and terminal graphics capabilities. Native frames
rasterize at the terminal's actual pixel dimensions. Finished viewport pixels are cached, so a
revisit can skip SVG parsing, rasterization, resizing, transparency analysis, and compositing.
Encoding and terminal output still run when switching images.

## Processing and caches

- Metadata analysis extracts the timeline without rendering. Composition validates the first frame
  and retains its parsed tree. General animations release it after the first frame. Safe translation
  animations reuse it for all frames.
- The font database loads once per process. Font fallback decisions, including unsuccessful
  searches, use a 256-entry cache keyed by character and the complete excluded-font list. Requests
  excluding more than 32 fonts bypass caching. The default resolver still selects the fonts.
- Native SVGs rasterize using actual cell pixels, fit geometry, rotation, and zoom. Each raster axis
  is capped at 4096 pixels. Glyph output keeps its existing sampling grid.
- Native transparency processing blends directly into RGBA storage. It preserves the existing
  background selection and blending results without an intermediate RGB image.
- The animation cache retains at most 64 frames within a 128 MiB pixel budget. Native entries hold
  finished viewports using lossless RGBA compression when it saves memory. Otherwise they retain
  shared raw pixels. Glyph entries hold prepared rasters. The current native source shares the byte
  budget so pan and zoom can reuse it. Oversized entries can render without remaining cached.

The native cache key includes the frame, viewport, terminal cell dimensions, cell aspect, explicit
width, margin, rotation, fit, background, color mode, protocol, zoom, and pan. Kitty transmission
compression remains a screen-layer concern and does not invalidate cached pixels. Frame storage
compression is independent of the selected terminal protocol.

System font metadata, parsed SVG trees, temporary rasterization buffers, and protocol encoding use
additional memory. Eviction releases cache ownership, while the active session and screen can still
retain shared pixels. These are cache payload limits, not process memory limits.

## Reproduce measurements

Build the debug workspace, then run binaries sequentially without competing builds:

```sh
cargo build --workspace
python3 scripts/benchmark-svg.py target/debug/peek test-images/loader-dots.svg \
  --kitty-compression --samples 5 --loop-frames 48
python3 scripts/benchmark-svg.py target/debug/peek test-images/airlock-demo.svg \
  --kitty-compression --samples 5 --timeout 90
```

The harness emulates a Kitty terminal and drains protocol bytes. It does not display images or
measure GPU presentation. The default content area is 100 columns by 40 rows, with 10×20-pixel
cells. Use `--columns`, `--rows`, `--cell-width`, and `--cell-height` for other geometries.
`--decode-images` validates uploaded RGBA payloads and records their hashes, adding decode time to
measurements. `--pdfium-lib` supplies a library directory when needed by the local build.

`--loop-frames N` measures two automatic playback loops after the initial frame. Supply the frame
count from Info: the loader fixture has 48 frames, and airlock has 55. The harness then pauses
playback, waits for its acknowledgment, and measures forward steps and cached revisits. Forward
samples following full-loop warm-up are also cached. Omit `--loop-frames` to measure new forward
frames. Pending protocol bytes are retained between frame reads so a fast animation cannot lose
frames between samples.

The JSON includes startup, individual frame timings, medians, loop durations, bytes transferred,
peak resident memory when available, and stage timings. Debug instrumentation uses the existing
`PEEK_PDF_PROFILE` switch, which the harness enables automatically. SVG stages include:

| Stage                   | Work measured                                        |
| ----------------------- | ---------------------------------------------------- |
| `svg_font_database`     | Initial system font indexing                         |
| `svg_font_fallback`     | Uncached default fallback searches                   |
| `svg_marker`            | Per-frame attribute substitution                     |
| `svg_parse`             | SVG parsing and text shaping                         |
| `svg_rasterize`         | Rasterization and straight-alpha conversion          |
| `svg_prepare`           | Preparing an uncached source raster                  |
| `svg_native_frame_miss` | Complete native viewport preparation on a miss       |
| `svg_native_frame_hit`  | Finished-frame lookup and decoding or sharing pixels |
| `viewport_*`            | Source copying, resizing, opacity, and compositing   |
| `protocol_encode`       | Native protocol encoding                             |
| `terminal_write`        | Screen output to the emulated terminal               |

Stages nest. Do not add their durations together. Stage sample counts also show how many lookups hit
the finished-frame cache and how many frames required parsing or pixel preparation.

## Earlier measurements

Local measurements on 2026-11-29 used the debug build, the loader fixture, a 100×40 content area,
10×20-pixel cells, truecolor output, and Kitty compression. Each step used three forward samples and
six revisits after navigation warm-up. These timings depend on hardware and system fonts. They are
not release-build estimates or CI performance thresholds.

| Change                  | New forward frame, median | Cached revisit, median |
| ----------------------- | ------------------------- | ---------------------- |
| Baseline                | 1,105 ms                  | 804 ms                 |
| Direct RGBA compositing | 646 ms                    | 348 ms                 |
| Actual pixel resolution | 146 ms                    | 109 ms                 |

Compositing fell from 461 ms to 75 ms, and resizing fell from 263 ms to about 1.2 ms. With the
finished-frame cache, a separate full-loop run measured 7.21 seconds while filling the cache and
1.45 seconds on the next loop. Cached steps were about 33 ms. Airlock cached revisits were about 18
ms. These cache measurements preceded the additional debug dependency optimization settings.

The debug profile uses optimization level 2 for SVG parsing, font indexing, text shaping, and
outline dependencies. The existing image and rasterization dependencies use the same level. This
keeps debug playback usable without changing dependency versions or release settings.

With the final debug dependency settings, the same three-sample benchmark measured:

| Fixture | Content area | Cell pixels | First frame | New frame, median | Cached revisit, median |
| ------- | ------------ | ----------- | ----------- | ----------------- | ---------------------- |
| Loader  | 100×40       | 10×20       | 986 ms      | 146 ms            | 25 ms                  |
| Loader  | 60×20        | 10×20       | 869 ms      | 36 ms             | 7 ms                   |
| Loader  | 100×40       | 8×16        | 867 ms      | 98 ms             | 17 ms                  |
| Loader  | 60×20        | 8×16        | 884 ms      | 34 ms             | 8 ms                   |
| Airlock | 100×40       | 10×20       | 7,725 ms    | 6,998 ms          | 26 ms                  |
| Airlock | 60×20        | 10×20       | 8,563 ms    | 6,878 ms          | 10 ms                  |
| Airlock | 100×40       | 8×16        | 8,261 ms    | 7,130 ms          | 18 ms                  |
| Airlock | 60×20        | 8×16        | 7,858 ms    | 6,811 ms          | 6 ms                   |

A final loader full-loop run took 6.16 seconds while filling the cache and 1.36 seconds on the next
loop. Its cached step median was 19 ms in that run.

Before these changes, airlock did not produce a first native frame within a 45-second observation
window. At that stage, cold text-heavy frames still took about seven seconds to parse regardless of
viewport size, while cached revisits avoided that work. The retained translation renderer described
in the next section removes this repeated parsing cost for eligible animations. Metadata queries for
airlock now complete in about 0.69 seconds instead of exceeding 20 seconds.

## Remaining costs

General animations still parse the complete frame SVG and shape its text on a cold frame. Safe
single-target translation animations reuse their shaped tree instead. The airlock recording has 410
text elements and 999 `use` references, including content outside the visible viewport. The
retained-tree renderer avoids parsing this recording again on new frames and geometry changes.
Unsupported ancestor effects or references keep the general rendering path.

Large viewports, deep zoom, and poorly compressible content reduce the number of frames that fit
within the byte budget. The budget now charges compressed storage rather than every decoded
viewport, preventing raw-frame size alone from forcing repeated eviction of compressible recordings.
An animation exceeding that capacity can miss again on later loops. Native encoding and transmission
also remain on the path when changing images. Playback keeps the existing frame ordering and
synchronous timing behavior, so missed rendering deadlines can stretch a loop.

## Compressed frames and retained translations

Native frame caching is independent of Kitty transmission compression. Each entry stores compressed
RGBA only when its allocated capacity is smaller than the original buffer. The cache decodes only
the requested frame with an exact output-size check. It holds no strong or weak references to
compressed entries' raw buffers, so their allocations are released when the screen drops them.
Decode failures discard the entry and render it again.

Translation reuse applies to one transform-only target in the main drawing tree, with an unnamed
source ancestor chain and no attribute-selector CSS. The renderer validates ancestors and simple
viewport clips before retaining the tree. It delegates unchanged subtrees to resvg, moves the
animated target, and keeps the ancestor viewport clips fixed. Unsupported structures retain the
general renderer. Tests compare early, middle, and final airlock frames against full SVG parsing,
including nested clips and scaled output. Public node rendering can introduce floating-point
rounding, so comparisons bound composited RGB differences to two channel levels on black and white
backgrounds.

The additional debug timing stages are `svg_translation_reuse`, `svg_cache_compress`, and
`svg_cache_decompress`. Cached frame lookup timing includes decompression for compressed entries.
The preceding measurements describe the earlier uncompressed implementation.

## Compressed-cache and translation measurements

The same debug benchmark at 131×40 cells with 10×20-pixel cells and Kitty compression produced these
results. Each row uses three new forward samples and six cached revisits after navigation warm-up.

| Fixture | Version                                   | First frame | New frame, median | Cached revisit, median |
| ------- | ----------------------------------------- | ----------- | ----------------- | ---------------------- |
| Airlock | Before                                    | 9,396 ms    | 7,491 ms          | 33 ms                  |
| Airlock | Compressed cache and retained translation | 5,902 ms    | 815 ms            | 35 ms                  |
| Loader  | Before                                    | 1,075 ms    | 142 ms            | 25 ms                  |
| Loader  | Compressed cache                          | 945 ms      | 148 ms            | 26 ms                  |

Airlock's new-frame median improved by about 9.2 times. Profiling recorded one SVG parse in the
optimized run, compared with six parses before the change. Its median retained-tree rendering stage
was 569 ms. Cache compression took about 7.1 ms per newly rendered frame, and decompression took
about 4.5 ms per cached retrieval. The loader still uses the general property-animation renderer.
Its small new-frame overhead comes with compressed storage rather than translation reuse.

Startup still includes parsing and shaping the complete initial SVG. The measured first-frame
variation does not establish a comparable startup improvement: a separate optimized full-loop run
started in 8,222 ms. First rendering remains a separate opportunity.

At this geometry, each airlock raw viewport is 1310×780 pixels, about 3.90 MiB. All 55 raw viewports
need about 214 MiB before the current source, so the previous 128 MiB cache could retain only about
31 frames. The optimized full-loop run recorded exactly 55 native frame misses and 70 hits across
two loops and subsequent navigation, with only one SVG parse. No frame needed preparation again on
the second loop. The first loop took 50.67 seconds while filling the cache. The next took 14.91
seconds, close to the source timeline's 14.586-second duration. Cached navigation medians in that
run were 52–54 ms. The cache fills on demand. No background loading or frame skipping was added.

The full-loop process reached a peak resident set of about 309 MiB. The cache's 128 MiB limit covers
retained pixel payloads, not the parsed scene, fonts, protocol buffers, temporary layers, or
allocator retention. These timings measure delivery to the emulated terminal, not visible
presentation.
