use std::cmp::{max, min, Ordering};
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::time::Duration;

use log::{debug, log_enabled, trace, warn};
use pango::glib::translate::ToGlibPtr as _;
use pango::prelude::FontExt as _;
use rand::seq::SliceRandom as _;
use tokio::time::{sleep, Instant, Sleep};

use super::Pattern;
use crate::backend::Backend;
use crate::bail;
use crate::config;
use crate::errors::Result;
use crate::secret::{Passphrase, SecBuf};

mod ffi {
    #![allow(non_upper_case_globals)]
    #![allow(non_camel_case_types)]
    #![allow(non_snake_case)]
    #![allow(dead_code)]
    #![allow(deref_nullptr)]
    #![allow(clippy::all, clippy::pedantic)]

    include!(concat!(
        env!("XASKPASS_BUILD_HEADER_DIR"),
        "/pango_sys_fixes.rs"
    ));
}

/// How long the indicator shows that input was rejected.
const REJECTED_DURATION: Duration = Duration::from_millis(500);

pub enum Direction {
    Left,
    Right,
}

impl From<Direction> for i32 {
    fn from(dir: Direction) -> i32 {
        if let Direction::Left = dir {
            -1
        } else {
            1
        }
    }
}

#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct Base {
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) width: f64,
    pub(super) height: f64,
    border_width: f64,
    has_focus: bool,
    foreground: Pattern,
    background: Pattern,
    border_pattern: Pattern,
    border_pattern_focused: Pattern,
    border_pattern_rejected: Pattern,
    /// None when Caps Lock is not warned about.
    caps_lock_pattern: Option<Pattern>,
    caps_lock: bool,
    indicator_pattern: Pattern,
    dirty: bool,
    dirty_blink: bool,
    blink_enabled: bool,
    cursor_visible: bool,
    show_selection_do: bool,
    rejected: bool,
    blink_timeout: Pin<Box<Sleep>>,
    show_selection_timeout: Pin<Box<Sleep>>,
    rejected_timeout: Pin<Box<Sleep>>,
    pub pass: SecBuf<char>,
}

impl Base {
    pub fn new(config: config::IndicatorCommon, height: f64) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height,
            border_width: config.border_width,
            foreground: config.foreground.into(),
            background: Pattern::get_pattern(
                height - config.border_width,
                config.background,
                config.background_stop,
            ),
            border_pattern: config.border_color.into(),
            border_pattern_focused: config.border_color_focused.into(),
            border_pattern_rejected: config.border_color_rejected.into(),
            caps_lock_pattern: config.caps_lock_color.map(Into::into),
            caps_lock: false,
            indicator_pattern: Pattern::get_pattern(
                height - config.border_width,
                config.indicator_color,
                config.indicator_color_stop,
            ),
            has_focus: false,
            dirty: false,
            dirty_blink: false,
            cursor_visible: true,
            blink_enabled: config.blink,
            show_selection_do: false,
            rejected: false,
            blink_timeout: Box::pin(sleep(Duration::from_millis(800))),
            show_selection_timeout: Box::pin(sleep(Duration::from_millis(0))),
            rejected_timeout: Box::pin(sleep(Duration::from_millis(0))),
            pass: SecBuf::new(vec!['X'; 512]),
        }
    }

    pub fn dirty(&self) -> bool {
        self.dirty || self.dirty_blink
    }

    /// An indicator without a size shows nothing: that is how the settings hide it.
    fn is_hidden(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    pub fn pass_delete(&mut self) {
        self.key_pressed();
        if self.pass.len > 0 {
            self.pass.len -= 1;
            self.dirty = true;
        }
    }

    pub fn into_pass(self) -> Passphrase {
        Passphrase(self.pass)
    }

    pub fn pass_clear(&mut self) {
        self.key_pressed();
        if self.pass.len != 0 {
            self.pass.len = 0;
            self.dirty = true;
        }
    }

    pub fn pass_insert(&mut self, s: &str, pasted: bool) {
        self.key_pressed();
        if !self.pass_fits(s.chars().count()) {
            return;
        }
        let mut inserted = false;
        for c in s.chars() {
            inserted |= self.pass.push(c);
        }
        if inserted {
            if pasted {
                self.show_selection();
            }
            self.dirty = true;
        }
    }

    /// Tells if `count` more characters fit in the passphrase. If they do not, the input must
    /// not be used even partly, and the user is shown that it was rejected. A passphrase which
    /// got cut without a notice would only be found out as a wrong one.
    fn pass_fits(&mut self, count: usize) -> bool {
        if count <= self.pass.capacity() - self.pass.len {
            return true;
        }
        warn!(
            "input rejected: the passphrase cannot have more than {} characters",
            self.pass.capacity()
        );
        self.rejected = true;
        self.rejected_timeout
            .as_mut()
            .reset(Instant::now().checked_add(REJECTED_DURATION).unwrap());
        self.dirty = true;
        false
    }

    pub fn on_rejected_timeout(&mut self) {
        assert!(self.rejected);
        self.rejected = false;
        self.dirty = true;
    }

    pub fn set_caps_lock(&mut self, caps_lock: bool) {
        if self.caps_lock != caps_lock {
            self.caps_lock = caps_lock;
            self.dirty |= self.caps_lock_pattern.is_some();
        }
    }

    /// The color which warns about Caps Lock, when there is something to warn about: the keys
    /// come here and they type capital letters.
    fn caps_lock_warning(&self) -> Option<&Pattern> {
        self.caps_lock_pattern
            .as_ref()
            .filter(|_| self.caps_lock && self.has_focus)
    }

    fn current_border(&self) -> &Pattern {
        if self.rejected {
            &self.border_pattern_rejected
        } else if let Some(warning) = self.caps_lock_warning() {
            warning
        } else if self.has_focus {
            &self.border_pattern_focused
        } else {
            &self.border_pattern
        }
    }

    pub fn init_timeouts(&mut self) {
        if self.blink_do() {
            self.reset_blink();
        }
    }

    pub async fn handle_events(&mut self) {
        tokio::select! {
            () = &mut self.blink_timeout, if self.blink_do() => {
                self.on_blink_timeout();
            }
            () = &mut self.show_selection_timeout, if self.show_selection_do => {
                self.on_show_selection_timeout();
            }
            () = &mut self.rejected_timeout, if self.rejected => {
                self.on_rejected_timeout();
            }
            else => std::future::pending().await
        }
    }

    pub fn set_painted(&mut self) {
        self.dirty = false;
        self.dirty_blink = false;
    }

    fn clear(&self, cr: &cairo::Context, background: &super::Pattern) {
        // offset by one to clear antialiasing too
        cr.rectangle(
            self.x - 1.0,
            self.y - 1.0,
            self.width + 2.0,
            self.height + 2.0,
        );
        cr.save().unwrap();
        cr.set_operator(cairo::Operator::Source);
        cr.set_source(background).unwrap();
        cr.fill().unwrap();
        cr.restore().unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn blink(
        &self,
        cr: &cairo::Context,
        height: f64,
        x: f64,
        y: f64,
        bg: Option<&Pattern>,
        sharp: bool,
        width: f64,
    ) {
        cr.save().unwrap();

        cr.translate(self.x, self.y);

        if self.has_focus && self.cursor_visible {
            cr.set_source(&self.foreground).unwrap();
            if sharp {
                cr.move_to(x.floor() + 0.5, y.round());
            } else {
                cr.move_to(x, y);
            }
            cr.rel_line_to(0.0, height);
            cr.set_line_width(width);
            cr.stroke().unwrap();
        } else {
            cr.rectangle(x - 1.0, y - 1.0, 3.0, height + 2.0);
            cr.set_operator(cairo::Operator::Source);
            cr.set_source(bg.unwrap_or(&self.background)).unwrap();
            cr.fill().unwrap();
        }

        cr.restore().unwrap();
    }

    pub fn on_show_selection_timeout(&mut self) {
        assert!(self.show_selection_do);
        self.show_selection_do = false;
        self.dirty = true;
    }

    fn show_selection(&mut self) {
        self.show_selection_do = true;
        self.show_selection_timeout.as_mut().reset(
            Instant::now()
                .checked_add(Duration::from_millis(200))
                .unwrap(),
        );
        self.dirty = true;
    }

    pub fn key_pressed(&mut self) {
        if self.blink_enabled {
            if !self.cursor_visible {
                self.dirty_blink = true;
            }
            self.cursor_visible = true;
            self.reset_blink();
        }
    }

    pub fn set_focused(&mut self, is_focused: bool) {
        self.dirty = self.dirty || is_focused != self.has_focus;
        self.has_focus = is_focused;
        if self.blink_enabled {
            self.cursor_visible = is_focused;
            if is_focused {
                self.reset_blink();
            }
        }
    }

    pub fn blink_do(&self) -> bool {
        self.has_focus && self.blink_enabled
    }

    pub fn on_blink_timeout(&mut self) {
        trace!("blink timeout");
        self.cursor_visible = !self.cursor_visible;
        self.dirty_blink = true;
        self.reset_blink();
    }

    fn reset_blink(&mut self) {
        let duration = if self.cursor_visible {
            Duration::from_millis(800)
        } else {
            Duration::from_millis(400)
        };
        self.blink_timeout
            .as_mut()
            .reset(Instant::now().checked_add(duration).unwrap());
    }
}

#[derive(Debug)]
pub struct Circle {
    pub base: Base,
    indicator_count: u32,
    inner_radius: f64,
    spacing_angle: f64,
    light_up: bool,
    rotate: bool,
    frame_increment: f64,
    frame_increment_start: f64,
    frame_increment_gain: f64,
    angle: f64,
    animation_distance: f64,
    rotation: f64,
    lock_color: Pattern,
    oldlen: usize,
    old_timestamp: Option<Instant>,
    paint_pending: bool,
}

impl Deref for Circle {
    type Target = Base;

    fn deref(&self) -> &Self::Target {
        &self.base
    }
}

impl DerefMut for Circle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.base
    }
}

