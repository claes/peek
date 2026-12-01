//! Reuse shaped SVG content for one translation-only target. Ancestors with
//! filters, masks, or nontrivial compositing stay on the general renderer.
//! Nested SVG viewport clips remain fixed while the target moves beneath them.

use anyhow::{Context, Result};
use image::DynamicImage;
use quick_xml::Reader;
use quick_xml::events::Event;
use resvg::{tiny_skia as sk, usvg};

use super::{Frame, ResolvedTarget};

pub(crate) struct TranslationSpec {
    pub id: String,
    offsets: Vec<(f32, f32)>,
}

pub(super) fn spec(
    text: &str,
    styles: &str,
    targets: &[ResolvedTarget],
    frames: &[Frame],
) -> Option<TranslationSpec> {
    let [target] = targets else {
        return None;
    };
    let id = "__peek_translation_root";
    // Adding an ID must not change attribute-selector matching. User clips
    // could depend on a moving object bounding box; generated viewport clips do not.
    if !target.animated_props.is_empty() || text.contains(id) || styles.contains('[') {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("clippath") || lower.contains("<filter") || lower.contains("<mask") {
        return None;
    }
    let mut reader = Reader::from_str(text);
    let mut parents = Vec::new();
    loop {
        let at = reader.buffer_position() as usize;
        match reader.read_event().ok()? {
            Event::Start(tag) | Event::Empty(tag) if at == target.open_at => {
                if parents.iter().any(|&unsafe_parent| unsafe_parent)
                    || tag
                        .attributes()
                        .flatten()
                        .any(|a| a.key.local_name().as_ref() == "id")
                {
                    return None;
                }
                break;
            }
            Event::Start(tag) => {
                let name = tag.local_name();
                let definition = matches!(name.as_ref(), "defs" | "symbol" | "pattern" | "marker");
                let named = tag
                    .attributes()
                    .flatten()
                    .any(|a| a.key.local_name().as_ref() == "id");
                parents.push(definition || named);
            }
            Event::End(_) => {
                parents.pop();
            }
            Event::Eof => return None,
            _ => {}
        }
    }
    let offsets = frames
        .iter()
        .map(|frame| {
            let [state] = frame.targets.as_slice() else {
                return None;
            };
            if !state.slots.is_empty() {
                return None;
            }
            if state.transform.is_empty() {
                return Some((0.0, 0.0));
            }
            let (x, y) = state
                .transform
                .strip_prefix("translate(")?
                .strip_suffix(')')?
                .split_once(',')?;
            let (x, y): (f32, f32) = (x.parse().ok()?, y.parse().ok()?);
            (x.is_finite() && y.is_finite()).then_some((x, y))
        })
        .collect::<Option<Vec<_>>>()?;
    let first = offsets.first()?;
    if offsets
        .iter()
        .any(|p| !(p.0 - first.0).is_finite() || !(p.1 - first.1).is_finite())
    {
        return None;
    }
    Some(TranslationSpec {
        id: id.into(),
        offsets,
    })
}

pub(crate) struct TranslationRenderer {
    tree: Box<usvg::Tree>,
    path: Vec<usize>,
    offsets: Vec<(f32, f32)>,
}

impl TranslationRenderer {
    pub fn try_new(
        spec: Option<&TranslationSpec>,
        tree: Box<usvg::Tree>,
    ) -> std::result::Result<Self, Box<usvg::Tree>> {
        let Some(spec) = spec else {
            return Err(tree);
        };
        let Some(path) = find_target(tree.root(), &spec.id, 0) else {
            return Err(tree);
        };
        let mut group = tree.root();
        for &idx in &path[..path.len() - 1] {
            let usvg::Node::Group(child) = &group.children()[idx] else {
                return Err(tree);
            };
            if child.opacity().get() != 1.0
                || child.blend_mode() != usvg::BlendMode::Normal
                || child.mask().is_some()
                || !child.filters().is_empty()
            {
                return Err(tree);
            }
            if let Some(clip) = child.clip_path()
                && !simple_clip(clip)
            {
                return Err(tree);
            }
            group = child;
        }
        Ok(Self {
            tree,
            path,
            offsets: spec.offsets.clone(),
        })
    }

    pub fn rasterize(&self, frame: usize, width: u32, height: u32) -> Result<DynamicImage> {
        let _timing = crate::viewer::profile::PdfTimer::start("svg_translation_reuse");
        let mut pixmap =
            sk::Pixmap::new(width, height).context("failed to allocate translated SVG")?;
        let scale = sk::Transform::from_scale(
            width as f32 / self.tree.size().width(),
            height as f32 / self.tree.size().height(),
        );
        let first = self.offsets[0];
        let offset = self.offsets[frame];
        draw_children(
            self.tree.root(),
            &self.path,
            scale,
            (offset.0 - first.0, offset.1 - first.1),
            &mut pixmap,
        )?;
        super::super::svg::straight_rgba(pixmap)
    }
}

fn find_target(group: &usvg::Group, id: &str, depth: usize) -> Option<Vec<usize>> {
    if depth > 128 {
        return None;
    }
    for (idx, node) in group.children().iter().enumerate() {
        if let usvg::Node::Group(child) = node {
            if child.id() == id {
                return Some(vec![idx]);
            }
            if let Some(mut path) = find_target(child, id, depth + 1) {
                path.insert(0, idx);
                return Some(path);
            }
        }
    }
    None
}

fn simple_clip(clip: &usvg::ClipPath) -> bool {
    let [usvg::Node::Path(path)] = clip.root().children() else {
        return false;
    };
    clip.clip_path().is_none()
        && path.is_visible()
        && path.stroke().is_none()
        && path.fill().is_some_and(|fill| {
            fill.opacity().get() == 1.0 && matches!(fill.paint(), usvg::Paint::Color(_))
        })
}

fn draw_node(node: &usvg::Node, transform: sk::Transform, pixmap: &mut sk::Pixmap) {
    if let Some(bbox) = node.abs_layer_bounding_box() {
        // render_node normalizes the absolute bounding-box origin. Undo that
        // normalization so the supplied parent transform retains SVG coordinates.
        resvg::render_node(
            node,
            transform.pre_translate(bbox.x(), bbox.y()),
            &mut pixmap.as_mut(),
        );
    }
}

fn draw_children(
    group: &usvg::Group,
    path: &[usize],
    transform: sk::Transform,
    delta: (f32, f32),
    pixmap: &mut sk::Pixmap,
) -> Result<()> {
    for (idx, node) in group.children().iter().enumerate() {
        if idx != path[0] {
            draw_node(node, transform, pixmap);
            continue;
        }
        if path.len() == 1 {
            draw_node(node, transform.pre_translate(delta.0, delta.1), pixmap);
            continue;
        }
        let usvg::Node::Group(child) = node else {
            unreachable!("validated group path");
        };
        let transform = transform.pre_concat(child.transform());
        if child.should_isolate() {
            let mut layer = sk::Pixmap::new(pixmap.width(), pixmap.height())
                .context("failed to allocate SVG clip layer")?;
            draw_children(child, &path[1..], transform, delta, &mut layer)?;
            if let Some(clip) = child.clip_path() {
                apply_clip(clip, transform, &mut layer)?;
            }
            pixmap.draw_pixmap(
                0,
                0,
                layer.as_ref(),
                &sk::PixmapPaint::default(),
                sk::Transform::identity(),
                None,
            );
        } else {
            draw_children(child, &path[1..], transform, delta, pixmap)?;
        }
    }
    Ok(())
}

fn apply_clip(
    clip: &usvg::ClipPath,
    transform: sk::Transform,
    layer: &mut sk::Pixmap,
) -> Result<()> {
    let [usvg::Node::Path(path)] = clip.root().children() else {
        unreachable!("validated clip path");
    };
    let mut coverage = sk::Pixmap::new(layer.width(), layer.height())
        .context("failed to allocate SVG clip coverage")?;
    coverage.fill(sk::Color::BLACK);
    let paint = sk::Paint {
        blend_mode: sk::BlendMode::Clear,
        anti_alias: path.rendering_mode().use_shape_antialiasing(),
        ..Default::default()
    };
    let rule = match path.fill().expect("validated fill").rule() {
        usvg::FillRule::NonZero => sk::FillRule::Winding,
        usvg::FillRule::EvenOdd => sk::FillRule::EvenOdd,
    };
    coverage.fill_path(
        path.data(),
        &paint,
        rule,
        transform.pre_concat(clip.transform()),
        None,
    );
    let mut mask = sk::Mask::from_pixmap(coverage.as_ref(), sk::MaskType::Alpha);
    mask.invert();
    layer.apply_mask(&mask);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{render_frame, try_parse_bytes};
    use super::*;
    use crate::types::image::pipeline::render::composite_with_bg;
    use crate::viewer::image_render::Background;

    fn compare(source: &[u8], frames: &[usize], sizes: &[(u32, u32)]) {
        let mut model = try_parse_bytes(source).expect("animated SVG");
        assert!(model.translation.is_some(), "translation eligibility");
        let renderer = TranslationRenderer::try_new(
            model.translation.as_ref(),
            model.first_tree.take().unwrap(),
        )
        .unwrap_or_else(|_| panic!("unsupported ancestor chain"));
        for &idx in frames {
            for &(w, h) in sizes {
                let fast = renderer.rasterize(idx, w, h).unwrap();
                let reference = if idx == 0 {
                    super::super::super::svg::rasterize_tree(&renderer.tree, w, h).unwrap()
                } else {
                    super::super::super::svg::rasterize_svg_bytes(
                        render_frame(&model, idx).as_bytes(),
                        w,
                        h,
                    )
                    .unwrap()
                };
                for bg in [Background::Black, Background::White] {
                    let a = composite_with_bg(fast.clone(), bg).into_rgb8();
                    let b = composite_with_bg(reference.clone(), bg).into_rgb8();
                    let worst = a
                        .as_raw()
                        .iter()
                        .zip(b.as_raw())
                        .map(|(a, b)| a.abs_diff(*b))
                        .max()
                        .unwrap();
                    assert!(
                        worst <= 2,
                        "frame {idx}, {w}x{h}, {bg:?}: channel difference {worst}"
                    );
                }
            }
        }
    }

    #[test]
    fn translated_content_matches_general_renderer_with_viewport_clips() {
        let source = br#"<svg xmlns="http://www.w3.org/2000/svg" width="240" height="120">
<style>@keyframes move{0%{transform:translateX(10px)}50%{transform:translateX(-80px)}}</style>
<rect width="240" height="120" fill="white"/>
<svg x="15" y="10" width="210" height="100" viewBox="0 0 105 50">
<g transform="translate(0.25,0.5)"><g style="animation:move 1s steps(1,end) infinite">
<rect width="100" height="50" fill="red"/><circle cx="160" cy="25" r="25" fill="blue"/>
</g></g></svg><rect x="200" y="100" width="20" height="10" fill="green"/></svg>"#;
        compare(source, &[0, 1], &[(240, 120), (137, 79)]);
    }

    #[test]
    fn airlock_translation_matches_general_renderer() {
        compare(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test-images/airlock-demo.svg"
            )),
            &[0, 20, 54],
            &[(160, 96)],
        );
    }

    #[test]
    fn unsafe_references_and_properties_keep_general_renderer() {
        let base = r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><style>@keyframes m{0%{transform:translateX(0)}50%{transform:translateX(5px)}}</style><g style="animation:m 1s steps(1,end) infinite"><rect width="10" height="10"/></g></svg>"#;
        for source in [
            base.replace("<g style", "<g id=\"referenced\" style"),
            base.replace("</style>", "g[id]{fill:red}</style>"),
            base.replace("<g style", "<defs><g style")
                .replace("</g>", "</g></defs><use href=\"#missing\"/>"),
            base.replace("translateX(5px)", "translateX(5px);opacity:0.5"),
        ] {
            if let Some(model) = try_parse_bytes(source.as_bytes()) {
                assert!(model.translation.is_none());
            }
        }
        let mut model = try_parse_bytes(
            base.replace("<g style", "<g opacity=\"0.5\"><g style")
                .replace("</g>", "</g></g>")
                .as_bytes(),
        )
        .unwrap();
        assert!(
            TranslationRenderer::try_new(
                model.translation.as_ref(),
                model.first_tree.take().unwrap()
            )
            .is_err()
        );
    }
}
