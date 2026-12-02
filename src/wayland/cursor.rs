//! The cursor of the pointer as a picture from the cursor theme, for a compositor which does
//! not have the cursors by their names.

use log::{debug, trace};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_pointer::WlPointer;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_surface::{self, WlSurface};
use wayland_client::{Connection, Dispatch, Proxy as _, QueueHandle};
use wayland_cursor::CursorTheme;
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;

use super::Events;

/// The size of a cursor in the units of a surface when `XCURSOR_SIZE` does not tell it.
const SIZE: u32 = 24;

/// The names a cursor theme can have the cursor with, the one of today first.
fn names(shape: Shape) -> [&'static str; 2] {
    match shape {
        Shape::Text => ["text", "xterm"],
        _ => ["default", "left_ptr"],
    }
}

/// Marks the surface of the cursor: nothing the compositor tells about it is of use.
pub struct CursorSurface;

impl Dispatch<WlSurface, CursorSurface> for Events {
    fn event(
        _: &mut Self,
        _: &WlSurface,
        _: wl_surface::Event,
        _: &CursorSurface,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

pub struct Cursors {
    surface: WlSurface,
    /// The pictures are read from the theme only when the pointer comes over the window.
    theme: Option<CursorTheme>,
    /// How many pixels of the pictures of `theme` a unit of the surface is.
    scale: u32,
}

impl Cursors {
    pub fn new(compositor: &WlCompositor, qh: &QueueHandle<Events>) -> Self {
        Self {
            surface: compositor.create_surface(qh, CursorSurface),
            theme: None,
            scale: 0,
        }
    }

    /// Sets the cursor of the pointer which came over the window with `serial`. `scale` tells
    /// how many pixels a unit of the surface of the window is.
    pub fn set(
        &mut self,
        conn: &Connection,
        shm: &WlShm,
        pointer: &WlPointer,
        serial: u32,
        shape: Shape,
        scale: f64,
    ) {
        // The scale of a picture can be told from the version 3 on, and only as a whole number.
        let scale = if self.surface.version() >= 3 {
            scale.ceil().clamp(1.0, 8.0) as u32
        } else {
            1
        };
        if self.theme.is_none() || self.scale != scale {
            self.theme = load(conn, shm, scale);
            self.scale = scale;
        }
        let Some(theme) = &mut self.theme else {
            return;
        };
        let Some(name) = names(shape)
            .into_iter()
            .find(|name| theme.get_cursor(name).is_some())
        else {
            debug!("the cursor theme has no cursor for {shape:?}");
            return;
        };
        let Some(cursor) = theme.get_cursor(name) else {
            return;
        };
        trace!("cursor {name} from the theme");
        // A cursor which moves stays as its first picture.
        let image = &cursor[0];
        let (hotspot_x, hotspot_y) = image.hotspot();
        if self.surface.version() >= 3 {
            self.surface.set_buffer_scale(to_i32(scale));
        }
        self.surface.attach(Some(image), 0, 0);
        self.surface.damage(0, 0, i32::MAX, i32::MAX);
        self.surface.commit();
        pointer.set_cursor(
            serial,
            Some(&self.surface),
            to_i32(hotspot_x / scale),
            to_i32(hotspot_y / scale),
        );
    }
}

fn to_i32(number: u32) -> i32 {
    i32::try_from(number).unwrap_or(i32::MAX)
}

/// The cursor theme of the user with pictures for `scale`.
fn load(conn: &Connection, shm: &WlShm, scale: u32) -> Option<CursorTheme> {
    let name = std::env::var("XCURSOR_THEME").unwrap_or_else(|_| "default".into());
    let size = std::env::var("XCURSOR_SIZE")
        .ok()
        .and_then(|size| size.parse().ok())
        .filter(|size| (1..=512).contains(size))
        .unwrap_or(SIZE);
    debug!("cursor theme {name} with the size {size} and the scale {scale}");
    CursorTheme::load_from_name(conn, shm.clone(), &name, size * scale)
        .inspect_err(|err| debug!("no cursor theme: {err}"))
        .ok()
}