impl Circle {
    pub fn new(
        config: config::IndicatorCommon,
        circle: config::IndicatorCircle,
        text_height: f64,
    ) -> Result<Self> {
        // With these the rotation would never get to its end, and the dialog would be painted
        // again and again for as long as it is open.
        if circle.rotate {
            if circle.indicator_count == 0 {
                bail!("invalid indicator_count 0: it has to be at least 1");
            }
            let (start, gain) = (circle.rotation_speed_start, circle.rotation_speed_gain);
            if start.is_nan() || start <= 0.0 {
                bail!("invalid rotation_speed_start {start}: it has to be more than 0");
            }
            if gain.is_nan() || gain < 1.0 {
                bail!("invalid rotation_speed_gain {gain}: it has to be at least 1");
            }
        }
        let diameter = circle
            .diameter
            .unwrap_or_else(|| (text_height * 3.0).round());
        let inner_radius =
            (diameter / 2.0 - circle.indicator_width.unwrap_or(diameter / 4.0)).max(0.0);
        let diameter = diameter + config.border_width * 2.0;

        let base = Base {
            width: diameter,
            cursor_visible: config.blink,
            ..Base::new(config, diameter)
        };

        let indicator_count = circle.indicator_count;
        let spacing_angle = circle
            .spacing_angle
            .min(2.0 * std::f64::consts::PI / f64::from(indicator_count));
        let frame_increment_start = circle.rotation_speed_start;
        Ok(Self {
            base,
            indicator_count,
            inner_radius,
            spacing_angle,
            light_up: circle.light_up,
            rotate: circle.rotate,
            lock_color: circle.lock_color.into(),
            frame_increment: frame_increment_start,
            frame_increment_start,
            frame_increment_gain: circle.rotation_speed_gain,
            angle: 2.0 * std::f64::consts::PI / f64::from(indicator_count),
            animation_distance: 0.0,
            rotation: 0.0,
            oldlen: 0,
            old_timestamp: None,
            paint_pending: false,
        })
    }

    pub fn pass_delete(&mut self) {
        self.base.pass_delete();
        if self.rotate {
            self.init_rotation();
        }
    }

    pub fn pass_clear(&mut self) {
        self.base.pass_clear();
        if self.rotate {
            self.init_rotation();
        }
    }

    pub fn pass_insert(&mut self, s: &str, pasted: bool) {
        self.base.pass_insert(s, pasted);
        if self.rotate {
            self.init_rotation();
        }
    }

    fn init_rotation(&mut self) {
        const FULL_ROUND: f64 = 2.0 * std::f64::consts::PI;
        trace!("run animation");
        self.rotation %= FULL_ROUND;
        self.animation_distance +=
            f64::from(i32::try_from(self.pass.len).unwrap() - i32::try_from(self.oldlen).unwrap())
                * (self.angle / f64::from(self.indicator_count));
        self.oldlen = self.pass.len;
        if self.animation_distance.abs() > 2.0 * FULL_ROUND {
            self.animation_distance %= FULL_ROUND;
            if self.animation_distance > 0.0 {
                self.animation_distance += FULL_ROUND;
            } else {
                self.animation_distance -= FULL_ROUND;
            }
        }
        if !self.paint_pending && self.animation_distance != 0.0 {
            self.animate_frame();
        }
    }

