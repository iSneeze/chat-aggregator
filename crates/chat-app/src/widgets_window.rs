//! The Widgets window: the widgets in a list on the left (the built-in ones
//! first, then those imported into the widgets folder), the picked one's
//! settings on the right, and its URL to copy into an OBS browser source.
//!
//! The form is built from the settings a widget declares in its own page
//! (the block described in `chat_server::widgets`), so a new widget needs
//! no code here. The values picked are kept in `config.toml`
//! (`[widgets.<name>]`) and go into the widget's URL: OBS gets them with
//! the address, so there's nothing to keep in sync.
//!
//! Switches and choices apply at once. Typed values apply once typing
//! pauses, as in the settings window, so the "7" on the way to "72" is
//! never refused as too small; so do the − and + of a number field, so
//! ten clicks save once.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chat_engine::EngineHandle;
use chat_engine::widgets::{self, Import, Kind, Manifest, Value, Values, Widget, WidgetError};
use chat_render::fonts;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::StepAction;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, Sizable, StyledExt, WindowExt, h_flex,
    scroll::ScrollableElement, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app_config::{AppConfig, edit_settings};
use crate::font_picker::installed_system_fonts;
use crate::ui::{Debouncer, card, confirm, open_folder, parse_number, report, stepped};
use form::{Form, set};

mod form;

/// A widget in the list.
#[derive(Debug, PartialEq)]
struct Entry {
    /// Its name in the URL (and its file's, if imported).
    name: String,
    builtin: bool,
    /// The widget, or why its file can't be one.
    widget: Result<Widget, WidgetError>,
}

impl Entry {
    /// What the window calls it: its title, or its file's name if the file
    /// can't be read as a widget.
    fn title(&self) -> &str {
        self.widget
            .as_ref()
            .map_or(&self.name, |widget| &widget.manifest.title)
    }
}

/// Only the built-in widgets (in memory, no disk I/O).
fn builtin_entries() -> Vec<Entry> {
    Widget::builtin()
        .iter()
        .map(|widget| Entry {
            name: widget.name.clone(),
            builtin: true,
            widget: Ok(widget.clone()),
        })
        .collect()
}

/// The built-in widgets, then the ones in the widgets folder `dir`.
/// Runs on a background executor so directory reads never block the UI thread.
fn scan(dir: &Path) -> Vec<Entry> {
    let imported = widgets::imported(dir).into_iter().map(|found| Entry {
        name: found.name,
        builtin: false,
        widget: found.widget,
    });
    builtin_entries().into_iter().chain(imported).collect()
}

/// What the window knows about the widget `name` in `entries`: its
/// settings, why it can't be used, or `None` if it's not there.
fn shown<'a>(entries: &'a [Entry], name: &str) -> Option<Result<&'a Manifest, &'a WidgetError>> {
    entries
        .iter()
        .find(|entry| entry.name == name)
        .map(|entry| entry.widget.as_ref().map(|widget| &widget.manifest))
}

pub struct WidgetsWindow {
    engine: EngineHandle,
    config: Entity<AppConfig>,
    /// For reporting problems from places that don't get the window (the
    /// typing timer, closing).
    window: AnyWindowHandle,
    /// The overlay's address (`http://127.0.0.1:7878/`): the widgets are
    /// served next to it, so their URLs follow a new port.
    server: String,
    /// The profile switch whose widget values the form shows
    /// (`AppConfig::switches`).
    loaded_for: u64,
    entries: Vec<Entry>,
    /// Monotonic counter so stale background scans are ignored.
    scan_gen: u64,
    /// Whether a background directory scan is currently in flight.
    scanning: bool,
    /// The widget shown on the right, by name.
    selected: String,
    /// Its settings, if it's a widget that can be used.
    form: Option<Form>,
    /// Debounces typed edits and number stepping.
    debounce: Debouncer,
    /// Why the last file picked couldn't be imported.
    import_error: Option<String>,
    /// Installed OS font families (cached once when the window opens).
    system_fonts: Vec<String>,
    /// Valid font filenames found in `fonts/` (refreshed during `rescan`).
    imported_fonts: Vec<String>,
    _subscriptions: Vec<Subscription>,
}

