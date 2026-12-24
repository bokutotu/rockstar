//! Full-color file tree icons, resolved without touching the filesystem.
use gpui_kit::{
    App, DevicePixels, InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _,
    RenderImage, Role, StatefulInteractiveElement as _, Styled as _, StyledImage as _, SvgSize,
    base::TestSupportExt as _, component::ActiveTheme as _, div, img, prelude::FluentBuilder as _,
    px, size,
};
use std::{
    ops::Range,
    path::Path,
    sync::{Arc, OnceLock},
};

const SIZE: i32 = 16;
const DATA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/file_icons.bin"));
// Case-folded key, default icon index, light-theme icon index.
type Associations = &'static [(&'static str, usize, usize)];
include!(concat!(env!("OUT_DIR"), "/file_icons.rs"));

struct Icon {
    label: &'static str,
    svg: Range<usize>,
    image: OnceLock<Option<Arc<RenderImage>>>,
}

impl Icon {
    const fn new(label: &'static str, svg: Range<usize>) -> Self {
        Self {
            label,
            svg,
            image: OnceLock::new(),
        }
    }

    fn image(&self, cx: &App) -> Option<Arc<RenderImage>> {
        self.image
            .get_or_init(|| {
                // SVG view boxes range from 16 to over 1000 units. Rasterize only
                // visible icons at twice the display size, not their intrinsic size.
                let renderer = cx.svg_renderer();
                let svg = renderer.parse_svg(&DATA[self.svg.clone()]).ok()?;
                let side = DevicePixels(SIZE * 2);
                renderer
                    .render_parsed(&svg, SvgSize::Size(size(side, side)))
                    .ok()
            })
            .clone()
    }
}

fn resolve(path: &str, expanded: bool, dark: bool) -> (usize, usize) {
    let lookup = |table: Associations, key: &str| {
        let index = table.binary_search_by(|entry| entry.0.cmp(key)).ok()?;
        let (_, default, light) = table[index];
        Some(if dark { default } else { light })
    };
    // VS Code allows names qualified by one parent folder, e.g. github/workflows.
    let trimmed = path.trim_end_matches('/');
    let start = trimmed.rmatch_indices('/').nth(1).map_or(0, |(i, _)| i + 1);
    let qualified = trimmed[start..].to_lowercase();
    let name = qualified.rsplit('/').next().unwrap();
    let named = |table| {
        if name == qualified {
            lookup(table, name)
        } else {
            lookup(table, &qualified).or_else(|| lookup(table, name))
        }
    };
    if path.ends_with('/') {
        let (names, fallback) = if expanded {
            (OPEN_FOLDER_NAMES, OPEN_FOLDER)
        } else {
            (FOLDER_NAMES, FOLDER)
        };
        return (named(names).unwrap_or(fallback), fallback);
    }

    // Prefer exact names, then the longest extension (d.ts before ts).
    let icon = named(FILE_NAMES)
        .or_else(|| {
            name.match_indices('.')
                .find_map(|(i, _)| lookup(EXTENSIONS, &name[i + 1..]))
        })
        .or_else(|| {
            lookup(
                LANGUAGES,
                crate::syntax::language_settings(Path::new(path)).0,
            )
        });
    (icon.unwrap_or(FILE), FILE)
}

pub(super) fn view(path: &str, expanded: bool, cx: &App) -> impl IntoElement {
    let (icon, fallback) = resolve(path, expanded, cx.theme().is_dark());
    let rendered = [icon, fallback].into_iter().find_map(|index| {
        let icon = &ICONS[index];
        icon.image(cx).map(|image| (icon.label, image))
    });
    div()
        .id("file-type-icon")
        .size(px(SIZE as f32))
        .flex_shrink_0()
        .when_some(rendered, |icon, (label, image)| {
            icon.role(Role::Image)
                .aria_label(label)
                .child(img(image).size_full().object_fit(ObjectFit::Contain))
        })
        .test_support()
}