    pub fn set_next_frame(&mut self) {
        trace!("set_next_frame");
        assert!(!self.dirty && !self.dirty_blink);
        if self.animation_distance == 0.0 {
            trace!("not animating");
            return;
        }
        self.animate_frame();
    }

    fn animate_frame(&mut self) {
        assert!(!self.paint_pending);
        self.paint_pending = true;
        let mut animation_running = true;
        if self.animation_distance > 0.0 {
            self.rotation += self.frame_increment.min(self.animation_distance);
            self.animation_distance -= self.frame_increment;
            if self.animation_distance <= 0.0 {
                animation_running = false;
            }
            trace!(
                "animation_distance {}, rotation {}",
                self.animation_distance,
                self.rotation
            );
        } else {
            self.rotation -= self.frame_increment.min(-self.animation_distance);
            self.animation_distance += self.frame_increment;
            if self.animation_distance >= 0.0 {
                animation_running = false;
            }
        }

        if animation_running {
            self.frame_increment *= self.frame_increment_gain;
        } else {
            self.frame_increment = self.frame_increment_start;
            self.animation_distance = 0.0;
        }

        self.dirty = true;
        if log_enabled!(log::Level::Debug) {
            self.old_timestamp = Some(Instant::now());
        }
    }

    fn blink(&self, cr: &cairo::Context) {
        let height = (self.height / 3.0).round();
        self.base.blink(
            cr,
            height,
            self.width / 2.0,
            (self.height - height) / 2.0,
            Some(&self.lock_color),
            false,
            1.0,
        );
    }

    pub fn set_painted(&mut self) {
        trace!("set_painted paint_pending {:?}", self.paint_pending,);
        self.paint_pending = false;
        self.base.set_painted();
    }

    // TODO
    pub fn repaint(&self, cr: &cairo::Context, background: &super::Pattern) {
        if self.is_hidden() {
            return;
        }
        if self.dirty {
            trace!("indicator dirty");
            self.clear(cr, background);
            self.paint(cr);
        } else if self.dirty_blink {
            trace!("dirty blink");
            self.blink(cr);
        }
    }

    pub fn paint(&self, cr: &cairo::Context) {
        if self.is_hidden() {
            return;
        }
        cr.save().unwrap();

        // calculate coordinates and dimensions inside the borders:
        let x = self.x + self.border_width;
        let y = self.y + self.border_width;
        cr.translate(x, y);
        let diameter = self.width - 2.0 * self.border_width;

        let middle = (diameter / 2.0, diameter / 2.0);
        let stroke_radius = diameter / 2.0 + self.border_width / 2.0;

        // draw the lock icon
        let lock_width = diameter / 5.0;
        cr.save().unwrap();
        cr.translate(
            (diameter - lock_width) / 2.0,
            (diameter - lock_width * 2.0) / 2.0,
        );
        cr.new_path();
        cr.arc(
            lock_width / 2.0,
            lock_width / 2.0,
            lock_width / 2.0,
            0.0,
            2.0 * std::f64::consts::PI,
        );
        cr.move_to(lock_width / 2.0, 0.0);
        cr.line_to(lock_width, lock_width * 2.0);
        cr.line_to(0.0, lock_width * 2.0);
        cr.close_path();
        cr.set_source(&self.lock_color).unwrap();
        cr.fill().unwrap();
        cr.restore().unwrap();

        // draw the indicators
        cr.new_path();
        cr.arc(
            middle.0,
            middle.1,
            self.width / 2.0,
            0.0,
            2.0 * std::f64::consts::PI,
        );

        cr.new_sub_path();
        cr.arc(
            middle.0,
            middle.1,
            self.inner_radius - self.border_width / 2.0,
            0.0,
            2.0 * std::f64::consts::PI,
        );
        cr.set_fill_rule(cairo::FillRule::EvenOdd);
        cr.clip();

        cr.set_line_width(self.border_width);
        for ix in 0..self.indicator_count {
            let is_lid = self.light_up
                && self.pass.len > 0
                && (self.show_selection_do
                    || (i64::try_from(self.pass.len).unwrap() - 1)
                        % i64::from(self.indicator_count)
                        == i64::from(if self.rotate {
                            self.indicator_count - 1 - ix
                        } else {
                            ix
                        }));

            let rotation = self.rotation % (2.0 * std::f64::consts::PI);
            let from_angle = self.angle * (f64::from(ix) - 1.0) + rotation;
            let to_angle = self.angle * f64::from(ix) - self.spacing_angle + rotation;

            cr.new_path();
            cr.arc(middle.0, middle.1, stroke_radius, from_angle, to_angle);
            cr.line_to(middle.0, middle.1);
            cr.close_path();
            let pat = if is_lid {
                &self.indicator_pattern
            } else {
                &self.background
            };
            cr.set_source(pat).unwrap();
            cr.fill_preserve().unwrap();
            let bfg = self.current_border();
            cr.set_source(bfg).unwrap();
            cr.stroke().unwrap();

            cr.new_path();
            cr.arc(middle.0, middle.1, self.inner_radius, from_angle, to_angle);
            cr.set_source(bfg).unwrap();
            cr.stroke().unwrap();
        }

        cr.restore().unwrap();

        if self.has_focus && self.cursor_visible {
            self.blink(cr);
        }
    }
}

#[derive(Debug)]
struct Element {
    x: f64,
    y: f64,
}

#[derive(Debug)]
pub struct Classic {
    max_count: u16,
    min_count: u16,
    // includes the border width
    element_width: f64,
    element_height: f64,
    horizontal_spacing: f64,
    radius_x: f64,
    radius_y: f64,
    indicators: Vec<Element>,
    pub base: Base,
}

impl Deref for Classic {
    type Target = Base;

    fn deref(&self) -> &Self::Target {
        &self.base
    }
}

impl DerefMut for Classic {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.base
    }
}

