use std::ffi::{CStr, OsStr, OsString};
use std::ops::{Deref, DerefMut};
use std::os::unix::ffi::OsStrExt as _;
use std::pin::Pin;
use std::time::Duration;

use libc::{LC_ALL, LC_CTYPE};
use log::{debug, info, log_enabled, trace, warn};
use pango::prelude::FontExt as _;
use tokio::time::{sleep, Instant, Sleep};
use zeroize::Zeroize;

use crate::backend::{Backend, Button as PointerButton};
use crate::bail;
use crate::config;
use crate::config::{IndicatorType, Rgba};
use crate::errors::Result;
use crate::keyboard::{
    self, keysyms, xkb_compose_feed_result, xkb_compose_status, Keyboard, Keycode,
};
use crate::secret::Passphrase;
use crate::secret::SecBuf;

pub mod indicator;
pub mod layout;

/// A longer input timeout is cut to this. Nobody waits for it, and the time it ends at can
/// always be counted.
const MAX_INPUT_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// The largest width and height of a surface cairo draws to.
pub const MAX_SIZE: u16 = 32767;

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Nothing,
    Ok,
    Cancel,
    PastePrimary,
    PasteClipboard,
    PlainText,
}

/// What the dialog is for. OpenSSH tells it with `SSH_ASKPASS_PROMPT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// A passphrase is typed in.
    Entry,
    /// The label is a question which is answered with yes or no.
    Confirm,
    /// The label is a notification and nothing is asked.
    Notify,
}

impl Prompt {
    pub const ENV: &'static str = "SSH_ASKPASS_PROMPT";

    /// An unknown hint asks for a passphrase like no hint does.
    pub fn from_hint(hint: Option<&OsStr>) -> Self {
        match hint.and_then(OsStr::to_str) {
            Some(hint) if hint.eq_ignore_ascii_case("confirm") => Self::Confirm,
            Some(hint) if hint.eq_ignore_ascii_case("none") => Self::Notify,
            _ => Self::Entry,
        }
    }
}

/// What the user gave when the dialog was not cancelled.
pub enum Answer {
    Passphrase(Passphrase),
    /// Yes to a question.
    Confirmed,
}

pub struct Components {
    clipboard_config: Option<config::ClipboardButton>,
    plaintext_config: Option<config::TextButton>,
    labels: Vec<Label>,
    indicator_label_text: String,
    indicator_label_foreground: Option<Rgba>,
    pango_context: pango::Context,
    buttons: Vec<Button>,
    text_height: f64,
    /// How wide the dialog can be to fit on the monitor.
    max_width: f64,
}

impl Components {
    const ACTIONS: [Action; 4] = [
        Action::Ok,
        Action::Cancel,
        Action::PasteClipboard,
        Action::PlainText,
    ];

    fn label(&mut self) -> &mut Label {
        &mut self.labels[0]
    }

    /// Calculates the size of the label. `other_width` is what the layout has beside the label:
    /// the label is wrapped if it would not fit on the monitor with that.
    fn calc_label_extents(&mut self, config: &config::Layout, other_width: f64) {
        let max_width = (self.max_width - other_width).floor().max(1.0) as u32;
        self.label()
            .calc_extents(config.text_width, Some(max_width), true);
    }

    fn ok(&mut self) -> &mut Button {
        &mut self.buttons[0]
    }

    fn cancel(&mut self) -> &mut Button {
        &mut self.buttons[1]
    }

    fn clipboard(&mut self) -> &mut Button {
        if self.buttons.get_mut(2).is_none() {
            debug!("creating clipboard button");
            let config = self.clipboard_config.take().unwrap();
            let clipboard_label = Label::ClipboardLabel(ClipboardLabel::new(
                config.foreground.into(),
                self.text_height,
            ));
            self.buttons.push(Button::new(
                config.button,
                clipboard_label,
                self.text_height,
            ));
        }
        &mut self.buttons[2]
    }

    fn plaintext(&mut self) -> &mut Button {
        if self.buttons.get_mut(3).is_none() {
            debug!("creating plaintext button");
            let config = self.plaintext_config.take().unwrap();
            let layout = pango::Layout::new(&self.pango_context);
            layout.set_text(&config.label);
            let label = Label::TextLabel(TextLabel::new(config.foreground.into(), layout));
            self.buttons
                .push(Button::new(config.button, label, self.text_height));
        }
        &mut self.buttons[3]
    }

    fn indicator_label(&mut self) -> &mut Label {
        if self.labels.get_mut(1).is_none() {
            debug!("creating indicator label");
            let indicator_layout = pango::Layout::new(&self.pango_context);
            indicator_layout.set_text(&self.indicator_label_text);
            let indicator_label = Label::TextLabel(TextLabel::new(
                self.indicator_label_foreground.take().unwrap().into(),
                indicator_layout,
            ));

            self.labels.push(indicator_label);
        }
        &mut self.labels[1]
    }
}

// https://users.rust-lang.org/t/performance-implications-of-box-trait-vs-enum-delegation/11957
#[derive(Debug)]
pub enum Pattern {
    Solid(cairo::SolidPattern),
    Linear(cairo::LinearGradient),
}

impl Pattern {
    pub fn get_pattern(fill_height: f64, start: Rgba, end: Option<Rgba>) -> Self {
        if let Some(end) = end {
            let grad = cairo::LinearGradient::new(0.0, 0.0, 0.0, fill_height);
            grad.add_color_stop_rgba(
                0.0,
                f64::from(start.red) / f64::from(u8::MAX),
                f64::from(start.green) / f64::from(u8::MAX),
                f64::from(start.blue) / f64::from(u8::MAX),
                f64::from(start.alpha) / f64::from(u8::MAX),
            );
            grad.add_color_stop_rgba(
                1.0,
                f64::from(end.red) / f64::from(u8::MAX),
                f64::from(end.green) / f64::from(u8::MAX),
                f64::from(end.blue) / f64::from(u8::MAX),
                f64::from(end.alpha) / f64::from(u8::MAX),
            );
            Self::Linear(grad)
        } else {
            Self::from(start)
        }
    }
}

impl From<Rgba> for Pattern {
    fn from(val: Rgba) -> Self {
        Self::Solid(cairo::SolidPattern::from_rgba(
            f64::from(val.red) / f64::from(u8::MAX),
            f64::from(val.green) / f64::from(u8::MAX),
            f64::from(val.blue) / f64::from(u8::MAX),
            f64::from(val.alpha) / f64::from(u8::MAX),
        ))
    }
}

impl AsRef<cairo::Pattern> for Pattern {
    fn as_ref(&self) -> &cairo::Pattern {
        match self {
            Self::Solid(ref p) => p,
            Self::Linear(ref p) => p,
        }
    }
}

