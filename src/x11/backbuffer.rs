use std::ops::Deref;
use std::ptr;

use log::{debug, trace};
use x11rb::connection::Connection as _;
use x11rb::connection::RequestConnection as _;
use x11rb::protocol::present::{self, ConnectionExt as _};
use x11rb::protocol::xproto;
use x11rb::protocol::xproto::PixmapWrapper;
use x11rb::xcb_ffi::XCBConnection;

use super::{Connection, XId};
use crate::dialog::Dialog;
use crate::errors::{Context as _, Result, Unsupported};

/// The largest width and height of a surface cairo draws to.
pub const MAX_SIZE: u16 = 32767;

#[derive(Eq, PartialEq, Debug, Clone, Copy)]
enum State {
    Sync,
    // Window needs redraw
    Exposed,
    // Windows needs redraw from our backbuffer
    Dirty,
}

pub struct Backbuffer<'a> {
    conn: &'a Connection,
    window: xproto::Window,
    eid: Option<XId>,
    serial: u32,
    vsync_completed: bool,
    dirty: State,
    is_idle: bool,
    surface: XcbSurface<'a>,
    pub(super) cr: cairo::Context,
    pub(super) resize_requested: Option<(u16, u16)>,
    // TODO how to know when the window is not exposed at all?
    pub(super) visible: bool,
}

pub struct Cookie<'a> {
    conn: &'a Connection,
    version: x11rb::cookie::Cookie<'a, XCBConnection, present::QueryVersionReply>,
    caps: Option<x11rb::cookie::Cookie<'a, XCBConnection, present::QueryCapabilitiesReply>>,
    window: xproto::Window,
    surface: XcbSurface<'a>,
    pub(super) cr: cairo::Context,
}

impl<'a> Cookie<'a> {
    pub fn reply(self) -> Result<Backbuffer<'a>> {
        if log::log_enabled!(log::Level::Debug) {
            let version = self.version.reply()?;
            let caps = self.caps.unwrap().reply()?;
            debug!(
                "present version: {}.{}, capabilities: async {}, fence: {}, ust: {}",
                version.major_version,
                version.minor_version,
                caps.capabilities & u32::from(present::Capability::ASYNC) != 0,
                caps.capabilities & u32::from(present::Capability::FENCE) != 0,
                caps.capabilities & u32::from(present::Capability::UST) != 0,
            );
        }

        let me = Backbuffer {
            conn: self.conn,
            window: self.window,
            eid: None,
            serial: 0,
            vsync_completed: true,
            dirty: State::Sync,
            is_idle: true,
            surface: self.surface,
            cr: self.cr,
            resize_requested: None,
            visible: false,
        };
        Ok(me)
    }
}