impl Classic {
    pub fn new(
        config: config::IndicatorCommon,
        classic: config::IndicatorClassic,
        text_height: f64,
    ) -> Self {
        let border_width = config.border_width;
        let element_height = classic
            .element_height
            .unwrap_or(text_height.ceil() + 2.0 * border_width);
        let height = element_height;
        let base = Base {
            height,
            cursor_visible: false,
            blink_enabled: false,
            ..Base::new(config, height)
        };

        Self {
            base,
            max_count: classic.max_count,
            min_count: classic.min_count,
            element_width: classic
                .element_width
                .unwrap_or(text_height.round() * 2.0 + 2.0 * border_width),
            element_height,
            radius_x: classic.radius_x,
            radius_y: classic.radius_y,
            horizontal_spacing: classic
                .horizontal_spacing
                .unwrap_or_else(|| (text_height / 3.0).round()),
            indicators: Vec::new(),
        }
    }

    pub fn for_width(&mut self, for_width: f64) {
        let indicator_count = min(
            max(
                ((for_width + self.horizontal_spacing)
                    / (self.element_width + self.horizontal_spacing))
                    .round() as u16,
                self.min_count,
            ),
            self.max_count,
        );
        self.width = f64::from(indicator_count) * (self.element_width + self.horizontal_spacing)
            - self.horizontal_spacing;

        let mut x = 0.0;
        for _ in 0..indicator_count {
            let e = Element { x, y: 0.0 };
            self.indicators.push(e);
            x += self.element_width + self.horizontal_spacing;
        }
    }

    /// Makes the indicator `width` wide when it does not have fewer squares than fit into it:
    /// they are then made a little wider so that nothing is left over. Returns whether there
    /// is no room left beside the squares. Otherwise the indicator has the width of the
    /// squares it has.
    pub fn fill_width(&mut self, width: f64) -> bool {
        let fit = ((width + self.horizontal_spacing)
            / (self.element_width + self.horizontal_spacing))
            .floor()
            .max(0.0);
        let count = min(max(fit as u16, self.min_count), self.max_count);
        let fills = count > 0 && fit <= f64::from(count);
        let mut left_over = 0.0;
        // With more squares than fit they are wider than `width` as they are.
        if fills && fit == f64::from(count) {
            let squares = width - f64::from(count - 1) * self.horizontal_spacing;
            // Whole pixels so that the lines stay sharp. The rest goes between the squares.
            self.element_width = (squares / f64::from(count)).floor();
            left_over = squares - f64::from(count) * self.element_width;
        }

        self.indicators.clear();
        self.width = 0.0;
        let mut x = 0.0;
        for _ in 0..count {
            self.indicators.push(Element { x, y: 0.0 });
            self.width = x + self.element_width;
            x = self.width + self.horizontal_spacing;
            if left_over >= 1.0 {
                x += 1.0;
                left_over -= 1.0;
            }
        }
        fills
    }

    // TODO
    pub fn repaint(&self, cr: &cairo::Context, background: &super::Pattern) {
        if self.dirty && !self.is_hidden() {
            trace!("indicator dirty");
            self.clear(cr, background);
            self.paint(cr);
        }
    }

    pub fn paint(&self, cr: &cairo::Context) {
        trace!("paint start");
        if self.is_hidden() {
            return;
        }
        cr.save().unwrap();
        cr.translate(self.x, self.y);
        cr.set_line_width(self.border_width);
        for (ix, i) in self.indicators.iter().enumerate() {
            let is_lid = self.pass.len > 0
                && (self.show_selection_do || (self.pass.len - 1) % self.indicators.len() == ix);
            super::Button::rounded_rectangle(
                cr,
                self.radius_x,
                self.radius_y,
                i.x + self.border_width / 2.0,
                i.y + self.border_width / 2.0,
                self.element_width - self.border_width,
                self.element_height - self.border_width,
            );
            let bg = if is_lid {
                &self.indicator_pattern
            } else {
                &self.background
            };
            cr.set_source(bg).unwrap();
            cr.fill_preserve().unwrap();
            cr.set_source(self.current_border()).unwrap();
            cr.stroke().unwrap();
        }
        cr.restore().unwrap();
        trace!("paint end");
    }
}

#[derive(Debug)]
enum StringType {
    Disco(Disco),
    Custom(Custom),
    Asterisk(Asterisk),
}

impl StringType {
    pub fn use_cursor(&self) -> bool {
        match self {
            Self::Disco(..) | Self::Custom(..) => false,
            // An empty asterisk shows nothing to move a cursor in.
            Self::Asterisk(asterisk) => !asterisk.characters.is_empty(),
        }
    }

    pub fn for_width(&mut self, layout: &pango::Layout, for_width: f64) -> i32 {
        match self {
            Self::Disco(disco) => disco.for_width(layout, for_width),
            Self::Custom(custom) => custom.width,
            Self::Asterisk(asterisk) => asterisk.for_width(layout, for_width),
        }
    }

    /// Makes the text `width` wide, or as wide as it has to be when that is more.
    pub fn fill_width(&mut self, layout: &pango::Layout, width: f64) -> i32 {
        let needed = self.for_width(layout, width);
        let width = needed.max(width as i32);
        layout.set_width(width * pango::SCALE);
        width
    }

    pub fn set_text(&mut self, layout: &pango::Layout, pass: &SecBuf<char>, show_paste: bool) {
        match self {
            Self::Disco(disco) => disco.set_text(layout, pass, show_paste),
            Self::Custom(custom) => custom.set_text(layout, pass, show_paste),
            Self::Asterisk(asterisk) => asterisk.set_text(layout, pass),
        }
    }
}

#[derive(Debug)]
pub struct Strings {
    pub base: Base,
    content: StringType,
    //paste_string: String,
    //paste_width: f64,
    radius_x: f64,
    radius_y: f64,
    vertical_spacing: f64,
    horizontal_spacing: f64,
    //text_widths: Vec<f64>,
    blink_spacing: f64,
    /// The size of the sign of Caps Lock.
    caps_lock_width: f64,
    caps_lock_height: f64,
    /// How much room there is for the sign at the end of the indicator, after the text.
    caps_lock_spacing: f64,
    layout: pango::Layout,
    show_plain: bool,
    cursor: usize,
    hover: bool,
}

impl Deref for Strings {
    type Target = Base;

    fn deref(&self) -> &Self::Target {
        &self.base
    }
}

impl DerefMut for Strings {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.base
    }
}

