use log::{debug, trace};
use serde::{Deserialize, Serialize};

use super::{Components, Indicator};
use crate::config;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Layout {
    BottomLeft,
    Center,
    Form,
    MiddleCompact,
    TopRight,
}

impl Layout {
    pub fn get_fn(self) -> fn(&config::Layout, &mut Components, &mut Indicator) -> (f64, f64) {
        match self {
            Layout::TopRight => top_right,
            Layout::Center => center,
            Layout::Form => form,
            Layout::BottomLeft => bottom_left,
            Layout::MiddleCompact => middle_compact,
        }
    }
}

impl Layout {
    /// The layout of a dialog without an indicator.
    pub fn get_message_fn(self) -> fn(&config::Layout, &mut Components) -> (f64, f64) {
        match self {
            Layout::Form => form_message,
            Layout::TopRight | Layout::Center | Layout::BottomLeft | Layout::MiddleCompact => {
                message
            }
        }
    }
}

/// The spaces of the form layout: around everything horizontally and vertically, and between
/// two things which are side by side. The ones of the other layouts are too small for it.
fn form_spacing(config: &config::Layout, text_height: f64) -> (f64, f64, f64) {
    (
        config.horizontal_spacing_or((text_height * 1.3).round()),
        config.vertical_spacing_or((text_height * 1.1).round()),
        (text_height / 3.0).round(),
    )
}

/// How wide each of `count` buttons is when they fill a row which is `width` wide with `gap`
/// between them, and how many pixels are left over: the buttons start at whole pixels.
fn filling_width(count: f64, width: f64, gap: f64) -> (f64, f64) {
    let buttons = width - gap * (count - 1.0);
    let button_width = (buttons / count).floor();
    (button_width, (buttons - button_width * count).floor())
}

/// Puts the buttons of the dialog in a row which is `width` wide, each of them as wide as the
/// others. They fill the row, but in a wide dialog they would be much wider than a button is:
/// there they have a width of their own at the end of the row. Returns the height of the row.
fn form_buttons(
    components: &mut Components,
    count: usize,
    x: f64,
    y: f64,
    width: f64,
    gap: f64,
) -> f64 {
    /// How many text heights wide a button can get, and how wide it is when it would get wider.
    const MAX_WIDTH: f64 = 12.0;
    const OWN_WIDTH: f64 = 8.0;

    let text_height = components.text_height;
    let buttons = &mut components.buttons[..count];
    let count = buttons.iter().fold(0.0, |count, _| count + 1.0);
    let (mut button_width, mut left_over) = filling_width(count, width, gap);
    let mut start = x;
    if button_width > (MAX_WIDTH * text_height).round() {
        let natural = buttons.iter().map(|b| b.width).fold(0.0, f64::max);
        button_width = natural.max((OWN_WIDTH * text_height).round());
        left_over = 0.0;
        start = x + width - count * button_width - (count - 1.0) * gap;
    }
    let mut height: f64 = 0.0;
    for b in buttons.iter_mut() {
        // The first ones get the pixels which were left over, so that the row starts where
        // the label does and ends where the indicator does.
        let wider = if left_over >= 1.0 { 1.0 } else { 0.0 };
        left_over -= wider;
        b.interior_width = button_width + wider - 2.0 * b.config.border_width;
        b.calc_total_extents();
        b.x = start;
        b.y = y;
        start = b.x + b.width + gap;
        height = height.max(b.height);
    }
    height
}

/// Where the indicator starts in a row which is `width` wide and has `before` in front of the
/// indicator and `after` behind it, and how wide the row has to be.
///
/// An indicator which fills the row starts after what is before it. One with a size of its
/// own is in the middle of the row whatever it has on its sides: the eye looks for it in the
/// middle of the dialog, not for the middle of it and its buttons.
fn indicator_place(
    fills: bool,
    indicator_width: f64,
    before: f64,
    after: f64,
    width: f64,
) -> (f64, f64) {
    if fills {
        return (before, width.max(before + indicator_width + after));
    }
    let width = width.max(indicator_width + 2.0 * before.max(after));
    (((width - indicator_width) / 2.0).floor(), width)
}

