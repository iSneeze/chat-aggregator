//! The dynamic settings form for a single widget, built from the settings
//! declared in the widget's HTML manifest (`chat_server::widgets`).

use chat_engine::widgets::{Kind, Setting, Value, Values, Widget};
use chat_render::fonts::{self, FontSelection};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::date_picker::{DatePicker, DatePickerEvent, DatePickerState};
use gpui_kit::component::input::{
    Input, InputEvent, InputState, MaskPattern, NumberInput, NumberInputEvent, NumberStep,
};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::time_field::TimePrecision;
use gpui_kit::component::{ActiveTheme, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff1::civil::DateTime as CivilDateTime;

use super::WidgetsWindow;
use crate::font_picker::{FontSelectDelegate, build_font_groups, sync_font_select};
use crate::ui::{choice, parse_number, segmented};

/// The width of a setting's label: the controls line up after it.
const LABEL_WIDTH: Pixels = px(140.);

/// Normalizes a saved widget font value into the picker's `system:` / `file:`
/// format (`None` for empty / default). Legacy bare font names (saved before
/// `"type": "font"` existed) map to `"system:<name>"` so they appear selected
/// under `Installed fonts`.
fn widget_font_selection(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(match fonts::parse_selection(trimmed) {
        FontSelection::System(family) | FontSelection::Preset(family) => {
            fonts::format_system_value(family)
        }
        FontSelection::File(file) => fonts::format_file_value(file),
    })
}

/// Parses a saved `Kind::DateTime` ISO string (`YYYY-MM-DDTHH:MM`, optionally
/// with `:SS`) for `gpui-component`'s `DatePickerState`.
fn parse_widget_datetime(raw: &str) -> Option<CivilDateTime> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    CivilDateTime::strptime("%Y-%m-%dT%H:%M", trimmed)
        .or_else(|_| CivilDateTime::strptime("%Y-%m-%dT%H:%M:%S", trimmed))
        .ok()
}

/// The form for one widget's settings.
pub(super) struct Form {
    pub(super) widget: Widget,
    /// The values picked: only those that fit and differ from the default,
    /// which is what `config.toml` gets and the URL carries. Typed values
    /// join them once typing pauses.
    pub(super) values: Values,
    /// The text field of each number and text setting, by the setting's
    /// place in the block (`None` for switches, choices, fonts and datetimes).
    pub(super) fields: Vec<Option<Entity<InputState>>>,
    /// Searchable font picker state per setting index (`None` for non-font
    /// settings).
    pub(super) font_selects: Vec<Option<Entity<SelectState<FontSelectDelegate>>>>,
    /// Date & time picker state per setting index (`None` for non-datetime
    /// settings).
    pub(super) datetime_pickers: Vec<Option<Entity<DatePickerState>>>,
    /// What's wrong with a typed value, by the setting's place.
    pub(super) errors: Vec<Option<String>>,
    // Dropped with the form: a replaced form's fields stop reporting.
    _subscriptions: Vec<Subscription>,
}