#[derive(Debug)]
pub enum Indicator {
    Strings(indicator::Strings),
    Circle(indicator::Circle),
    Classic(indicator::Classic),
}

impl Indicator {
    pub fn set_hover(&mut self, hover: bool, backend: &mut impl Backend) -> Result<()> {
        match self {
            Self::Strings(i) => i.set_hover(hover, backend),
            Self::Circle(..) | Self::Classic(..) => Ok(()),
        }
    }

    pub fn is_inside(&mut self, x: f64, y: f64) -> bool {
        match self {
            Self::Strings(i) => i.is_inside(x, y),
            Self::Circle(..) | Self::Classic(..) => false,
        }
    }

    pub async fn handle_events(&mut self) {
        match self {
            Self::Strings(i) => i.handle_events().await,
            Self::Circle(i) => i.handle_events().await,
            Self::Classic(i) => i.handle_events().await,
        }
    }

    pub fn pass_insert(&mut self, s: &str, pasted: bool) {
        match self {
            Self::Strings(i) => i.pass_insert(s, pasted),
            Self::Circle(i) => i.pass_insert(s, pasted),
            Self::Classic(i) => i.pass_insert(s, pasted),
        }
    }

    pub fn pass_clear(&mut self) {
        match self {
            Self::Strings(i) => i.pass_clear(),
            Self::Circle(i) => i.pass_clear(),
            Self::Classic(i) => i.pass_clear(),
        }
    }

    pub fn pass_delete(&mut self, word: bool) {
        match self {
            Self::Strings(i) => i.pass_delete(word),
            Self::Circle(i) => i.pass_delete(),
            Self::Classic(i) => i.pass_delete(),
        }
    }

    /// Deletes forward from the cursor. Only the strings indicator can have characters there, so
    /// the others delete like `pass_delete` to not leave the key dead.
    pub fn pass_delete_forward(&mut self, word: bool) {
        match self {
            Self::Strings(i) => i.pass_delete_forward(word),
            Self::Circle(i) => i.pass_delete(),
            Self::Classic(i) => i.pass_delete(),
        }
    }

    pub fn move_visually(&mut self, direction: indicator::Direction, word: bool) {
        match self {
            Self::Strings(i) => i.move_visually(direction, word),
            Self::Circle(..) | Self::Classic(..) => {}
        }
    }

    pub fn set_cursor(&mut self, x: f64, y: f64) -> bool {
        match self {
            Self::Strings(i) => i.set_cursor(x, y),
            Self::Circle(..) | Self::Classic(..) => false,
        }
    }

    // TODO
    pub fn has_plaintext(&self) -> bool {
        match self {
            Self::Strings(..) => true,
            Self::Circle(..) | Self::Classic(..) => false,
        }
    }

    // TODO
    pub fn toggle_plaintext(&mut self) {
        match self {
            Self::Strings(i) => i.toggle_plaintext(),
            Self::Circle(..) | Self::Classic(..) => unimplemented!(),
        }
    }

    pub fn into_pass(self) -> Passphrase {
        match self {
            Self::Strings(i) => i.base.into_pass(),
            Self::Circle(i) => i.base.into_pass(),
            Self::Classic(i) => i.base.into_pass(),
        }
    }

    pub fn paint(&self, cr: &cairo::Context) {
        match self {
            Self::Strings(i) => i.paint(cr),
            Self::Circle(i) => i.paint(cr),
            Self::Classic(i) => i.paint(cr),
        }
    }

    pub fn set_painted(&mut self) {
        match self {
            Self::Strings(i) => i.set_painted(),
            Self::Circle(i) => i.set_painted(),
            Self::Classic(i) => i.set_painted(),
        }
    }

    pub fn set_next_frame(&mut self) {
        match self {
            Self::Strings(..) | Self::Classic(..) => {}
            Self::Circle(i) => i.set_next_frame(),
        }
    }

    pub fn repaint(&self, cr: &cairo::Context, bg: &Pattern) {
        match self {
            Self::Strings(i) => i.repaint(cr, bg),
            Self::Circle(i) => i.repaint(cr, bg),
            Self::Classic(i) => i.repaint(cr, bg),
        }
    }

    pub fn for_width(&mut self, width: f64) {
        match self {
            Self::Strings(i) => i.for_width(width),
            Self::Circle(..) => {} // TODO
            Self::Classic(i) => i.for_width(width),
        }
    }

    /// Makes an indicator which can be that wide `width` wide, and returns whether it is one.
    /// The others are given their own width, which is not more than `width` if they can be
    /// that narrow.
    pub fn fill_width(&mut self, width: f64) -> bool {
        match self {
            Self::Strings(i) => {
                i.fill_width(width);
                true
            }
            Self::Circle(..) => false,
            Self::Classic(i) => i.fill_width(width),
        }
    }
}

impl Deref for Indicator {
    type Target = indicator::Base;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Strings(i) => i,
            Self::Circle(i) => i,
            Self::Classic(i) => i,
        }
    }
}

impl DerefMut for Indicator {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Strings(i) => i,
            Self::Circle(i) => i,
            Self::Classic(i) => i,
        }
    }
}

#[derive(Debug)]
pub struct Rectangle {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Debug)]
pub enum Label {
    TextLabel(TextLabel),
    ClipboardLabel(ClipboardLabel),
}

impl Deref for Label {
    type Target = Rectangle;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::TextLabel(i) => &i.rectangle,
            Self::ClipboardLabel(i) => &i.rectangle,
        }
    }
}

impl DerefMut for Label {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::TextLabel(i) => &mut i.rectangle,
            Self::ClipboardLabel(i) => &mut i.rectangle,
        }
    }
}

impl Label {
    pub fn calc_extents(
        &mut self,
        textwidth_req: Option<u32>,
        max_width: Option<u32>,
        compact: bool,
    ) {
        match self {
            Self::TextLabel(l) => l.calc_extents(textwidth_req, max_width, compact),
            Self::ClipboardLabel(..) => {}
        }
    }
    pub fn paint(&self, cr: &cairo::Context) {
        match self {
            Self::TextLabel(l) => l.paint(cr),
            Self::ClipboardLabel(l) => l.paint(cr),
        }
    }
    /// Where the label is in a space which is wider than it: 0 at the left, 1 at the right.
    fn placement(&self) -> f64 {
        match self {
            Self::TextLabel(l) => l.placement(),
            Self::ClipboardLabel(..) => 0.5,
        }
    }
    pub fn cairo_context_changed(&self, cr: &cairo::Context) {
        match self {
            Self::TextLabel(l) => l.cairo_context_changed(cr),
            Self::ClipboardLabel(..) => {}
        }
    }
}

#[derive(Debug)]
pub struct ClipboardLabel {
    rectangle: Rectangle,
    foreground: Pattern,
}