/// The label, below it the indicator with its buttons after it, and the buttons of the dialog
/// as wide as the dialog below them. A text field is as wide as the dialog, and so are the
/// squares when there can be as many of them as fit. Otherwise the indicator is in the middle.
pub fn form(
    config: &config::Layout,
    components: &mut Components,
    indicator: &mut Indicator,
) -> (f64, f64) {
    let (horizontal_spacing, vertical_spacing, gap) = form_spacing(config, components.text_height);
    components.calc_label_extents(config, 2.0 * horizontal_spacing);

    let has_plaintext = indicator.has_plaintext();
    // The buttons of a text field are as high as it.
    let height = has_plaintext.then_some(indicator.height);
    let mut after = components.clipboard().width + gap;
    if has_plaintext {
        after += components.plaintext().width + gap;
    }
    let before = if matches!(indicator, Indicator::Circle(..)) {
        components.indicator_label().calc_extents(None, None, false);
        components.indicator_label().width + gap
    } else {
        0.0
    };
    let buttons_width = components.ok().width + components.cancel().width + gap;
    let width = components.label().width.max(buttons_width);
    let fills = indicator.fill_width(width - before - after);
    let (indicator_x, width) = indicator_place(fills, indicator.width, before, after, width);

    let placement = components.label().placement();
    components.label().x =
        horizontal_spacing + ((width - components.label().width) * placement).floor();
    components.label().y = vertical_spacing;

    let row_y = components.label().y + components.label().height + (vertical_spacing * 0.6).round();
    let mut side_buttons = vec![2];
    if has_plaintext {
        side_buttons.push(3);
    }
    let mut row_height = indicator.height;
    for &i in &side_buttons {
        let b = &mut components.buttons[i];
        if let Some(height) = height {
            b.interior_height = height - 2.0 * b.config.border_width;
            b.calc_total_extents();
        }
        row_height = row_height.max(b.height);
    }
    if before > 0.0 {
        row_height = row_height.max(components.indicator_label().height);
    }
    let middle = |height: f64| row_y + ((row_height - height) / 2.0).floor();
    let mut x = horizontal_spacing + indicator_x - before;
    if before > 0.0 {
        let label_height = components.indicator_label().height;
        components.indicator_label().x = x;
        components.indicator_label().y = middle(label_height);
        x += before;
    }
    indicator.x = x;
    indicator.y = middle(indicator.height);
    x += indicator.width;
    for &i in &side_buttons {
        let b = &mut components.buttons[i];
        b.x = x + gap;
        b.y = middle(b.height);
        x = b.x + b.width;
    }

    let button_y = row_y + row_height + (vertical_spacing * 1.2).round();
    let button_height = form_buttons(components, 2, horizontal_spacing, button_y, width, gap);
    (
        width + 2.0 * horizontal_spacing,
        button_y + button_height + vertical_spacing,
    )
}

/// The form layout of a dialog without an indicator: the label with the buttons as wide as
/// the dialog below it.
pub fn form_message(config: &config::Layout, components: &mut Components) -> (f64, f64) {
    let (horizontal_spacing, vertical_spacing, gap) = form_spacing(config, components.text_height);
    components.calc_label_extents(config, 2.0 * horizontal_spacing);
    let count = components.buttons.len();
    // A gap after every button but the last one.
    let buttons_width = components
        .buttons
        .iter()
        .map(|b| b.width + gap)
        .sum::<f64>()
        - gap;
    let width = components.label().width.max(buttons_width);

    let placement = components.label().placement();
    components.label().x =
        horizontal_spacing + ((width - components.label().width) * placement).floor();
    components.label().y = vertical_spacing;
    let button_y =
        components.label().y + components.label().height + (vertical_spacing * 1.2).round();
    let button_height = form_buttons(components, count, horizontal_spacing, button_y, width, gap);
    (
        width + 2.0 * horizontal_spacing,
        button_y + button_height + vertical_spacing,
    )
}