impl Strings {
    pub fn new(
        config: config::IndicatorCommon,
        strings_cfg: config::IndicatorStrings,
        layout: pango::Layout,
        text_height: f64,
    ) -> Self {
        let content = match strings_cfg.strings {
            config::StringType::Asterisk { asterisk } => {
                StringType::Asterisk(Asterisk::new(asterisk, &layout))
            }
            config::StringType::Disco { disco } => StringType::Disco(Disco::new(disco, &layout)),
            config::StringType::Custom { custom } => {
                StringType::Custom(Custom::new(custom, &layout))
            }
        };
        let vertical_spacing = strings_cfg
            .vertical_spacing
            .unwrap_or(text_height / 3.0)
            .round();
        let horizontal_spacing = strings_cfg
            .horizontal_spacing
            .unwrap_or(text_height / 2.0)
            .round();
        debug!(
            "strings indicator: vertical_spacing: {}, horizontal_spacing: {}, border_width: {}",
            vertical_spacing, horizontal_spacing, config.border_width
        );
        let height = text_height.ceil() + 2.0 * vertical_spacing + 2.0 * config.border_width;
        let base = Base {
            ..Base::new(config, height)
        };

        layout.set_height((text_height * f64::from(pango::SCALE)).ceil() as i32);
        layout.set_single_paragraph_mode(true);

        let blink_spacing = if content.use_cursor() { 0.0 } else { 8.0 };
        let caps_lock_height = (text_height * 0.8).round();
        Self {
            base,
            content,
            caps_lock_width: (caps_lock_height * 0.8).round(),
            caps_lock_height,
            caps_lock_spacing: 0.0,
            radius_x: strings_cfg.radius_x,
            radius_y: strings_cfg.radius_y,
            horizontal_spacing,
            vertical_spacing,
            blink_spacing,
            layout,
            show_plain: false,
            cursor: 0,
            hover: false,
        }
    }

    pub fn is_inside(&mut self, x: f64, y: f64) -> bool {
        x >= self.x + self.border_width
            && x < self.x + self.width - self.border_width
            && y >= self.y + self.border_width
            && y < self.y + self.height - self.border_width
    }

    pub fn set_hover(&mut self, hover: bool, backend: &mut impl Backend) -> Result<()> {
        if self.content.use_cursor() || self.show_plain {
            if hover && !self.hover {
                backend.set_input_cursor()?;
            } else if !hover && self.hover {
                backend.set_default_cursor()?;
            }
            self.hover = hover;
        }
        Ok(())
    }

    pub fn pass_clear(&mut self) {
        self.key_pressed();
        if self.pass.len != 0 {
            self.cursor = 0;
            self.pass.len = 0;
            self.set_text();
            self.dirty = true;
        }
    }

    pub fn pass_insert(&mut self, s: &str, pasted: bool) {
        trace!("pass insert");
        self.base.key_pressed();
        let count = s.chars().count();
        if !self.base.pass_fits(count) {
            return;
        }
        let cursor = self.cursor;
        let inserted = self.pass.insert_many(cursor, s.chars(), count);
        if inserted > 0 {
            if pasted {
                self.show_selection();
            }
            self.set_text();
            self.cursor += inserted;
            // The new characters can form a cluster with the ones after them.
            self.cursor_out_of_cluster();
            self.dirty = true;
            trace!("pass inserted");
        }
    }

    fn get_log_attrs(layout: &pango::Layout) -> &[ffi::PangoLogAttr] {
        unsafe {
            let mut n_attrs: libc::c_int = 0;
            let log_attrs = pango_sys::pango_layout_get_log_attrs_readonly(
                layout.to_glib_none().0,
                std::ptr::addr_of_mut!(n_attrs),
            );
            assert!(!log_attrs.is_null());
            std::slice::from_raw_parts(log_attrs.cast(), n_attrs.try_into().expect("n_attrs"))
        }
    }

    /// Moves a cursor which is inside a grapheme cluster of the shown password to the end of the
    /// cluster. The layout has to be up to date.
    fn cursor_out_of_cluster(&mut self) {
        if !self.show_plain {
            return;
        }
        let log_attrs = Self::get_log_attrs(&self.layout);
        while self.cursor < self.pass.len && log_attrs[self.cursor].is_cursor_position() == 0 {
            self.cursor += 1;
        }
    }

    fn move_backward_word(&self) -> usize {
        if self.cursor == 0 || !self.show_plain {
            return 0;
        }
        let log_attrs = Self::get_log_attrs(&self.layout);
        let mut cursor = self.cursor - 1;
        while cursor > 0 && log_attrs[cursor].is_word_start() == 0 {
            cursor -= 1;
        }
        cursor
    }

    fn move_forward_word(&self) -> usize {
        if self.cursor >= self.pass.len || !self.show_plain {
            return self.pass.len;
        }
        let log_attrs = Self::get_log_attrs(&self.layout);
        let mut cursor = self.cursor + 1;
        while cursor < log_attrs.len() - 1 && log_attrs[cursor].is_word_end() == 0 {
            cursor += 1;
        }
        cursor
    }

    fn move_backspace(&self) -> usize {
        if self.cursor == 0 {
            return 0;
        }
        // The layout holds the password only in plaintext mode. Otherwise its log attrs describe
        // the indicator text, which the password cursor must not index.
        if !self.show_plain {
            return self.cursor - 1;
        }
        let log_attrs = Self::get_log_attrs(&self.layout);
        if log_attrs.is_empty()
            || log_attrs[std::cmp::min(self.cursor, log_attrs.len() - 1)]
                .backspace_deletes_character()
                == 1
        {
            self.cursor - 1
        } else {
            let mut new_cursor = self.cursor - 1;
            while new_cursor > 0 && log_attrs[new_cursor].is_cursor_position() == 0 {
                new_cursor -= 1;
            }
            new_cursor
        }
    }

    /// The end of the character after the cursor, which is the whole grapheme cluster when the
    /// password is shown.
    fn move_delete(&self) -> usize {
        if self.cursor >= self.pass.len {
            return self.pass.len;
        }
        let mut new_cursor = self.cursor + 1;
        if self.show_plain {
            let log_attrs = Self::get_log_attrs(&self.layout);
            while new_cursor < self.pass.len && log_attrs[new_cursor].is_cursor_position() == 0 {
                new_cursor += 1;
            }
        }
        new_cursor
    }

    pub fn pass_delete_forward(&mut self, word: bool) {
        if !self.content.use_cursor() && !self.show_plain {
            // Without a cursor there is nothing in front of it either.
            self.pass_delete(word);
            return;
        }
        trace!("pass delete forward");
        self.base.key_pressed();
        let end = if word {
            self.move_forward_word()
        } else {
            self.move_delete()
        };
        if end == self.cursor {
            return;
        }
        assert!(end > self.cursor);
        let cursor = self.cursor;
        self.pass.delete(cursor, end - 1);
        self.dirty = true;
        self.set_text();
        // The characters around the deleted ones can now form a cluster.
        self.cursor_out_of_cluster();
    }