impl Form {
    pub(super) fn new(
        widget: Widget,
        saved: &Values,
        system_fonts: &[String],
        imported_fonts: &[String],
        window: &mut Window,
        cx: &mut Context<WidgetsWindow>,
    ) -> Self {
        let settings = &widget.manifest.settings;
        // Saved values that no longer fit (the widget was updated since)
        // are left out, and so leave `config.toml` with the next change.
        let values: Values = settings
            .iter()
            .filter_map(|setting| {
                let value = saved.get(&setting.name)?;
                let wanted = setting.accepts(value) && *value != setting.default_value();
                wanted.then(|| (setting.name.clone(), value.clone()))
            })
            .collect();
        let mut subscriptions = Vec::new();
        let mut fields = Vec::with_capacity(settings.len());
        let mut font_selects = Vec::with_capacity(settings.len());
        let mut datetime_pickers = Vec::with_capacity(settings.len());
        for (i, setting) in settings.iter().enumerate() {
            let current = values
                .get(&setting.name)
                .cloned()
                .unwrap_or_else(|| setting.default_value());
            match (&setting.kind, current) {
                // An empty number field means the default: it shows
                // greyed out.
                (Kind::Number { default, .. }, Value::Number(number)) => {
                    let input = cx.new(|cx| {
                        let mut input = InputState::new(window, cx)
                            .placeholder(default.to_string())
                            .default_value(number.to_string())
                            // A number field (`NumberInput`) would only take
                            // digits and a dot; `typed_value` takes a comma too,
                            // and says what's wrong with anything else.
                            .mask_pattern(MaskPattern::None);
                        // Without a step of its own, − and + only report
                        // (`NumberInputEvent::Step`): `step` does them.
                        input.set_step(None::<NumberStep>, window, cx);
                        input
                    });
                    subscriptions.push(cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                        if let InputEvent::Change = event {
                            this.typed(cx);
                        }
                    }));
                    subscriptions.push(cx.subscribe_in(
                        &input,
                        window,
                        move |this, _, event: &NumberInputEvent, window, cx| {
                            // Its only kind of event: `let` takes it apart
                            // without a `match` (and stops compiling if
                            // gpui-component adds another, to be looked at).
                            let NumberInputEvent::Step(action) = event;
                            this.step(i, *action, window, cx);
                        },
                    ));
                    fields.push(Some(input));
                    font_selects.push(None);
                    datetime_pickers.push(None);
                }
                // No placeholder: an empty text is a value of its own
                // (no sticker, say), not the default.
                (Kind::Text { .. }, Value::Text(text)) => {
                    let input = cx.new(|cx| InputState::new(window, cx).default_value(text));
                    subscriptions.push(cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                        if let InputEvent::Change = event {
                            this.typed(cx);
                        }
                    }));
                    fields.push(Some(input));
                    font_selects.push(None);
                    datetime_pickers.push(None);
                }
                (Kind::Font { .. }, Value::Text(current_font)) => {
                    let selected = widget_font_selection(&current_font);
                    let groups =
                        build_font_groups(system_fonts, imported_fonts, selected.as_deref());
                    let select = cx.new(|cx| {
                        let mut state = SelectState::new(groups, None, window, cx).searchable(true);
                        if let Some(val) = &selected {
                            state.set_selected_value(val, window, cx);
                        }
                        state
                    });
                    subscriptions.push(cx.subscribe_in(
                        &select,
                        window,
                        move |this, _, event: &SelectEvent<FontSelectDelegate>, window, cx| {
                            let SelectEvent::Confirm(picked) = event;
                            match picked {
                                Some(value) => {
                                    this.pick(i, Value::Text(value.clone()), cx);
                                }
                                None => {
                                    this.reset_font_setting(i, window, cx);
                                }
                            }
                        },
                    ));
                    fields.push(None);
                    font_selects.push(Some(select));
                    datetime_pickers.push(None);
                }
                (Kind::DateTime { .. }, Value::Text(current_dt)) => {
                    let initial = parse_widget_datetime(&current_dt);
                    let picker = cx.new(|cx| {
                        let mut state = DatePickerState::new(window, cx)
                            .time_precision(TimePrecision::Minute)
                            .date_format("%Y-%m-%d %H:%M");
                        if let Some(dt) = initial {
                            state.set_date_time(dt, window, cx);
                        }
                        state
                    });
                    subscriptions.push(cx.subscribe(
                        &picker,
                        move |this, _, event: &DatePickerEvent, cx| {
                            let DatePickerEvent::Change(dt) = event;
                            let value = dt
                                .start()
                                .map(|naive| naive.strftime("%Y-%m-%dT%H:%M").to_string())
                                .unwrap_or_default();
                            this.pick(i, Value::Text(value), cx);
                        },
                    ));
                    fields.push(None);
                    font_selects.push(None);
                    datetime_pickers.push(Some(picker));
                }
                _ => {
                    fields.push(None);
                    font_selects.push(None);
                    datetime_pickers.push(None);
                }
            }
        }
        Self {
            errors: vec![None; settings.len()],
            widget,
            values,
            fields,
            font_selects,
            datetime_pickers,
            _subscriptions: subscriptions,
        }
    }

    /// Refreshes the item list of every font picker after `fonts/` is rescanned
    /// or a new font file is imported, keeping current selections intact.
    pub(super) fn refresh_fonts(
        &self,
        system_fonts: &[String],
        imported_fonts: &[String],
        window: &mut Window,
        cx: &mut App,
    ) {
        for (i, setting) in self.widget.manifest.settings.iter().enumerate() {
            let Some(select) = self.font_selects.get(i).and_then(Option::as_ref) else {
                continue;
            };
            if let Value::Text(font) = self.current(setting) {
                let selected = widget_font_selection(&font);
                sync_font_select(
                    select,
                    selected.as_deref(),
                    system_fonts,
                    imported_fonts,
                    window,
                    cx,
                );
            }
        }
    }

    /// Takes the typed values in: those that fit replace what was picked
    /// before; the others get a note saying what's wrong, and the last
    /// value that fit stays in place.
    pub(super) fn read_fields(&mut self, cx: &App) {
        let settings = &self.widget.manifest.settings;
        for (i, setting) in settings.iter().enumerate() {
            let Some(field) = &self.fields[i] else {
                continue;
            };
            match typed_value(setting, &field.read(cx).value()) {
                Ok(value) => {
                    self.errors[i] = None;
                    set(&mut self.values, setting, value);
                }
                Err(problem) => self.errors[i] = Some(problem),
            }
        }
    }

    pub(super) fn has_errors(&self) -> bool {
        self.errors.iter().any(Option::is_some)
    }

    /// The value the form shows for `setting`: picked, or the default.
    pub(super) fn current(&self, setting: &Setting) -> Value {
        self.values
            .get(&setting.name)
            .cloned()
            .unwrap_or_else(|| setting.default_value())
    }
}