pub fn bottom_left(
    config: &config::Layout,
    components: &mut Components,
    indicator: &mut Indicator,
) -> (f64, f64) {
    let horizontal_spacing: f64 = config.horizontal_spacing(components.text_height);
    indicator.for_width(components.ok().width);
    let buttonind_area_width = (4.0 * horizontal_spacing)
        + components.ok().width
        + components.cancel().width
        + indicator.width;
    components.calc_label_extents(config, 2.0 * horizontal_spacing);
    let label_area_width = components.label().width + (2.0 * horizontal_spacing);
    let width = label_area_width.max(buttonind_area_width);
    // floor instead of round so these stay within the widths specified above
    let inter_buttonind_space = ((width - components.ok().width - indicator.width) / 3.0).floor();
    indicator.x = inter_buttonind_space;
    components.label().x = horizontal_spacing;
    components.ok().x = width - horizontal_spacing - components.ok().width;
    components.cancel().x = components.ok().x;

    let vertical_spacing = config.vertical_spacing(components.text_height);
    let button_area_height: f64 =
        vertical_spacing + components.ok().height + components.cancel().height;
    let buttonind_area_height = button_area_height.max(indicator.height);
    let space = vertical_spacing;
    let height =
        (2.0 * vertical_spacing) + components.label().height + buttonind_area_height + space;
    components.label().y = vertical_spacing;
    components.ok().y = components.label().y + components.label().height + space;
    indicator.y = components.ok().y
        + (height - components.ok().y - indicator.height - vertical_spacing) / 2.0;
    components.cancel().y = components.ok().y + components.ok().height + vertical_spacing;

    (width, height)
}

pub fn middle_compact(
    config: &config::Layout,
    components: &mut Components,
    indicator: &mut Indicator,
) -> (f64, f64) {
    let horizontal_spacing: f64 = config.horizontal_spacing(components.text_height);
    indicator.for_width(components.ok().width);
    let buttonind_area_width = (8.0 * horizontal_spacing)
        + components.ok().width
        + components.cancel().width
        + indicator.width;
    components.calc_label_extents(config, 2.0 * horizontal_spacing);
    let label_area_width = components.label().width + (2.0 * horizontal_spacing);
    let width = label_area_width.max(buttonind_area_width);
    components.label().x = (width - components.label().width) / 2.0;
    let inter_space =
        (width - components.ok().width - components.cancel().width - indicator.width) / 4.0;
    components.ok().x = inter_space;
    indicator.x = components.ok().x + components.ok().width + inter_space;
    components.cancel().x = indicator.x + indicator.width + inter_space;

    let vertical_spacing = config.vertical_spacing(components.text_height);
    let buttonind_area_height = components
        .ok()
        .height
        .max(components.cancel().height)
        .max(indicator.height);
    let height = (3.0 * vertical_spacing) + components.label().height + buttonind_area_height;
    components.label().y = vertical_spacing;
    components.ok().y = height - vertical_spacing - components.ok().height;
    components.cancel().y = components.ok().y;
    indicator.y = height - vertical_spacing - buttonind_area_height
        + (buttonind_area_height - indicator.height) / 2.0;
    trace!(
        "buttonind_area_height: {}, indicator.height: {}, components.ok().height: {}",
        buttonind_area_height,
        indicator.height,
        components.ok().height
    );
    (width, height)
}