impl ClipboardLabel {
    pub fn new(foreground: Pattern, text_height: f64) -> Self {
        Self {
            rectangle: Rectangle {
                x: 0.0,
                y: 0.0,
                height: text_height,
                width: text_height * 0.83,
            },
            foreground,
        }
    }
    pub fn paint(&self, cr: &cairo::Context) {
        cr.save().unwrap();
        cr.translate(self.rectangle.x, self.rectangle.y);

        let dot = self.rectangle.height / 18.0;
        let line_width = dot * 1.5;
        let small_height =
            ((self.rectangle.width - 4.0 * dot - 2.0 * line_width) * 0.8).max(2.0 * dot);
        cr.rectangle(0.0, 0.0, self.rectangle.width, self.rectangle.height);
        cr.rectangle(
            line_width,
            0.0,
            self.rectangle.width - 2.0 * line_width,
            small_height,
        );
        cr.set_fill_rule(cairo::FillRule::EvenOdd);
        cr.clip();

        let y_offset = dot;
        Button::rounded_rectangle(
            cr,
            2.0 * dot,
            2.0 * dot,
            line_width / 2.0,
            line_width / 2.0 + y_offset,
            self.rectangle.width - line_width,
            self.rectangle.height - line_width - y_offset,
        );
        cr.set_source(&self.foreground).unwrap();
        cr.set_line_width(line_width);
        cr.stroke().unwrap();

        cr.reset_clip();
        let small_width = self.rectangle.width - 4.0 * dot - 3.0 * line_width;
        cr.rectangle(
            line_width + dot * 2.0 + line_width / 2.0,
            line_width / 2.0,
            small_width,
            small_height - line_width,
        );
        cr.stroke().unwrap();

        cr.restore().unwrap();
    }
}

#[derive(Debug)]
pub struct TextLabel {
    rectangle: Rectangle,
    xoff: f64,
    yoff: f64,
    foreground: Pattern,
    pub layout: pango::Layout,
}

impl TextLabel {
    pub fn new(foreground: Pattern, layout: pango::Layout) -> Self {
        Self {
            rectangle: Rectangle {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            },
            xoff: 0.0,
            yoff: 0.0,
            foreground,
            layout,
        }
    }

    /// Calculates the size of the label. Text wider than `textwidth_req` is wrapped at about
    /// that width, and it is never left wider than `max_width`.
    pub fn calc_extents(
        &mut self,
        textwidth_req: Option<u32>,
        max_width: Option<u32>,
        compact: bool,
    ) {
        let mut rect = if compact {
            self.layout.pixel_extents().0
        } else {
            self.layout.pixel_extents().1
        };
        debug!("label rect: {rect:?}");
        let mut width: u32 = rect.width().try_into().unwrap();
        let mut height: u32 = rect.height().try_into().unwrap();

        let mut wrap_width = None;
        if let Some(textwidth_req) = textwidth_req {
            if width > textwidth_req {
                debug!("width: {width} > textwidth_req: {textwidth_req}");
                while width > textwidth_req {
                    width /= 2;
                    height *= 2;
                    if height >= width {
                        debug!("height: {height} > width: {width}");
                        width *= 2;
                        break;
                    }
                }
                width = width.max(textwidth_req);
                wrap_width = Some(width);
            }
        }
        if let Some(max_width) = max_width {
            if width > max_width {
                debug!("width: {width} > max_width: {max_width}");
                wrap_width = Some(max_width);
            }
        }
        if let Some(wrap_width) = wrap_width {
            debug!("adjusted width: {wrap_width}");
            // The widest of the widths which pango takes.
            let wrap_width = i32::try_from(wrap_width)
                .unwrap_or(i32::MAX)
                .min(i32::MAX / pango::SCALE);
            self.layout.set_width(wrap_width * pango::SCALE);
            self.layout.set_wrap(pango::WrapMode::WordChar);
            // A word which is cut must not get a hyphen: it can be a path or a fingerprint, and
            // the hyphen would look like a part of it.
            let attrs = pango::AttrList::new();
            attrs.insert(pango::AttrInt::new_insert_hyphens(false));
            self.layout.set_attributes(Some(&attrs));
            rect = if compact {
                self.layout.pixel_extents().0
            } else {
                self.layout.pixel_extents().1
            };
        }

        self.xoff = f64::from(rect.x());
        self.yoff = f64::from(rect.y());
        self.rectangle.width = f64::from(rect.width());
        self.rectangle.height = f64::from(rect.height());
    }

    /// Where the text is in a space which is wider than it: 0 at the left, 1 at the right.
    /// The alignment is the one of the text, and text which is written from the right has its
    /// start there.
    fn placement(&self) -> f64 {
        let rtl = self
            .layout
            .line_readonly(0)
            .is_some_and(|line| line.resolved_direction() == pango::Direction::Rtl);
        match (self.layout.alignment(), rtl) {
            (pango::Alignment::Center, _) => 0.5,
            (pango::Alignment::Right, false) | (pango::Alignment::Left, true) => 1.0,
            _ => 0.0,
        }
    }

    pub fn paint(&self, cr: &cairo::Context) {
        cr.save().unwrap();
        cr.translate(self.rectangle.x, self.rectangle.y);
        cr.set_source(&self.foreground).unwrap();
        // TODO am I doin right?
        cr.move_to(-self.xoff, -self.yoff);

        pangocairo::functions::show_layout(cr, &self.layout);
        // DEBUG
        //cr.set_operator(cairo::Operator::Source);
        //cr.rectangle(0.0, 0.0, self.width, self.height);
        //cr.set_source_rgb(0.0, 0.0, 0.0);
        //cr.set_line_width(1.0);
        //cr.stroke();

        cr.restore().unwrap();
    }

    pub fn cairo_context_changed(&self, cr: &cairo::Context) {
        pangocairo::functions::update_layout(cr, &self.layout);
        self.layout.context_changed();
    }
}

#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct Button {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    pressed: bool,
    hover: bool,
    dirty: bool,
    border_pattern: Pattern,
    border_pattern_pressed: Pattern,
    vertical_spacing: f64,
    horizontal_spacing: f64,
    interior_width: f64,
    interior_height: f64,
    label: Label,
    background: Option<Pattern>,
    bg_pressed: Option<Pattern>,
    bg_hover: Option<Pattern>,
    config: config::Button,
    toggled: bool,
}