impl<'a> Backbuffer<'a> {
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        conn: &'a Connection,
        window: xproto::Window,
        surface: XcbSurface<'a>,
    ) -> Result<Cookie<'a>> {
        conn.extension_information(present::X11_EXTENSION_NAME)?
            .ok_or_else(|| Unsupported("x11 present extension required".into()))?;
        // TODO is this correct?
        let (major, minor) = present::X11_XML_VERSION;
        let version = conn.present_query_version(major, minor)?;

        let caps = if log::log_enabled!(log::Level::Debug) {
            Some(conn.present_query_capabilities(window)?)
        } else {
            None
        };

        let cr = cairo::Context::new(&surface).expect("cairo context new");

        Ok(Cookie {
            conn,
            version,
            caps,
            window,
            surface,
            cr,
        })
    }

    pub fn set_exposed(&mut self) {
        trace!("set_exposed");
        self.visible = true;
        if self.vsync_completed && self.dirty == State::Sync {
            self.dirty = State::Exposed;
        }
    }

    pub fn init(&mut self, window: xproto::Window, dialog: &mut Dialog) -> Result<()> {
        trace!("init");
        self.eid = Some(self.conn.generate_id()?);
        self.conn.present_select_input(
            self.eid.unwrap(),
            window,
            present::EventMask::COMPLETE_NOTIFY | present::EventMask::IDLE_NOTIFY,
        )?;

        self.window = window;

        let (w, h) = dialog.window_size(&self.cr);
        self.surface.setup_pixmap(w, h)?;
        dialog.cairo_context_changed(&self.cr);
        dialog.init(&self.cr);
        dialog.set_painted();
        self.dirty = State::Dirty;
        Ok(())
    }

    pub fn commit(&mut self, dialog: &mut Dialog) -> Result<()> {
        trace!("commit");
        if !self.visible {
            debug!("not visible");
            return Ok(());
        }
        if dialog.dirty() || self.resize_requested.is_some() {
            if !self.is_idle {
                // The server still uses the pixmap, so the changes cannot be painted yet.
                // Presenting the old frame now would start the next frame of a dialog which
                // still waits for this one to get painted. The idle notify brings us back.
                trace!("commit: backbuffer not idle");
                return Ok(());
            }
            self.repaint(dialog)?;
        }
        if self.dirty != State::Sync {
            self.present(dialog)?;
        }
        Ok(())
    }

    fn repaint(&mut self, dialog: &mut Dialog) -> Result<()> {
        trace!("repaint");
        self.dirty = State::Dirty;
        if let Some((width, height)) = self.resize_requested {
            trace!("resize requested");
            let surface_cleared = self.surface.resize(width, height)?;
            dialog.resize(&self.cr, width, height, surface_cleared);
            self.resize_requested = None;
        } else {
            dialog.repaint(&self.cr);
        }
        self.surface.flush();
        dialog.set_painted();
        Ok(())
    }

    pub fn on_idle_notify(&mut self, ev: &present::IdleNotifyEvent) {
        trace!("on_idle_notify: {ev:?}");
        if ev.serial == self.serial {
            self.is_idle = true;
            trace!("idle notify: backbuffer became idle");
        } else {
            trace!("idle notify: not idle");
        }
    }

    pub fn on_vsync_completed(&mut self, ev: present::CompleteNotifyEvent) {
        trace!("on_vsync_completed: {ev:?}");
        if ev.serial == self.serial {
            if ev.mode == present::CompleteMode::SKIP {
                debug!("present completemode skip: {ev:?}");
            }
            self.vsync_completed = true;
        } else {
            panic!("on_vsync_completed: ev.serial != self.serial");
        }
    }

    fn present(&mut self, dialog: &mut Dialog) -> Result<()> {
        trace!("present");
        if !self.vsync_completed {
            trace!(
                "a frame (serial {}) already pending for present",
                self.serial
            );
            return Ok(());
        }
        self.serial = self.get_next_serial();
        // The pixmap must be copied. A flipped pixmap stays in use until the next one replaces
        // it, and as there is only one, it would never get idle to be painted again.
        self.conn.present_pixmap(
            self.window,
            self.surface.pixmap(),
            self.serial,
            0,                            // valid
            0,                            // update
            0,                            // x_off
            0,                            // y_off
            0,                            // target_crtc
            0,                            // wait_fence
            0,                            // idle_fence
            present::Option::COPY.into(), // options, see above
            0,                            // target_msc
            0,   // divisor, if 0, the presentation occus after the current field
            0,   // remainder
            &[], // notifiers
        )?;
        self.is_idle = false;
        self.dirty = State::Sync;
        self.vsync_completed = false;

        self.conn.flush()?;
        dialog.set_next_frame();
        Ok(())
    }

    fn get_next_serial(&self) -> u32 {
        self.serial.wrapping_add(1)
    }
}

impl Drop for Backbuffer<'_> {
    fn drop(&mut self) {
        debug!("dropping backbuffer");
        if let Some(eid) = self.eid {
            if let Err(err) =
                self.conn
                    .present_select_input(eid, self.window, present::EventMask::NO_EVENT)
            {
                debug!("present select event clear failed: {err}");
            }
        }
    }
}

#[derive(Debug)]
pub struct XcbSurface<'a> {
    conn: &'a super::Connection,
    pixmap: PixmapWrapper<&'a Connection>,
    surface: cairo::XCBSurface,
    width: u16,
    height: u16,
    drawable: xproto::Drawable,
    depth: u8,
}

impl<'a> XcbSurface<'a> {
    pub fn pixmap(&self) -> xproto::Pixmap {
        self.pixmap.pixmap()
    }

    pub fn new(
        conn: &'a XCBConnection,
        drawable: xproto::Drawable,
        depth: u8,
        visual_type: &xproto::Visualtype,
        width: u16,
        height: u16,
    ) -> Result<Self> {
        let pixmap = PixmapWrapper::create_pixmap(conn, depth, drawable, width, height)?;
        let surface = Self::create(conn, pixmap.pixmap(), visual_type, width, height)?;

        Ok(Self {
            conn,
            pixmap,
            surface,
            width,
            height,
            drawable,
            depth,
        })
    }