    pub fn pass_delete(&mut self, word: bool) {
        trace!("pass delete");
        self.base.key_pressed();
        let new_cursor = if word {
            self.move_backward_word()
        } else {
            self.move_backspace()
        };
        if new_cursor == self.cursor {
            return;
        }
        assert!(new_cursor < self.cursor);
        let old_index = self.cursor - 1;
        self.pass.delete(new_cursor, old_index);
        self.cursor = new_cursor;
        self.dirty = true;
        self.set_text();
        // The characters around the deleted ones can now form a cluster.
        self.cursor_out_of_cluster();
    }

    pub fn move_visually(&mut self, direction: Direction, word: bool) {
        if !self.content.use_cursor() && !self.show_plain {
            return;
        }
        self.key_pressed();
        let new_cursor = if word {
            let line = self.layout.line_readonly(0).unwrap();
            let text_dir = line.resolved_direction();
            if text_dir == pango::Direction::Rtl {
                match direction {
                    Direction::Right => self.move_backward_word(),
                    Direction::Left => self.move_forward_word(),
                }
            } else {
                match direction {
                    Direction::Left => self.move_backward_word(),
                    Direction::Right => self.move_forward_word(),
                }
            }
        } else {
            let new_cursor = self.layout.move_cursor_visually(
                true,
                self.cursor_bytes(self.cursor),
                0,
                direction.into(),
            );
            if new_cursor.0 == i32::MAX || new_cursor.0 == -1 {
                return;
            }
            let layout_cursor = self.layout_chars(new_cursor.0, new_cursor.1);
            if self.show_plain {
                layout_cursor
            } else {
                // Step over one password character however many characters represent it.
                match layout_cursor.cmp(&(self.cursor * self.chars_per_pass_char())) {
                    Ordering::Less => self.cursor - 1,
                    Ordering::Equal => self.cursor,
                    Ordering::Greater => self.cursor + 1,
                }
            }
        };
        if new_cursor != self.cursor {
            self.dirty = true;
            self.cursor = new_cursor;
        }
    }

    /// How many characters of the layout text represent one character of the password.
    fn chars_per_pass_char(&self) -> usize {
        match &self.content {
            StringType::Asterisk(asterisk) if !self.show_plain => {
                asterisk.characters.chars().count().max(1)
            }
            _ => 1,
        }
    }

    /// Converts a byte index and trailing count of the layout text into a character index of it.
    fn layout_chars(&self, idx: i32, trailing: i32) -> usize {
        assert!(self.content.use_cursor() || self.show_plain);
        let gs = self.layout.text();
        let s = gs.as_str();
        let cb = usize::try_from(idx).unwrap();
        let f = s
            .char_indices()
            .enumerate()
            .find(|(_, (b, _))| *b == cb)
            .unwrap();
        f.0 + usize::try_from(trailing).unwrap()
    }

    /// Converts a position in the layout text into the nearest cursor position in the password.
    fn cursor_chars(&self, idx: i32, trailing: i32) -> usize {
        let per_char = self.chars_per_pass_char();
        min(
            (self.layout_chars(idx, trailing) + per_char / 2) / per_char,
            self.pass.len,
        )
    }

    /// Converts a cursor position in the password into a byte index of the layout text.
    fn cursor_bytes(&self, cursor: usize) -> i32 {
        assert!(self.content.use_cursor() || self.show_plain);
        if cursor == 0 {
            return 0;
        }
        if !self.show_plain {
            if let StringType::Asterisk(asterisk) = &self.content {
                return i32::try_from(cursor * asterisk.characters.len()).unwrap();
            }
        }
        let gs = self.layout.text();
        let s = gs.as_str();
        let indice = s.char_indices().nth(cursor - 1).unwrap();
        i32::try_from(indice.0 + indice.1.len_utf8()).unwrap()
    }

    pub fn for_width(&mut self, for_width: f64) {
        self.width = f64::from(self.content.for_width(&self.layout, for_width))
            + 2.0 * self.horizontal_spacing
            + self.blink_spacing
            + 2.0 * self.border_width;
    }

    /// Makes the indicator `width` wide, or as wide as what it shows has to be when that is
    /// more.
    pub fn fill_width(&mut self, width: f64) {
        // There is room for the sign of Caps Lock, which the text must not get under.
        if self.caps_lock_pattern.is_some() {
            self.caps_lock_spacing = self.caps_lock_width + self.horizontal_spacing;
        }
        let around = 2.0 * self.horizontal_spacing
            + self.blink_spacing
            + self.caps_lock_spacing
            + 2.0 * self.border_width;
        let text_width = (width - around).floor().max(0.0);
        self.width = f64::from(self.content.fill_width(&self.layout, text_width)) + around;
    }

    pub fn toggle_plaintext(&mut self) {
        self.show_plain = !self.show_plain;
        if self.show_plain {
            self.layout.set_ellipsize(pango::EllipsizeMode::Middle);
        }

        self.set_text();

        if self.show_plain {
            // The cursor may have been left in the middle of a grapheme cluster.
            self.cursor_out_of_cluster();
        } else if !self.content.use_cursor() {
            // Nothing shows where the cursor is and it cannot be moved anymore, so the input has
            // to go to the end.
            self.cursor = self.pass.len;
        }
    }

    pub fn paint(&self, cr: &cairo::Context) {
        trace!("strings paint start");
        if self.is_hidden() {
            return;
        }
        cr.save().unwrap();
        cr.translate(self.x, self.y);
        super::Button::rounded_rectangle(
            cr,
            self.radius_x,
            self.radius_y,
            self.border_width / 2.0,
            self.border_width / 2.0,
            self.width - self.border_width,
            self.height - self.border_width,
        );
        cr.set_source(&self.background).unwrap();
        cr.set_line_width(self.border_width);
        cr.fill_preserve().unwrap();
        cr.set_source(self.current_border()).unwrap();
        cr.stroke().unwrap();

        cr.save().unwrap();
        cr.translate(
            self.text_offset() + self.horizontal_spacing + self.border_width,
            self.vertical_spacing + self.border_width,
        );
        cr.set_source(&self.foreground).unwrap();
        cr.move_to(0.0, 0.0);
        pangocairo::functions::show_layout(cr, &self.layout);
        // TODO text is drawn too high
        // pangocairo::show_layout_line(&cr, &self.layout.get_line_readonly(self.layout.get_line_count() - 1).unwrap());
        cr.restore().unwrap();

        if self.caps_lock_spacing > 0.0 {
            if let Some(warning) = self.caps_lock_warning() {
                cr.translate(
                    self.width - self.border_width - self.horizontal_spacing - self.caps_lock_width,
                    ((self.height - self.caps_lock_height) / 2.0).round(),
                );
                cr.set_source(warning).unwrap();
                Self::caps_lock_sign(cr, self.caps_lock_width, self.caps_lock_height);
            }
        }

        cr.restore().unwrap();

        if self.cursor_shown() {
            self.blink(cr);
        }

        trace!("paint end");
    }

