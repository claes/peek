# SVG animation performance

SVG animation uses the shared image pipeline and terminal graphics capabilities. Native frames
rasterize at the terminal's actual pixel dimensions. Finished viewport pixels are cached, so a
revisit can skip SVG parsing, rasterization, resizing, transparency analysis, and compositing.
Encoding and terminal output still run when switching images.

## Processing and caches

- Metadata analysis extracts the timeline without rendering. Composition validates the first frame
  and retains its parsed tree for the first displayed frame. The tree is then released.
- The font database loads once per process. Font fallback decisions, including unsuccessful
  searches, use a 256-entry cache keyed by character and the complete excluded-font list. Requests
  excluding more than 32 fonts bypass caching. The default resolver still selects the fonts.
- Native SVGs rasterize using actual cell pixels, fit geometry, rotation, and zoom. Each raster axis
  is capped at 4096 pixels. Glyph output keeps its existing sampling grid.
- Native transparency processing blends directly into RGBA storage. It preserves the existing
  background selection and blending results without an intermediate RGB image.
- The animation cache retains at most 64 frames within a 128 MiB pixel budget. Native entries hold
  finished viewports. Glyph entries hold prepared rasters. The current native source shares the byte
  budget so pan and zoom can reuse it. Oversized entries can render without remaining cached.

The native cache key includes the frame, viewport, terminal cell dimensions, cell aspect, explicit
width, margin, rotation, fit, background, color mode, protocol, zoom, and pan. Compression remains a
screen-layer concern and does not invalidate cached pixels.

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

| Stage                   | Work measured                                      |
| ----------------------- | -------------------------------------------------- |
| `svg_font_database`     | Initial system font indexing                       |
| `svg_font_fallback`     | Uncached default fallback searches                 |
| `svg_marker`            | Per-frame attribute substitution                   |
| `svg_parse`             | SVG parsing and text shaping                       |
| `svg_rasterize`         | Rasterization and straight-alpha conversion        |
| `svg_prepare`           | Preparing an uncached source raster                |
| `svg_native_frame_miss` | Complete native viewport preparation on a miss     |
| `svg_native_frame_hit`  | Finished-frame lookup and shared-pixel reuse       |
| `viewport_*`            | Source copying, resizing, opacity, and compositing |
| `protocol_encode`       | Native protocol encoding                           |
| `terminal_write`        | Screen output to the emulated terminal             |

Stages nest. Do not add their durations together. Stage sample counts also show how many lookups hit
the finished-frame cache and how many frames required parsing or pixel preparation.

## Measurements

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
window. The final build displays it, but cold text-heavy frames remain slow. Their parsing takes
about seven seconds regardless of viewport size, while cached revisits avoid that work. Metadata
queries for airlock now complete in about 0.69 seconds instead of exceeding 20 seconds.

## Remaining costs

A cold frame still parses the complete frame SVG and shapes its text. The airlock recording has 410
text elements and 999 `use` references, including content outside the visible viewport.
Finished-frame caching removes that work from revisits, but not from new frames or cache misses
following geometry changes.

Large viewports and deep zoom reduce the number of frames that fit within the byte budget. An
animation exceeding that capacity can miss again on later loops. Native encoding and transmission
also remain on the path when changing images. Playback keeps the existing frame ordering and
synchronous timing behavior, so missed rendering deadlines can stretch a loop.
