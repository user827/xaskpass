use std::io::Write;
use std::path::Path;

use log::warn;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use toml::Value;

use crate::errors::{Context as _, Error, Result};
use crate::{bail, NAME};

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
        let config = Config::from_toml(&data).with_context(file)?;
        // The settings as they were written tell what the ones above do not: a setting which
        // is not known is left out without an error, and it is most likely a typing error.
        let written: toml::Table = toml::from_str(&data).with_context(file)?;
        if let Some((setting, number)) = non_finite_number(&written, "") {
            bail!(
                "{}: invalid {setting} {number}: it has to be a finite number",
                file()
            );
        }
        let mut unknown = Vec::new();
        unknown_settings(&written, &known_settings()?, "", &mut unknown);
        for setting in unknown {
            warn!("{}: unknown setting {setting}", path.display());
        }
        Ok(config)
    }

    pub fn print(cfg: &Config) -> Result<()> {
        let toml = toml::to_string_pretty(cfg).context("toml serialize")?;
        // The reader can be gone already.
        std::io::stdout()
            .write_all(toml.as_bytes())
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

/// Every setting there is: the default configuration with the tables of every type of an
/// indicator, of which a configuration has only the one in use.
fn known_settings() -> Result<toml::Table> {
    let strings = |strings| IndicatorType::Strings {
        strings: IndicatorStrings {
            strings,
            ..IndicatorStrings::default()
        },
    };
    let indicator_types = [
        IndicatorType::Circle {
            circle: IndicatorCircle::default(),
        },
        IndicatorType::Classic {
            classic: IndicatorClassic::default(),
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
    let mut known = toml::Table::new();
    for indicator_type in indicator_types {
        let mut config = Config::default();
        config.dialog.indicator.indicator_type = indicator_type;
        merge_tables(
            &mut known,
            toml::Table::try_from(config).context("toml serialize")?,
        );
    }
    // What every button has: a label is always of one button.
    let every_button =
        toml::Table::try_from(ClipboardButton::default()).context("toml serialize")?;
    if let Some(Value::Table(dialog)) = known.get_mut("dialog") {
        dialog.insert(EVERY_BUTTON.into(), Value::Table(every_button));
    }
    Ok(known)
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
    /// The settings of `toml` on top of the default ones.
    ///
    /// A table of the configuration has its own defaults for what is left out of it, and they
    /// are not always what the table has by default in the place it is in: every button has
    /// a label of its own, for example. So the defaults are put under what was written before
    /// it is read.
    pub fn from_toml(toml: &str) -> std::result::Result<Self, toml::de::Error> {
        // These are the ones which tell where in the text an error is.
        toml::from_str::<Self>(toml)?;
        toml::from_str::<EveryButton>(toml)?;
        let mut written: toml::Table = toml::from_str(toml)?;
        spread_button_settings(&mut written);
        let defaults = toml::Table::try_from(Self::default()).map_err(serde::de::Error::custom)?;
        merge_tables(&mut written, defaults);
        written.try_into()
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
/// setting themselves.
fn spread_button_settings(written: &mut toml::Table) {
    let Some(Value::Table(dialog)) = written.get_mut("dialog") else {
        return;
    };
    let Some(Value::Table(every)) = dialog.remove(EVERY_BUTTON) else {
        return;
    };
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

/// What the dialog is shown with.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowSystem {
    /// Wayland when the environment tells about a compositor and X11 otherwise.
    Auto,
    X11,
    Wayland,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Dialog {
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
        let button = Button::default();
        let ok_button = TextButton {
            label: "OK".into(),
            foreground: "#5c616c".parse().unwrap(),
            button: button.clone(),
        };
        let cancel_button = TextButton {
            label: "Cancel".into(),
            ..ok_button.clone()
        };

        let plaintext_button = TextButton {
            label: "abc".into(),
            ..ok_button.clone()
        };

        Self {
            foreground: "#5c616c".parse().unwrap(),
            indicator_label_foreground: "#5c616c".parse().unwrap(),
            background: "#f5f6f7ee".parse().unwrap(),
            radius: 10.0,
            border_width: 1.0,
            border_color: "#00000040".parse().unwrap(),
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
                foreground: "#5c616c".parse().unwrap(),
                button,
            },
            indicator: Indicator::default(),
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
        Self {
            foreground: "#5c616c".parse().unwrap(),
            button: Button::default(),
        }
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
            foreground: "#5c616c".parse().unwrap(),
            button: Button::default(),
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
        Self {
            background: "#fcfdfd".parse().unwrap(),
            background_stop: None,
            background_pressed: "#d3d8e2".parse().unwrap(),
            background_pressed_stop: None,
            background_hover: "#ffffff".parse().unwrap(),
            background_hover_stop: None,
            horizontal_spacing: None,
            vertical_spacing: None,
            border_width: 1.0,
            border_color: "#cfd6e6".parse().unwrap(),
            border_color_pressed: "#b7c0d3".parse().unwrap(),
            radius_x: 2.0,
            radius_y: 2.0,
            pressed_adjustment_x: 1.0,
            pressed_adjustment_y: 1.0,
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
            layout: crate::dialog::layout::Layout::Center,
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
        Self {
            min_count: 3,
            max_count: 3,
            radius_x: 2.0,
            radius_y: 2.0,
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
        Self {
            diameter: None,
            rotate: true,
            light_up: true,
            rotation_speed_start: 0.10,
            rotation_speed_gain: 1.05,
            spacing_angle: 0.5,
            indicator_count: 3,
            indicator_width: None,
            lock_color: "#ffffff".parse().unwrap(),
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
        Self {
            horizontal_spacing: None,
            vertical_spacing: None,
            radius_x: 2.0,
            radius_y: 2.0,
            strings: StringType::Asterisk {
                asterisk: Asterisk::default(),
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
    tagged_or_default(deserializer, "type", "Circle")
}

impl Default for Indicator {
    fn default() -> Self {
        Self {
            indicator_type: IndicatorType::Circle {
                circle: IndicatorCircle::default(),
            },
            common: IndicatorCommon::default(),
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
        Self {
            border_width: 1.0,
            foreground: "#5c616c".parse().unwrap(),
            background: "#ffffff".parse().unwrap(),
            background_stop: None,
            blink: true,
            border_color: "#cfd6e6".parse().unwrap(),
            border_color_focused: "#5294e2".parse().unwrap(),
            border_color_rejected: "#f04a50".parse().unwrap(),
            caps_lock_color: Some("#e5a50a".parse().unwrap()),
            indicator_color: "#d3d8e2".parse().unwrap(),
            indicator_color_stop: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Asterisk {
    pub alignment: PangoAlignment,
    pub asterisk: String,
    pub min_count: u16,
    pub max_count: u16,
}

impl Default for Asterisk {
    fn default() -> Self {
        Self {
            alignment: PangoAlignment::Center,
            asterisk: "*".into(),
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

    #[test]
    fn default_file_is_the_default() {
        let config = parse(include_str!("../xaskpass.default.toml"));
        let default = toml::to_string_pretty(&Config::default()).unwrap();
        assert_eq!(toml::to_string_pretty(&config).unwrap(), default);
        // What --gen-config prints can be read back.
        assert_eq!(toml::to_string_pretty(&parse(&default)).unwrap(), default);
    }

    fn unknown(toml: &str) -> Vec<String> {
        let mut unknown = Vec::new();
        unknown_settings(
            &toml::from_str(toml).unwrap(),
            &known_settings().unwrap(),
            "",
            &mut unknown,
        );
        unknown
    }

    #[test]
    fn default_file_has_only_known_settings() {
        // The file has the tables of every type of an indicator.
        assert_eq!(
            unknown(include_str!("../xaskpass.default.toml")),
            Vec::<String>::new()
        );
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
        assert_eq!(find(include_str!("../xaskpass.default.toml")), None);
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
            (IndicatorType::Circle { .. }, IndicatorType::Circle { .. })
        ));

        let config = parse("[dialog.indicator.classic]\nmax_count = 5");
        assert!(matches!(
            config.dialog.indicator.indicator_type,
            IndicatorType::Circle { .. }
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