    /// Paints the sign the keyboards have on Caps Lock: an arrow up with a bar under it.
    fn caps_lock_sign(cr: &cairo::Context, width: f64, height: f64) {
        let head = (height * 0.5).round();
        let bar = (height * 0.16).round().max(1.0);
        let stem = (width * 0.25).round();
        cr.new_path();
        cr.move_to(width / 2.0, 0.0);
        cr.line_to(width, head);
        cr.line_to(width - stem, head);
        cr.line_to(width - stem, height - 2.0 * bar);
        cr.line_to(stem, height - 2.0 * bar);
        cr.line_to(stem, head);
        cr.line_to(0.0, head);
        cr.close_path();
        cr.rectangle(stem, height - bar, width - 2.0 * stem, bar);
        cr.fill().unwrap();
    }

    pub fn on_show_selection_timeout(&mut self) {
        self.base.on_show_selection_timeout();
        self.set_text();
    }

    pub async fn handle_events(&mut self) {
        tokio::select! {
            () = &mut self.base.blink_timeout, if self.base.blink_do() => {
                self.on_blink_timeout();
            }
            () = &mut self.base.show_selection_timeout, if self.base.show_selection_do => {
                self.on_show_selection_timeout();
            }
            () = &mut self.base.rejected_timeout, if self.base.rejected => {
                self.base.on_rejected_timeout();
            }
            else => std::future::pending().await
        }
    }

    // TODO
    pub fn repaint(&self, cr: &cairo::Context, background: &super::Pattern) {
        // The cursor can be painted over the indicator, but it goes away only by painting the
        // indicator again. That needs the old one cleared first, or everything which is not
        // opaque gets painted over itself.
        if self.is_hidden() {
            return;
        }
        if self.dirty || (self.dirty_blink && !self.cursor_shown()) {
            trace!("indicator dirty");
            self.clear(cr, background);
            self.paint(cr);
        } else if self.dirty_blink {
            trace!("dirty blink");
            self.blink(cr);
        }
    }

    fn cursor_shown(&self) -> bool {
        self.has_focus && self.cursor_visible
    }

    // return is_inside
    pub fn set_cursor(&mut self, x: f64, y: f64) -> bool {
        if !self.show_plain && !self.content.use_cursor() {
            return false;
        }

        if self.is_inside(x, y) {
            let rec = self.layout.extents().1;
            let (inside, idx, trailing) = self.layout.xy_to_index(
                min(
                    max(
                        ((x - self.x
                            - self.text_offset()
                            - self.horizontal_spacing
                            - self.border_width)
                            * f64::from(pango::SCALE)) as i32,
                        rec.x(),
                    ),
                    rec.x() + rec.width() - 1,
                ),
                min(
                    max(
                        ((y - self.y - self.vertical_spacing - self.border_width)
                            * f64::from(pango::SCALE)) as i32,
                        rec.y(),
                    ),
                    rec.y() + rec.height() - 1,
                ),
            );
            if inside {
                self.key_pressed();
                self.cursor = self.cursor_chars(idx, trailing);
                self.dirty = true;
                return true;
            }

            // The layout has no text to hit, or the text has no width.
            debug!("click x: {x}, y: {y} missed the text: {idx} {trailing}");
            return false;
        }
        false
    }

    fn set_text(&mut self) {
        if self.show_plain {
            let mut buf: SecBuf<u8> = SecBuf::new(vec![0; 4 * self.pass.len]);
            for c in self.pass.unsecure() {
                let ret = c.encode_utf8(&mut buf.buf.unsecure_mut()[buf.len..]);
                buf.len += ret.len();
            }
            let s = unsafe { std::str::from_utf8_unchecked(buf.unsecure()) };
            // well this isn't stored in any secure way anyway
            self.layout.set_text(s);
        } else {
            self.content
                .set_text(&self.layout, &self.base.pass, self.show_selection_do);
        }
        self.dirty = true;
    }

    /// Where the cursor is with a text which shows no place for one, and how far the text
    /// is moved to make room for it. The cursor is after the end of the text, like it is when
    /// something has been typed into a text field. The room for it is after the text then.
    /// Only a text which goes from right to left ends on its left and is moved.
    fn end_cursor(&self) -> (i32, f64) {
        /// How far from the text the cursor is. A character can be as wide as the place it
        /// has, and the cursor would be a part of it.
        const GAP: i32 = 2 * pango::SCALE;

        let text = self.layout.text();
        let end = i32::try_from(text.len()).unwrap_or(i32::MAX);
        let x = self.layout.cursor_pos(end).0.x();
        if text.is_empty() {
            (x, 0.0)
        } else if x <= self.layout.extents().1.x() {
            (x - GAP, self.blink_spacing)
        } else {
            (x + GAP, 0.0)
        }
    }

    /// How far the text is from the start of the room it has.
    fn text_offset(&self) -> f64 {
        if self.show_plain || self.content.use_cursor() {
            0.0
        } else {
            self.end_cursor().1
        }
    }

    /// Paints the cursor when it is shown.
    fn blink(&self, cr: &cairo::Context) {
        if self.cursor_shown() {
            let pos = if self.show_plain || self.content.use_cursor() {
                let pos = self.layout.cursor_pos(self.cursor_bytes(self.cursor));
                (pos.0.x(), pos.1.x())
            } else {
                let end = self.end_cursor().0;
                (end, end)
            };
            let text_offset = self.text_offset();
            self.base.blink(
                cr,
                self.height - 2.0 * self.vertical_spacing - 2.0 * self.border_width,
                self.border_width
                    + self.horizontal_spacing
                    + (f64::from(pos.0) / f64::from(pango::SCALE)).round()
                    + text_offset,
                self.vertical_spacing + self.border_width,
                None,
                true,
                1.0,
            );
            if pos.0 != pos.1 {
                trace!("strong and weak cursor differ");
                self.base.blink(
                    cr,
                    self.height - 2.0 * self.vertical_spacing - 2.0 * self.border_width,
                    self.border_width
                        + self.horizontal_spacing
                        + (f64::from(pos.1) / f64::from(pango::SCALE)).round()
                        + text_offset,
                    self.vertical_spacing + self.border_width,
                    None,
                    false,
                    0.5,
                );
            }
        }
    }
}