impl Button {
    pub fn new(config: config::Button, label: Label, text_height: f64) -> Self {
        let vertical_spacing = config.vertical_spacing.unwrap_or(text_height / 3.0).round();
        let horizontal_spacing = if matches!(label, Label::ClipboardLabel(_)) {
            config
                .horizontal_spacing
                .unwrap_or(text_height / 2.0)
                .round()
        } else {
            config.horizontal_spacing.unwrap_or(text_height).round()
        };
        debug!(
            "button vertical_spacing: {}, horizontal_spacing: {}, border_width: {}",
            vertical_spacing, horizontal_spacing, config.border_width
        );
        let mut me = Self {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
            pressed: false,
            hover: false,
            dirty: true,
            border_pattern: config.border_color.into(),
            border_pattern_pressed: config.border_color_pressed.into(),
            interior_width: 0.0,
            interior_height: 0.0,
            vertical_spacing,
            horizontal_spacing,
            label,
            background: None,
            bg_pressed: None,
            bg_hover: None,
            config,
            toggled: false,
        };
        me.calc_extents();
        me
    }

    pub fn toggle(&mut self) {
        self.toggled = !self.toggled;
        self.dirty = true;
    }

    fn clear(&self, cr: &cairo::Context, bg: &Pattern) {
        cr.rectangle(
            self.x - 1.0,
            self.y - 1.0,
            self.width + 2.0,
            self.height + 2.0,
        );
        cr.save().unwrap();
        cr.set_operator(cairo::Operator::Source);
        cr.set_source(bg).unwrap();
        cr.fill().unwrap();
        cr.restore().unwrap();
    }

    fn calc_extents(&mut self) {
        self.label.calc_extents(None, None, false);
        self.interior_width = self.label.width + (2.0 * self.horizontal_spacing);
        self.interior_height = self.label.height + (2.0 * self.vertical_spacing);
        self.calc_total_extents();
    }

    fn calc_total_extents(&mut self) {
        self.width = self.interior_width + 2.0 * self.config.border_width;
        self.height = self.interior_height + 2.0 * self.config.border_width;

        // TODO placement
        let fill_height = self.height - self.config.border_width;
        self.background = Some(Pattern::get_pattern(
            fill_height,
            self.config.background,
            self.config.background_stop,
        ));
        self.bg_pressed = Some(Pattern::get_pattern(
            fill_height,
            self.config.background_pressed,
            self.config.background_pressed_stop,
        ));
        self.bg_hover = Some(Pattern::get_pattern(
            fill_height,
            self.config.background_hover,
            self.config.background_hover_stop,
        ));
    }

    fn calc_label_position(&mut self) {
        self.label.x = (self.width - self.label.width) / 2.0;
        self.label.y = (self.height - self.label.height) / 2.0;
        debug!(
            "button/label: label.x: {}, label.y: {}",
            self.label.x, self.label.y
        );
    }

    pub fn is_inside(&self, x: f64, y: f64) -> bool {
        x >= self.x + self.config.border_width
            && x < self.x + self.width - self.config.border_width
            && y >= self.y + self.config.border_width
            && y < self.y + self.height - self.config.border_width
    }

    pub fn set_hover(&mut self, hover: bool) {
        self.dirty = self.dirty || self.hover != hover;
        self.hover = hover;
    }

    pub fn set_pressed(&mut self, pressed: bool) {
        self.dirty = self.dirty || self.pressed != pressed;
        self.pressed = pressed;
    }

    // from https://www.cairographics.org/cookbook/roundedrectangles/
    fn rounded_rectangle(
        cr: &cairo::Context,
        mut radius_x: f64,
        mut radius_y: f64,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    ) {
        const ARC_TO_BEZIER: f64 = 0.552_284_75;
        trace!("rounded_rectangle x: {x}, y: {y}, w: {w}, h: {h}");
        // from mono moonlight aka mono silverlight
        // test limits (without using multiplications)
        // http://graphics.stanford.edu/courses/cs248-98-fall/Final/q1.html
        if radius_x > w - radius_x {
            radius_x = w / 2.0;
        }
        if radius_y > h - radius_y {
            radius_y = h / 2.0;
        }

        // approximate (quite close) the arc using a bezier curve
        let c1 = ARC_TO_BEZIER * radius_x;
        let c2 = ARC_TO_BEZIER * radius_y;

        cr.new_path();
        cr.move_to(x + radius_x, y);
        cr.rel_line_to(w - 2.0 * radius_x, 0.0);
        cr.rel_curve_to(c1, 0.0, radius_x, c2, radius_x, radius_y);
        cr.rel_line_to(0.0, h - 2.0 * radius_y);
        cr.rel_curve_to(0.0, c2, c1 - radius_x, radius_y, -radius_x, radius_y);
        cr.rel_line_to(-w + 2.0 * radius_x, 0.0);
        cr.rel_curve_to(-c1, 0.0, -radius_x, -c2, -radius_x, -radius_y);
        cr.rel_line_to(0.0, -h + 2.0 * radius_y);
        cr.rel_curve_to(0.0, -c2, radius_x - c1, -radius_y, radius_x, -radius_y);
        cr.close_path();
    }

    pub fn set_painted(&mut self) {
        self.dirty = false;
    }

    pub fn paint(&self, cr: &cairo::Context) {
        trace!("button paint start");
        cr.save().unwrap();
        cr.translate(self.x, self.y);

        // "Note that while stroking the path transfers the source for half of the line width on
        // each side of the path, filling a path fills directly up to the edge of the path and no
        // further." We use stroke below so modifying accordingly.
        let x = self.config.border_width / 2.0;
        let y = self.config.border_width / 2.0;
        let width = self.width - self.config.border_width;
        let height = self.height - self.config.border_width;
        Self::rounded_rectangle(
            cr,
            self.config.radius_x,
            self.config.radius_y,
            x,
            y,
            width,
            height,
        );

        let bg = if self.pressed && self.hover {
            &self.bg_pressed
        } else if self.hover {
            &self.bg_hover
        } else if self.toggled {
            &self.bg_pressed
        } else {
            &self.background
        };
        cr.set_source(bg.as_ref().unwrap()).unwrap();
        cr.fill_preserve().unwrap();

        if self.config.border_width > 0.0 {
            if std::ptr::eq(bg, &raw const self.bg_pressed) {
                cr.set_source(&self.border_pattern_pressed).unwrap();
            } else {
                cr.set_source(&self.border_pattern).unwrap();
            }
            cr.set_line_width(self.config.border_width);
            cr.stroke().unwrap();
        } else {
            // The label must not get the path of the button: the clipboard clips with its own.
            cr.new_path();
        }

        if self.pressed && self.hover {
            cr.translate(
                self.config.pressed_adjustment_x,
                self.config.pressed_adjustment_y,
            );
        }
        self.label.paint(cr);

        cr.restore().unwrap();
    }
}

fn balance_button_extents(button1: &mut Button, button2: &mut Button) {
    button1.interior_width = button1.interior_width.max(button2.interior_width);
    button2.interior_width = button1.interior_width;
    button1.interior_height = button1.interior_height.max(button2.interior_height);
    button2.interior_height = button1.interior_height;
    button1.calc_total_extents();
    button2.calc_total_extents();
}

