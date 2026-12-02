use std::io::Write;
use std::path::Path;

use log::warn;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use toml::Value;

use crate::errors::{Context as _, Error, Result};
use crate::{bail, NAME};

/// The default configuration with comments.
const DEFAULT_FILE: &str = include_str!("../xaskpass.default.toml");

pub struct Loader {
    pub xdg_dirs: xdg::BaseDirectories,
}
impl Loader {
    pub fn new() -> Self {
        let xdg_dirs = xdg::BaseDirectories::with_prefix(NAME);
        Self { xdg_dirs }
    }

    pub fn load(&self) -> Result<Config> {
        self.xdg_dirs
            .find_config_file(format!("{NAME}.toml"))
            .as_deref()
            .map_or_else(|| Ok(Config::default()), Self::load_path)
    }

    pub fn load_path(path: &Path) -> Result<Config> {
        // A file which was found and not given is not known to the user otherwise.
        let file = || format!("config file {}", path.display());
        let data = std::fs::read_to_string(path).with_context(file)?;
        // The settings as they were written tell what the configuration does not: a setting
        // which is not known is left out without an error, and it is most likely a typing
        // error.
        let (config, written, known) = Config::read(&data).with_context(file)?;
        if let Some((setting, number)) = non_finite_number(&written, "") {
            bail!(
                "{}: invalid {setting} {number}: it has to be a finite number",
                file()
            );
        }
        let mut unknown = Vec::new();
        unknown_settings(&written, &known, "", &mut unknown);
        for setting in unknown {
            warn!("{}: unknown setting {setting}", path.display());
        }
        Ok(config)
    }

    /// Prints the default configuration as the file which tells what the settings are. What
    /// a theme sets is not set in it, so the file can be used with any theme.
    pub fn print_default() -> Result<()> {
        // The reader can be gone already.
        std::io::stdout()
            .write_all(DEFAULT_FILE.as_bytes())
            .context("writing the configuration")?;
        Ok(())
    }
}

/// The name of the setting `key` in the table `table`.
fn setting_name(table: &str, key: &str) -> String {
    if table.is_empty() {
        key.into()
    } else {
        format!("{table}.{key}")
    }
}

/// Every setting there is with what a theme has for it: the configuration of the theme with
/// the tables of every type of an indicator, of which a configuration has only the one in use.
fn theme_settings(theme: Theme) -> std::result::Result<toml::Table, toml::ser::Error> {
    let strings = |strings| IndicatorType::Strings {
        strings: IndicatorStrings {
            strings,
            ..IndicatorStrings::themed(theme)
        },
    };
    let indicator_types = [
        // The default one is the first, so that it is the one the settings tell to be in use.
        Indicator::themed(theme).indicator_type,
        IndicatorType::Circle {
            circle: IndicatorCircle::themed(theme),
        },
        IndicatorType::Classic {
            classic: IndicatorClassic::themed(theme),
        },
        strings(StringType::Asterisk {
            asterisk: Asterisk::default(),
        }),
        strings(StringType::Custom {
            custom: Custom::default(),
        }),
        strings(StringType::Disco {
            disco: Disco::default(),
        }),
    ];
    let mut settings = toml::Table::new();
    for indicator_type in indicator_types {
        let mut config = Config::themed(theme);
        config.dialog.indicator.indicator_type = indicator_type;
        merge_tables(&mut settings, toml::Table::try_from(config)?);
    }
    Ok(settings)
}

/// What the table of every button has, of every setting there is: what a button without
/// a label has. A label is always of one button.
fn every_button_settings(settings: &toml::Table) -> Option<&toml::Table> {
    settings.get("dialog")?.get("clipboard_button")?.as_table()
}

/// Makes every setting there is of the settings of a theme, which do not have the table of
/// every button.
fn known_settings(mut settings: toml::Table) -> toml::Table {
    let button = every_button_settings(&settings).cloned();
    if let (Some(Value::Table(dialog)), Some(button)) = (settings.get_mut("dialog"), button) {
        dialog.insert(EVERY_BUTTON.into(), Value::Table(button));
    }
    settings
}

/// Adds to `into` what it does not have of `from`.
fn merge_tables(into: &mut toml::Table, from: toml::Table) {
    for (key, value) in from {
        match into.entry(key) {
            toml::map::Entry::Vacant(entry) => {
                entry.insert(value);
            }
            toml::map::Entry::Occupied(mut entry) => {
                if let (Value::Table(into), Value::Table(from)) = (entry.get_mut(), value) {
                    merge_tables(into, from);
                }
            }
        }
    }
}

/// Collects the names of the settings of `written` which are not in `known`.
fn unknown_settings(
    written: &toml::Table,
    known: &toml::Table,
    table: &str,
    unknown: &mut Vec<String>,
) {
    for (key, value) in written {
        let name = setting_name(table, key);
        match (known.get(key), value) {
            (None, _) => unknown.push(name),
            (Some(Value::Table(known)), Value::Table(written)) => {
                unknown_settings(written, known, &name, unknown);
            }
            _ => {}
        }
    }
}