// TODO mess
pub fn center(
    config: &config::Layout,
    components: &mut Components,
    indicator: &mut Indicator,
) -> (f64, f64) {
    let horizontal_spacing: f64 = config.horizontal_spacing(components.text_height);
    let button_area_width =
        (3.0 * horizontal_spacing) + components.ok().width + components.cancel().width;
    components.calc_label_extents(config, 2.0 * horizontal_spacing);
    let label_area_width = components.label().width + (2.0 * horizontal_spacing);
    let w = label_area_width.max(button_area_width);
    let indicator_spacing = (components.text_height / 4.0).round();
    debug!("layout indicator_spacing: {indicator_spacing}");
    let indicator_label_space = if matches!(indicator, Indicator::Circle(..)) {
        components.indicator_label().calc_extents(None, None, false);
        components.indicator_label().width + indicator_spacing
    } else {
        0.0
    };
    let mut for_width = w
        - 2.0 * horizontal_spacing
        - components.clipboard().width
        - indicator_spacing
        - indicator_label_space;
    if indicator.has_plaintext() {
        for_width -= components.plaintext().width + indicator_spacing;
    }
    // A text field is in the middle together with its buttons, as it is what there is the
    // most of in the row.
    let fills = if matches!(indicator, Indicator::Strings(..)) {
        indicator.for_width(for_width);
        true
    } else {
        indicator.fill_width(for_width)
    };
    let mut after = components.clipboard().width + indicator_spacing;
    if indicator.has_plaintext() {
        after += components.plaintext().width + indicator_spacing;
    }
    let (indicator_x, row_width) = indicator_place(
        fills,
        indicator.width,
        indicator_label_space,
        after,
        indicator_label_space + indicator.width + after,
    );
    let width = w.max(row_width + 2.0 * horizontal_spacing);

    let indicator_label_x =
        ((width - row_width) / 2.0).floor() + indicator_x - indicator_label_space;
    if matches!(indicator, Indicator::Circle(..)) {
        components.indicator_label().x = indicator_label_x;
    }
    indicator.x = indicator_label_x + indicator_label_space;
    components.clipboard().x = indicator.x + indicator.width + indicator_spacing;
    if indicator.has_plaintext() {
        components.plaintext().x =
            components.clipboard().x + components.clipboard().width + indicator_spacing;
    }
    // floor instead of round so these stay within the widths specified above
    components.label().x = ((width - components.label().width) / 2.0).floor();
    let inter_button_space =
        ((width - components.ok().width - components.cancel().width) / 3.0).floor();
    components.ok().x = inter_button_space;
    components.cancel().x = components.ok().x + components.ok().width + inter_button_space;

    let vertical_spacing = config.vertical_spacing(components.text_height);
    let mut indicator_area_height = if matches!(indicator, Indicator::Circle(..)) {
        indicator
            .height
            .max(components.clipboard().height)
            .max(components.indicator_label().height)
    } else {
        indicator.height.max(components.clipboard().height)
    };
    if indicator.has_plaintext() {
        indicator_area_height = indicator_area_height.max(components.plaintext().height);
    }
    let height = (4.0 * vertical_spacing)
        + components.label().height
        + indicator_area_height
        + components.ok().height;

    components.label().y = vertical_spacing;
    let indicator_area_y = components.label().y + components.label().height + vertical_spacing;
    if matches!(indicator, Indicator::Circle(..)) {
        components.indicator_label().y = indicator_area_y
            + ((indicator_area_height - components.indicator_label().height) / 2.0).floor();
    }
    indicator.y = indicator_area_y + ((indicator_area_height - indicator.height) / 2.0).floor();
    components.clipboard().y =
        indicator_area_y + ((indicator_area_height - components.clipboard().height) / 2.0).floor();
    if indicator.has_plaintext() {
        components.plaintext().y = indicator_area_y
            + ((indicator_area_height - components.plaintext().height) / 2.0).floor();
    }
    components.ok().y = indicator_area_y + indicator_area_height + vertical_spacing;
    components.cancel().y = components.ok().y;

    (width, height)
}

