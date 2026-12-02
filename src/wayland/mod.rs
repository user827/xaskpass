//! Showing the dialog with a Wayland compositor.

use std::collections::VecDeque;
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd};
use std::time::Duration;

use log::{debug, trace, warn};
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::time::Instant;
use wayland_client::backend::WaylandError;
use wayland_client::globals::{registry_queue_init, BindError, GlobalList, GlobalListContents};
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::{self, WlSurface};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::{
    self, WpFractionalScaleV1,
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1::{
    self, ZxdgToplevelDecorationV1,
};
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::{self, XdgToplevel};
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};
use zeroize::Zeroize as _;

mod buffer;
mod cursor;
mod selection;

use crate::backend::{Backend, Button};
use crate::dialog::{self, Action, Answer, Dialog, Prompt};
use crate::errors::{Context as _, Result, Unsupported};
use crate::keyboard::{Keyboard, Keycode};
use crate::{bail, charset, config, Opts};
use buffer::{Backbuffer, Scaling, SCALE_UNIT};
use cursor::Cursors;
use selection::{Offer, Paste, Progress, Selection};

/// How a held key types again when the compositor does not tell it: after this many
/// milliseconds, this many times in a second.
const REPEAT_DELAY: i32 = 600;
const REPEAT_RATE: i32 = 25;

/// The keys of the compositor are numbered from this on in a keymap.
const KEYCODE_OFFSET: u32 = 8;

/// The buttons of the pointer as the kernel numbers them.
const BTN_LEFT: u32 = 0x110;
const BTN_MIDDLE: u32 = 0x112;

/// What the compositor told and what the dialog has to do something about.
enum Event {
    /// The window got a size. One which is not positive is ours to choose.
    Configure {
        serial: u32,
        width: i32,
        height: i32,
        /// Something draws a frame around the window, or it has edges which a frame of its
        /// own does not belong to.
        framed: bool,
    },
    Close,
    FrameDone(WlCallback),
    BufferReleased(WlBuffer),
    Keymap {
        fd: OwnedFd,
        size: u32,
    },
    NoKeymap,
    /// The keys come to the window from now on.
    KeyboardEnter,
    KeyboardLeave,
    Key {
        key: u32,
        pressed: bool,
    },
    Modifiers {
        depressed: u32,
        latched: u32,
        locked: u32,
        group: u32,
    },
    RepeatInfo {
        rate: i32,
        delay: i32,
    },
    /// The seat got a pointer.
    Pointer(WlPointer),
    NoPointer,
    /// The pointer came over the window. The place is in the coordinates of the surface.
    PointerEnter {
        serial: u32,
        x: f64,
        y: f64,
    },
    PointerLeave,
    Motion {
        x: f64,
        y: f64,
    },
    Button {
        button: u32,
        pressed: bool,
    },
    /// How many pixels the compositor wants for a unit of the surface, in parts of
    /// `SCALE_UNIT`.
    Scale(u32),
    /// Another program has something else as the selection, or nothing with `None`.
    Selection {
        selection: Selection,
        offer: Option<Offer>,
    },
}

/// A monitor.
struct Output {
    proxy: WlOutput,
    /// The size of its mode in pixels.
    width: i32,
    height: i32,
    /// It is turned on its side, so the picture is as wide as the mode is high.
    rotated: bool,
    /// How many of its pixels a unit of a surface is on it.
    scale: i32,
}

impl Output {
    /// The width of the picture in pixels, or in the units of a surface with `in_units`.
    fn width(&self, in_units: bool) -> i32 {
        let width = if self.rotated {
            self.height
        } else {
            self.width
        };
        if in_units {
            width / self.scale.max(1)
        } else {
            width
        }
    }
}

/// Where the events of the compositor go when they are read. The ones the dialog has to do
/// something about wait in the queue, and the rest is kept up to date here.
#[derive(Default)]
struct Events {
    queue: VecDeque<Event>,
    /// The size the compositor last gave for the window. It holds from the next configure of
    /// the surface on.
    toplevel_size: (i32, i32),
    /// The window fills the monitor or a side of it. This too holds from the next configure
    /// of the surface on.
    toplevel_fills: bool,
    /// The compositor draws the title bar and the borders of the window.
    decorated: bool,
    outputs: Vec<Output>,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    /// The scale is the whole number the compositor tells for the surface. Otherwise it is
    /// told more exactly some other way, or not at all.
    buffer_scale: bool,
}