/// Finds a number which is infinite or not a number at all. TOML has them, but nothing can be
/// laid out or painted with one.
fn non_finite_number(written: &toml::Table, table: &str) -> Option<(String, f64)> {
    fn of_value(value: &Value, name: &str) -> Option<(String, f64)> {
        match value {
            Value::Float(number) if !number.is_finite() => Some((name.into(), *number)),
            Value::Array(values) => values.iter().find_map(|value| of_value(value, name)),
            Value::Table(written) => non_finite_number(written, name),
            _ => None,
        }
    }
    written
        .iter()
        .find_map(|(key, value)| of_value(value, &setting_name(table, key)))
}

pub fn option_explicit_none<'de, T, D>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::String(ref value) if value.to_lowercase() == "none" => None,
        value => Some(T::deserialize(value).map_err(serde::de::Error::custom)?),
    })
}

pub fn option_explicit_serialize<T, S>(
    val: &Option<T>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: Serializer,
    T: Serialize,
{
    match val {
        None => str::serialize("none", serializer),
        Some(ref val) => T::serialize(val, serializer),
    }
}

/// Deserializes a flattened enum which is tagged with the key `tag`. A derived one needs the tag
/// to be there. Here the variant `default` is used without it, as every other setting has
/// a default too.
fn tagged_or_default<'de, T, D>(
    deserializer: D,
    tag: &str,
    default: &str,
) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let mut table = toml::Table::deserialize(deserializer)?;
    if !table.contains_key(tag) {
        table.insert(tag.into(), Value::String(default.into()));
    }
    T::deserialize(Value::Table(table)).map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Copy)]
pub struct Rgba {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

impl Serialize for Rgba {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let hex = if self.alpha == u8::MAX {
            hex::encode([self.red, self.green, self.blue])
        } else {
            hex::encode([self.red, self.green, self.blue, self.alpha])
        };
        serializer.serialize_str(&format!("#{hex}"))
    }
}

impl<'de> Deserialize<'de> for Rgba {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl std::str::FromStr for Rgba {
    type Err = Error;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        log::trace!("rgba::from_str {s}");
        let without_prefix = s.trim_start_matches('#');
        match without_prefix.len() {
            8 => {
                let mut bytes = [0_u8; 4];
                hex::decode_to_slice(without_prefix, &mut bytes).context("color")?;
                log::trace!("rgba::from_str {bytes:?}");
                Ok(Rgba {
                    red: bytes[0],
                    green: bytes[1],
                    blue: bytes[2],
                    alpha: bytes[3],
                })
            }
            6 => {
                let mut bytes = [0_u8; 3];
                hex::decode_to_slice(without_prefix, &mut bytes).context("color")?;
                log::trace!("rgba::from_str {bytes:?}");
                Ok(Rgba {
                    red: bytes[0],
                    green: bytes[1],
                    blue: bytes[2],
                    alpha: u8::MAX,
                })
            }
            n => bail!("invalid hex color length: {}", n),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub title: Option<String>,
    pub grab_keyboard: bool,
    pub show_hostname: bool,
    pub resizable: bool,
    pub depth: u8,
    pub window_system: WindowSystem,
    pub dialog: Dialog,
}

impl Config {
    /// The settings of `toml` on top of the ones of its theme.
    ///
    /// A table of the configuration has its own defaults for what is left out of it, and they
    /// are not always what the table has by default in the place it is in: every button has
    /// a label of its own, for example. So the defaults are put under what was written before
    /// it is read.
    #[cfg(test)]
    pub fn from_toml(toml: &str) -> std::result::Result<Self, toml::de::Error> {
        Self::read(toml).map(|(config, ..)| config)
    }

    /// Like `from_toml`, with the settings as they were written and with every setting
    /// there is.
    fn read(toml: &str) -> std::result::Result<(Self, toml::Table, toml::Table), toml::de::Error> {
        // These are the ones which tell where in the text an error is.
        let theme = toml::from_str::<Self>(toml)?.dialog.theme;
        toml::from_str::<EveryButton>(toml)?;
        let written: toml::Table = toml::from_str(toml)?;
        // With the tables of every type of an indicator: the type which is chosen has what the
        // theme has for it too.
        let defaults = theme_settings(theme).map_err(serde::de::Error::custom)?;
        let mut settings = written.clone();
        spread_button_settings(&mut settings, every_button_settings(&defaults));
        merge_tables(&mut settings, defaults.clone());
        Ok((settings.try_into()?, written, known_settings(defaults)))
    }