    pub fn create(
        conn: &XCBConnection,
        drawable: xproto::Drawable,
        visual_type: &xproto::Visualtype,
        width: u16,
        height: u16,
    ) -> Result<cairo::XCBSurface> {
        let cairo_conn =
            unsafe { cairo::XCBConnection::from_raw_none(conn.get_raw_xcb_connection().cast()) };
        let mut xcb_visualtype: xcb_visualtype_t = (*visual_type).into();
        let cairo_visual = unsafe {
            cairo::XCBVisualType::from_raw_none(ptr::addr_of_mut!(xcb_visualtype).cast())
        };
        let cairo_drawable = cairo::XCBDrawable(drawable);
        trace!("creating cairo::XCBSurface {width}, {height}");
        // Cairo does not draw with every visual, for example with one of 8 bits and a colormap.
        Ok(cairo::XCBSurface::create(
            &cairo_conn,
            &cairo_drawable,
            &cairo_visual,
            width.into(),
            height.into(),
        )
        .with_context(|| {
            format!(
                "cairo cannot draw with the visual {} of the screen",
                visual_type.visual_id
            )
        })?)
    }

    pub fn resize(&mut self, width: u16, height: u16) -> Result<bool> {
        if width <= self.width && height <= self.height {
            return Ok(false);
        }
        // Grow in big steps to not make a new pixmap for every size on the way. A window larger
        // than what can be drawn to is only drawn in part.
        let grow = |old: u16, new: u16| {
            if new > old {
                old.saturating_mul(2).max(new).min(MAX_SIZE)
            } else {
                old
            }
        };
        let new_width = grow(self.width, width);
        let new_height = grow(self.height, height);
        if (new_width, new_height) == (self.width, self.height) {
            return Ok(false);
        }
        debug!("resizing");

        self.setup_pixmap(new_width, new_height)?;
        Ok(true)
    }

    pub fn setup_pixmap(&mut self, new_width: u16, new_height: u16) -> Result<()> {
        let pixmap = PixmapWrapper::create_pixmap(
            self.conn,
            self.depth,
            self.drawable,
            new_width,
            new_height,
        )?;

        let cairo_pixmap = cairo::XCBDrawable(pixmap.pixmap());
        self.surface
            .set_drawable(&cairo_pixmap, new_width.into(), new_height.into())
            .with_context(|| format!("cairo surface of {new_width}x{new_height} pixels"))?;
        self.pixmap = pixmap;

        self.width = new_width;
        self.height = new_height;
        Ok(())
    }
}

impl Drop for XcbSurface<'_> {
    fn drop(&mut self) {
        debug!("dropping xcb surface");
        self.surface.finish();
    }
}

impl Deref for XcbSurface<'_> {
    type Target = cairo::XCBSurface;
    fn deref(&self) -> &Self::Target {
        &self.surface
    }
}

impl AsRef<cairo::Surface> for XcbSurface<'_> {
    fn as_ref(&self) -> &cairo::Surface {
        &self.surface
    }
}

#[allow(non_camel_case_types)]
pub type xcb_visualid_t = u32;

#[derive(Debug, Clone, Copy)]
#[allow(non_camel_case_types)]
#[repr(C)]
pub struct xcb_visualtype_t {
    pub visual_id: xcb_visualid_t,
    pub class: u8,
    pub bits_per_rgb_value: u8,
    pub colormap_entries: u16,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub pad0: [u8; 4],
}

impl From<xproto::Visualtype> for xcb_visualtype_t {
    fn from(value: xproto::Visualtype) -> Self {
        Self {
            visual_id: value.visual_id,
            class: value.class.into(),
            bits_per_rgb_value: value.bits_per_rgb_value,
            colormap_entries: value.colormap_entries,
            red_mask: value.red_mask,
            green_mask: value.green_mask,
            blue_mask: value.blue_mask,
            pad0: [0; 4],
        }
    }
}

// NOTES
// documentation for current versions of the present protocol:
// https://gitlab.freedesktop.org/xorg/proto/xorgproto/-/blob/master/presentproto.txt

// If 'divisor' is zero, then the presentation will occur after the current field:
// https://keithp.com/blogs/Present/