impl Events {
    fn push(&mut self, event: Event) {
        self.queue.push_back(event);
    }

    /// The width of the narrowest monitor, as the dialog can show up on any of them. It is in
    /// pixels when the dialog is painted in the scale of the compositor. With `in_units` the
    /// scale is not known, a pixel of the dialog is a unit of the surface, and the width is in
    /// them.
    fn monitor_width(&self, in_units: bool) -> u16 {
        let width = self
            .outputs
            .iter()
            .map(|output| output.width(in_units))
            .filter(|width| *width > 0)
            .min();
        debug!("monitor width: {width:?}, in units: {in_units}");
        width.map_or(dialog::MAX_SIZE, |width| {
            u16::try_from(width).unwrap_or(dialog::MAX_SIZE)
        })
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Events {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // What comes and goes while the dialog is shown is not taken into use.
    }
}

delegate_noop!(Events: WlCompositor);
delegate_noop!(Events: WlShmPool);
delegate_noop!(Events: ZxdgDecorationManagerV1);
delegate_noop!(Events: WpCursorShapeManagerV1);
delegate_noop!(Events: WpCursorShapeDeviceV1);
// The formats of the pixels: the one we use is always there.
delegate_noop!(Events: ignore WlShm);
delegate_noop!(Events: WpViewporter);
delegate_noop!(Events: WpViewport);
delegate_noop!(Events: WpFractionalScaleManagerV1);

impl Dispatch<WlSurface, ()> for Events {
    fn event(
        events: &mut Self,
        _: &WlSurface,
        event: wl_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The rest tells the monitors the window is on.
        if let wl_surface::Event::PreferredBufferScale { factor } = event {
            if let (true, Ok(factor)) = (events.buffer_scale, u32::try_from(factor)) {
                events.push(Event::Scale(factor * SCALE_UNIT));
            }
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            events.push(Event::Scale(scale));
        }
    }
}

impl Dispatch<WlBuffer, ()> for Events {
    fn event(
        events: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            events.push(Event::BufferReleased(buffer.clone()));
        }
    }
}

impl Dispatch<WlCallback, ()> for Events {
    fn event(
        events: &mut Self,
        callback: &WlCallback,
        event: wl_callback::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            events.push(Event::FrameDone(callback.clone()));
        }
    }
}

impl Dispatch<XdgWmBase, ()> for Events {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The compositor asks if we are alive.
        if let xdg_wm_base::Event::Ping { serial } = event {
            trace!("ping");
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for Events {
    fn event(
        events: &mut Self,
        _: &XdgSurface,
        event: xdg_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            let (width, height) = events.toplevel_size;
            events.push(Event::Configure {
                serial,
                width,
                height,
                framed: events.decorated || events.toplevel_fills,
            });
        }
    }
}

impl Dispatch<XdgToplevel, ()> for Events {
    fn event(
        events: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                events.toplevel_size = (width, height);
                events.toplevel_fills = fills(&states);
            }
            xdg_toplevel::Event::Close => events.push(Event::Close),
            _ => {}
        }
    }
}

/// Tells if a window in these states fills the monitor or a side of it. It then has edges
/// where rounded corners would only show what is behind the window.
fn fills(states: &[u8]) -> bool {
    use xdg_toplevel::State;
    states
        .as_chunks::<4>()
        .0
        .iter()
        .filter_map(|state| State::try_from(u32::from_ne_bytes(*state)).ok())
        .any(|state| {
            matches!(
                state,
                State::Maximized
                    | State::Fullscreen
                    | State::TiledLeft
                    | State::TiledRight
                    | State::TiledTop
                    | State::TiledBottom
            )
        })
}

impl Dispatch<ZxdgToplevelDecorationV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            debug!("decoration mode: {mode:?}");
            // The configure of the surface which follows tells the dialog.
            events.decorated = mode == WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        }
    }
}