    /// The default configuration with the colors and the shapes of `theme`.
    pub fn themed(theme: Theme) -> Self {
        Self {
            dialog: Dialog::themed(theme),
            ..Self::default()
        }
    }
}

/// The tables of the buttons in the table `dialog`.
const BUTTONS: [&str; 4] = [
    "ok_button",
    "cancel_button",
    "clipboard_button",
    "plaintext_button",
];

/// The table `dialog.button`, which has what a button has but for all of them. It is not
/// a part of `Config`: the settings are moved from it to the buttons when a file is read.
const EVERY_BUTTON: &str = "button";

/// Reads the table of every button only to find what is wrong in it.
#[derive(Deserialize)]
struct EveryButton {
    #[allow(dead_code)]
    dialog: Option<EveryButtonDialog>,
}

#[derive(Deserialize)]
struct EveryButtonDialog {
    #[allow(dead_code)]
    button: Option<ClipboardButton>,
}

/// Gives the settings of the table of every button to the buttons which do not have the
/// setting themselves. Only the ones of `known` are given: a button can have a setting which
/// the table does not, and it would get one which is told to be unknown.
fn spread_button_settings(written: &mut toml::Table, known: Option<&toml::Table>) {
    let Some(Value::Table(dialog)) = written.get_mut("dialog") else {
        return;
    };
    let Some(Value::Table(mut every)) = dialog.remove(EVERY_BUTTON) else {
        return;
    };
    every.retain(|setting, _| known.is_some_and(|known| known.contains_key(setting)));
    for button in BUTTONS {
        let button = dialog
            .entry(button)
            .or_insert_with(|| Value::Table(toml::Table::new()));
        if let Value::Table(button) = button {
            merge_tables(button, every.clone());
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            title: None,
            grab_keyboard: false,
            show_hostname: true,
            resizable: false,
            depth: 32,
            window_system: WindowSystem::Auto,
            dialog: Dialog::default(),
        }
    }
}

/// The colors and the shapes of the dialog: what the settings for them are when they are not
/// set.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    #[default]
    Light,
    Dark,
    /// The look the dialog had before it had themes, after the GTK theme of that name.
    Arc,
}

fn color(color: &str) -> Rgba {
    color.parse().expect("a valid color")
}

/// What the dialog is shown with.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowSystem {
    /// Wayland when the environment tells about a compositor and X11 otherwise.
    Auto,
    Wayland,
    X11,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Dialog {
    pub theme: Theme,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub font: Option<String>,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub font_file: Option<std::ffi::CString>,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub direction: Option<PangoDirection>,
    pub label: String,
    pub yes_label: String,
    pub no_label: String,
    pub close_label: String,
    pub alignment: PangoAlignment,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub scale: Option<f64>,
    pub indicator_label: String,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub input_timeout: Option<u64>,
    pub foreground: Rgba,
    pub indicator_label_foreground: Rgba,
    pub background: Rgba,
    pub radius: f64,
    pub border_width: f64,
    pub border_color: Rgba,
    pub layout_opts: Layout,
    pub ok_button: TextButton,
    pub cancel_button: TextButton,
    pub clipboard_button: ClipboardButton,
    pub plaintext_button: TextButton,
    pub indicator: Indicator,
}

impl Default for Dialog {
    fn default() -> Self {
        Self::themed(Theme::default())
    }
}

impl Dialog {
    fn themed(theme: Theme) -> Self {
        let button = Button::themed(theme);
        // The text of the dialog, the text of a button with an action of the dialog and the
        // text of a button of the indicator.
        let (foreground, button_foreground, indicator_button_foreground) = match theme {
            Theme::Light => ("#303034", "#303034", "#5e5e64"),
            Theme::Dark => ("#eeeeee", "#eeeeee", "#c0c0c0"),
            Theme::Arc => ("#5c616c", "#5c616c", "#5c616c"),
        };
        let (background, radius, border_color) = match theme {
            Theme::Light => ("#fafafb", 12.0, "#00000033"),
            Theme::Dark => ("#242424", 12.0, "#ffffff26"),
            Theme::Arc => ("#f5f6f7ee", 4.0, "#00000040"),
        };
        let cancel_button = TextButton {
            label: "Cancel".into(),
            foreground: color(button_foreground),
            button: button.clone(),
        };
        let ok_button = TextButton {
            label: "OK".into(),
            ..match theme {
                // The one which is pressed with Enter has the color which stands out.
                Theme::Light | Theme::Dark => TextButton {
                    foreground: color("#ffffff"),
                    button: Button {
                        background: color("#3584e4"),
                        background_hover: color("#4a90e9"),
                        background_pressed: color("#2a6fc9"),
                        border_color: color("#3584e4"),
                        border_color_pressed: color("#2a6fc9"),
                        ..button.clone()
                    },
                    ..cancel_button.clone()
                },
                Theme::Arc => cancel_button.clone(),
            }
        };
        // The buttons of the indicator are small ones beside it.
        let plaintext_button = TextButton {
            label: "abc".into(),
            foreground: color(indicator_button_foreground),
            button: Button {
                horizontal_spacing: match theme {
                    Theme::Light | Theme::Dark => Some(10.0),
                    Theme::Arc => None,
                },
                ..button.clone()
            },
        };

        Self {
            theme,
            foreground: color(foreground),
            indicator_label_foreground: color(foreground),
            background: color(background),
            radius,
            border_width: 1.0,
            border_color: color(border_color),
            label: "Please enter your authentication passphrase:".into(),
            yes_label: "Yes".into(),
            no_label: "No".into(),
            close_label: "Close".into(),
            alignment: PangoAlignment::Left,
            indicator_label: "Secret:".into(),
            input_timeout: Some(30),
            font: Some("default 11".into()),
            direction: None,
            scale: None,
            font_file: None,
            layout_opts: Layout::default(),
            ok_button,
            cancel_button,
            plaintext_button,
            clipboard_button: ClipboardButton {
                foreground: color(indicator_button_foreground),
                button,
            },
            indicator: Indicator::themed(theme),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardButton {
    pub foreground: Rgba,
    #[serde(flatten)]
    pub button: Button,
}

impl Default for ClipboardButton {
    fn default() -> Self {
        Dialog::default().clipboard_button
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TextButton {
    pub label: String,
    pub foreground: Rgba,
    #[serde(flatten)]
    pub button: Button,
}

impl Default for TextButton {
    fn default() -> Self {
        Self {
            label: "label".into(),
            ..Dialog::default().cancel_button
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Button {
    #[serde(deserialize_with = "option_explicit_none")]
    #[serde(serialize_with = "option_explicit_serialize")]
    pub horizontal_spacing: Option<f64>,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub vertical_spacing: Option<f64>,
    pub border_width: f64,
    pub radius_x: f64,
    pub radius_y: f64,
    pub pressed_adjustment_x: f64,
    pub pressed_adjustment_y: f64,
    pub background: Rgba,
    pub border_color: Rgba,
    pub border_color_pressed: Rgba,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub background_stop: Option<Rgba>,
    pub background_pressed: Rgba,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub background_pressed_stop: Option<Rgba>,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub background_hover_stop: Option<Rgba>,
    pub background_hover: Rgba,
}

impl Default for Button {
    fn default() -> Self {
        Self::themed(Theme::default())
    }
}

impl Button {
    fn themed(theme: Theme) -> Self {
        // A button without a border, which tells that it is pressed with its color only.
        let flat = |background, hover, pressed| Self {
            background: color(background),
            background_stop: None,
            background_pressed: color(pressed),
            background_pressed_stop: None,
            background_hover: color(hover),
            background_hover_stop: None,
            horizontal_spacing: None,
            vertical_spacing: Some(8.0),
            border_width: 0.0,
            border_color: color(background),
            border_color_pressed: color(pressed),
            radius_x: 6.0,
            radius_y: 6.0,
            pressed_adjustment_x: 0.0,
            pressed_adjustment_y: 0.0,
        };
        match theme {
            Theme::Light => flat("#e6e6e9", "#dcdce0", "#cfcfd4"),
            Theme::Dark => flat("#3a3a3a", "#454545", "#505050"),
            Theme::Arc => Self {
                background: color("#fcfdfd"),
                background_stop: None,
                background_pressed: color("#d3d8e2"),
                background_pressed_stop: None,
                background_hover: color("#ffffff"),
                background_hover_stop: None,
                horizontal_spacing: None,
                vertical_spacing: None,
                border_width: 1.0,
                border_color: color("#cfd6e6"),
                border_color_pressed: color("#b7c0d3"),
                radius_x: 2.0,
                radius_y: 2.0,
                pressed_adjustment_x: 1.0,
                pressed_adjustment_y: 1.0,
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub layout: crate::dialog::layout::Layout,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    horizontal_spacing: Option<f64>,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    vertical_spacing: Option<f64>,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub text_width: Option<u32>,
}

impl Layout {
    pub fn horizontal_spacing(&self, text_height: f64) -> f64 {
        self.horizontal_spacing_or((text_height / 1.7).round())
    }
    pub fn vertical_spacing(&self, text_height: f64) -> f64 {
        self.vertical_spacing_or((text_height / 1.7).round())
    }
    /// The spacing of a layout which has another one by itself than the other layouts.
    pub fn horizontal_spacing_or(&self, default: f64) -> f64 {
        self.horizontal_spacing.unwrap_or(default)
    }
    pub fn vertical_spacing_or(&self, default: f64) -> f64 {
        self.vertical_spacing.unwrap_or(default)
    }
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            layout: crate::dialog::layout::Layout::Form,
            horizontal_spacing: None,
            vertical_spacing: None,
            text_width: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Copy)]
#[serde(default)]
pub struct IndicatorClassic {
    pub min_count: u16,
    pub max_count: u16,
    pub radius_x: f64,
    pub radius_y: f64,
    #[serde(deserialize_with = "option_explicit_none")]
    #[serde(serialize_with = "option_explicit_serialize")]
    pub horizontal_spacing: Option<f64>,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub element_height: Option<f64>,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub element_width: Option<f64>,
}

impl Default for IndicatorClassic {
    fn default() -> Self {
        Self::themed(Theme::default())
    }
}

impl IndicatorClassic {
    fn themed(theme: Theme) -> Self {
        let radius = match theme {
            Theme::Light | Theme::Dark => 6.0,
            Theme::Arc => 2.0,
        };
        Self {
            min_count: 3,
            max_count: 3,
            radius_x: radius,
            radius_y: radius,
            horizontal_spacing: None,
            element_height: None,
            element_width: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Copy)]
#[serde(default)]
pub struct IndicatorCircle {
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub diameter: Option<f64>,
    pub rotate: bool,
    pub rotation_speed_start: f64,
    pub rotation_speed_gain: f64,
    pub light_up: bool,
    pub spacing_angle: f64,
    pub indicator_count: u32,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub indicator_width: Option<f64>,
    pub lock_color: Rgba,
}

impl Default for IndicatorCircle {
    fn default() -> Self {
        Self::themed(Theme::default())
    }
}

impl IndicatorCircle {
    fn themed(theme: Theme) -> Self {
        Self {
            diameter: None,
            rotate: true,
            light_up: true,
            rotation_speed_start: 0.10,
            rotation_speed_gain: 1.05,
            spacing_angle: 0.5,
            indicator_count: 3,
            indicator_width: None,
            // The background of the indicator.
            lock_color: IndicatorCommon::themed(theme).background,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Disco {
    pub min_count: u16,
    pub max_count: u16,
    pub three_states: bool,
}

impl Default for Disco {
    fn default() -> Self {
        Self {
            min_count: 3,
            max_count: 3,
            three_states: false,
        }
    }
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub enum PangoAlignment {
    Left,
    Center,
    Right,
}

impl From<PangoAlignment> for pango::Alignment {
    fn from(val: PangoAlignment) -> Self {
        match val {
            PangoAlignment::Left => Self::Left,
            PangoAlignment::Center => Self::Center,
            PangoAlignment::Right => Self::Right,
        }
    }
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub enum PangoDirection {
    Ltr,
    Neutral,
    Rtl,
    WeakLtr,
    WeakRtl,
}

impl From<PangoDirection> for pango::Direction {
    fn from(val: PangoDirection) -> Self {
        match val {
            PangoDirection::Ltr => Self::Ltr,
            PangoDirection::Neutral => Self::Neutral,
            PangoDirection::Rtl => Self::Rtl,
            PangoDirection::WeakLtr => Self::WeakLtr,
            PangoDirection::WeakRtl => Self::WeakRtl,
        }
    }
}

fn strings<'de, D>(d: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::de::Deserializer<'de>,
{
    let arr: Vec<String> = Vec::deserialize(d)?;

    if arr.len() < 2 {
        return Err(serde::de::Error::custom(
            "strings should have at least 2 elements",
        ));
    }

    Ok(arr)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Custom {
    pub alignment: PangoAlignment,
    pub justify: bool,
    pub randomize: bool,
    #[serde(deserialize_with = "strings")]
    pub strings: Vec<String>,
}

#[allow(clippy::unicode_not_nfc)]
impl Default for Custom {
    fn default() -> Self {
        Self {
            alignment: PangoAlignment::Center,
            justify: false,
            randomize: true,
            strings: vec![
                "pasted 🤯".into(),
                "(っ-̶●̃益●̶̃)っ ,︵‿ ".into(),
                "(⊙.⊙(☉̃ₒ☉)⊙.⊙)".into(),
                "ʕ•́ᴥ•̀ʔっ".into(),
                "ヽ(´ー`)人(´∇｀)人(`Д´)ノ".into(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "strings")]
pub enum StringType {
    Disco {
        #[serde(default)]
        disco: Disco,
    },
    Custom {
        #[serde(default)]
        custom: Custom,
    },
    Asterisk {
        #[serde(default)]
        asterisk: Asterisk,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IndicatorStrings {
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub horizontal_spacing: Option<f64>,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub vertical_spacing: Option<f64>,
    pub radius_x: f64,
    pub radius_y: f64,
    #[serde(flatten)]
    #[serde(deserialize_with = "string_type")]
    pub strings: StringType,
}

fn string_type<'de, D>(deserializer: D) -> std::result::Result<StringType, D::Error>
where
    D: Deserializer<'de>,
{
    // The same as in the default of `IndicatorStrings`.
    tagged_or_default(deserializer, "strings", "Asterisk")
}

impl Default for IndicatorStrings {
    fn default() -> Self {
        Self::themed(Theme::default())
    }
}

impl IndicatorStrings {
    fn themed(theme: Theme) -> Self {
        let strings = StringType::Asterisk {
            asterisk: Asterisk::default(),
        };
        match theme {
            // As high as the buttons and with their corners.
            Theme::Light | Theme::Dark => Self {
                horizontal_spacing: Some(10.0),
                vertical_spacing: Some(8.0),
                radius_x: 6.0,
                radius_y: 6.0,
                strings,
            },
            Theme::Arc => Self {
                horizontal_spacing: None,
                vertical_spacing: None,
                radius_x: 2.0,
                radius_y: 2.0,
                strings,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum IndicatorType {
    Strings {
        #[serde(default)]
        strings: IndicatorStrings,
    },
    Circle {
        #[serde(default)]
        circle: IndicatorCircle,
    },
    Classic {
        #[serde(default)]
        classic: IndicatorClassic,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Indicator {
    #[serde(flatten)]
    pub common: IndicatorCommon,
    #[serde(flatten)]
    #[serde(deserialize_with = "indicator_type")]
    pub indicator_type: IndicatorType,
}

fn indicator_type<'de, D>(deserializer: D) -> std::result::Result<IndicatorType, D::Error>
where
    D: Deserializer<'de>,
{
    // The same as in the default of `Indicator`.
    tagged_or_default(deserializer, "type", "Strings")
}

impl Default for Indicator {
    fn default() -> Self {
        Self::themed(Theme::default())
    }
}

impl Indicator {
    fn themed(theme: Theme) -> Self {
        Self {
            indicator_type: IndicatorType::Strings {
                strings: IndicatorStrings::themed(theme),
            },
            common: IndicatorCommon::themed(theme),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Copy)]
#[serde(default)]
pub struct IndicatorCommon {
    pub border_width: f64,
    pub blink: bool,
    pub foreground: Rgba,
    pub background: Rgba,
    #[serde(deserialize_with = "option_explicit_none")]
    #[serde(serialize_with = "option_explicit_serialize")]
    pub background_stop: Option<Rgba>,
    pub border_color: Rgba,
    pub border_color_focused: Rgba,
    pub border_color_rejected: Rgba,
    #[serde(deserialize_with = "option_explicit_none")]
    #[serde(serialize_with = "option_explicit_serialize")]
    pub caps_lock_color: Option<Rgba>,
    pub indicator_color: Rgba,
    #[serde(deserialize_with = "option_explicit_none")]
    #[serde(serialize_with = "option_explicit_serialize")]
    pub indicator_color_stop: Option<Rgba>,
}

impl Default for IndicatorCommon {
    fn default() -> Self {
        Self::themed(Theme::default())
    }
}

impl IndicatorCommon {
    fn themed(theme: Theme) -> Self {
        let common =
            |foreground, background, border, focused, rejected, caps_lock, indicator| Self {
                border_width: 1.0,
                foreground: color(foreground),
                background: color(background),
                background_stop: None,
                blink: true,
                border_color: color(border),
                border_color_focused: color(focused),
                border_color_rejected: color(rejected),
                caps_lock_color: Some(color(caps_lock)),
                indicator_color: color(indicator),
                indicator_color_stop: None,
            };
        match theme {
            Theme::Light => common(
                "#303034", "#ffffff", "#c8c8ce", "#3584e4", "#e01b24", "#c88800", "#99c1f1",
            ),
            Theme::Dark => common(
                "#eeeeee", "#1e1e1e", "#4a4a4a", "#78aeed", "#ff7b63", "#f8e45c", "#1a5fb4",
            ),
            Theme::Arc => common(
                "#5c616c", "#ffffff", "#cfd6e6", "#5294e2", "#f04a50", "#e5a50a", "#d3d8e2",
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Asterisk {
    pub alignment: PangoAlignment,
    #[serde(serialize_with = "option_explicit_serialize")]
    #[serde(deserialize_with = "option_explicit_none")]
    pub asterisk: Option<String>,
    pub min_count: u16,
    pub max_count: u16,
}

impl Default for Asterisk {
    fn default() -> Self {
        Self {
            alignment: PangoAlignment::Left,
            asterisk: None,
            min_count: 10,
            max_count: 20,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> Config {
        Config::from_toml(toml).unwrap()
    }

    fn to_toml(config: &Config) -> String {
        toml::to_string_pretty(config).unwrap()
    }

    /// Fails with the lines which are not the same in the two.
    #[track_caller]
    fn assert_same(left: &str, right: &str) {
        let differ: Vec<_> = left
            .lines()
            .zip(right.lines())
            .filter(|(left, right)| left != right)
            .collect();
        assert!(differ.is_empty(), "{differ:#?}");
        assert_eq!(left.lines().count(), right.lines().count());
    }

    /// The default file with the settings which are commented out in it set. They are the
    /// ones of a theme. A commented out setting which the table also has without a comment
    /// is only an example of another value.
    fn default_file_with_theme_settings() -> String {
        fn setting(line: &str) -> Option<&str> {
            let (key, value) = line.split_once(" = ")?;
            let simple = |c: char| c.is_ascii_lowercase() || c == '_';
            (!key.is_empty() && key.chars().all(simple) && !value.is_empty()).then_some(key)
        }
        let mut file = String::new();
        // The tables one by one, the settings before the first one as one of them.
        let mut rest = DEFAULT_FILE;
        while !rest.is_empty() {
            let end = rest[1..].find("\n[").map_or(rest.len(), |i| i + 2);
            let (table, after) = rest.split_at(end);
            rest = after;
            let mut set: Vec<&str> = table.lines().filter_map(setting).collect();
            for line in table.lines() {
                match line
                    .strip_prefix('#')
                    .and_then(|line| Some((line, setting(line)?)))
                {
                    Some((line, key)) if !set.contains(&key) => {
                        set.push(key);
                        file.push_str(line);
                    }
                    _ => file.push_str(line),
                }
                file.push('\n');
            }
        }
        file
    }

    #[test]
    fn default_file_is_the_default() {
        let default = to_toml(&Config::default());
        assert_same(&to_toml(&parse(DEFAULT_FILE)), &default);
        // What the default is can be read back.
        assert_same(&to_toml(&parse(&default)), &default);
    }

    #[test]
    fn default_file_tells_the_settings_of_the_theme() {
        let file = default_file_with_theme_settings();
        // Something is set by it which the default file does not set.
        assert!(file.contains("\nbackground = "));
        assert!(!DEFAULT_FILE.contains("\nbackground = "));
        // The settings are set to what they are by default, also when the theme is another.
        let default = to_toml(&Config::default());
        assert_same(&to_toml(&parse(&file)), &default);
        let dark = file.replace("theme = 'Light'", "theme = 'Dark'");
        assert_ne!(dark, file);
        let mut config = parse(&dark);
        assert_eq!(config.dialog.theme, Theme::Dark);
        config.dialog.theme = Theme::Light;
        assert_same(&to_toml(&config), &default);
        // Every table of an indicator has what is in the default file.
        let mut settings = known_settings(theme_settings(Theme::default()).unwrap());
        let known = settings.clone();
        merge_tables(&mut settings, toml::from_str(&file).unwrap());
        assert_same(
            &toml::to_string(&settings).unwrap(),
            &toml::to_string(&known).unwrap(),
        );
    }

    #[test]
    fn theme_is_followed() {
        // The file which is given to be copied does not set what a theme sets.
        for (name, theme) in [
            ("Dark", Theme::Dark),
            ("Arc", Theme::Arc),
            ("Light", Theme::Light),
        ] {
            let themed = to_toml(&Config::themed(theme));
            let file = DEFAULT_FILE.replace("theme = 'Light'", &format!("theme = '{name}'"));
            assert_same(&to_toml(&parse(&file)), &themed);
            assert_eq!(
                to_toml(&parse(&format!("[dialog]\ntheme = '{name}'"))),
                themed
            );
        }
        assert_ne!(
            to_toml(&Config::themed(Theme::Dark)),
            to_toml(&Config::default())
        );

        // What is set is used instead of what the theme has.
        let config = parse("[dialog]\ntheme = 'Dark'\nbackground = '#010203'");
        assert_eq!(config.dialog.background.blue, 3);
        assert_eq!(
            config.dialog.foreground.red,
            Dialog::themed(Theme::Dark).foreground.red
        );

        // The tables of a type which is not the default one are the ones of the theme too.
        let config = parse(
            "[dialog]\ntheme = 'Arc'\n[dialog.indicator]\ntype = 'Strings'\n\
             [dialog.indicator.strings]\nradius_y = 9",
        );
        let IndicatorType::Strings { strings } = config.dialog.indicator.indicator_type else {
            panic!("not strings");
        };
        let arc = IndicatorStrings::themed(Theme::Arc);
        assert!((strings.radius_x - arc.radius_x).abs() < f64::EPSILON);
        assert!((strings.radius_y - 9.0).abs() < f64::EPSILON);
        assert_eq!(strings.vertical_spacing, arc.vertical_spacing);
        assert_ne!(
            strings.vertical_spacing,
            IndicatorStrings::default().vertical_spacing
        );
    }

    fn unknown(toml: &str) -> Vec<String> {
        let mut unknown = Vec::new();
        unknown_settings(
            &toml::from_str(toml).unwrap(),
            &known_settings(theme_settings(Theme::default()).unwrap()),
            "",
            &mut unknown,
        );
        unknown
    }

    #[test]
    fn default_file_has_only_known_settings() {
        // The file has the tables of every type of an indicator.
        assert_eq!(unknown(DEFAULT_FILE), Vec::<String>::new());
        assert_eq!(
            unknown("[dialog]\nfont_file = '/a/font.ttf'"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn unknown_settings_are_found() {
        assert_eq!(
            unknown(
                "tittle = 'a'\n[dialog]\ninput_timout = 5\n[dialog.indicator.circl]\n\
                 diameter = 5\n[dialog.indicator.circle]\ndiametre = 5\n[nosuch]\na = 1"
            ),
            [
                "dialog.indicator.circl",
                "dialog.indicator.circle.diametre",
                "dialog.input_timout",
                "nosuch",
                "tittle"
            ]
        );
    }

    #[test]
    fn non_finite_numbers_are_found() {
        let find = |toml: &str| {
            non_finite_number(&toml::from_str(toml).unwrap(), "").map(|(setting, _)| setting)
        };
        assert_eq!(find(DEFAULT_FILE), None);
        assert_eq!(
            find("[dialog.ok_button]\nradius_x = nan").as_deref(),
            Some("dialog.ok_button.radius_x")
        );
        assert_eq!(
            find("[dialog]\nscale = inf").as_deref(),
            Some("dialog.scale")
        );
        assert_eq!(
            find("[dialog.indicator.circle]\nspacing_angle = -inf").as_deref(),
            Some("dialog.indicator.circle.spacing_angle")
        );
        assert_eq!(find("[dialog]\nscale = 1e300"), None);
    }

    #[test]
    fn written_table_keeps_its_other_defaults() {
        let config = parse("[dialog.cancel_button]\nradius_x = 5");
        let default = Dialog::default();
        let button = config.dialog.cancel_button;
        assert!((button.button.radius_x - 5.0).abs() < f64::EPSILON);
        assert_eq!(button.label, default.cancel_button.label);
        assert_ne!(button.label, TextButton::default().label);
        assert_eq!(config.dialog.ok_button.label, default.ok_button.label);

        // The tables of another type than the default one are not in the defaults.
        let config = parse(
            "[dialog.indicator]\ntype = 'Classic'\n[dialog.indicator.classic]\nmax_count = 5",
        );
        let IndicatorType::Classic { classic } = config.dialog.indicator.indicator_type else {
            panic!("not classic");
        };
        assert_eq!(classic.max_count, 5);
        assert_eq!(classic.min_count, IndicatorClassic::default().min_count);
    }

    #[test]
    fn button_table_is_for_every_button() {
        let config = parse(
            "[dialog.button]\nradius_x = 7\nforeground = '#010203'\n\
             [dialog.ok_button]\nradius_x = 3\n[dialog.plaintext_button]\nlabel = 'show'",
        );
        let dialog = config.dialog;
        let radius = |button: &Button| button.radius_x.round() as u8;
        assert_eq!(radius(&dialog.ok_button.button), 3);
        assert_eq!(radius(&dialog.cancel_button.button), 7);
        assert_eq!(radius(&dialog.clipboard_button.button), 7);
        assert_eq!(radius(&dialog.plaintext_button.button), 7);
        assert_eq!(dialog.ok_button.foreground.blue, 3);
        assert_eq!(dialog.clipboard_button.foreground.blue, 3);
        assert_eq!(dialog.plaintext_button.label, "show");
        assert_eq!(
            dialog.cancel_button.label,
            Dialog::default().cancel_button.label
        );

        assert_eq!(
            unknown("[dialog.button]\nradius_x = 7\nlabel = 'a'\nradius = 2"),
            ["dialog.button.label", "dialog.button.radius"]
        );
        // A setting which is told to be unknown is not in use either.
        let dialog = parse("[dialog.button]\nlabel = 'a'").dialog;
        assert_eq!(dialog.ok_button.label, Dialog::default().ok_button.label);
        assert_eq!(
            dialog.plaintext_button.label,
            Dialog::default().plaintext_button.label
        );
        // The error tells the table: the place in it is not known for a flattened one.
        let err = Config::from_toml("[dialog]\n[dialog.button]\nradius_x = 'round'").unwrap_err();
        assert!(err.to_string().contains("[dialog.button]"), "{err}");
    }

    #[test]
    fn errors_tell_where_they_are() {
        let err = Config::from_toml("[dialog]\nscale = 'large'").unwrap_err();
        assert!(err.to_string().contains("line 2"), "{err}");
    }

    #[test]
    fn indicator_type_can_be_left_out() {
        let config = parse("[dialog.indicator]\nblink = false");
        assert!(!config.dialog.indicator.common.blink);
        assert!(matches!(
            (
                config.dialog.indicator.indicator_type,
                Indicator::default().indicator_type
            ),
            (IndicatorType::Strings { .. }, IndicatorType::Strings { .. })
        ));

        let config = parse("[dialog.indicator.classic]\nmax_count = 5");
        assert!(matches!(
            config.dialog.indicator.indicator_type,
            IndicatorType::Strings { .. }
        ));
    }

    #[test]
    fn indicator_type_is_followed() {
        let config = parse("[dialog.indicator]\ntype = 'Classic'\nblink = false");
        assert!(!config.dialog.indicator.common.blink);
        assert!(matches!(
            config.dialog.indicator.indicator_type,
            IndicatorType::Classic { .. }
        ));

        let config = parse(
            "[dialog.indicator]\ntype = 'Classic'\n[dialog.indicator.classic]\nmax_count = 5",
        );
        let IndicatorType::Classic { classic } = config.dialog.indicator.indicator_type else {
            panic!("not classic");
        };
        assert_eq!(classic.max_count, 5);

        assert!(Config::from_toml("[dialog.indicator]\ntype = 'Square'").is_err());
    }

    #[test]
    fn strings_type_can_be_left_out() {
        let strings = |toml: &str| {
            let IndicatorType::Strings { strings } = parse(toml).dialog.indicator.indicator_type
            else {
                panic!("not strings");
            };
            strings
        };
        let asterisk =
            |strings: &IndicatorStrings| matches!(strings.strings, StringType::Asterisk { .. });
        assert!(asterisk(&IndicatorStrings::default()));
        assert!(asterisk(&strings("[dialog.indicator]\ntype = 'Strings'")));

        let radius = strings(
            "[dialog.indicator]\ntype = 'Strings'\n[dialog.indicator.strings]\nradius_x = 8",
        );
        assert!(asterisk(&radius));
        assert!((radius.radius_x - 8.0).abs() < f64::EPSILON);

        let disco = strings(
            "[dialog.indicator]\ntype = 'Strings'\n[dialog.indicator.strings]\nstrings = 'Disco'",
        );
        assert!(matches!(disco.strings, StringType::Disco { .. }));
    }
}