impl WidgetsWindow {
    pub fn new(
        engine: EngineHandle,
        config: Entity<AppConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let entries = builtin_entries();
        let server = engine.status().borrow().overlay_url.clone();
        let loaded_for = config.read(cx).switches();
        let subscriptions = vec![
            // The JSON API switched on, here or in the settings: the
            // banner goes. Another profile: its values in the form.
            cx.observe_in(&config, window, |this, config, window, cx| {
                let switches = config.read(cx).switches();
                if switches != this.loaded_for {
                    this.loaded_for = switches;
                    let saved = config.read(cx).settings().profile.widgets;
                    let values = saved.get(&this.selected).cloned().unwrap_or_default();
                    // Anything typed was flushed before the switch.
                    this.open_form(values, window, cx);
                }
                cx.notify();
            }),
            // Back from editing a widget's file or the widgets folder: show
            // them as they are now.
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.rescan(window, cx);
                }
            }),
            // Closing the window within the typing pause mustn't lose the
            // last edit: apply it now.
            cx.on_release(|this, cx| {
                if this.debounce.take_dirty() {
                    this.apply(cx);
                }
            }),
        ];
        Self::watch_server(&engine, window, cx);
        let first = entries
            .first()
            .map(|entry| entry.name.clone())
            .unwrap_or_default();
        let system_fonts = installed_system_fonts(cx);
        let mut view = Self {
            engine,
            config,
            window: window.window_handle(),
            server,
            loaded_for,
            entries,
            scan_gen: 0,
            scanning: false,
            selected: String::new(),
            form: None,
            debounce: Debouncer::default(),
            import_error: None,
            system_fonts,
            imported_fonts: Vec::new(),
            _subscriptions: subscriptions,
        };
        view.select(first, window, cx);
        // Load imported widgets from disk off the UI thread.
        view.rescan(window, cx);
        view
    }

    /// Keeps `server` up to date: a new port in the settings moves the
    /// widgets too.
    fn watch_server(engine: &EngineHandle, window: &mut Window, cx: &mut Context<Self>) {
        let mut status = engine.status();
        // As in the main window: a weak handle, so the loop ends with the
        // window.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let server = status.borrow_and_update().overlay_url.clone();
                let open = this.update(cx, |view, cx| {
                    if view.server != server {
                        view.server = server;
                        cx.notify();
                    }
                });
                if open.is_err() || status.changed().await.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    fn widgets_dir(&self, cx: &App) -> PathBuf {
        self.config.read(cx).widgets_dir()
    }

    fn fonts_dir(&self, cx: &App) -> PathBuf {
        self.config.read(cx).fonts_dir()
    }

    // ---- the list ----

    /// Shows the widget `name` on the right, with the values saved for it.
    fn select(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        // What's typed for the widget being left is kept, not dropped.
        if self.debounce.take_dirty() {
            self.apply(cx);
        }
        let saved = self
            .config
            .read(cx)
            .settings()
            .profile
            .widgets
            .get(&name)
            .cloned();
        self.selected = name;
        self.open_form(saved.unwrap_or_default(), window, cx);
    }

    /// A fresh form for the selected widget, showing `values`.
    fn open_form(&mut self, values: Values, window: &mut Window, cx: &mut Context<Self>) {
        self.debounce.cancel();
        let widget = self
            .entries
            .iter()
            .find(|entry| entry.name == self.selected)
            .and_then(|entry| entry.widget.as_ref().ok())
            .cloned();
        self.form = widget.map(|widget| {
            Form::new(
                widget,
                &values,
                &self.system_fonts,
                &self.imported_fonts,
                window,
                cx,
            )
        });
        cx.notify();
    }

    /// Reads the widgets and fonts folders on a background executor so
    /// directory I/O never blocks the UI thread.
    fn rescan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.scan_gen += 1;
        let scan_gen = self.scan_gen;
        self.scanning = true;
        let dir = self.widgets_dir(cx);
        let fonts_dir = self.fonts_dir(cx);
        let scanning = cx
            .background_executor()
            .spawn(async move { (scan(&dir), fonts::list(&fonts_dir)) });
        cx.spawn_in(window, async move |this, cx| {
            let (entries, imported_fonts) = scanning.await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.scan_gen != scan_gen {
                    return;
                }
                view.scanning = false;
                view.apply_scanned(entries, imported_fonts, window, cx);
            });
        })
        .detach();
    }

    /// Applies freshly scanned entries and imported fonts. The form is only
    /// rebuilt if the widget it shows changed its settings (or broke, or got
    /// fixed): an edit to its look keeps what's being typed.
    fn apply_scanned(
        &mut self,
        entries: Vec<Entry>,
        imported_fonts: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries_unchanged = entries == self.entries;
        let fonts_unchanged = imported_fonts == self.imported_fonts;
        if entries_unchanged && fonts_unchanged {
            return;
        }
        let now = shown(&entries, &self.selected);
        let changed = now != shown(&self.entries, &self.selected);
        let gone = now.is_none();
        self.entries = entries;
        self.imported_fonts = imported_fonts;
        if gone {
            // Its file was deleted or renamed: show the first one instead.
            let first = self.entries.first().map(|e| e.name.clone());
            self.select(first.unwrap_or_default(), window, cx);
        } else if changed {
            if self.debounce.take_dirty() {
                self.apply(cx);
            }
            // The form's own values: newer than the settings' while the
            // engine is still saving them.
            let values = match &self.form {
                Some(form) => form.values.clone(),
                None => self
                    .config
                    .read(cx)
                    .settings()
                    .profile
                    .widgets
                    .get(&self.selected)
                    .cloned()
                    .unwrap_or_default(),
            };
            self.open_form(values, window, cx);
        } else if !fonts_unchanged && let Some(form) = &self.form {
            form.refresh_fonts(&self.system_fonts, &self.imported_fonts, window, cx);
        }
        cx.notify();
    }

    /// Asks for a widget file to import.
    fn pick_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import a widget (an .html file)".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = paths.await;
            let _ = this.update_in(cx, |view, window, cx| match result {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.into_iter().next() {
                        view.import_file(path, window, cx);
                    }
                }
                Ok(Ok(None)) | Err(_) => {} // cancelled
                // On Linux the dialog goes through xdg-desktop-portal,
                // which needs a portal backend installed.
                Ok(Err(e)) => report(
                    window,
                    cx,
                    format!(
                        "Couldn't open the file dialog ({e}). You can also copy the widget's \
                         file into the widgets folder (Open folder)."
                    ),
                ),
            });
        })
        .detach();
    }

    /// Checks the file `path` and imports it: right away if it's new,
    /// after asking if it would replace a widget of the same name.
    fn import_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.import_error = None;
        cx.notify();
        let dir = self.widgets_dir(cx);
        let file = path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        // File work off the UI thread, so the window never stutters.
        let checking = cx
            .background_executor()
            .spawn(async move { widgets::prepare_import(&dir, &path) });
        cx.spawn_in(window, async move |this, cx| {
            let checked = checking.await;
            let _ = this.update_in(cx, |view, window, cx| match checked {
                Err(problem) => {
                    view.import_error = Some(format!("{file} can't be imported: {problem}."));
                    cx.notify();
                }
                Ok(import) if import.replaces => {
                    let title = import.widget.manifest.title.clone();
                    // The question's answer may come back more than once
                    // (an `Fn`): share via `Arc` so it can move to the
                    // background executor when saving.
                    let import = Arc::new(import);
                    let weak = cx.entity().downgrade();
                    confirm(
                        window,
                        cx,
                        format!("Replace \"{title}\"?"),
                        "A widget of that name is imported already, likely an older version \
                         of it. The new file takes its place; the values picked for it stay \
                         where they still fit.",
                        "Replace",
                        move |window, cx| {
                            if let Some(view) = weak.upgrade() {
                                let import = import.clone();
                                view.update(cx, |view, cx| view.save_import(import, window, cx));
                            }
                        },
                    );
                }
                Ok(import) => view.save_import(Arc::new(import), window, cx),
            });
        })
        .detach();
    }

    fn save_import(&mut self, import: Arc<Import>, window: &mut Window, cx: &mut Context<Self>) {
        self.scan_gen += 1;
        let scan_gen = self.scan_gen;
        let dir = self.widgets_dir(cx);
        let import_for_io = import.clone();
        let saving = cx.background_executor().spawn(async move {
            import_for_io.save(&dir)?;
            Ok::<_, std::io::Error>(scan(&dir))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = saving.await;
            let _ = this.update_in(cx, |view, window, cx| match result {
                Err(e) => {
                    view.import_error = Some(format!("Couldn't save the widget: {e}"));
                    cx.notify();
                }
                Ok(entries) => {
                    if view.scan_gen == scan_gen {
                        view.scanning = false;
                        let imported_fonts = view.imported_fonts.clone();
                        // If it replaced the widget shown, apply_scanned updates the form.
                        view.apply_scanned(entries, imported_fonts, window, cx);
                    }
                    if view.selected != import.widget.name {
                        view.select(import.widget.name.clone(), window, cx);
                    }
                    let title = &import.widget.manifest.title;
                    window.push_notification(
                        Notification::success(format!("Imported \"{title}\"")),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn open_folder(&self, window: &mut Window, cx: &mut Context<Self>) {
        open_folder(&self.widgets_dir(cx), window, cx);
    }

    /// Asks, then deletes the selected imported widget's file and forgets
    /// the values picked for it.
    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.name == self.selected && !entry.builtin)
        else {
            return;
        };
        let name = entry.name.clone();
        let view = cx.entity().downgrade();
        confirm(
            window,
            cx,
            format!("Remove \"{}\"?", entry.title()),
            "Its file is deleted from the widgets folder, and the values picked for it are \
             forgotten. OBS sources showing it go blank.",
            "Remove",
            move |window, cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |view, cx| view.remove_now(name.clone(), window, cx));
                }
            },
        );
    }

    fn remove_now(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        // Its form goes without applying: a pending edit would otherwise
        // save its values again.
        if self.selected == name {
            self.form = None;
            self.debounce.cancel();
        }
        self.scan_gen += 1;
        let scan_gen = self.scan_gen;
        let dir = self.widgets_dir(cx);
        let removed_name = name.clone();
        let removing = cx.background_executor().spawn(async move {
            match widgets::remove(&dir, &removed_name) {
                Ok(()) => Ok(scan(&dir)),
                // Already gone (deleted in the file manager): only the values
                // are left to forget.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(scan(&dir)),
                Err(e) => Err(e),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = removing.await;
            let _ = this.update_in(cx, |view, window, cx| match result {
                Err(e) => report(window, cx, format!("Couldn't remove the widget: {e}")),
                Ok(entries) => {
                    edit_settings(
                        &view.engine,
                        window.window_handle(),
                        move |s| {
                            s.profile.widgets.remove(&name);
                        },
                        cx,
                    );
                    if view.scan_gen == scan_gen {
                        view.scanning = false;
                        let imported_fonts = view.imported_fonts.clone();
                        view.apply_scanned(entries, imported_fonts, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    // ---- the form ----

    /// Whether Reset has anything to do: a value that isn't the default,
    /// something typed and not taken in yet, or a typed value with a note.
    fn can_reset(&self) -> bool {
        self.form.as_ref().is_some_and(|form| {
            !form.values.is_empty() || self.debounce.is_dirty() || form.has_errors()
        })
    }

    /// Reset: asks, then puts every setting of the selected widget back to
    /// the default its block gives.
    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.form else {
            return;
        };
        let name = form.widget.name.clone();
        let view = cx.entity().downgrade();
        confirm(
            window,
            cx,
            format!("Reset \"{}\"?", form.widget.manifest.title),
            "Every setting goes back to the widget's own default. OBS sources keep their \
             URL until you copy the new one in.",
            "Reset",
            move |window, cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |view, cx| view.reset_now(name.clone(), window, cx));
                }
            },
        );
    }

    fn reset_now(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected == name {
            // A fresh form shows the defaults, and drops what's typed along
            // with its timer (`open_form`): taking it in would only be
            // undone here.
            self.open_form(Values::new(), window, cx);
        }
        edit_settings(
            &self.engine,
            window.window_handle(),
            move |s| {
                s.profile.widgets.remove(&name);
            },
            cx,
        );
    }

    /// A field was typed in: (re)starts the timer that takes it in.
    pub(super) fn typed(&mut self, cx: &mut Context<Self>) {
        self.debounce.schedule(cx, |this, cx| {
            this.apply(cx);
            cx.notify();
        });
        cx.notify(); // Reset may have something to do now
    }

    /// − or + (or ↑ ↓) on the number field of setting `i`: one step from
    /// what it shows, taken in like typing.
    pub(super) fn step(
        &mut self,
        i: usize,
        action: StepAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &self.form else {
            return;
        };
        let Some(setting) = form.widget.manifest.settings.get(i) else {
            return;
        };
        // Copies of the numbers (`f64` is `Copy`); `..` leaves the unit,
        // a `String`, where it is.
        let Kind::Number {
            default,
            min,
            max,
            step,
            ..
        } = setting.kind
        else {
            return;
        };
        let Some(field) = form.fields.get(i).cloned().flatten() else {
            return;
        };
        let text = field.read(cx).value();
        let from = if text.trim().is_empty() {
            default // what an empty field shows
        } else if let Some(typed) = parse_number(&text) {
            typed // out of range too: − brings a typed 9999 back in
        } else {
            // No number at all: from the last value that fit.
            match form.current(setting) {
                Value::Number(fitting) => fitting,
                _ => default,
            }
        };
        // No step in the block: 1, like a browser's number field.
        let to = stepped(from, action, min, max, step.unwrap_or(1.0));
        if to == from {
            return; // at the end already
        }
        field.update(cx, |field, cx| field.set_value(to.to_string(), window, cx));
        // `set_value` doesn't report a change (only typing does): say it.
        self.typed(cx);
        cx.notify();
    }

    /// Applies what's typed right away, without waiting for the pause:
    /// before a profile switch, so it reaches the profile it was typed in.
    pub(crate) fn flush(&mut self, cx: &mut App) {
        if self.debounce.take_dirty() {
            self.apply(cx);
        }
    }

    /// A switch or choice: applies at once, along with what's typed.
    pub(super) fn pick(&mut self, setting: usize, value: Value, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else {
            return;
        };
        let Some(setting) = form.widget.manifest.settings.get(setting) else {
            return;
        };
        set(&mut form.values, setting, value);
        self.debounce.cancel();
        self.apply(cx);
        cx.notify();
    }

    /// Resets a font setting back to its default (triggered by clearing the
    /// font dropdown).
    pub(super) fn reset_font_setting(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.form
            && let Some(setting) = form.widget.manifest.settings.get(index)
        {
            set(&mut form.values, setting, setting.default_value());
            form.refresh_fonts(&self.system_fonts, &self.imported_fonts, window, cx);
            self.debounce.cancel();
            self.apply(cx);
            cx.notify();
        }
    }

    /// Opens a native file dialog to import a `.ttf`/`.otf`/`.woff2`/`.woff`
    /// file into `fonts/`, then selects it for setting `index`.
    pub(super) fn import_font_for_setting(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let widget_name = self.selected.clone();
        let fonts_dir = self.fonts_dir(cx);
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import a font file (.ttf, .otf, .woff2, .woff)".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = paths.await;
            let path = match result {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Ok(None)) | Err(_) => None,
                Ok(Err(e)) => {
                    let _ = this.update_in(cx, |_, window, cx| {
                        report(window, cx, format!("Couldn't open the file dialog ({e})."));
                    });
                    None
                }
            };
            let Some(path) = path else {
                return;
            };
            let importing = cx.background_executor().spawn(async move {
                let filename = fonts::import(&fonts_dir, &path)?;
                let all = fonts::list(&fonts_dir);
                Ok::<_, anyhow::Error>((filename, all))
            });
            let outcome = importing.await;
            let _ = this.update_in(cx, |view, window, cx| match outcome {
                Ok((filename, imported_fonts)) => {
                    view.imported_fonts = imported_fonts;
                    let label = fonts::display_name(&filename);
                    let value = Value::Text(fonts::format_file_value(&filename));
                    if let Some(form) = &mut view.form
                        && form.widget.name == widget_name
                    {
                        if let Some(setting) = form.widget.manifest.settings.get(index) {
                            set(&mut form.values, setting, value);
                        }
                        form.refresh_fonts(&view.system_fonts, &view.imported_fonts, window, cx);
                        view.debounce.cancel();
                        view.apply(cx);
                    }
                    window.push_notification(
                        Notification::success(format!("Imported font \"{label}\"")),
                        cx,
                    );
                    cx.notify();
                }
                Err(e) => report(window, cx, format!("Couldn't import font: {e:#}")),
            });
        })
        .detach();
    }

    pub(super) fn open_fonts_folder(&self, window: &mut Window, cx: &mut Context<Self>) {
        open_folder(&self.fonts_dir(cx), window, cx);
    }

    /// Takes the typed values in and saves the widget's values (none at all
    /// removes its table from `config.toml`). Takes `App` rather than
    /// `Context<Self>`: it's also called while the window is being
    /// released, when only `App` is available.
    fn apply(&mut self, cx: &mut App) {
        self.debounce.cancel();
        let Some(form) = &mut self.form else {
            return;
        };
        form.read_fields(cx);
        let name = form.widget.name.clone();
        let values = form.values.clone();
        edit_settings(
            &self.engine,
            self.window,
            move |s| {
                if values.is_empty() {
                    s.profile.widgets.remove(&name);
                } else {
                    s.profile.widgets.insert(name, values);
                }
            },
            cx,
        );
    }

    /// The URL with the values picked, for the clipboard.
    fn copy_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // What's typed counts, even within the pause.
        if self.debounce.take_dirty() {
            self.apply(cx);
            cx.notify();
        }
        let Some(form) = &self.form else {
            return;
        };
        if form.has_errors() {
            report(
                window,
                cx,
                "Some settings need fixing first: they're marked in red.".into(),
            );
            return;
        }
        let url = form.widget.url(&self.server, &form.values);
        cx.write_to_clipboard(ClipboardItem::new_string(url));
        window.push_notification(Notification::success("Widget URL copied"), cx);
    }

    fn switch_api_on(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        edit_settings(
            &self.engine,
            window.window_handle(),
            |s| s.server.api = true,
            cx,
        );
    }

    // ---- drawing ----

    /// Widgets get chat through the JSON API: without it they show nothing.
    fn render_api_banner(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        h_flex()
            .gap_3()
            .items_center()
            .p_3()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(cx.theme().warning)
            .child(
                div().flex_1().text_color(cx.theme().warning).child(
                    "Widgets get chat through the JSON API, which is off: they can't connect.",
                ),
            )
            .child(
                Button::new("widgets-api-on")
                    .label("Switch it on")
                    .primary()
                    .small()
                    .on_click(cx.listener(|this, _, window, cx| this.switch_api_on(window, cx))),
            )
    }

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self
            .entries
            .iter()
            .enumerate()
            .map(|(i, entry)| self.render_entry(i, entry, cx).into_any_element())
            .collect::<Vec<_>>();
        let muted = cx.theme().muted_foreground;
        card(cx)
            .w(px(300.))
            .flex_none()
            .min_h_0()
            .child(
                div()
                    .id("widget-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(v_flex().gap_1().children(rows)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("widget-import")
                            .label("Import…")
                            .icon(IconName::Plus)
                            .small()
                            .on_click(
                                cx.listener(|this, _, window, cx| this.pick_file(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("widget-folder")
                            .label("Open folder")
                            .icon(IconName::FolderOpen)
                            .small()
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_folder(window, cx)),
                            ),
                    ),
            )
            .child(div().text_sm().text_color(muted).child(
                "Only import widgets from people you trust: a widget runs its own code in OBS.",
            ))
            .children(
                self.import_error
                    .clone()
                    .map(|e| div().text_sm().text_color(cx.theme().danger).child(e)),
            )
    }

    fn render_entry(&self, i: usize, entry: &Entry, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (note, color) = match &entry.widget {
            Err(problem) => (problem.to_string(), theme.danger),
            Ok(_) if entry.builtin => ("built in".to_string(), theme.muted_foreground),
            Ok(_) => ("imported".to_string(), theme.muted_foreground),
        };
        let name = entry.name.clone();
        v_flex()
            .id(("widget", i))
            .p_1()
            .rounded(theme.radius)
            .cursor_pointer()
            .when(entry.name == self.selected, |row| row.bg(theme.accent))
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.selected != name {
                    this.select(name.clone(), window, cx);
                }
            }))
            .child(
                div()
                    .font_semibold()
                    .text_ellipsis()
                    .child(entry.title().to_string()),
            )
            .child(div().text_sm().text_color(color).line_clamp(2).child(note))
            // Findable by its id in the UI tests (does nothing otherwise).
            // Last: it wraps the element.
            .test_support()
    }

    fn render_selected(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let pane = card(cx).flex_1().min_w_0().min_h_0();
        let Some(entry) = self.entries.iter().find(|e| e.name == self.selected) else {
            return pane;
        };
        let heading = h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .text_lg()
                    .font_semibold()
                    .child(entry.title().to_string()),
            )
            // Only with a form: a file that can't be a widget has no
            // settings to reset.
            .when(self.form.is_some(), |row| {
                row.child(
                    Button::new("widget-reset")
                        .label("Reset")
                        .small()
                        .disabled(!self.can_reset())
                        .on_click(cx.listener(|this, _, window, cx| this.reset(window, cx))),
                )
            })
            .when(!entry.builtin, |row| {
                row.child(
                    Button::new("widget-remove")
                        .label("Remove")
                        .icon(IconName::Delete)
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| this.remove(window, cx))),
                )
            });
        let pane = pane.child(heading);
        let (Ok(widget), Some(form)) = (&entry.widget, &self.form) else {
            let problem = entry
                .widget
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default();
            return pane
                .child(
                    div()
                        .text_color(cx.theme().danger)
                        .child(format!("This file can't be used as a widget: {problem}.")),
                )
                .child(div().text_color(muted).child(
                    "Fix it in the widgets folder (it's read again when you come back to this \
                     window), or remove it.",
                ));
        };

        let url = widget.url(&self.server, &form.values);
        let address = h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_family("monospace")
                    .text_sm()
                    .child(url),
            )
            .child(
                Button::new("widget-copy")
                    .icon(IconName::Copy)
                    .label("Copy URL")
                    .small()
                    .on_click(cx.listener(|this, _, window, cx| this.copy_url(window, cx))),
            );
        let rows = widget
            .manifest
            .settings
            .iter()
            .enumerate()
            .map(|(i, setting)| self.render_setting(i, setting, form, cx).into_any_element())
            .collect::<Vec<_>>();
        let settings = if rows.is_empty() {
            div()
                .text_color(muted)
                .child("This widget has no settings.")
                .into_any_element()
        } else {
            div()
                .id("widget-settings")
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(v_flex().gap_3().children(rows))
                .into_any_element()
        };

        let description = &widget.manifest.description;
        pane.when(!description.is_empty(), |pane| {
            pane.child(div().text_color(muted).child(description.clone()))
        })
        .child(address)
        .child(settings)
    }
}

