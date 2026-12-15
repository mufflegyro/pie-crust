//! Bundled Hugeicons glyphs.
//!
//! From the free "Stroke Rounded" set (https://hugeicons.com, MIT licensed);
//! only the glyphs the app uses are vendored, copied from the PiCode app
//! (https://github.com/hieunc229/PiCode).

use std::borrow::Cow;

use gpui::{AssetSource, SharedString, Styled as _};

const ICONS: &[(&str, &[u8])] = &[
    (
        "icons/add-01.svg",
        include_bytes!("../assets/icons/add-01.svg"),
    ),
    (
        "icons/alert-01.svg",
        include_bytes!("../assets/icons/alert-01.svg"),
    ),
    (
        "icons/arrow-down-01.svg",
        include_bytes!("../assets/icons/arrow-down-01.svg"),
    ),
    (
        "icons/arrow-left-01.svg",
        include_bytes!("../assets/icons/arrow-left-01.svg"),
    ),
    (
        "icons/arrow-right-01.svg",
        include_bytes!("../assets/icons/arrow-right-01.svg"),
    ),
    (
        "icons/arrow-up-01.svg",
        include_bytes!("../assets/icons/arrow-up-01.svg"),
    ),
    (
        "icons/arrow-up-right-01.svg",
        include_bytes!("../assets/icons/arrow-up-right-01.svg"),
    ),
    (
        "icons/bookmark-01.svg",
        include_bytes!("../assets/icons/bookmark-01.svg"),
    ),
    ("icons/bulb.svg", include_bytes!("../assets/icons/bulb.svg")),
    (
        "icons/checkmark-circle-01.svg",
        include_bytes!("../assets/icons/checkmark-circle-01.svg"),
    ),
    (
        "icons/clock-01.svg",
        include_bytes!("../assets/icons/clock-01.svg"),
    ),
    (
        "icons/copy-01.svg",
        include_bytes!("../assets/icons/copy-01.svg"),
    ),
    (
        "icons/edit-02.svg",
        include_bytes!("../assets/icons/edit-02.svg"),
    ),
    (
        "icons/expand-01.svg",
        include_bytes!("../assets/icons/expand-01.svg"),
    ),
    (
        "icons/file-01.svg",
        include_bytes!("../assets/icons/file-01.svg"),
    ),
    (
        "icons/folder-02.svg",
        include_bytes!("../assets/icons/folder-02.svg"),
    ),
    (
        "icons/folder-open.svg",
        include_bytes!("../assets/icons/folder-open.svg"),
    ),
    (
        "icons/home-07.svg",
        include_bytes!("../assets/icons/home-07.svg"),
    ),
    (
        "icons/layers.svg",
        include_bytes!("../assets/icons/layers.svg"),
    ),
    (
        "icons/layout-align-left.svg",
        include_bytes!("../assets/icons/layout-align-left.svg"),
    ),
    (
        "icons/message-01.svg",
        include_bytes!("../assets/icons/message-01.svg"),
    ),
    (
        "icons/mic-01.svg",
        include_bytes!("../assets/icons/mic-01.svg"),
    ),
    (
        "icons/more-horizontal.svg",
        include_bytes!("../assets/icons/more-horizontal.svg"),
    ),
    (
        "icons/notification-01.svg",
        include_bytes!("../assets/icons/notification-01.svg"),
    ),
    (
        "icons/package.svg",
        include_bytes!("../assets/icons/package.svg"),
    ),
    (
        "icons/refresh.svg",
        include_bytes!("../assets/icons/refresh.svg"),
    ),
    (
        "icons/search-01.svg",
        include_bytes!("../assets/icons/search-01.svg"),
    ),
    (
        "icons/settings-02.svg",
        include_bytes!("../assets/icons/settings-02.svg"),
    ),
    (
        "icons/settings-filter.svg",
        include_bytes!("../assets/icons/settings-filter.svg"),
    ),
    (
        "icons/shrink.svg",
        include_bytes!("../assets/icons/shrink.svg"),
    ),
    (
        "icons/stethoscope.svg",
        include_bytes!("../assets/icons/stethoscope.svg"),
    ),
    ("icons/stop.svg", include_bytes!("../assets/icons/stop.svg")),
    (
        "icons/terminal.svg",
        include_bytes!("../assets/icons/terminal.svg"),
    ),
    ("icons/view.svg", include_bytes!("../assets/icons/view.svg")),
    (
        "icons/view-off.svg",
        include_bytes!("../assets/icons/view-off.svg"),
    ),
];

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(ICONS
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, prefix: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(ICONS
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(name, _)| SharedString::from(*name))
            .collect())
    }
}

/// One icon at a fixed size, tinted like text.
pub fn icon(name: &str, size: f32, color: gpui::Hsla) -> gpui::Svg {
    gpui::svg()
        .path(SharedString::from(format!("icons/{name}.svg")))
        .size(gpui::px(size))
        .text_color(color)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_vendored_icon_loads() {
        for (name, bytes) in ICONS {
            assert!(!bytes.is_empty(), "{name} is empty");
            assert!(
                std::str::from_utf8(bytes).is_ok_and(|text| text.contains("<svg")),
                "{name} is not an SVG"
            );
            assert!(Assets.load(name).unwrap().is_some(), "{name} is not served");
        }
        assert!(Assets.load("icons/missing.svg").unwrap().is_none());
    }
}