/// Takes the locale of the environment into use. The system might not have it, for example when
/// the environment comes from another host. That must not stop the dialog.
pub fn set_locale_from_env() {
    if !unsafe { libc::setlocale(LC_ALL, c"".as_ptr()) }.is_null() {
        return;
    }
    // One category which is not there fails them all. The character set and the language of
    // the text come from this one.
    if unsafe { libc::setlocale(LC_CTYPE, c"".as_ptr()) }.is_null() {
        warn!("the system does not have the locale of the environment: using the C locale");
    } else {
        debug!("the system has only a part of the locale of the environment");
    }
}

pub fn get_character_locale() -> Result<OsString> {
    let locale = unsafe { libc::setlocale(LC_CTYPE, std::ptr::null()) };
    if locale.is_null() {
        bail!("setlocale failed");
    }
    Ok(unsafe { OsStr::from_bytes(CStr::from_ptr(locale).to_bytes()).to_os_string() })
}

#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct Dialog {
    background: Pattern,
    background_original: Rgba,
    buttons: Vec<Button>,
    labels: Vec<Label>,
    /// Only a passphrase prompt has one.
    indicator: Option<Indicator>,
    prompt: Prompt,
    width: f64,
    height: f64,
    mouse_middle_pressed: bool,
    input_timeout_duration: Option<Duration>,
    input_timeout: Option<Pin<Box<Sleep>>>,
    debug: bool,
    button_pressed: bool,
    transparency: bool,
    dirty: bool,
    pango_context: pango::Context,
    config_direction: Option<pango::Direction>,
    /// The frame which is painted when nothing else draws one around the window.
    radius: f64,
    border_width: f64,
    border: Pattern,
    /// Something else draws the frame of the window.
    framed: bool,
    /// The size of what is painted on in pixels, when it is not the size of the dialog.
    surface_size: Option<(u16, u16)>,
}

impl Dialog {
    /// `max_width` is the width of the monitor in pixels.
    #[allow(clippy::too_many_lines)]
    pub fn new(
        config: config::Dialog,
        cr: &cairo::Context,
        label: Option<&str>,
        prompt: Prompt,
        max_width: u16,
        debug: bool,
    ) -> Result<Self> {
        if let Some(font_file) = config.font_file {
            debug!("using a specific font file");
            unsafe {
                let fc = fontconfig_sys::FcConfigCreate();
                if fontconfig_sys::FcConfigSetCurrent(fc) == 0 {
                    bail!("FcConfigSetCurrent failed");
                }
                if fontconfig_sys::FcConfigAppFontAddFile(
                    std::ptr::null_mut(),
                    font_file.as_ptr().cast(),
                ) == 0
                {
                    bail!("Could not load font file: {}", font_file.to_string_lossy());
                }
            }
        }

        if let Some(scale) = config.scale {
            debug!("config scale {scale}");
            if scale <= 0.0 {
                bail!("invalid scale {scale}");
            }
            cr.scale(scale, scale);
            // Cairo does not take every number, and it would tell that only when it is asked
            // for something else.
            if let Err(err) = cr.status() {
                bail!("invalid scale {scale}: {err}");
            }
        }

        let pango_context = pangocairo::functions::create_context(cr);

        let language = pango::Language::default();
        debug!("language {language}");
        pango_context.set_language(Some(&language));
        debug!("default base_dir {:?}", pango_context.base_dir());

        if let Some(font) = config.font {
            let mut font_desc = pango::FontDescription::from_string(&font);
            debug!("font request: {font_desc}");
            if font_desc.size() == 0 {
                debug!("setting font size to default 11");
                font_desc.set_size(11 * pango::SCALE);
            }
            pango_context.set_font_description(&font_desc);
        }

        if log_enabled!(log::Level::Debug) {
            let closest_font = pango_context
                .load_font(&pango_context.font_description().unwrap())
                .unwrap()
                .describe()
                .to_string();
            debug!("closest font: {closest_font}");
        }

        let metrics = pango_context.metrics(None, None);
        let text_height = f64::from(metrics.ascent() + metrics.descent()) / f64::from(pango::SCALE);
        // Whole pixels on the screen. The components are laid out in user space, where the scale
        // gets applied when they are painted.
        let text_height = cr
            .user_to_device_distance(0.0, text_height)
            .expect("cairo user_to_device_distance")
            .1
            .ceil();
        let text_height = cr
            .device_to_user_distance(0.0, text_height)
            .expect("cairo device_to_user_distance")
            .1;
        debug!("text height: {text_height}");

        let label_layout = pango::Layout::new(&pango_context);
        label_layout.set_text(label.unwrap_or(&config.label));
        label_layout.set_alignment(config.alignment.into());
        let label = Label::TextLabel(TextLabel::new(config.foreground.into(), label_layout));

        let text_button = |button: config::TextButton, text: &str| {
            let layout = pango::Layout::new(&pango_context);
            layout.set_text(text);
            let label = Label::TextLabel(TextLabel::new(button.foreground.into(), layout));
            Button::new(button.button, label, text_height)
        };
        // The buttons look the same whatever they are for.
        let (ok_text, cancel_text) = match prompt {
            Prompt::Entry => (
                Some(config.ok_button.label.as_str()),
                config.cancel_button.label.as_str(),
            ),
            Prompt::Confirm => (Some(config.yes_label.as_str()), config.no_label.as_str()),
            // There is nothing to accept.
            Prompt::Notify => (None, config.close_label.as_str()),
        };
        let mut cancel_button = text_button(config.cancel_button.clone(), cancel_text);
        let mut buttons = Vec::with_capacity(4);
        if let Some(ok_text) = ok_text {
            let mut ok_button = text_button(config.ok_button.clone(), ok_text);
            balance_button_extents(&mut ok_button, &mut cancel_button);
            buttons.push(ok_button);
        }
        buttons.push(cancel_button);

        let mut indicator =
            if prompt == Prompt::Entry {
                Some(match config.indicator.indicator_type {
                    IndicatorType::Strings { strings } => {
                        let indicator_layout = pango::Layout::new(&pango_context);
                        Indicator::Strings(indicator::Strings::new(
                            config.indicator.common,
                            strings,
                            indicator_layout,
                            text_height,
                        ))
                    }
                    IndicatorType::Classic { classic } => Indicator::Classic(
                        indicator::Classic::new(config.indicator.common, classic, text_height),
                    ),
                    IndicatorType::Circle { circle } => Indicator::Circle(indicator::Circle::new(
                        config.indicator.common,
                        circle,
                        text_height,
                    )?),
                })
            } else {
                None
            };

        let mut labels = Vec::with_capacity(2);
        labels.push(label);
        let mut components = Components {
            plaintext_config: Some(config.plaintext_button),
            clipboard_config: Some(config.clipboard_button),
            indicator_label_foreground: Some(config.indicator_label_foreground),
            indicator_label_text: config.indicator_label,
            buttons,
            text_height,
            labels,
            pango_context,
            // The components are laid out in user space.
            max_width: cr
                .device_to_user_distance(f64::from(max_width), 0.0)
                .expect("cairo device_to_user_distance")
                .0,
        };

        let (width, height) = if let Some(indicator) = &mut indicator {
            config.layout_opts.layout.get_fn()(&config.layout_opts, &mut components, indicator)
        } else {
            config.layout_opts.layout.get_message_fn()(&config.layout_opts, &mut components)
        };

        let mut buttons = components.buttons;

        for b in &mut buttons {
            b.calc_label_position();
        }

        // A notification is there until the one who showed it takes it away.
        let input_timeout = if prompt == Prompt::Notify {
            None
        } else {
            config.input_timeout
        };
        debug!("input timeout: {input_timeout:?}");
        Ok(Self {
            indicator,
            prompt,
            buttons,
            labels: components.labels,
            width,
            height,
            mouse_middle_pressed: false,
            background: config.background.into(),
            background_original: config.background,
            input_timeout_duration: input_timeout
                .map(|timeout| Duration::from_secs(timeout).min(MAX_INPUT_TIMEOUT)),
            input_timeout: None,
            debug,
            button_pressed: false,
            transparency: true,
            dirty: false,
            pango_context: components.pango_context,
            config_direction: config.direction.map(std::convert::Into::into),
            radius: config.radius.max(0.0),
            border_width: config.border_width.max(0.0),
            border: config.border_color.into(),
            framed: true,
            surface_size: None,
        })
    }

