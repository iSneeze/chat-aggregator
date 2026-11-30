//! Shared searchable font picker helpers for the Themes and Widgets windows.
//!
//! Both windows offer the same two groups (`Imported fonts` from `fonts/` and
//! `Installed fonts` from the OS via GPUI's text system), preserving missing or
//! uninstalled selections as fallback items so saved configs never vanish.

use std::collections::{BTreeMap, HashMap};

use chat_render::fonts::{self, FontSelection};
use gpui_kit::component::select::{SearchableVec, SelectGroup, SelectItem, SelectState};
use gpui_kit::*;

/// One installed or imported font item in a searchable font picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FontItem {
    pub(crate) title: SharedString,
    pub(crate) value: String,
}

impl SelectItem for FontItem {
    type Value = String;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

pub(crate) type FontSelectDelegate = SearchableVec<SelectGroup<FontItem>>;

/// Collects installed OS font family names (Windows DirectWrite / Linux
/// fontconfig via GPUI), deduplicated and sorted case-insensitively.
pub(crate) fn installed_system_fonts(cx: &App) -> Vec<String> {
    let mut seen = BTreeMap::<String, String>::new();
    for name in cx.text_system().all_font_names() {
        let trimmed = name.trim();
        // Skip internal dot-prefixed UI fonts and any name that isn't safe
        // inside a CSS font-family declaration.
        if trimmed.starts_with('.') || !fonts::is_valid_system_font(trimmed) {
            continue;
        }
        seen.entry(trimmed.to_lowercase())
            .or_insert_with(|| trimmed.to_string());
    }
    seen.into_values().collect()
}

/// Builds the grouped searchable font list (`Imported fonts` + `Installed fonts`),
/// preserving `selected` as a fallback entry if a saved font isn't currently on
/// disk or installed on this machine.
pub(crate) fn build_font_groups(
    system_fonts: &[String],
    imported_fonts: &[String],
    selected: Option<&str>,
) -> FontSelectDelegate {
    let mut groups = Vec::new();

    // Disambiguate imported files that share a stem (e.g. Foo.ttf + Foo.woff2).
    let mut stem_counts: HashMap<String, usize> = HashMap::new();
    for file in imported_fonts {
        *stem_counts
            .entry(fonts::display_name(file).to_lowercase())
            .or_insert(0) += 1;
    }

    let mut imported_items: Vec<FontItem> = imported_fonts
        .iter()
        .map(|file| {
            let stem = fonts::display_name(file);
            let title = if stem_counts.get(&stem.to_lowercase()).copied().unwrap_or(0) > 1 {
                file.clone()
            } else {
                stem
            };
            FontItem {
                title: title.into(),
                value: fonts::format_file_value(file),
            }
        })
        .collect();

    if let Some(raw) = selected
        && let FontSelection::File(file) = fonts::parse_selection(raw)
        && !imported_fonts.iter().any(|f| f == file)
    {
        imported_items.insert(
            0,
            FontItem {
                title: format!("{} (missing)", fonts::display_name(file)).into(),
                value: fonts::format_file_value(file),
            },
        );
    }

    if !imported_items.is_empty() {
        groups.push(SelectGroup::new("Imported fonts").items(imported_items));
    }

    let mut system_items: Vec<FontItem> = system_fonts
        .iter()
        .map(|family| FontItem {
            title: family.clone().into(),
            value: fonts::format_system_value(family),
        })
        .collect();

    if let Some(raw) = selected
        && let FontSelection::System(family) = fonts::parse_selection(raw)
        && !system_fonts.iter().any(|f| f == family)
    {
        system_items.insert(
            0,
            FontItem {
                title: format!("{family} (not installed)").into(),
                value: fonts::format_system_value(family),
            },
        );
    }

    if !system_items.is_empty() {
        groups.push(SelectGroup::new("Installed fonts").items(system_items));
    }

    SearchableVec::new(groups)
}

/// Updates a font picker's items and selection for `selected` (`Some("system:…")`
/// or `Some("file:…")`, or `None` when using a default/preset) without emitting
/// a `Confirm` event.
pub(crate) fn sync_font_select(
    select: &Entity<SelectState<FontSelectDelegate>>,
    selected: Option<&str>,
    system_fonts: &[String],
    imported_fonts: &[String],
    window: &mut Window,
    cx: &mut App,
) {
    let groups = build_font_groups(system_fonts, imported_fonts, selected);
    select.update(cx, |state, cx| {
        state.set_items(groups, window, cx);
        match selected {
            Some(val) => state.set_selected_value(&val.to_string(), window, cx),
            None => state.set_selected_index(None, window, cx),
        }
    });
}
