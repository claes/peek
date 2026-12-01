//! Exercise the opaque-paper contract against real Pdfium compositing.
//! Raw PDF resources cover masks and transparency groups without relying on
//! the fixture writer to choose how those features are represented.

use pdfium_render::prelude::*;
use peek_theme::StyleMode;

use super::viewport::PdfViewport;
use crate::types::image::native_render::{Opacity, finish_bitmap};
use crate::viewer::image_render::zoom::ZoomedView;
use crate::viewer::image_render::{Background, FitMode, ImageConfig, ImageMode};

/// Called from the single serialized Pdfium integration test.
pub(super) fn assert_rendering(pdfium: &Pdfium) {
    for mode in [
        "Normal",
        "Multiply",
        "Screen",
        "Overlay",
        "Darken",
        "Lighten",
        "ColorDodge",
        "ColorBurn",
        "HardLight",
        "SoftLight",
        "Difference",
        "Exclusion",
        "Hue",
        "Saturation",
        "Color",
        "Luminosity",
    ] {
        for (isolated, knockout) in [(false, false), (true, false), (false, true), (true, true)] {
            for mask in ["Alpha", "Luminosity"] {
                let bytes = fixture(mode, isolated, knockout, mask);
                let document = pdfium
                    .load_pdf_from_byte_vec(bytes, None)
                    .expect("transparency fixture");
                let page = document.pages().first().expect("page");
                for (offset, size, expected) in [
                    ((0.0, 0.0), (100, 100), Opacity::KnownOpaque),
                    ((-20.0, -10.0), (60, 70), Opacity::KnownOpaque),
                    ((0.49, 0.49), (100, 100), Opacity::KnownOpaque),
                    ((0.51, 0.51), (100, 100), Opacity::Unknown),
                    ((10.0, 10.0), (120, 120), Opacity::Unknown),
                    ((-110.0, 0.0), (20, 20), Opacity::Unknown),
                ] {
                    let raster = PdfViewport {
                        size,
                        scale: (1.0, 1.0),
                        offset,
                        page_size: (100.0, 100.0),
                        content_bounds: super::viewport::ContentBounds::PAGE,
                        rotation: Default::default(),
                    }
                    .render(&page)
                    .expect("render");
                    assert_eq!(raster.opacity, expected);
                    let rgba = raster.pixels.as_rgba8().expect("RGBA");
                    if expected == Opacity::KnownOpaque {
                        assert!(
                            rgba.pixels().all(|p| p[3] == 255),
                            "lost opacity: blend={mode}, isolated={isolated}, knockout={knockout}, mask={mask}"
                        );
                    } else {
                        assert!(rgba.pixels().any(|p| p[3] == 0), "transparent margins lost");
                    }
                    if offset == (0.0, 0.0) && mode == "Normal" && !isolated && !knockout {
                        assert_eq!(
                            rgba.get_pixel(10, 50).0,
                            [255, 0, 0, 255],
                            "opaque paint missing"
                        );
                        assert_eq!(
                            rgba.get_pixel(99, 0).0,
                            [255, 255, 255, 255],
                            "white paper missing"
                        );
                        let green = rgba.get_pixel(90, 80).0;
                        assert!(
                            green[0] > 0
                                && green[0] < 255
                                && green[1] == 255
                                && green[2] == green[0],
                            "soft mask not exercised: {green:?}"
                        );
                        assert!(
                            (40..60).any(|x| (10..20).any(|y| {
                                let p = rgba.get_pixel(x, y).0;
                                p[1] == 255 && p[0] > 0 && p[0] < 255 && p[0] == p[2]
                            })),
                            "image soft mask not exercised"
                        );
                    }
                    // Compare finishing with and without the provenance hint.
                    // Both paths must preserve all background and color policies.
                    if mode == "Normal" && !isolated && !knockout && mask == "Alpha" {
                        for background in [
                            Background::Auto,
                            Background::Black,
                            Background::White,
                            Background::Checkerboard,
                        ] {
                            for style in [
                                StyleMode::TrueColor,
                                StyleMode::Grayscale,
                                StyleMode::Ansi16,
                                StyleMode::Ansi256,
                            ] {
                                let config = ImageConfig {
                                    rotation: Default::default(),
                                    mode: ImageMode::Kitty,
                                    width: 0,
                                    margin: 0,
                                    background,
                                    style_mode: style,
                                    edge_density: 0.1,
                                    fit: FitMode::Contain,
                                };
                                let view = ZoomedView {
                                    base_cols: 10,
                                    base_rows: 10,
                                    term_cols: 10,
                                    term_rows: 10,
                                    zoom: 1.0,
                                };
                                let fast = finish_bitmap(
                                    raster.pixels.clone(),
                                    config,
                                    view,
                                    ImageMode::Kitty,
                                    raster.opacity,
                                )
                                .bitmap
                                .expect("fast");
                                let reference = finish_bitmap(
                                    raster.pixels.clone(),
                                    config,
                                    view,
                                    ImageMode::Kitty,
                                    Opacity::Unknown,
                                )
                                .bitmap
                                .expect("reference");
                                assert_eq!(
                                    fast.rgba, reference.rgba,
                                    "finishing changed: {mode}/{mask}/{style:?}/{background:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

fn fixture(blend: &str, isolated: bool, knockout: bool, mask: &str) -> Vec<u8> {
    let group = format!("/Group << /S /Transparency /I {isolated} /K {knockout} /CS /DeviceRGB >>");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] {group} /Contents 4 0 R /Annots [12 0 R] /Resources << /ExtGState << /GS 5 0 R /SM 6 0 R >> /XObject << /Img 7 0 R /St 9 0 R /G 11 0 R >> /Font << /F1 14 0 R >> >> >>"
        ),
        stream(
            "",
            "q 1 0 0 rg 0 0 30 100 re f Q\nq /GS gs 0 0 1 rg 20 20 60 60 re f Q\nq /SM gs 0 1 0 rg 60 0 40 40 re f Q\nq 20 0 0 20 40 70 cm /Img Do Q\nq 0 1 1 rg 16 0 0 8 80 45 cm /St Do Q\nq /G Do Q\nq /GS gs BT /F1 12 Tf 5 85 Td (alpha) Tj ET Q",
        ),
        format!("<< /Type /ExtGState /ca 0.5 /CA 0.5 /BM /{blend} >>"),
        format!("<< /Type /ExtGState /SMask << /S /{mask} /G 10 0 R >> >>"),
        stream(
            "/Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask 8 0 R /Filter /ASCIIHexDecode",
            "FF000000FF000000FFFFFFFF>",
        ),
        stream(
            "/Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /ASCIIHexDecode",
            "004080FF>",
        ),
        stream(
            "/Type /XObject /Subtype /Image /Width 8 /Height 1 /ImageMask true /BitsPerComponent 1 /Filter /ASCIIHexDecode",
            "55>",
        ),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Group << /S /Transparency /CS /DeviceGray /I true >> /Resources << /ExtGState << /GS 5 0 R >> >>",
            "q /GS gs 0.5 g 0 0 100 100 re f Q",
        ),
        stream(
            &format!(
                "/Type /XObject /Subtype /Form /BBox [0 0 100 100] {group} /Resources << /ExtGState << /GS 5 0 R >> >>"
            ),
            "q /GS gs 1 0.5 0 rg 35 40 20 20 re f 0 0 1 rg 45 50 20 20 re f Q",
        ),
        "<< /Type /Annot /Subtype /Square /Rect [60 60 90 90] /CA 0.5 /AP << /N 13 0 R >> >>"
            .into(),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 30 30] /Resources << /ExtGState << /GS 5 0 R >> >>",
            "q /GS gs 1 0 1 rg 0 0 30 30 re f Q",
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
    ];
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", i + 1).as_bytes());
    }
    let xref = bytes.len();
    bytes.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    bytes.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    bytes
}

fn stream(dictionary: &str, data: &str) -> String {
    format!(
        "<< {dictionary} /Length {} >>\nstream\n{data}\nendstream",
        data.len()
    )
}