impl Render for WidgetsWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let api_on = self.config.read(cx).settings().server.api;
        let banner = (!api_on).then(|| self.render_api_banner(cx));
        v_flex()
            .size_full()
            .p_4()
            .gap_3()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                v_flex()
                    .child(div().text_lg().font_semibold().child("Widgets"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(
                                "Pages that show chat their own way, as OBS browser sources: pick \
                         their settings here, then paste the URL into a browser source.",
                            ),
                    ),
            )
            .children(banner)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .items_stretch()
                    .child(self.render_list(cx))
                    .child(self.render_selected(cx)),
            )
    }
}

/// UI tests: the real window, headless, driven by simulated clicks and
/// typing (see `app_view::tests` for how these work).
#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use chat_engine::widgets::{Value, Values, Widget};
    use chat_engine::{ConfigFile, Engine, EngineConfig, Settings};
    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AppContext as _, Entity, SharedString, TestAppContext, WindowHandle};

    use super::WidgetsWindow;
    use crate::app_config::AppConfig;
    use crate::ui::APPLY_AFTER;

    struct Ui {
        window: WindowHandle<Root>,
        /// `None` once a test lets go of it, so closing releases it.
        view: Option<Entity<WidgetsWindow>>,
        engine: Engine,
        dir: PathBuf,
        _runtime: tokio::runtime::Runtime,
    }

    impl Drop for Ui {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Ui {
        fn view(&self) -> &Entity<WidgetsWindow> {
            self.view.as_ref().unwrap()
        }

        fn widgets_dir(&self) -> PathBuf {
            ConfigFile::widgets_dir(&self.dir)
        }

        fn settings(&self) -> Settings {
            self.engine.handle().settings().borrow().clone()
        }

        /// The values the engine has for the widget `name`.
        fn saved(&self, name: &str) -> Option<Values> {
            self.settings().profile.widgets.get(name).cloned()
        }

        fn saved_value(&self, name: &str, setting: &str) -> Option<Value> {
            self.saved(name)?.get(setting).cloned()
        }
    }

    /// The window with the JSON API on, after `prepare` had its way with
    /// the engine's settings and the (empty) settings folder.
    fn open(cx: &mut TestAppContext, prepare: impl FnOnce(&mut EngineConfig, &Path)) -> Ui {
        cx.update(gpui_kit::init);
        // The engine answers from its tokio threads (see
        // `manual_window::tests::run_until`).
        cx.executor().allow_parking();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        static NEXT_DIR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("chat-app-widgets-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = EngineConfig::default();
        config.settings.server.port = 0;
        config.settings.server.api = true;
        config.save_to = Some(dir.join("config.toml"));
        config.widgets_dir = Some(ConfigFile::widgets_dir(&dir));
        prepare(&mut config, &dir);
        let engine = runtime.block_on(Engine::start(config)).unwrap();
        let handle = engine.handle();
        let settings_dir = dir.clone();
        let mut view = None;
        let window = cx.add_window(|window, cx| {
            let config = AppConfig::new(&handle, settings_dir, cx);
            let widgets = cx.new(|cx| WidgetsWindow::new(handle, config, window, cx));
            view = Some(widgets.clone());
            Root::new(widgets, window, cx)
        });
        let ui = Ui {
            window,
            view,
            engine,
            dir,
            _runtime: runtime,
        };
        // Wait for the initial background folder scan to finish so tests see
        // any pre-populated widgets immediately.
        run_until(cx, |cx| !ui.view().read_with(cx, |v, _| v.scanning));
        ui
    }

    /// A small widget with one setting, a size defaulting to `size`.
    fn page(title: &str, size: u32) -> String {
        format!(
            concat!(
                "<!doctype html><title>{title}</title>\n",
                r#"<script type="application/json" id="widget">"#,
                r#"{{"title": "{title}", "settings": [{{"name": "size", "label": "Size", "#,
                r#""type": "number", "default": {size}, "min": 8, "max": 512, "unit": "px"}}]}}"#,
                "</script>\n<script>document.body.dataset.ready = '1';</script>\n",
            ),
            title = title,
            size = size,
        )
    }

    /// Where the built-in Live Emoji has `setting`: the form's controls are
    /// numbered by it.
    fn live_emoji(setting: &str) -> usize {
        let widget = &Widget::builtin()[0];
        assert_eq!(widget.name, "live-emoji");
        let settings = &widget.manifest.settings;
        settings.iter().position(|s| s.name == setting).unwrap()
    }

    fn run_until(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
        for _ in 0..500 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out");
    }

    fn act(
        cx: &mut TestAppContext,
        ui: &Ui,
        f: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App),
    ) {
        cx.update_window(ui.window.into(), |_, window, cx| {
            window.render_frame(cx);
            f(window, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// Runs `f` on the view, with its window.
    fn with_view(
        cx: &mut TestAppContext,
        ui: &Ui,
        f: impl FnOnce(&mut WidgetsWindow, &mut gpui_kit::Window, &mut gpui_kit::Context<WidgetsWindow>),
    ) {
        let view = ui.view().clone();
        cx.update_window(ui.window.into(), |_, window, cx| {
            view.update(cx, |view, cx| f(view, window, cx));
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// Replaces the text of the form's field `setting` (typing would add to
    /// it), as typing would report it.
    fn type_into(cx: &mut TestAppContext, ui: &Ui, setting: usize, text: &str) {
        with_view(cx, ui, |view, window, cx| {
            let field = view.form.as_ref().unwrap().fields[setting].clone().unwrap();
            field.update(cx, |field, cx| field.set_value(text, window, cx));
            // `set_value` doesn't report a change (only typing does): say it.
            view.typed(cx);
        });
    }

    fn selected(cx: &mut TestAppContext, ui: &Ui) -> String {
        ui.view().read_with(cx, |view, _| view.selected.clone())
    }

    fn names(cx: &mut TestAppContext, ui: &Ui) -> Vec<String> {
        ui.view().read_with(cx, |view, _| {
            view.entries.iter().map(|e| e.name.clone()).collect()
        })
    }

    /// What the list shows: the built-in widgets, then the folder's
    /// `files` (in the list's order). Counted from the built-ins, so the
    /// tests don't depend on how many come with the app.
    fn listed(files: &[&str]) -> Vec<String> {
        Widget::builtin()
            .iter()
            .map(|widget| widget.name.clone())
            .chain(files.iter().map(|name| name.to_string()))
            .collect()
    }

    /// The list row of the folder's `n`th widget (from 0): after the
    /// built-in ones.
    fn file_row(n: usize) -> usize {
        Widget::builtin().len() + n
    }

    fn error(cx: &mut TestAppContext, ui: &Ui, setting: usize) -> Option<String> {
        ui.view().read_with(cx, |view, _| {
            view.form
                .as_ref()
                .and_then(|form| form.errors[setting].clone())
        })
    }

    fn clipboard(cx: &mut TestAppContext) -> Option<String> {
        cx.read_from_clipboard().and_then(|item| item.text())
    }

    fn dialog_open(cx: &mut TestAppContext, ui: &Ui) -> bool {
        cx.update_window(ui.window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.try_find("dialog").is_some()
        })
        .unwrap()
    }

    /// As in `app_view::tests`: a dialog takes clicks once it has faded in.
    fn click_in_dialog(cx: &mut TestAppContext, ui: &Ui, button: &'static str) {
        let fade_in = *gpui_kit::component::dialog::ANIMATION_DURATION;
        std::thread::sleep(fade_in + Duration::from_millis(50));
        act(cx, ui, |window, cx| {
            window.within("dialog").click(button, cx)
        });
    }

    #[gpui_kit::test]
    fn picked_values_are_saved_and_go_into_the_url(cx: &mut TestAppContext) {
        let ui = open(cx, |_, _| {});
        assert_eq!(selected(cx, &ui), "live-emoji", "the built-in one first");
        let base = format!("http://{}/widgets/live-emoji", ui.engine.addr());
        act(cx, &ui, |window, cx| window.click("widget-copy", cx));
        assert_eq!(clipboard(cx), Some(base.clone()), "nothing picked yet");

        // A choice applies at once...
        let calm = SharedString::from(format!("widget-choice-{}", live_emoji("mode")));
        act(cx, &ui, |window, cx| window.click((calm, 1usize), cx));
        let calm = Some(Value::Text("calm".into()));
        run_until(cx, |_| ui.saved_value("live-emoji", "mode") == calm);

        // ...a step button steps the field...
        let size = live_emoji("size");
        step_button(cx, &ui, size, "increment");
        assert_eq!(shown(cx, &ui, size), "60");

        // ...and a typed value applies once typing pauses.
        type_into(cx, &ui, size, "7");
        type_into(cx, &ui, size, "72");
        cx.executor().advance_clock(APPLY_AFTER / 2);
        cx.run_until_parked();
        assert_eq!(
            ui.saved_value("live-emoji", "size"),
            None,
            "not while typing"
        );
        cx.executor().advance_clock(APPLY_AFTER);
        run_until(cx, |_| {
            ui.saved_value("live-emoji", "size") == Some(Value::Number(72.))
        });
        assert_eq!(
            error(cx, &ui, size),
            None,
            "the \"7\" on the way was never refused"
        );

        act(cx, &ui, |window, cx| window.click("widget-copy", cx));
        assert_eq!(clipboard(cx), Some(format!("{base}?mode=calm&size=72")));
        let file = ui.dir.join("config.toml");
        run_until(cx, |_| {
            ConfigFile::load(&file, None).is_ok_and(|f| {
                f.profile.widgets["live-emoji"].get("size") == Some(&Value::Number(72.))
            })
        });

        // Copy takes what's typed, within the pause too.
        type_into(cx, &ui, size, "96");
        act(cx, &ui, |window, cx| window.click("widget-copy", cx));
        assert_eq!(clipboard(cx), Some(format!("{base}?mode=calm&size=96")));

        // Back to the defaults: nothing left to keep.
        type_into(cx, &ui, size, "");
        let party = SharedString::from(format!("widget-choice-{}", live_emoji("mode")));
        act(cx, &ui, |window, cx| window.click((party, 0usize), cx));
        run_until(cx, |_| ui.saved("live-emoji").is_none());
        act(cx, &ui, |window, cx| window.click("widget-copy", cx));
        assert_eq!(clipboard(cx), Some(base));
    }

    /// Clicks − (`"decrement"`) or + (`"increment"`) of the form's number
    /// field `setting`.
    fn step_button(cx: &mut TestAppContext, ui: &Ui, setting: usize, button: &'static str) {
        act(cx, ui, |window, cx| {
            window.within(("widget-field", setting)).click(button, cx)
        });
    }

    /// What the form's field `setting` shows.
    fn shown(cx: &mut TestAppContext, ui: &Ui, setting: usize) -> String {
        ui.view().read_with(cx, |view, cx| {
            let form = view.form.as_ref().unwrap();
            form.fields[setting]
                .as_ref()
                .unwrap()
                .read(cx)
                .value()
                .to_string()
        })
    }

    #[gpui_kit::test]
    fn reset_asks_then_puts_back_the_defaults(cx: &mut TestAppContext) {
        let ui = open(cx, |config, _| {
            let values = Values::from([
                ("mode".to_string(), Value::Text("calm".into())),
                ("size".to_string(), Value::Number(72.)),
            ]);
            config
                .settings
                .profile
                .widgets
                .insert("live-emoji".into(), values);
        });
        let size = live_emoji("size");
        assert_eq!(shown(cx, &ui, size), "72");

        // Cancel keeps it all, what's typed too.
        type_into(cx, &ui, size, "96");
        act(cx, &ui, |window, cx| window.click("widget-reset", cx));
        assert!(dialog_open(cx, &ui));
        click_in_dialog(cx, &ui, "cancel");
        assert_eq!(shown(cx, &ui, size), "96");
        cx.executor().advance_clock(APPLY_AFTER * 2);
        run_until(cx, |_| {
            ui.saved_value("live-emoji", "size") == Some(Value::Number(96.))
        });

        // Reset, with something typed on top that isn't taken in yet.
        type_into(cx, &ui, size, "100");
        act(cx, &ui, |window, cx| window.click("widget-reset", cx));
        click_in_dialog(cx, &ui, "ok");
        run_until(cx, |_| ui.saved("live-emoji").is_none());
        assert_eq!(shown(cx, &ui, size), "56", "the block's default");
        let file = ui.dir.join("config.toml");
        run_until(cx, |_| {
            ConfigFile::load(&file, None)
                .is_ok_and(|f| !f.profile.widgets.contains_key("live-emoji"))
        });
        // The typed "100" was dropped, not saved after all.
        cx.executor().advance_clock(APPLY_AFTER * 2);
        cx.run_until_parked();
        assert_eq!(ui.saved("live-emoji"), None);
        let base = format!("http://{}/widgets/live-emoji", ui.engine.addr());
        act(cx, &ui, |window, cx| window.click("widget-copy", cx));
        assert_eq!(clipboard(cx), Some(base));

        // Nothing left to reset: the button does nothing.
        act(cx, &ui, |window, cx| window.click("widget-reset", cx));
        assert!(!dialog_open(cx, &ui));
        // Typing makes it worth asking again.
        type_into(cx, &ui, size, "60");
        act(cx, &ui, |window, cx| window.click("widget-reset", cx));
        assert!(dialog_open(cx, &ui));
    }

    #[gpui_kit::test]
    fn a_typed_value_that_doesnt_fit_is_not_saved(cx: &mut TestAppContext) {
        let ui = open(cx, |config, _| {
            let values = Values::from([("size".to_string(), Value::Number(72.))]);
            config
                .settings
                .profile
                .widgets
                .insert("live-emoji".into(), values);
        });
        let size = live_emoji("size");
        for typed in ["9999", "big"] {
            type_into(cx, &ui, size, typed);
            cx.executor().advance_clock(APPLY_AFTER * 2);
            cx.run_until_parked();
            let problem = error(cx, &ui, size);
            assert_eq!(
                problem.as_deref(),
                Some("A number from 8 to 512 px"),
                "{typed}"
            );
        }
        // Copy refuses rather than copying a URL without what's typed.
        act(cx, &ui, |window, cx| window.click("widget-copy", cx));
        assert_eq!(clipboard(cx), None);

        // A switch saves the form: the last size that fit stays.
        let glow = ("widget-switch", live_emoji("glow"));
        act(cx, &ui, |window, cx| window.click(glow, cx));
        run_until(cx, |_| {
            ui.saved_value("live-emoji", "glow") == Some(Value::Bool(false))
        });
        assert_eq!(
            ui.saved_value("live-emoji", "size"),
            Some(Value::Number(72.))
        );

        type_into(cx, &ui, size, "0,5e2"); // a comma for the decimal point
        cx.executor().advance_clock(APPLY_AFTER * 2);
        run_until(cx, |_| {
            ui.saved_value("live-emoji", "size") == Some(Value::Number(50.))
        });
        assert_eq!(error(cx, &ui, size), None);
    }

    #[gpui_kit::test]
    fn importing_adds_a_widget_and_replacing_one_asks_first(cx: &mut TestAppContext) {
        let ui = open(cx, |_, _| {});
        let downloads = ui.dir.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        // Downloaded widgets are often just "index.html": named by title.
        std::fs::write(downloads.join("index.html"), page("Test Widget", 56)).unwrap();
        let file = downloads.join("index.html");
        with_view(cx, &ui, |view, window, cx| {
            view.import_file(file, window, cx)
        });
        run_until(cx, |cx| selected(cx, &ui) == "test-widget");
        assert_eq!(names(cx, &ui), listed(&["test-widget"]));
        let imported = ui.widgets_dir().join("test-widget.html");
        assert!(imported.is_file());

        type_into(cx, &ui, 0, "72");
        cx.executor().advance_clock(APPLY_AFTER * 2);
        run_until(cx, |_| {
            ui.saved_value("test-widget", "size") == Some(Value::Number(72.))
        });

        // A newer version: same title, a new default.
        let newer = downloads.join("test-widget-2.html");
        std::fs::write(&newer, page("Test Widget", 64)).unwrap();
        let import = |cx: &mut TestAppContext| {
            let file = newer.clone();
            with_view(cx, &ui, |view, window, cx| {
                view.import_file(file, window, cx)
            });
            run_until(cx, |cx| dialog_open(cx, &ui));
        };
        import(cx);
        click_in_dialog(cx, &ui, "cancel");
        run_until(cx, |cx| !dialog_open(cx, &ui));
        let kept = std::fs::read_to_string(&imported).unwrap();
        assert!(kept.contains("\"default\": 56"), "cancel keeps the old one");

        import(cx);
        click_in_dialog(cx, &ui, "ok"); // "Replace"
        run_until(cx, |cx| {
            ui.view().read_with(cx, |view, _| {
                view.form.as_ref().is_some_and(|form| {
                    form.widget.manifest.settings[0].default_value() == Value::Number(64.)
                })
            })
        });
        assert_eq!(names(cx, &ui), listed(&["test-widget"]));
        let (default, size) = ui.view().read_with(cx, |view, _| {
            let form = view.form.as_ref().unwrap();
            let setting = &form.widget.manifest.settings[0];
            (setting.default_value(), form.current(setting))
        });
        assert_eq!(
            default,
            Value::Number(64.),
            "the form shows the new version"
        );
        assert_eq!(size, Value::Number(72.), "the value picked stays");
    }

    #[gpui_kit::test]
    fn removing_deletes_the_file_and_forgets_its_values(cx: &mut TestAppContext) {
        let ui = open(cx, |config, dir| {
            let widgets = ConfigFile::widgets_dir(dir);
            std::fs::create_dir_all(&widgets).unwrap();
            std::fs::write(widgets.join("test-widget.html"), page("Test Widget", 56)).unwrap();
            std::fs::write(widgets.join("broken.html"), "<p>Not a widget.</p>").unwrap();
            let values = Values::from([("size".to_string(), Value::Number(72.))]);
            config
                .settings
                .profile
                .widgets
                .insert("test-widget".into(), values);
        });
        assert_eq!(names(cx, &ui), listed(&["broken", "test-widget"]));
        let has_remove = |cx: &mut TestAppContext| {
            cx.update_window(ui.window.into(), |_, window, cx| {
                window.render_frame(cx);
                window.try_find("widget-remove").is_some()
            })
            .unwrap()
        };
        assert!(!has_remove(cx), "the built-in one stays");

        act(cx, &ui, |window, cx| {
            window.click(("widget", file_row(1)), cx)
        });
        assert_eq!(selected(cx, &ui), "test-widget");
        act(cx, &ui, |window, cx| window.click("widget-remove", cx));
        click_in_dialog(cx, &ui, "ok");
        run_until(cx, |cx| {
            ui.saved("test-widget").is_none() && selected(cx, &ui) == "live-emoji"
        });
        assert!(!ui.widgets_dir().join("test-widget.html").exists());

        // A file that can't be a widget says why, and can go too.
        act(cx, &ui, |window, cx| {
            window.click(("widget", file_row(0)), cx)
        });
        let problem = ui.view().read_with(cx, |view, _| {
            assert!(view.form.is_none(), "no form for it");
            view.entries[file_row(0)]
                .widget
                .as_ref()
                .err()
                .map(ToString::to_string)
        });
        assert!(problem.is_some_and(|p| p.contains("no widget block")));
        act(cx, &ui, |window, cx| window.click("widget-remove", cx));
        click_in_dialog(cx, &ui, "ok");
        run_until(cx, |cx| names(cx, &ui) == listed(&[]));
        assert!(!ui.widgets_dir().join("broken.html").exists());
    }

    #[gpui_kit::test]
    fn without_the_json_api_a_banner_switches_it_on(cx: &mut TestAppContext) {
        let ui = open(cx, |config, _| config.settings.server.api = false);
        let banner = |cx: &mut TestAppContext| {
            cx.update_window(ui.window.into(), |_, window, cx| {
                window.render_frame(cx);
                window.try_find("widgets-api-on").is_some()
            })
            .unwrap()
        };
        assert!(banner(cx));
        act(cx, &ui, |window, cx| window.click("widgets-api-on", cx));
        run_until(cx, |cx| ui.settings().server.api && !banner(cx));
    }

    #[test]
    fn a_step_lands_on_the_grid_from_min_within_the_range() {
        use crate::ui::stepped;
        use gpui_kit::component::input::StepAction::{Decrement as Down, Increment as Up};

        // Live Emoji's size: 8 to 512, steps of 4.
        let size = |from, action| stepped(from, action, 8., 512., 4.);
        assert_eq!(size(56., Up), 60.);
        assert_eq!(size(56., Down), 52.);
        assert_eq!(size(57., Up), 60., "off the grid: to the next step up");
        assert_eq!(size(57., Down), 56., "...or down");
        assert_eq!(size(512., Up), 512., "not past max");
        assert_eq!(size(8., Down), 8., "nor min");
        assert_eq!(size(9999., Down), 512., "from beyond max: back in");
        assert_eq!(size(2., Up), 8., "from below min too");

        // A max that's off the grid is still reached, and left onto it.
        let thirds = |from, action| stepped(from, action, 0., 10., 3.);
        assert_eq!(thirds(9., Up), 10.);
        assert_eq!(thirds(10., Down), 9.);

        // Tenths come out as the field should show them, not as float
        // noise, and that noise doesn't count as off the grid.
        let tenths = |from, action| stepped(from, action, 0., 3., 0.1);
        assert_eq!(tenths(0.2, Up), 0.3);
        assert_eq!(tenths(0.1 + 0.2, Up), 0.4);
        assert_eq!(tenths(1., Down), 0.9);
        assert_eq!(tenths(0.7, Up).to_string(), "0.8");

        // The grid starts at min, with min's decimals.
        assert_eq!(stepped(0.25, Up, 0.25, 10., 1.), 1.25);
        assert_eq!(stepped(1., Up, 0.25, 10., 1.), 1.25);
    }

    #[gpui_kit::test]
    fn danmaku_and_timer_use_font_picker_and_preserve_legacy_fonts(cx: &mut TestAppContext) {
        let ui = open(cx, |config, _| {
            // Simulate a legacy plain font name saved before `type: "font"` existed.
            config.settings.profile.widgets.insert(
                "timer".into(),
                Values::from([("font".into(), Value::Text("Georgia".into()))]),
            );
        });

        // Drop a valid imported font into `fonts/` and trigger a rescan.
        let fonts_dir = ConfigFile::fonts_dir(&ui.dir);
        std::fs::create_dir_all(&fonts_dir).unwrap();
        std::fs::write(fonts_dir.join("CustomFont.woff2"), b"wOF2dummy").unwrap();
        cx.update_window(ui.window.into(), |_, window, cx| {
            ui.view().update(cx, |view, cx| view.rescan(window, cx));
        })
        .unwrap();
        run_until(cx, |cx| {
            ui.view()
                .read_with(cx, |v, _| v.imported_fonts == vec!["CustomFont.woff2"])
        });

        // Select Danmaku and pick the imported font.
        cx.update_window(ui.window.into(), |_, window, cx| {
            ui.view()
                .update(cx, |view, cx| view.select("danmaku".into(), window, cx));
        })
        .unwrap();
        let danmaku_font = ui.view().read_with(cx, |v, _| {
            let form = v.form.as_ref().unwrap();
            let i = form
                .widget
                .manifest
                .settings
                .iter()
                .position(|s| s.name == "font")
                .expect("danmaku has a font setting");
            assert!(form.font_selects[i].is_some());
            i
        });
        cx.update_window(ui.window.into(), |_, _, cx| {
            ui.view().update(cx, |view, cx| {
                view.pick(
                    danmaku_font,
                    Value::Text("file:CustomFont.woff2".into()),
                    cx,
                );
            });
        })
        .unwrap();
        run_until(cx, |_| {
            ui.saved_value("danmaku", "font") == Some(Value::Text("file:CustomFont.woff2".into()))
        });

        // Copy URL carries the imported font cleanly.
        act(cx, &ui, |window, cx| window.click("widget-copy", cx));
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("URL copied");
        assert!(
            copied.ends_with("/widgets/danmaku?font=file%3ACustomFont.woff2"),
            "unexpected URL: {copied}"
        );

        // Clearing the font resets it back to the default (removed from saved values).
        cx.update_window(ui.window.into(), |_, window, cx| {
            ui.view().update(cx, |view, cx| {
                view.reset_font_setting(danmaku_font, window, cx);
            });
        })
        .unwrap();
        run_until(cx, |_| ui.saved_value("danmaku", "font").is_none());

        // Select Timer: the legacy bare `"Georgia"` value shows up selected as `"system:Georgia"`.
        cx.update_window(ui.window.into(), |_, window, cx| {
            ui.view()
                .update(cx, |view, cx| view.select("timer".into(), window, cx));
        })
        .unwrap();
        let timer_selected = ui.view().read_with(cx, |v, cx| {
            let form = v.form.as_ref().unwrap();
            let i = form
                .widget
                .manifest
                .settings
                .iter()
                .position(|s| s.name == "font")
                .expect("timer has a font setting");
            form.font_selects[i]
                .as_ref()
                .expect("timer font uses picker")
                .read(cx)
                .selected_value()
                .cloned()
        });
        assert_eq!(timer_selected, Some("system:Georgia".to_string()));
    }

    #[gpui_kit::test]
    fn timer_datetime_picker_round_trips_into_saved_values_and_url(cx: &mut TestAppContext) {
        let ui = open(cx, |config, _| {
            config.settings.profile.widgets.insert(
                "timer".into(),
                Values::from([
                    ("mode".into(), Value::Text("until".into())),
                    ("target".into(), Value::Text("2027-01-01T00:00".into())),
                ]),
            );
        });

        cx.update_window(ui.window.into(), |_, window, cx| {
            ui.view()
                .update(cx, |view, cx| view.select("timer".into(), window, cx));
        })
        .unwrap();

        let (target_idx, initial) = ui.view().read_with(cx, |v, cx| {
            let form = v.form.as_ref().unwrap();
            let i = form
                .widget
                .manifest
                .settings
                .iter()
                .position(|s| s.name == "target")
                .expect("timer has a target datetime setting");
            let picker = form.datetime_pickers[i]
                .as_ref()
                .expect("target uses DatePickerState");
            (i, picker.read(cx).date_time().start())
        });
        let expected_initial =
            jiff1::civil::DateTime::strptime("%Y-%m-%dT%H:%M", "2027-01-01T00:00").unwrap();
        assert_eq!(initial, Some(expected_initial));

        // Copy URL carries both `mode=until` and the encoded ISO target.
        act(cx, &ui, |window, cx| window.click("widget-copy", cx));
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("URL copied");
        assert!(
            copied.ends_with("/widgets/timer?mode=until&target=2027-01-01T00%3A00"),
            "unexpected URL: {copied}"
        );

        // Changing the DatePicker value updates saved settings and URL.
        let new_dt =
            jiff1::civil::DateTime::strptime("%Y-%m-%dT%H:%M", "2027-06-15T18:30").unwrap();
        cx.update_window(ui.window.into(), |_, window, cx| {
            let picker = ui.view().read(cx).form.as_ref().unwrap().datetime_pickers[target_idx]
                .clone()
                .unwrap();
            picker.update(cx, |state, cx| {
                state.set_date_time(new_dt, window, cx);
                cx.emit(gpui_kit::component::date_picker::DatePickerEvent::Change(
                    state.date_time(),
                ));
            });
        })
        .unwrap();
        run_until(cx, |_| {
            ui.saved_value("timer", "target") == Some(Value::Text("2027-06-15T18:30".into()))
        });
    }
}