/// Picks `value` for `setting`: the default isn't kept (the URL leaves it
/// out anyway, and a widget's new default then applies).
pub(super) fn set(values: &mut Values, setting: &Setting, value: Value) {
    if value == setting.default_value() {
        values.remove(&setting.name);
    } else {
        values.insert(setting.name.clone(), value);
    }
}

/// A typed value for `setting`, or what's wrong with it.
fn typed_value(setting: &Setting, text: &str) -> Result<Value, String> {
    match &setting.kind {
        Kind::Number {
            default,
            min,
            max,
            unit,
            ..
        } => {
            if text.trim().is_empty() {
                return Ok(Value::Number(*default));
            }
            match parse_number(text) {
                // `contains` is false for "NaN", and "inf" is out of range.
                Some(number) if (min..=max).contains(&&number) => Ok(Value::Number(number)),
                _ => {
                    let unit = unit.as_deref().map(|u| format!(" {u}")).unwrap_or_default();
                    Err(format!("A number from {min} to {max}{unit}"))
                }
            }
        }
        Kind::Text { .. } => Ok(Value::Text(text.to_string())),
        // Switches, choices, fonts and datetimes have no text field.
        Kind::Bool { .. } | Kind::Choice { .. } | Kind::Font { .. } | Kind::DateTime { .. } => {
            Ok(setting.default_value())
        }
    }
}