    // TODO
    #[cfg_attr(not(feature = "x11"), allow(dead_code))]
    pub fn uses_cursor(&self) -> bool {
        matches!(self.indicator, Some(Indicator::Strings(..)))
    }

    pub fn set_focused(&mut self, focused: bool) {
        if let Some(indicator) = &mut self.indicator {
            indicator.set_focused(focused);
        }
    }

    /// Tells if Caps Lock is on. The indicator warns about it.
    pub fn set_caps_lock(&mut self, caps_lock: bool) {
        if let Some(indicator) = &mut self.indicator {
            indicator.set_caps_lock(caps_lock);
        }
    }

    /// Inserts pasted text into the passphrase.
    pub fn paste(&mut self, s: &str) {
        if let Some(indicator) = &mut self.indicator {
            indicator.pass_insert(s, true);
        }
    }

    pub fn into_answer(self) -> Answer {
        match self.indicator {
            Some(indicator) => Answer::Passphrase(indicator.into_pass()),
            None => Answer::Confirmed,
        }
    }

    /// Tells if something draws the windows on top of each other. Without it the dialog is
    /// not seen through.
    #[cfg_attr(not(feature = "x11"), allow(dead_code))]
    pub fn set_transparency(&mut self, enable: bool) {
        if self.transparency == enable {
            debug!("set_transparency: status not changed");
            return;
        }
        if self.background_original.alpha == u8::MAX {
            debug!("set_transparency: original background not transparent");
            return;
        }
        debug!("set_transparency: {enable}");
        self.dirty = true;
        self.transparency = enable;
        if enable {
            self.background = self.background_original.into();
        } else {
            let mut background = self.background_original;
            background.alpha = u8::MAX;
            self.background = background.into();
        }
    }

    /// Tells if something else draws a frame around the window. Without one the dialog paints
    /// its own border and rounds its corners.
    #[cfg_attr(not(feature = "wayland"), allow(dead_code))]
    pub fn set_framed(&mut self, framed: bool) {
        if self.framed != framed {
            debug!("set_framed: {framed}");
            self.framed = framed;
            self.dirty |= self.radius > 0.0 || self.border_width > 0.0;
        }
    }

    pub fn set_next_frame(&mut self) {
        if let Some(indicator) = &mut self.indicator {
            indicator.set_next_frame();
        }
    }

    pub fn set_painted(&mut self) {
        trace!("set_painted");
        if let Some(indicator) = &mut self.indicator {
            indicator.set_painted();
        }
        for b in &mut self.buttons {
            b.set_painted();
        }
        self.dirty = false;
    }

    pub fn dirty(&self) -> bool {
        if self.indicator.as_ref().is_some_and(|i| i.dirty()) {
            return true;
        }
        for b in &self.buttons {
            if b.dirty {
                return true;
            }
        }
        self.dirty
    }

    pub fn repaint(&self, cr: &cairo::Context) {
        if self.dirty {
            return self.init(cr);
        }

        if let Some(indicator) = &self.indicator {
            indicator.repaint(cr, &self.background);
        }
        for (i, b) in self.buttons.iter().enumerate() {
            if b.dirty {
                trace!("button {i} dirty");
                b.clear(cr, &self.background);
                b.paint(cr);
            }
        }
    }

    pub fn window_size(&self, cr: &cairo::Context) -> (u16, u16) {
        let size = cr
            .user_to_device_distance(self.width, self.height)
            .expect("cairo user_to_device_distance");
        (size.0.round() as u16, size.1.round() as u16)
    }

    /// The size of the window, or an error when a window cannot have it.
    pub fn checked_window_size(&self, cr: &cairo::Context) -> Result<(u16, u16)> {
        let (width, height) = self.window_size(cr);
        debug!("window width: {width}, height: {height}");
        if width == 0 || height == 0 {
            bail!(
                "the dialog would have no size: the scale, a spacing or a width might not be valid"
            );
        }
        if width > MAX_SIZE || height > MAX_SIZE {
            bail!(
                "the dialog would be larger than {0}x{0} pixels: the label might be too long",
                MAX_SIZE
            );
        }
        Ok((width, height))
    }

    pub fn set_keyboard(&self, keyboard: &Keyboard) {
        if matches!(self.indicator, Some(Indicator::Strings(..))) {
            let direction = self
                .config_direction
                .unwrap_or_else(|| keyboard.get_direction());
            debug!("keyboard direction: {direction:?}");
            self.pango_context.set_base_dir(direction);
        }
    }

