# Images

peek displays static and animated images as pixels when your terminal supports Kitty, Sixel, or
iTerm2 graphics. The default `auto` mode selects a protocol. Kitty uploads use lossless compression
when your terminal confirms support. Other terminals use glyph art in 24-bit color.

![A photo rendered as glyph-matched color art in the default mode](../img/image-render.webp)

_The `full` glyph mode: every terminal cell picks the glyph, foreground color, and background color
that best match the pixels beneath it._

| Format  | Extensions             |
| ------- | ---------------------- |
| PNG     | `.png`                 |
| JPEG    | `.jpg`, `.jpeg`        |
| GIF     | `.gif`                 |
| BMP     | `.bmp`                 |
| WebP    | `.webp`                |
| TIFF    | `.tiff`, `.tif`        |
| ICO     | `.ico`                 |
| AVIF    | `.avif`                |
| PNM     | `.pnm`, `.pbm`, `.pgm` |
| TGA     | `.tga`                 |
| OpenEXR | `.exr`                 |
| QOI     | `.qoi`                 |
| DDS     | `.dds`                 |

peek decodes images with the [image](https://crates.io/crates/image) crate. For AVIF, it uses
[avif-decode](https://crates.io/crates/avif-decode), which builds on the pure-Rust `rav1d` decoder.

## Render modes

To cycle through the render modes, press `m`. To pick one from the command line, use
`--image-mode <mode>`.

| Mode      | Description                                                            |
| --------- | ---------------------------------------------------------------------- |
| `auto`    | Native graphics when supported, otherwise `full`. This is the default. |
| `kitty`   | Kitty graphics. Unavailable requests warn and use glyphs.              |
| `sixel`   | Sixel graphics. Unavailable requests warn and use glyphs.              |
| `iterm2`  | iTerm2 graphics. Unavailable requests warn and use glyphs.             |
| `full`    | All glyphs: block, quadrant, and extended                              |
| `block`   | Block and quadrant elements, plus a subset of ASCII                    |
| `geo`     | Block and quadrant elements, plus line segments only                   |
| `ascii`   | Legacy density ramp based on luminance, for terminals without blocks   |
| `contour` | Sobel edge detection, rendered as line art                             |

To tune how many lines the `contour` mode draws, use `--edge-density`.

Native graphics use the same fit, zoom, pan, margin, and background controls as glyph rendering. The
selected color mode also applies to pixels, including grayscale and reduced palettes. `--print`,
redirected output, plain mode, tmux, and GNU screen use glyph rendering. Animated GIF, WebP, and SVG
use the same graphics selection as static images. Use `--image-mode full` to select glyph art.

<!-- peek-skip -->

![The same photo rendered as Sobel edge line-art](../img/image-contour.svg)

_The same photo in `contour` mode. It draws the Sobel edges as line art instead of filled color._

<!-- /peek-skip -->

## Backgrounds

An image with transparency needs a background to composite onto before peek renders it. Without one,
transparent regions turn black, and dark content becomes invisible on a dark terminal.

To cycle through the backgrounds, press `b`. To pick one from the command line, use
`--background <mode>`.

| Background     | Description                                                                                        |
| -------------- | -------------------------------------------------------------------------------------------------- |
| `auto`         | A white background for dark content and a black background for light content. This is the default. |
| `black`        | Solid black                                                                                        |
| `white`        | Solid white                                                                                        |
| `checkerboard` | An 8×8 gray checkerboard, like the one in Photoshop                                                |

## Fit modes

To cycle through the fit modes, press `f`. To select the initial fit, use `--fit contain`,
`--fit width`, or `--fit height`.

| Mode        | Behavior                                                                                 |
| ----------- | ---------------------------------------------------------------------------------------- |
| `Contain`   | The image fits within both axes, so you see all of it. This is the default.              |
| `FitWidth`  | The image fills the terminal width. Its height grows freely, so you scroll vertically.   |
| `FitHeight` | The image fills the terminal height. Its width grows freely, so you scroll horizontally. |

Output to a pipe or with `--print` always uses containment. [PDF pages](pdf.md#read) also offer
smart variants that trim near-white outer margins. Other image views use the corresponding ordinary
fit.

The regular [scroll keys](../keyboard-shortcuts.md#navigation) move along the axis that overflows.
In `FitWidth`, they scroll vertically. In `FitHeight`, they scroll horizontally. The keys that jump
to the top and bottom go to the top-left and bottom-right corners.

## Rotation

Press `r` to rotate 90° clockwise or `R` to rotate 90° counterclockwise. The current fit mode
applies to the rotated dimensions. Each turn resets zoom to 1× and scrolling to the origin. Four
turns restore the original orientation. Animated images keep playing from the current frame.

To set the initial rotation, use a signed multiple of 90:

```sh
peek photo.jpg --rotate -90
peek book.pdf --rotate 90 --fit width-smart
```

Positive angles turn clockwise. Negative angles turn counterclockwise. The default is `0`. Rotation
affects image views and printed image rendering. It does not modify source files or extracted
images. In text and table views, `r` and `R` keep their existing meanings.

## Zoom

For the keys and how zoom works, see [Zoom and pan](../viewer/zoom-pan.md).

## Animated GIF and WebP

Animations play automatically at their native frame rate.

- To play or pause, press `Space`.
- To step to the next or previous frame, press `n` or `p`.
- To extract the current frame as a PNG, press `e`.

In print mode, peek renders the first frame. The file info screen shows the frame statistics.

## Info view

The Info view shows the dimensions, megapixels, color mode, bit depth, ICC profile, HDR detection,
animation statistics, EXIF, and XMP metadata. peek detects HDR from Ultra HDR gain map markers.

The EXIF section shows these fields:

- Camera make and model
- Lens
- Orientation
- Resolution and DPI
- Exposure, aperture, and ISO
- Focal length
- Flash
- White balance
- Date taken
- GPS
- Artist and copyright

peek reads XMP from the bytes at the start of the file. It shows the Dublin Core and XMP fields:
title, subject, description, creator, rights, rating, and label.