pub fn top_right(
    config: &config::Layout,
    components: &mut Components,
    indicator: &mut Indicator,
) -> (f64, f64) {
    let horizontal_spacing: f64 = config.horizontal_spacing(components.text_height);
    // debug!("label() width {}", label().width);
    let h_space = 2.0 * horizontal_spacing;
    indicator.for_width(components.ok().width);
    let beside_label = (4.0 * horizontal_spacing) + indicator.width + h_space;
    components.calc_label_extents(config, beside_label);
    let label_area_width = components.label().width + beside_label;
    // debug!("label() area width {}", label());
    let button_area_width =
        (3.0 * horizontal_spacing) + components.ok().width + components.cancel().width;
    let width = label_area_width.max(button_area_width);
    components.label().x = horizontal_spacing * 2.0;
    indicator.x = width - horizontal_spacing * 2.0 - indicator.width;
    components.ok().x = width - horizontal_spacing - components.ok().width;
    components.cancel().x = components.ok().x - horizontal_spacing - components.cancel().width;

    let vertical_spacing = config.vertical_spacing(components.text_height);
    let label_area_height = components.label().height.max(indicator.height);
    let v_space = 3.0 * vertical_spacing;
    let height = (2.0 * vertical_spacing) + label_area_height + components.ok().height + v_space;
    components.label().y = vertical_spacing;
    indicator.y = components.label().y;
    components.ok().y = components.label().y + label_area_height + v_space;
    components.cancel().y = components.ok().y;

    (width, height)
}

/// The layout of a dialog without an indicator: the label with the buttons in a row below it.
pub fn message(config: &config::Layout, components: &mut Components) -> (f64, f64) {
    let horizontal_spacing: f64 = config.horizontal_spacing(components.text_height);
    let vertical_spacing = config.vertical_spacing(components.text_height);
    let (buttons_width, button_height, spaces) = components
        .buttons
        .iter()
        .fold((0.0_f64, 0.0_f64, 1.0), |(width, height, spaces), b| {
            (width + b.width, height.max(b.height), spaces + 1.0)
        });
    let button_area_width = buttons_width + spaces * horizontal_spacing;
    components.calc_label_extents(config, 2.0 * horizontal_spacing);
    let label_area_width = components.label().width + (2.0 * horizontal_spacing);
    let width = label_area_width.max(button_area_width);
    // floor instead of round so these stay within the widths specified above
    components.label().x = ((width - components.label().width) / 2.0).floor();
    components.label().y = vertical_spacing;

    let button_y = components.label().y + components.label().height + vertical_spacing;
    let inter_button_space = ((width - buttons_width) / spaces).floor();
    let mut x = inter_button_space;
    for b in &mut components.buttons {
        b.x = x;
        b.y = button_y;
        x += b.width + inter_button_space;
    }

    (width, button_y + button_height + vertical_spacing)
}

#[cfg(test)]
mod tests {
    use super::{filling_width, indicator_place};

    #[test]
    fn buttons_which_fill_leave_whole_pixels_over() {
        assert_eq!(filling_width(2.0, 300.0, 6.0), (147.0, 0.0));
        assert_eq!(filling_width(2.0, 301.0, 6.0), (147.0, 1.0));
        assert_eq!(filling_width(3.0, 302.0, 6.0), (96.0, 2.0));
        assert_eq!(filling_width(1.0, 301.0, 6.0), (301.0, 0.0));
    }

    #[test]
    fn indicator_with_its_own_size_is_in_the_middle() {
        // There is room: the row stays as it is.
        assert_eq!(
            indicator_place(false, 60.0, 50.0, 40.0, 400.0),
            (170.0, 400.0)
        );
        // The wider side is given to both sides.
        assert_eq!(
            indicator_place(false, 60.0, 50.0, 40.0, 100.0),
            (50.0, 160.0)
        );
        assert_eq!(
            indicator_place(false, 60.0, 0.0, 40.0, 100.0),
            (40.0, 140.0)
        );
    }

    #[test]
    fn indicator_which_fills_starts_the_row() {
        assert_eq!(indicator_place(true, 360.0, 0.0, 40.0, 400.0), (0.0, 400.0));
        // The squares which do not fit make the row wider.
        assert_eq!(indicator_place(true, 150.0, 0.0, 40.0, 100.0), (0.0, 190.0));
    }
}