    /// Paints the background on everything, with the frame when the window has no other.
    fn paint_background(&self, cr: &cairo::Context) {
        // TODO can I preserve antialiasing without clearing the image first?
        cr.set_operator(cairo::Operator::Source);
        if self.framed || (self.radius <= 0.0 && self.border_width <= 0.0) {
            cr.set_source(&self.background).unwrap();
            cr.paint().unwrap();
            cr.set_operator(cairo::Operator::Over);
            return;
        }
        // Nothing is outside the corners.
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.paint().unwrap();
        // The frame is around everything which is painted on, and the dialog can be in the
        // middle of something larger.
        let (surface_width, surface_height) =
            self.surface_size.unwrap_or_else(|| self.window_size(cr));
        let (x, y) = cr.device_to_user(0.0, 0.0).expect("cairo device_to_user");
        let (width, height) = cr
            .device_to_user_distance(f64::from(surface_width), f64::from(surface_height))
            .expect("cairo device_to_user_distance");
        // The border is inside the edge, and half of a stroke is on each side of its path.
        let inset = self.border_width / 2.0;
        Button::rounded_rectangle(
            cr,
            (self.radius - inset).max(0.0),
            (self.radius - inset).max(0.0),
            x + inset,
            y + inset,
            width - self.border_width,
            height - self.border_width,
        );
        cr.set_source(&self.background).unwrap();
        cr.fill_preserve().unwrap();
        cr.set_operator(cairo::Operator::Over);
        if self.border_width > 0.0 {
            cr.set_source(&self.border).unwrap();
            cr.set_line_width(self.border_width);
            cr.stroke().unwrap();
        } else {
            cr.new_path();
        }
    }

    pub fn init(&self, cr: &cairo::Context) {
        debug!("dialog init");
        self.paint_background(cr);
        debug!("dialog first paint");
        self.paint(cr);
        debug!("dialog first paint completed");
    }

    fn paint(&self, cr: &cairo::Context) {
        trace!("paint");
        for l in &self.labels {
            l.paint(cr);
        }
        if let Some(indicator) = &self.indicator {
            indicator.paint(cr);
        }
        for b in &self.buttons {
            b.paint(cr);
        }
    }

    pub fn init_events(&mut self) {
        if let Some(indicator) = &mut self.indicator {
            indicator.init_timeouts();
        }
        self.input_timeout = Some(Box::pin(sleep(
            self.input_timeout_duration
                .unwrap_or_else(|| Duration::from_secs(0)),
        )));
    }

    pub async fn handle_events(&mut self) -> Action {
        let Self {
            indicator,
            input_timeout,
            input_timeout_duration,
            ..
        } = self;
        tokio::select! {
            () = input_timeout.as_mut().unwrap(), if input_timeout_duration.is_some() => {
                info!("input timeout");
                Action::Cancel
            }
            () = async {
                match indicator {
                    Some(indicator) => indicator.handle_events().await,
                    None => std::future::pending().await,
                }
            } => {
                Action::Nothing
            }
            else => std::future::pending().await
        }
    }

    pub fn handle_motion(&mut self, x: f64, y: f64, backend: &mut impl Backend) -> Result<()> {
        let mut found = false;
        for b in &mut self.buttons {
            if found {
                b.set_hover(false);
            } else if b.is_inside(x, y) {
                b.set_hover(self.button_pressed == b.pressed);
                found = true;
            } else {
                b.set_hover(false);
            }
        }
        if let Some(indicator) = &mut self.indicator {
            let hover = !found && indicator.is_inside(x, y);
            indicator.set_hover(hover, backend)?;
        }
        Ok(())
    }

    pub fn handle_leave(&mut self, backend: &mut impl Backend) -> Result<()> {
        for b in &mut self.buttons {
            b.set_hover(false);
        }
        if let Some(indicator) = &mut self.indicator {
            indicator.set_hover(false, backend)?;
        }
        Ok(())
    }

    pub fn cairo_context_changed(&mut self, cr: &cairo::Context) {
        for l in &mut self.labels {
            l.cairo_context_changed(cr);
        }
        for b in &mut self.buttons {
            b.label.cairo_context_changed(cr);
        }
    }

    pub fn resize(&mut self, cr: &cairo::Context, width: u16, height: u16, surface_cleared: bool) {
        self.surface_size = Some((width, height));
        // TODO put to clear()
        if surface_cleared {
            // clear the whole buffer
            self.paint_background(cr);
        } else {
            // use the translation matrix for the previous window size to clear the previously used
            // area
            // TODO
            cr.set_operator(cairo::Operator::Source);
            cr.set_source(&self.background).unwrap();
            cr.rectangle(-1.0, -1.0, self.width + 2.0, self.height + 2.0);
            cr.fill().unwrap();
            cr.set_operator(cairo::Operator::Over);
        }

        let mut m = cr.matrix();

        let (dialog_width, dialog_height) = self.window_size(cr);
        if width > dialog_width {
            // floor to pixels
            m.set_x0(f64::from((width - dialog_width) / 2));
        } else {
            m.set_x0(0.0);
        }
        if height > dialog_height {
            // floor to pixels
            m.set_y0(f64::from((height - dialog_height) / 2));
        } else {
            m.set_y0(0.0);
        }

        cr.set_matrix(m);

        self.cairo_context_changed(cr);

        self.paint(cr);
    }

    pub fn handle_button_press(
        &mut self,
        button: PointerButton,
        x: f64,
        y: f64,
        isrelease: bool,
        backend: &mut impl Backend,
    ) -> Result<Action> {
        if let Some(timeout) = self.input_timeout_duration {
            self.input_timeout
                .as_mut()
                .unwrap()
                .as_mut()
                .reset(Instant::now().checked_add(timeout).unwrap());
        }

        let action = match (button, isrelease) {
            (PointerButton::Middle, false) => {
                self.mouse_middle_pressed = true;
                Action::Nothing
            }
            (PointerButton::Middle, true) if self.mouse_middle_pressed => {
                self.mouse_middle_pressed = false;
                let inside = x >= 0.0 && x < self.width && y >= 0.0 && y < self.height;
                // Without an indicator there is nothing to paste into.
                if inside && self.indicator.is_some() {
                    Action::PastePrimary
                } else {
                    Action::Nothing
                }
            }
            (PointerButton::Left, _) => self.handle_mouse_left_button_press(x, y, isrelease),
            _ => {
                trace!("unknown button action: {button:?}, isrelease: {isrelease}");
                Action::Nothing
            }
        };

        match action {
            Action::Ok => return Ok(Action::Ok),
            Action::Cancel => return Ok(Action::Cancel),
            Action::PastePrimary => {
                backend.paste_primary()?;
            }
            Action::PasteClipboard => {
                backend.paste_clipboard()?;
            }
            Action::PlainText => {
                if let Some(indicator) = &mut self.indicator {
                    indicator.toggle_plaintext();
                    self.buttons[3].toggle();
                }
            }
            Action::Nothing => {}
        }

        Ok(Action::Nothing)
    }