impl WidgetsWindow {
    pub(super) fn render_setting(
        &self,
        i: usize,
        setting: &Setting,
        form: &Form,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let field = form.fields.get(i).cloned().flatten();
        let control = match (&setting.kind, form.current(setting), field) {
            // − value unit +: the buttons and ↑ ↓ report to `step`.
            (Kind::Number { unit, .. }, _, Some(field)) => div()
                .id(("widget-field", i))
                .w(px(200.))
                .child(
                    NumberInput::new(&field)
                        .accessibility_label(setting.label.clone())
                        .when_some(unit.clone(), |input, unit| {
                            input.suffix(div().text_sm().text_color(muted).child(unit))
                        }),
                )
                // Findable in the UI tests, to click − or + within it.
                .test_support()
                .into_any_element(),
            (Kind::Text { .. }, _, Some(field)) => Input::new(&field)
                .id(("widget-field", i))
                .into_any_element(),
            (Kind::Bool { .. }, Value::Bool(on), _) => Switch::new(("widget-switch", i))
                .checked(on)
                .on_click(cx.listener(move |this, on: &bool, _, cx| {
                    this.pick(i, Value::Bool(*on), cx);
                }))
                .into_any_element(),
            (Kind::Choice { options, .. }, Value::Text(picked), _) => {
                // One id per setting, each option numbered within it.
                let id = SharedString::from(format!("widget-choice-{i}"));
                segmented(
                    cx,
                    options.iter().enumerate().map(|(n, option)| {
                        let value = Value::Text(option.clone());
                        choice((id.clone(), n), option.clone(), *option == picked).on_click(
                            cx.listener(move |this, _, _, cx| this.pick(i, value.clone(), cx)),
                        )
                    }),
                )
                .into_any_element()
            }
            (Kind::Font { .. }, _, _) => {
                if let Some(select) = form.font_selects.get(i).cloned().flatten() {
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            div().flex_1().min_w_0().max_w(px(260.)).child(
                                Select::new(&select)
                                    .id(("widget-font", i))
                                    .small()
                                    .cleanable(true)
                                    .placeholder("Installed or imported font…")
                                    .search_placeholder("Search fonts…")
                                    .highlight_matches(true)
                                    .menu_width(px(280.))
                                    .accessibility_label(setting.label.clone()),
                            ),
                        )
                        .child(
                            Button::new(("widget-font-import", i))
                                .label("Import…")
                                .small()
                                .tooltip("Import a .ttf, .otf, .woff2, or .woff font file")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.import_font_for_setting(i, window, cx);
                                })),
                        )
                        .child(
                            Button::new(("widget-font-folder", i))
                                .icon(IconName::FolderOpen)
                                .small()
                                .ghost()
                                .tooltip("Open imported fonts folder")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_fonts_folder(window, cx);
                                })),
                        )
                        .into_any_element()
                } else {
                    div().into_any_element()
                }
            }
            (Kind::DateTime { .. }, _, _) => {
                if let Some(picker) = form.datetime_pickers.get(i).cloned().flatten() {
                    div()
                        .id(("widget-datetime", i))
                        .w(px(220.))
                        .child(
                            DatePicker::new(&picker)
                                .small()
                                .cleanable(true)
                                .placeholder("Pick date & time…"),
                        )
                        .test_support()
                        .into_any_element()
                } else {
                    div().into_any_element()
                }
            }
            // A value of the wrong type can't be current (`Form::new` and
            // `set` only keep fitting ones), nor a typed setting without
            // its field.
            _ => div().into_any_element(),
        };
        // Help and problems line up under the control.
        let note = |text: String| div().pl(LABEL_WIDTH + px(12.)).text_sm().child(text);
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .w(LABEL_WIDTH)
                            .flex_none()
                            .text_color(muted)
                            .child(setting.label.clone()),
                    )
                    .child(div().flex_1().min_w_0().child(control)),
            )
            .children(
                setting
                    .help
                    .clone()
                    .map(|help| note(help).text_color(muted)),
            )
            .children(
                form.errors
                    .get(i)
                    .cloned()
                    .flatten()
                    .map(|problem| note(problem).text_color(cx.theme().danger)),
            )
    }
}