#[derive(Debug)]
struct Custom {
    width: i32,
    strings: Vec<String>,
}

impl Custom {
    pub fn new(config: config::Custom, layout: &pango::Layout) -> Self {
        let width = config
            .strings
            .iter()
            .map(|s| {
                layout.set_text(s);
                layout.pixel_size().0
            })
            .max()
            .unwrap();
        layout.set_width(width * pango::SCALE);
        layout.set_alignment(config.alignment.into());
        layout.set_justify(config.justify);
        let mut strings = config.strings;
        if config.randomize {
            let mut rand = rand::rng();
            strings[1..].shuffle(&mut rand);
        }
        Self { width, strings }
    }

    pub fn set_text(&mut self, layout: &pango::Layout, pass: &SecBuf<char>, show_paste: bool) {
        if pass.len == 0 {
            layout.set_text("");
            return;
        }
        let idx = if show_paste {
            0
        } else {
            (pass.len - 1) % (self.strings.len() - 1) + 1
        };

        layout.set_text(&self.strings[idx]);
    }
}

#[derive(Debug)]
struct Disco {
    dancer_max_width: f64,
    separator_width: f64,
    dancer_count: u16,
    config: config::Disco,
}

impl Disco {
    pub const DANCER: &'static [&'static str] = &["┗(･o･)┛", "┏(･o･)┛", "┗(･o･)┓", "┏(･o･)┓"];
    pub const SEPARATOR: &'static str = " ♪ ";

    pub fn new(config: config::Disco, layout: &pango::Layout) -> Self {
        trace!("disco new start");
        let strings = Self::DANCER;
        let sizes = strings.iter().map(|s| {
            layout.set_text(s);
            layout.pixel_size().0
        });
        // every string with the same font should have the same logical height
        let dancer_max_width = f64::from(sizes.max().unwrap());
        layout.set_text(Self::SEPARATOR);
        let separator_width = f64::from(layout.pixel_size().0);
        layout.set_text("");
        trace!("disco new end");
        Self {
            dancer_max_width,
            separator_width,
            config,
            dancer_count: 0,
        }
    }

    pub fn for_width(&mut self, layout: &pango::Layout, for_width: f64) -> i32 {
        trace!("for_width start");
        self.dancer_count = min(
            max(
                ((for_width + self.separator_width)
                    / (self.dancer_max_width + self.separator_width))
                    .round() as u16,
                self.config.min_count,
            ),
            self.config.max_count,
        );
        let last = if self.config.three_states { 4 } else { 3 };
        let width = (0..last)
            .map(|l| {
                self.set_text_do(layout, l, l == 0);
                layout.pixel_size().0
            })
            .max()
            .unwrap();
        // would not match the above:
        //let width = self.dancer_count as f64 * (self.dancer_max_width + self.separator_width)
        //- self.separator_width;
        trace!("for_width end");
        layout.set_width(width * pango::SCALE);
        layout.set_text("");
        width
    }

    pub fn set_text(&mut self, layout: &pango::Layout, pass: &SecBuf<char>, show_paste: bool) {
        self.set_text_do(layout, pass.len, show_paste);
    }

    fn set_text_do(&mut self, layout: &pango::Layout, pass_len: usize, show_paste: bool) {
        if pass_len == 0 && !show_paste {
            layout.set_text("");
            return;
        }
        let mut buf = String::with_capacity(
            (Self::DANCER[0].len() + Self::SEPARATOR.len()) * usize::from(self.dancer_count),
        );
        for i in 0..self.dancer_count {
            let states = if self.config.three_states { 3 } else { 2 };
            let idx: usize = if show_paste {
                0
            } else {
                (pass_len % states) as u8 + 1
            }
            .into();
            buf.push_str(Self::DANCER[idx]);
            if i + 1 != self.dancer_count {
                buf.push_str(Self::SEPARATOR);
            }
        }
        layout.set_text(&buf);
    }
}

#[derive(Debug)]
struct Asterisk {
    width: f64,
    characters: String,
    count: u16,
    min_count: u16,
    max_count: u16,
}

impl Asterisk {
    /// What is shown when the configuration leaves it to us, the best one first.
    const CHARACTERS: [char; 3] = ['●', '•', '*'];

    pub fn new(config: config::Asterisk, layout: &pango::Layout) -> Self {
        let characters = config.asterisk.unwrap_or_else(|| {
            // Only the font of the dialog is looked at. Pango would find the character in
            // some other font, but looking for one takes a tenth of the time the dialog
            // takes to start.
            let context = layout.context();
            let font = context
                .font_description()
                .and_then(|description| context.load_font(&description));
            let character = Self::CHARACTERS
                .into_iter()
                .find(|character| font.as_ref().is_some_and(|font| font.has_char(*character)));
            debug!("asterisk: {character:?}");
            character.unwrap_or('*').into()
        });
        layout.set_text(&characters);
        let (asterisk_width, _) = layout.pixel_size();
        layout.set_alignment(config.alignment.into());
        layout.set_text("");
        Self {
            width: f64::from(asterisk_width),
            characters,
            min_count: config.min_count,
            max_count: config.max_count,
            count: 0,
        }
    }

    pub fn for_width(&mut self, layout: &pango::Layout, for_width: f64) -> i32 {
        self.count = min(
            max((for_width / self.width).round() as u16, self.min_count),
            self.max_count,
        );
        layout.set_text(&self.characters.repeat(self.count.into()));
        let w = layout.pixel_size().0;
        layout.set_width(w * pango::SCALE);
        layout.set_text("");
        w
    }

    pub fn set_text(&mut self, layout: &pango::Layout, pass: &SecBuf<char>) {
        layout.set_ellipsize(pango::EllipsizeMode::Start);

        if pass.len == 0 {
            layout.set_text("");
            return;
        }

        layout.set_text(&self.characters.repeat(pass.len));
    }
}