    // Return true iff dialog should be repainted
    fn handle_mouse_left_button_press(&mut self, x: f64, y: f64, release: bool) -> Action {
        if release {
            self.button_pressed = false;
            // The only button of a notification closes it.
            let actions: &[Action] = if self.prompt == Prompt::Notify {
                &[Action::Cancel]
            } else {
                &Components::ACTIONS
            };
            for (i, b) in self.buttons.iter_mut().enumerate() {
                if b.pressed {
                    b.set_pressed(false);
                    if b.is_inside(x, y) {
                        trace!("release inside button {i}");
                        return actions[i];
                    }
                    return Action::Nothing;
                }
            }
        } else {
            let inside = self
                .indicator
                .as_mut()
                .is_some_and(|indicator| indicator.set_cursor(x, y));
            if inside {
                return Action::Nothing;
            }
            for (i, b) in self.buttons.iter_mut().enumerate() {
                if b.is_inside(x, y) {
                    trace!("inside button {i}");
                    b.set_pressed(true);
                    self.button_pressed = true;
                    return Action::Nothing;
                }
            }
        }
        Action::Nothing
    }

    fn get_secure_utf8_do(keyboard: &Keyboard, key_press: Keycode, composed: bool) -> SecBuf<u8> {
        // Like snprintf, these return the length of the whole string without the terminating
        // NUL, and truncate the output if it and the NUL do not fit in the buffer.
        let get_utf8 = |buf: &mut [u8]| {
            if composed {
                keyboard
                    .compose
                    .as_ref()
                    .unwrap()
                    .compose_state_get_utf8(buf)
            } else {
                keyboard.key_get_utf8(key_press, buf)
            }
        };
        let mut buf = SecBuf::new(vec![0; 60]);
        let mut len = get_utf8(buf.buf.unsecure_mut());
        if len >= buf.buf.unsecure().len() {
            buf = SecBuf::new(vec![0; len + 1]);
            len = get_utf8(buf.buf.unsecure_mut());
        }
        buf.len = len.min(buf.buf.unsecure().len() - 1);
        buf
    }

    pub fn handle_key_press(&mut self, key: Keycode, backend: &mut impl Backend) -> Result<Action> {
        if let Some(timeout) = self.input_timeout_duration {
            self.input_timeout
                .as_mut()
                .unwrap()
                .as_mut()
                .reset(Instant::now().checked_add(timeout).unwrap());
        }

        let keyboard = backend.keyboard();
        let mut key_sym = keyboard.key_get_one_sym(key);
        if self.debug {
            debug!("key: {key:#x}, key_sym {key_sym:#x}");
        }

        let Some(indicator) = &mut self.indicator else {
            // Nothing is typed in. A notification must not go away by a key which was meant
            // for another window, so only Escape closes it.
            return Ok(match key_sym {
                keysyms::XKB_KEY_Return | keysyms::XKB_KEY_KP_Enter
                    if self.prompt == Prompt::Confirm =>
                {
                    Action::Ok
                }
                keysyms::XKB_KEY_Escape => Action::Cancel,
                _ => Action::Nothing,
            });
        };

        let mut composed = false;
        if let Some(ref compose) = keyboard.compose {
            if compose.state_feed(key_sym) == xkb_compose_feed_result::XKB_COMPOSE_FEED_ACCEPTED {
                match compose.state_get_status() {
                    xkb_compose_status::XKB_COMPOSE_NOTHING => {}
                    xkb_compose_status::XKB_COMPOSE_COMPOSING => {
                        return Ok(Action::Nothing);
                    }
                    xkb_compose_status::XKB_COMPOSE_COMPOSED => {
                        key_sym = compose.state_get_one_sym();
                        composed = true;
                    }
                    xkb_compose_status::XKB_COMPOSE_CANCELLED => {
                        compose.state_reset();
                        return Ok(Action::Nothing);
                    }
                    _ => unreachable!(),
                }
            }
        }

        let ctrl = keyboard.key_has_ctrl(key);
        let shift = keyboard.mod_name_is_active(
            keyboard::names::XKB_MOD_NAME_SHIFT,
            keyboard::xkb_state_component::XKB_STATE_MODS_EFFECTIVE,
        );
        // The shortcuts with a letter have to work in the layouts which do not have the letter.
        if ctrl && !composed {
            key_sym = keyboard.key_get_shortcut_sym(key);
        }

        let mut matched = true;
        let mut action = Action::Nothing;
        match key_sym {
            keysyms::XKB_KEY_Return | keysyms::XKB_KEY_KP_Enter => {
                action = Action::Ok;
            }
            keysyms::XKB_KEY_j | keysyms::XKB_KEY_m if ctrl => {
                action = Action::Ok;
            }
            keysyms::XKB_KEY_Escape => {
                action = Action::Cancel;
            }
            keysyms::XKB_KEY_BackSpace => indicator.pass_delete(ctrl),
            keysyms::XKB_KEY_Delete | keysyms::XKB_KEY_KP_Delete => {
                indicator.pass_delete_forward(ctrl);
            }
            keysyms::XKB_KEY_h if ctrl => indicator.pass_delete(false),
            keysyms::XKB_KEY_u if ctrl => indicator.pass_clear(),
            keysyms::XKB_KEY_v if ctrl => {
                backend.paste_clipboard()?;
            }
            keysyms::XKB_KEY_Left | keysyms::XKB_KEY_KP_Left => {
                indicator.move_visually(indicator::Direction::Left, ctrl);
            }
            keysyms::XKB_KEY_Right | keysyms::XKB_KEY_KP_Right => {
                indicator.move_visually(indicator::Direction::Right, ctrl);
            }
            keysyms::XKB_KEY_Insert if shift => {
                backend.paste_primary()?;
            }
            _ => {
                matched = false;
            }
        }
        key_sym.zeroize();
        if matched {
            return Ok(action);
        }
        if ctrl {
            // Not a shortcut we have. The key must not type anything either: a layout without
            // Latin letters would give its own letter instead of a control character.
            return Ok(Action::Nothing);
        }

        let buf = Self::get_secure_utf8_do(backend.keyboard(), key, composed);
        let s = unsafe { std::str::from_utf8_unchecked(buf.unsecure()) };
        // Keys without a binding above, like Tab, translate to ASCII control characters. Those
        // are not meant to be typed into the passphrase.
        if !s.is_empty() && !s.chars().any(char::is_control) {
            indicator.pass_insert(s, false);
        }
        Ok(Action::Nothing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_from_hint() {
        let prompt = |hint: &str| Prompt::from_hint(Some(OsStr::new(hint)));
        assert_eq!(Prompt::from_hint(None), Prompt::Entry);
        assert_eq!(prompt(""), Prompt::Entry);
        assert_eq!(prompt("confirm"), Prompt::Confirm);
        assert_eq!(prompt("Confirm"), Prompt::Confirm);
        assert_eq!(prompt("none"), Prompt::Notify);
        assert_eq!(prompt("NONE"), Prompt::Notify);
        // What a later OpenSSH might add.
        assert_eq!(prompt("something"), Prompt::Entry);
    }
}