impl Dispatch<WlOutput, ()> for Events {
    fn event(
        events: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = events.outputs.iter_mut().find(|o| o.proxy == *output) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { transform, .. } => {
                output.rotated = matches!(
                    transform,
                    WEnum::Value(
                        wl_output::Transform::_90
                            | wl_output::Transform::_270
                            | wl_output::Transform::Flipped90
                            | wl_output::Transform::Flipped270
                    )
                );
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                output.width = width;
                output.height = height;
            }
            wl_output::Event::Scale { factor } => output.scale = factor,
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for Events {
    fn event(
        events: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        else {
            return;
        };
        debug!("seat capabilities: {capabilities:?}");
        if capabilities.contains(wl_seat::Capability::Keyboard) {
            if events.keyboard.is_none() {
                events.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        } else if let Some(keyboard) = events.keyboard.take() {
            if keyboard.version() >= 3 {
                keyboard.release();
            }
            events.push(Event::NoKeymap);
        }
        if capabilities.contains(wl_seat::Capability::Pointer) {
            if events.pointer.is_none() {
                let pointer = seat.get_pointer(qh, ());
                events.pointer = Some(pointer.clone());
                events.push(Event::Pointer(pointer));
            }
        } else if let Some(pointer) = events.pointer.take() {
            if pointer.version() >= 3 {
                pointer.release();
            }
            events.push(Event::NoPointer);
        }
    }
}

impl Dispatch<WlPointer, ()> for Events {
    fn event(
        events: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => events.push(Event::PointerEnter {
                serial,
                x: surface_x,
                y: surface_y,
            }),
            wl_pointer::Event::Leave { .. } => events.push(Event::PointerLeave),
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => events.push(Event::Motion {
                x: surface_x,
                y: surface_y,
            }),
            wl_pointer::Event::Button { button, state, .. } => {
                let pressed = state == WEnum::Value(wl_pointer::ButtonState::Pressed);
                events.push(Event::Button { button, pressed });
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Events {
    fn event(
        events: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                    events.push(Event::Keymap { fd, size });
                } else {
                    warn!("unknown keymap format {format:?}");
                    events.push(Event::NoKeymap);
                }
            }
            wl_keyboard::Event::Enter { .. } => events.push(Event::KeyboardEnter),
            wl_keyboard::Event::Leave { .. } => events.push(Event::KeyboardLeave),
            wl_keyboard::Event::Key { key, state, .. } => {
                let pressed = match state {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => true,
                    WEnum::Value(wl_keyboard::KeyState::Released) => false,
                    // A key repeated by the compositor: we asked for a version without it.
                    _ => return,
                };
                events.push(Event::Key { key, pressed });
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => events.push(Event::Modifiers {
                depressed: mods_depressed,
                latched: mods_latched,
                locked: mods_locked,
                group,
            }),
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                events.push(Event::RepeatInfo { rate, delay });
            }
            _ => {}
        }
    }
}

enum State {
    Continue,
    Ready,
    Cancelled,
}

/// A held key which types again.
struct Repeat {
    key: Keycode,
    /// When it types the next time.
    at: Instant,
}

struct Context {
    conn: Connection,
    qh: QueueHandle<Events>,
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    shm: WlShm,
    backbuffer: Backbuffer,
    /// The user can change the size of the window.
    resizable: bool,
    /// There is none before the compositor has given the keymap.
    keyboard: Option<Keyboard>,
    repeat: Option<Repeat>,
    /// How long a key is held before it types again.
    repeat_delay: Duration,
    /// The time between the times a held key types. None if it types only once.
    repeat_interval: Option<Duration>,
    cursor_shape_manager: Option<WpCursorShapeManagerV1>,
    /// Sets the cursor of the pointer. There is none without a pointer or when the compositor
    /// does not have the cursors by their names.
    cursor_shape_device: Option<WpCursorShapeDeviceV1>,
    /// The cursors as pictures, when the compositor does not have them by their names.
    cursors: Option<Cursors>,
    /// The pointer the pictures are set for.
    wl_pointer: Option<WlPointer>,
    /// Tells the compositor which time over the window a cursor is set for.
    pointer_serial: u32,
    /// Where the pointer is over the dialog, in the coordinates of the dialog.
    pointer: Option<(f64, f64)>,
    /// What can be pasted. The compositor tells these when the window has the keyboard.
    clipboard: Option<Offer>,
    primary: Option<Offer>,
    /// The selection which is being pasted.
    paste: Option<Paste>,
    startup_time: Instant,
    first_configure_received: bool,
}

impl Context {
    fn set_repeat_info(&mut self, rate: i32, delay: i32) {
        debug!("key repeat: {rate} in a second after {delay}ms");
        self.repeat_delay = Duration::from_millis(u64::try_from(delay).unwrap_or(0));
        self.repeat_interval = u32::try_from(rate)
            .ok()
            .filter(|rate| *rate > 0)
            .map(|rate| Duration::from_secs(1) / rate);
        if self.repeat_interval.is_none() {
            self.repeat = None;
        }
    }

    /// Takes the keymap the compositor gave into use.
    fn set_keymap(&mut self, dialog: &mut Dialog, fd: &OwnedFd, size: u32) -> Result<()> {
        debug!("keymap of {size} bytes");
        let len = size as usize;
        if len == 0 {
            bail!("the keymap of the compositor is empty");
        }
        // The compositor wants the keymap to be mapped privately.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("mapping the keymap")?;
        }
        // SAFETY: the mapping is `len` bytes and it is there until it is unmapped below.
        let text = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
        let keyboard = match self.keyboard.take() {
            Some(mut keyboard) => keyboard.set_keymap(text).map(|()| keyboard),
            None => Keyboard::from_keymap(text),
        };
        unsafe { libc::munmap(ptr, len) };
        let keyboard = keyboard.context("the keymap of the compositor")?;
        dialog.set_keyboard(&keyboard);
        // The new keymap starts with no modifiers until the compositor tells them: what is
        // typed is not in capitals, whatever was told with the keymap before.
        dialog.set_caps_lock(keyboard.caps_lock());
        self.keyboard = Some(keyboard);
        // The key which is held can be another one now.
        self.repeat = None;
        Ok(())
    }

    fn key_pressed(&mut self, dialog: &mut Dialog, key: Keycode) -> Result<State> {
        let action = dialog.handle_key_press(key, self)?;
        trace!("action {action:?}");
        Ok(match action {
            Action::Ok => State::Ready,
            Action::Cancel => State::Cancelled,
            Action::Nothing => State::Continue,
            _ => unreachable!(),
        })
    }

    fn set_cursor(&mut self, shape: Shape) {
        if let Some(device) = &self.cursor_shape_device {
            device.set_shape(self.pointer_serial, shape);
        } else if let (Some(cursors), Some(pointer)) = (&mut self.cursors, &self.wl_pointer) {
            cursors.set(
                &self.conn,
                &self.shm,
                pointer,
                self.pointer_serial,
                shape,
                self.backbuffer.scale(),
            );
        }
    }

    /// The place in the coordinates of the dialog, given in the ones of the surface.
    fn to_dialog(&self, x: f64, y: f64) -> (f64, f64) {
        let scale = self.backbuffer.scale();
        self.backbuffer
            .cr
            .device_to_user(x * scale, y * scale)
            .expect("cairo device_to_user")
    }

    /// Tells the compositor the size the dialog has by itself. It holds from the next picture
    /// on.
    fn set_size_limits(&self, dialog: &Dialog) {
        let (width, height) = self.backbuffer.dialog_size(dialog);
        self.toplevel.set_min_size(width, height);
        if !self.resizable {
            self.toplevel.set_max_size(width, height);
        }
    }

    /// Asks for the selection. It gets pasted to the dialog when its owner has written it.
    fn paste(&mut self, selection: Selection) -> Result<()> {
        if let Some(paste) = &self.paste {
            // The owner of the selection might never write it. That must not disable pasting
            // for good.
            if paste.started.elapsed() < selection::TIMEOUT {
                warn!("a paste is already in progress");
                return Ok(());
            }
            warn!("the previous paste timed out");
            self.paste = None;
        }
        let offer = match selection {
            Selection::Clipboard => &self.clipboard,
            Selection::Primary => &self.primary,
        };
        let Some(offer) = offer else {
            debug!("there is nothing to paste");
            return Ok(());
        };
        self.paste = Paste::new(offer)?;
        if self.paste.is_none() {
            warn!("the selection is not text");
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn handle_event(&mut self, dialog: &mut Dialog, event: Event) -> Result<State> {
        match event {
            Event::Configure {
                serial,
                width,
                height,
                framed,
            } => {
                trace!("configure w: {width}, h: {height}");
                dialog.set_framed(framed);
                if !self.first_configure_received {
                    debug!(
                        "time until first configure {}ms",
                        self.startup_time.elapsed().as_millis()
                    );
                    self.first_configure_received = true;
                }
                self.xdg_surface.ack_configure(serial);
                self.backbuffer
                    .configure((width > 0 && height > 0).then_some((width, height)));
            }
            Event::Close => {
                debug!("close requested");
                return Ok(State::Cancelled);
            }
            Event::FrameDone(callback) => self.backbuffer.on_frame_done(&callback),
            Event::BufferReleased(buffer) => self.backbuffer.on_release(&buffer),
            Event::Keymap { fd, size } => self.set_keymap(dialog, &fd, size)?,
            Event::NoKeymap => {
                debug!("no keyboard");
                self.keyboard = None;
                self.repeat = None;
            }
            Event::KeyboardEnter => dialog.set_focused(true),
            Event::KeyboardLeave => {
                // The release of a held key goes to another window.
                self.repeat = None;
                dialog.set_focused(false);
            }
            Event::Key { key, pressed } => {
                let Some(keyboard) = &self.keyboard else {
                    return Ok(State::Continue);
                };
                let key = key + KEYCODE_OFFSET;
                if pressed {
                    // A key which does not repeat, like Shift, leaves the held one repeating.
                    if self.repeat_interval.is_some() && keyboard.key_repeats(key) {
                        self.repeat = Some(Repeat {
                            key,
                            at: Instant::now() + self.repeat_delay,
                        });
                    }
                    return self.key_pressed(dialog, key);
                }
                // The released keys tell the keys of the passphrase like the pressed ones do, so
                // they are not logged.
                if self.repeat.as_ref().is_some_and(|repeat| repeat.key == key) {
                    self.repeat = None;
                }
            }
            Event::Modifiers {
                depressed,
                latched,
                locked,
                group,
            } => {
                if let Some(keyboard) = &mut self.keyboard {
                    keyboard.update_mask(depressed, latched, locked, 0, 0, group);
                    dialog.set_caps_lock(keyboard.caps_lock());
                }
            }
            Event::RepeatInfo { rate, delay } => self.set_repeat_info(rate, delay),
            Event::Pointer(pointer) => {
                self.cursor_shape_device = self
                    .cursor_shape_manager
                    .as_ref()
                    .map(|manager| manager.get_pointer(&pointer, &self.qh, ()));
                self.wl_pointer = Some(pointer);
            }
            Event::NoPointer => {
                debug!("no pointer");
                self.wl_pointer = None;
                if let Some(device) = self.cursor_shape_device.take() {
                    device.destroy();
                }
                if self.pointer.take().is_some() {
                    dialog.handle_leave(self)?;
                }
            }
            Event::PointerEnter { serial, x, y } => {
                self.pointer_serial = serial;
                // The cursor is what the window the pointer came from left it as.
                self.set_cursor(Shape::Default);
                let (x, y) = self.to_dialog(x, y);
                self.pointer = Some((x, y));
                dialog.handle_motion(x, y, self)?;
            }
            // No motion tells that the pointer is not over anything in the dialog anymore.
            Event::PointerLeave => {
                self.pointer = None;
                dialog.handle_leave(self)?;
            }
            Event::Motion { x, y } => {
                let (x, y) = self.to_dialog(x, y);
                self.pointer = Some((x, y));
                dialog.handle_motion(x, y, self)?;
            }
            Event::Button { button, pressed } => {
                trace!(
                    "button {}: {button:#x}",
                    if pressed { "press" } else { "release" }
                );
                let Some((x, y)) = self.pointer else {
                    return Ok(State::Continue);
                };
                let button = match button {
                    BTN_LEFT => Button::Left,
                    BTN_MIDDLE => Button::Middle,
                    _ => Button::Other,
                };
                let action = dialog.handle_button_press(button, x, y, !pressed, self)?;
                match action {
                    Action::Ok => return Ok(State::Ready),
                    Action::Cancel => return Ok(State::Cancelled),
                    Action::Nothing => {}
                    _ => unreachable!(),
                }
            }
            Event::Scale(scale) => {
                if self.backbuffer.set_scale(scale) {
                    // In the units of the surface the dialog can be a bit of another size now.
                    self.set_size_limits(dialog);
                }
            }
            Event::Selection { selection, offer } => {
                trace!("{selection:?} selection: {}", offer.is_some());
                match selection {
                    Selection::Clipboard => self.clipboard = offer,
                    Selection::Primary => self.primary = offer,
                }
            }
        }
        Ok(State::Continue)
    }

    /// Sends what we have asked of the compositor.
    fn flush(&self) -> Result<()> {
        match self.conn.flush() {
            // The rest goes with the next flush.
            Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {
                debug!("the compositor does not take more requests now");
                Ok(())
            }
            ret => Ok(ret?),
        }
    }

    /// Runs the dialog until the user answers it. `None` tells it was cancelled.
    async fn run_events(
        &mut self,
        mut queue: EventQueue<Events>,
        mut events: Events,
        mut dialog: Dialog,
    ) -> Result<Option<Answer>> {
        dialog.init_events();
        // SAFETY: the connection owns the descriptor and keeps it open and unchanged for as long
        // as it lives, and it outlives `fd`.
        let fd = unsafe {
            AsyncFd::register_with_interest(self.conn.as_fd().as_raw_fd(), Interest::READABLE)
        }
        .map_err(std::io::Error::from)
        .context("asyncfd failed")?;
        let mut state = State::Continue;
        while matches!(state, State::Continue) {
            queue.dispatch_pending(&mut events)?;
            while let Some(event) = events.queue.pop_front() {
                state = self.handle_event(&mut dialog, event)?;
                if !matches!(state, State::Continue) {
                    break;
                }
            }
            if !matches!(state, State::Continue) {
                break;
            }
            self.backbuffer
                .commit(&mut dialog, &self.surface, &self.shm, &self.qh)?;
            self.flush()?;

            // Nothing else reads the connection, so this only tells that we are about to.
            let Some(guard) = queue.prepare_read() else {
                continue;
            };
            let repeat_at = self.repeat.as_ref().map(|repeat| repeat.at);
            let paste = &mut self.paste;
            tokio::select! {
                action = dialog.handle_events() => {
                    if matches!(action, Action::Cancel) {
                        state = State::Cancelled;
                    }
                }
                ready = fd.readable() => {
                    let mut ready = ready.context("wayland fd poll")?;
                    match guard.read() {
                        Ok(_) => {}
                        Err(WaylandError::Io(err))
                            if err.kind() == std::io::ErrorKind::WouldBlock =>
                        {
                            ready.clear_ready();
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
                () = tokio::time::sleep_until(repeat_at.unwrap_or_else(Instant::now)),
                    if repeat_at.is_some() =>
                {
                    if let (Some(repeat), Some(interval)) =
                        (&mut self.repeat, self.repeat_interval)
                    {
                        let key = repeat.key;
                        // Counted from now and not from when the key was to type: after a pause
                        // the key does not type all at once what it missed.
                        repeat.at = Instant::now() + interval;
                        state = self.key_pressed(&mut dialog, key)?;
                    }
                }
                progress = async { paste.as_mut().expect("a paste").read().await },
                    if paste.is_some() =>
                {
                    match progress? {
                        Progress::More => {}
                        Progress::Done => {
                            if let Some(mut text) = self.paste.take().and_then(Paste::into_text) {
                                dialog.paste(&text);
                                text.zeroize();
                            }
                        }
                        Progress::TooLong => {
                            warn!("the selection is too long to be a passphrase");
                            self.paste = None;
                        }
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        match state {
            State::Continue => unreachable!(),
            State::Ready => Ok(Some(dialog.into_answer())),
            State::Cancelled => Ok(None),
        }
    }
}

impl Backend for Context {
    fn keyboard(&self) -> &Keyboard {
        self.keyboard
            .as_ref()
            .expect("a key is handled only with a keymap")
    }

    fn set_default_cursor(&mut self) -> Result<()> {
        self.set_cursor(Shape::Default);
        Ok(())
    }

    fn set_input_cursor(&mut self) -> Result<()> {
        trace!("set input cursor");
        self.set_cursor(Shape::Text);
        Ok(())
    }

    fn paste_primary(&mut self) -> Result<()> {
        trace!("primary selection");
        self.paste(Selection::Primary)
    }

    fn paste_clipboard(&mut self) -> Result<()> {
        trace!("clipboard");
        self.paste(Selection::Clipboard)
    }
}

/// Connects to the compositor the environment tells about.
pub fn connect() -> Result<Connection> {
    Ok(Connection::connect_to_env().context("Wayland connect")?)
}

/// Takes into use something the compositor has to have.
fn bind<I>(
    globals: &GlobalList,
    qh: &QueueHandle<Events>,
    versions: std::ops::RangeInclusive<u32>,
) -> Result<I>
where
    I: Proxy + 'static,
    Events: Dispatch<I, ()>,
{
    globals.bind(qh, versions, ()).map_err(|err| {
        let name = I::interface().name;
        match err {
            BindError::NotPresent => Unsupported(format!("the compositor has no {name}")),
            BindError::UnsupportedVersion => {
                Unsupported(format!("the {name} of the compositor is too old"))
            }
        }
        .into()
    })
}

/// The monitors of the compositor. It tells their modes later.
fn outputs(globals: &GlobalList, qh: &QueueHandle<Events>) -> Vec<Output> {
    globals.contents().with_list(|list| {
        list.iter()
            .filter(|global| global.interface == "wl_output")
            .map(|global| Output {
                // The mode has been there from the beginning, the scale from the version 2 on.
                proxy: globals
                    .registry()
                    .bind(global.name, global.version.min(2), qh, ()),
                width: 0,
                height: 0,
                rotated: false,
                scale: 1,
            })
            .collect()
    })
}

/// Asks the compositor to draw the title bar and the borders of the window: we draw no title
/// bar. Tells if the compositor can do it. What it does is told when the window is configured.
fn decorate(globals: &GlobalList, qh: &QueueHandle<Events>, toplevel: &XdgToplevel) -> bool {
    if let Ok(manager) = globals.bind::<ZxdgDecorationManagerV1, _, _>(qh, 1..=1, ()) {
        manager
            .get_toplevel_decoration(toplevel, qh, ())
            .set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        true
    } else {
        debug!("the compositor does not decorate windows");
        false
    }
}

/// Asks the compositor to tell the scale it wants for the surface, in the best way it has.
fn scaling(
    globals: &GlobalList,
    qh: &QueueHandle<Events>,
    compositor: &WlCompositor,
    surface: &WlSurface,
) -> Scaling {
    match (
        globals.bind::<WpFractionalScaleManagerV1, _, _>(qh, 1..=1, ()),
        globals.bind::<WpViewporter, _, _>(qh, 1..=1, ()),
    ) {
        (Ok(fractional_scale_manager), Ok(viewporter)) => {
            fractional_scale_manager.get_fractional_scale(surface, qh, ());
            Scaling::Viewport(viewporter.get_viewport(surface, qh, ()))
        }
        // The scale of a surface is told from the version 6 on.
        _ if compositor.version() >= 6 => Scaling::Buffer,
        _ => {
            debug!("the compositor does not tell its scale");
            Scaling::None
        }
    }
}

pub async fn run(
    conn: Connection,
    config: config::Config,
    opts: Opts,
    prompt: Prompt,
    startup_time: Instant,
) -> Result<Option<Answer>> {
    debug!("connected to the compositor");
    // The label is what the one who started the dialog wrote, in the way it writes text.
    let label = opts.label.as_deref().map(charset::to_utf8_lossy);

    let (globals, mut queue) = registry_queue_init::<Events>(&conn).context("Wayland globals")?;
    let qh = queue.handle();
    let mut events = Events::default();

    let compositor: WlCompositor = bind(&globals, &qh, 1..=6)?;
    let shm: WlShm = bind(&globals, &qh, 1..=1)?;
    let wm_base: XdgWmBase = bind(&globals, &qh, 1..=1)?;
    // How a held key repeats is told from the version 4 on.
    let seat: Option<WlSeat> = globals.bind(&qh, 1..=5, ()).ok();
    if seat.is_none() {
        warn!("the compositor has no seat: there is no keyboard and no pointer");
    }
    let cursor_shape_manager: Option<WpCursorShapeManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    // Without a cursor from us the pointer keeps the one of the window it came from.
    let cursors = cursor_shape_manager.is_none().then(|| {
        debug!("the compositor does not have the cursors by their names");
        Cursors::new(&compositor, &qh)
    });
    events.outputs = outputs(&globals, &qh);
    // Only a passphrase can be pasted.
    if let (Some(seat), Prompt::Entry) = (&seat, prompt) {
        selection::listen(&globals, &qh, seat);
    }
    // The modes of the monitors are needed when the dialog gets laid out, and what the seat
    // has has to be asked for before the window so that the keymap comes before the first
    // picture is asked for.
    queue.roundtrip(&mut events)?;

    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title(crate::window_title(
        config.title,
        config.show_hostname,
        &crate::hostname(),
    ));
    toplevel.set_app_id(opts.name);
    events.decorated = decorate(&globals, &qh, &toplevel);
    let scaling = scaling(&globals, &qh, &compositor, &surface);
    events.buffer_scale = matches!(scaling, Scaling::Buffer);
    // The compositor answers this with the size of the window.
    surface.commit();
    let scale = if matches!(scaling, Scaling::None) {
        conn.flush()?;
        None
    } else {
        // A compositor which knows where the window is going to be tells the scale already.
        // The dialog is laid out for it then, and not painted again when the scale comes.
        queue.roundtrip(&mut events)?;
        events.queue.iter().rev().find_map(|event| match event {
            Event::Scale(scale) => Some(*scale),
            _ => None,
        })
    };

    if config.grab_keyboard {
        debug!("the keyboard cannot be grabbed with Wayland: the other programs do not see the keys anyway");
    }

    let mut backbuffer = Backbuffer::new(
        compositor.version() >= 4,
        scaling,
        scale.unwrap_or(SCALE_UNIT),
    )?;
    let mut dialog = Dialog::new(
        config.dialog,
        &backbuffer.cr,
        label.as_deref(),
        prompt,
        // The dialog is not laid out again when the scale comes later: the label has to fit
        // on the monitor with the size the dialog has now.
        events.monitor_width(scale.is_none()),
        opts.debug,
    )?;
    dialog.checked_window_size(&backbuffer.cr)?;
    // Without a frame from the compositor the dialog paints its own. A compositor which was
    // only asked for one is taken to draw it until it tells otherwise.
    dialog.set_framed(events.decorated);

    debug!("dialog init");
    backbuffer.init(&mut dialog)?;

    let mut context = Context {
        conn,
        qh,
        surface,
        xdg_surface,
        toplevel,
        shm,
        backbuffer,
        resizable: config.resizable,
        keyboard: None,
        repeat: None,
        repeat_delay: Duration::ZERO,
        repeat_interval: None,
        cursor_shape_manager,
        cursor_shape_device: None,
        cursors,
        wl_pointer: None,
        pointer_serial: 0,
        pointer: None,
        clipboard: None,
        primary: None,
        paste: None,
        startup_time,
        first_configure_received: false,
    };
    context.set_repeat_info(REPEAT_RATE, REPEAT_DELAY);
    context.set_size_limits(&dialog);
    debug!("init took {}ms", startup_time.elapsed().as_millis());

    context.run_events(queue, events, dialog).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_which_fill() {
        let states = |states: &[xdg_toplevel::State]| -> Vec<u8> {
            states
                .iter()
                .flat_map(|state| u32::from(*state).to_ne_bytes())
                .collect()
        };
        assert!(!fills(&[]));
        assert!(!fills(&states(&[
            xdg_toplevel::State::Activated,
            xdg_toplevel::State::Resizing
        ])));
        assert!(fills(&states(&[
            xdg_toplevel::State::Activated,
            xdg_toplevel::State::Maximized
        ])));
        assert!(fills(&states(&[xdg_toplevel::State::TiledLeft])));
        // A state which is not known yet.
        assert!(!fills(&1000_u32.to_ne_bytes()));
    }
}
