use anyhow::Context;
use log::{debug, info, trace, warn};
use tokio::io::unix::AsyncFd;
use tokio::time::{Duration, Instant};
use x11rb::connection::Connection as _;
use x11rb::connection::RequestConnection;
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::EventMask;
use x11rb::protocol::xproto::{self, ConnectionExt as _, CursorWrapper, WindowWrapper};
use x11rb::protocol::Event;
use zeroize::Zeroize;

use super::backbuffer::Backbuffer;
use super::Connection;
use crate::backend::{Backend, Button};
use crate::dialog::{Action, Answer, Dialog};
use crate::errors::{Error, Result, Unsupported};
use crate::keyboard::{self, Keyboard};

/// How long the owner of a selection is waited for before another paste can be tried.
const XSEL_TIMEOUT: Duration = Duration::from_secs(1);

/// The bit of `same_screen_focus` which tells that the pointer is on the screen of the window.
const SAME_SCREEN: u8 = 0x02;

/// A selection the owner has been asked for.
struct XselRequest {
    selection: xproto::Atom,
    /// The property of the dialog window where the owner is to store the selection.
    property: xproto::Atom,
    started: Instant,
}

enum State {
    Continue,
    Ready,
    Cancelled,
}

pub struct Config<'a> {
    pub xfd: &'a AsyncFd<Connection>,
    pub backbuffer: Backbuffer<'a>,
    pub window: WindowWrapper<&'a Connection>,
    pub keyboard: keyboard::x11::Keyboard<'a>,
    pub atoms: super::AtomCollection,
    pub width: u16,
    pub height: u16,
    pub grab_keyboard: bool,
    pub startup_time: Instant,
    pub input_cursor: Option<CursorWrapper<&'a Connection>>,
    pub compositor_atom: Option<xproto::Atom>,
    pub debug: bool,
    pub cycle_deadline: u128,
    pub root: xproto::Window,
}

#[allow(clippy::struct_excessive_bools)]
pub struct XContext<'a> {
    config: Config<'a>,
    keyboard_grabbed: bool,
    first_expose_received: bool,
    xsel_request: Option<XselRequest>,
    /// Properties no request is using.
    xsel_free: Vec<xproto::Atom>,
    /// Properties of the requests which were given up. Their owners can still store a selection
    /// there, so they cannot be used for another request before that.
    xsel_abandoned: Vec<xproto::Atom>,
    xfd_eagain: bool,
    xcb_events_queued_maybe: bool,
    x_unflushed_count: u32,
    max_work_time: u128,
}

impl<'a> Config<'a> {
    pub fn conn(&self) -> &'a Connection {
        self.xfd.get_ref()
    }
}

impl<'a> XContext<'a> {
    pub fn conn(&self) -> &'a Connection {
        self.config.conn()
    }

    pub fn new(config: Config<'a>) -> Result<Self> {
        if let Some(compositor_atom) = config.compositor_atom {
            config
                .conn()
                .extension_information(xfixes::X11_EXTENSION_NAME)?
                .ok_or_else(|| Unsupported("x11 xfixes extension required".into()))?;
            let (major, minor) = xfixes::X11_XML_VERSION;
            let version_cookie = config.conn().xfixes_query_version(major, minor)?;
            if log::log_enabled!(log::Level::Debug) {
                let version = version_cookie.reply()?;
                debug!(
                    "xfixes version {}.{}",
                    version.major_version, version.minor_version
                );
            }

            config.conn().xfixes_select_selection_input(
                config.window.window(),
                compositor_atom,
                xfixes::SelectionEventMask::SET_SELECTION_OWNER
                    | xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE,
            )?;
        }
        let xsel_free = vec![config.atoms.XSEL_DATA];
        Ok(Self {
            config,
            keyboard_grabbed: false,
            first_expose_received: false,
            xsel_request: None,
            xsel_free,
            xsel_abandoned: Vec::new(),
            xfd_eagain: false,
            xcb_events_queued_maybe: true, // assume there are to be safe
            x_unflushed_count: 0,
            max_work_time: 0,
        })
    }

    // Handles an event from X server.
    // TODO errors for discarded replies might still be pending in x11rb/xcb after this returns Ok(None)
    fn xcb_dequeue(&mut self, dialog: &mut Dialog) -> Result<Option<State>> {
        let mut state = None;
        while state.is_none() && self.xcb_dirty() {
            self.xcb_events_queued_maybe = true;
            // poll_for_event might not read from the fd until EAGAIN if there were pending errors
            if let Some(event) = self.conn().poll_for_event()? {
                // TODO after poll_for_event there might be pending errors queued by the xcb
                if self.config.debug {
                    trace!("event {event:?}");
                }
                state = Some(self.handle_event(dialog, event)?);
            } else {
                self.xfd_eagain = true;
                self.xcb_events_queued_maybe = false;
            }
            if state.is_some() {
                self.x_unflushed_count += 1;
            }
            // Flush once all the events in the queue have been handled
            if (state.is_none() && self.x_unflushed_count > 0) || self.x_unflushed_count > 10 {
                self.flush(dialog)?;
            } else {
                trace!("not flushing");
            }
        }
        Ok(state)
    }

    fn xcb_dirty(&self) -> bool {
        !self.xfd_eagain || self.xcb_events_queued_maybe
    }

    fn flush(&mut self, dialog: &mut Dialog) -> Result<()> {
        trace!("flush after {} events/replies", self.x_unflushed_count);
        // Xcb might queue something on flush and other commands
        self.xcb_events_queued_maybe = true;
        // TODO do not draw if the window is not exposed at all
        self.config.backbuffer.commit(dialog)?;
        self.conn().flush()?;
        self.x_unflushed_count = 0;
        Ok(())
    }

    fn stopwatch_stop(&mut self, timestamp: Instant) {
        let duration = timestamp.elapsed().as_micros();
        if duration > self.max_work_time {
            self.max_work_time = duration;
            debug!("event cycle took {duration}μs, new max");
        } else {
            trace!(
                "event cycle took {}μs, max {}μs",
                duration,
                self.max_work_time
            );
        }
        if duration > self.config.cycle_deadline {
            warn!("event cycle took {duration}μs");
        }
    }

    /// Runs the dialog until the user answers it. `None` tells it was cancelled.
    pub async fn run_events(&mut self, mut dialog: Dialog) -> Result<Option<Answer>> {
        dialog.init_events();
        self.flush(&mut dialog)?;
        tokio::pin! { let events_ready = self.config.xfd.readable(); }
        let mut xcb_fd_guard = None;
        let mut state = State::Continue;
        while matches!(state, State::Continue) {
            trace!("event loop cycle start: xcb_dirty: {}", self.xcb_dirty());
            tokio::select! {
                action = dialog.handle_events() => {
                    let timestamp = Instant::now();
                    self.flush(&mut dialog)?;
                    if matches!(action, Action::Cancel) {
                        state = State::Cancelled;
                    }
                    self.stopwatch_stop(timestamp);
                }
                events_guard = &mut events_ready, if !self.xcb_dirty() => {
                    trace!("xfd returned ready");
                    self.xfd_eagain = false;
                    xcb_fd_guard = Some(events_guard.context("xfd poll")?);
                    events_ready.set(self.config.xfd.readable());
                }
                () = async {}, if self.xcb_dirty() => {
                    let timestamp = Instant::now();
                    if let Some(s) = self.xcb_dequeue(&mut dialog)? {
                        state = s;
                    } else {
                        assert!(
                            !self.xcb_dirty(),
                            "nothing found but still dirty: eagain {}, events {}",
                            self.xfd_eagain,
                            self.xcb_events_queued_maybe,
                            );
                        if let Some(ref mut guard) = xcb_fd_guard {
                            guard.clear_ready();
                            trace!("xfd clear ready");
                            xcb_fd_guard = None;
                        }

                    }
                    self.stopwatch_stop(timestamp);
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

    fn convert_selection(&mut self, selection: xproto::Atom) -> Result<()> {
        if let Some(request) = &self.xsel_request {
            // The owner of the selection might never answer. That must not disable pasting for
            // good.
            if request.started.elapsed() < XSEL_TIMEOUT {
                warn!("xsel already in progress");
                return Ok(());
            }
            warn!("previous xsel request timed out");
            // The owner might answer after all. With a property of its own the late answer
            // cannot be taken for the answer to the new request.
            self.xsel_abandoned.push(request.property);
            self.xsel_request = None;
        }
        let property = if let Some(property) = self.xsel_free.pop() {
            property
        } else {
            // Every property is in one of the lists, so the name is not in use.
            let name = format!("XSEL_DATA_{}", self.xsel_abandoned.len());
            self.conn()
                .intern_atom(false, name.as_bytes())?
                .reply()?
                .atom
        };
        self.conn().convert_selection(
            self.config.window.window(),
            selection,
            self.config.atoms.UTF8_STRING,
            property,
            x11rb::CURRENT_TIME,
        )?;
        self.xsel_request = Some(XselRequest {
            selection,
            property,
            started: Instant::now(),
        });
        Ok(())
    }

    /// Reads the selection a `SelectionNotify` tells about. Only the answer to the request in
    /// progress is accepted, as anyone can send the event and an owner can answer a request which
    /// was already given up.
    fn read_selection(&mut self, sn: &xproto::SelectionNotifyEvent) -> Result<Option<Vec<u8>>> {
        let window = self.config.window.window();
        if sn.requestor != window {
            warn!("selection notify for another window");
            return Ok(None);
        }
        if sn.property == x11rb::NONE {
            // The owner refused. The event does not tell the property of the request.
            match self.xsel_request.take() {
                Some(request) if request.selection == sn.selection => {
                    warn!("invalid selection");
                    if self.xsel_abandoned.is_empty() {
                        self.xsel_free.push(request.property);
                    } else {
                        // This can be the refusal of an abandoned request for the same selection.
                        self.xsel_abandoned.push(request.property);
                    }
                }
                request => {
                    debug!("selection refused but it is not waited for");
                    self.xsel_request = request;
                }
            }
            return Ok(None);
        }
        let waited = self.xsel_request.as_ref().map(|request| request.property);
        if waited != Some(sn.property) {
            if let Some(i) = self
                .xsel_abandoned
                .iter()
                .position(|property| *property == sn.property)
            {
                debug!("discarding the answer to an abandoned selection request");
                // Asking for no data tells the type without reading the selection.
                let reply = self
                    .conn()
                    .get_property(
                        false,
                        window,
                        sn.property,
                        xproto::GetPropertyType::ANY,
                        0,
                        0,
                    )?
                    .reply()?;
                // Deleting an INCR property would ask the owner to start sending the data.
                if reply.type_ != self.config.atoms.INCR {
                    self.conn().delete_property(window, sn.property)?;
                    self.xsel_abandoned.swap_remove(i);
                    self.xsel_free.push(sn.property);
                }
            } else {
                warn!("got selection notify but xsel not in progress");
            }
            return Ok(None);
        }
        self.xsel_request = None;
        let selection = self
            .conn()
            .get_property(
                false,
                window,
                sn.property,
                xproto::GetPropertyType::ANY,
                0,
                u32::MAX,
            )?
            .reply()?;
        // TODO
        if selection.type_ == self.config.atoms.INCR {
            warn!("Selection too big and INCR selection not implemented");
            // Deleting the property would ask the owner to start sending the data, and it does
            // that also when the property gets deleted after another request used it.
            self.xsel_abandoned.push(sn.property);
            return Ok(None);
        }
        // Do not leave the selection readable on the window.
        self.conn().delete_property(window, sn.property)?;
        self.xsel_free.push(sn.property);
        if selection.format != 8 {
            warn!("invalid selection format {}", selection.format);
            return Ok(None);
        }
        Ok(Some(selection.value))
    }

    /// Tells the dialog where the pointer is over it. The place is in the pixels of the window.
    fn pointer_at(&mut self, dialog: &mut Dialog, x: i16, y: i16) -> Result<()> {
        let (x, y) = self
            .config
            .backbuffer
            .cr
            .device_to_user(f64::from(x), f64::from(y))
            .expect("cairo device_to_user");
        dialog.handle_motion(x, y, self)
    }

    #[allow(clippy::too_many_lines)]
    fn handle_event(&mut self, dialog: &mut Dialog, event: Event) -> Result<State> {
        match event {
            Event::Error(error) => {
                return Err(Error::X11(error));
            }
            Event::Expose(expose_event) => {
                if expose_event.count > 0 {
                    return Ok(State::Continue);
                }

                self.config.backbuffer.set_exposed();

                if !self.first_expose_received {
                    debug!(
                        "time until first expose {}ms",
                        self.config.startup_time.elapsed().as_millis()
                    );
                    self.first_expose_received = true;
                }

                if self.config.grab_keyboard && !self.keyboard_grabbed {
                    debug!("grabbing keyboard");
                    let gk = self
                        .conn()
                        .grab_keyboard(
                            false,
                            self.config.window.window(),
                            x11rb::CURRENT_TIME,
                            xproto::GrabMode::ASYNC,
                            xproto::GrabMode::ASYNC,
                        )?
                        .reply()?;
                    let grabbed = gk.status;
                    match grabbed {
                        xproto::GrabStatus::SUCCESS => debug!("keyboard grab succeeded"),
                        // Not by us: grabbing again what we already have succeeds.
                        xproto::GrabStatus::ALREADY_GRABBED => warn!(
                            "could not grab the keyboard: another program has grabbed it. \
                             The passphrase can be typed only while the dialog has the focus"
                        ),
                        _ => warn!("could not grab the keyboard: {grabbed:?}"),
                    }
                }
            }
            Event::ConfigureNotify(ev) => {
                if self.config.width != ev.width || self.config.height != ev.height {
                    trace!("resize event w: {}, h: {}", ev.width, ev.height);
                    self.config.width = ev.width;
                    self.config.height = ev.height;
                    self.config.backbuffer.resize_requested = Some((ev.width, ev.height));
                }
            }
            Event::MotionNotify(me) => {
                if me.same_screen {
                    self.pointer_at(dialog, me.event_x, me.event_y)?;
                } else {
                    trace!("not same screen");
                }
            }
            // The pointer has not moved when the window shows up under it, or when a grab of
            // another program ends: this is all that tells where it is then.
            Event::EnterNotify(ee) => {
                if ee.same_screen_focus & SAME_SCREEN != 0 {
                    self.pointer_at(dialog, ee.event_x, ee.event_y)?;
                } else {
                    trace!("not same screen");
                }
            }
            // No motion tells that the pointer is not over anything in the dialog anymore.
            Event::LeaveNotify(..) => {
                dialog.handle_leave(self)?;
            }
            // both events have the same structure
            Event::ButtonPress(bp) | Event::ButtonRelease(bp) => {
                let isrelease = matches!(event, Event::ButtonRelease(_));
                trace!(
                    "button {}: {:?}",
                    if isrelease { "release" } else { "press" },
                    bp
                );
                if !bp.same_screen {
                    trace!("not same screen");
                    return Ok(State::Continue);
                }
                let (x, y) = self
                    .config
                    .backbuffer
                    .cr
                    .device_to_user(f64::from(bp.event_x), f64::from(bp.event_y))
                    .expect("cairo device_to_user");
                let button = match xproto::ButtonIndex::from(bp.detail) {
                    xproto::ButtonIndex::M1 => Button::Left,
                    xproto::ButtonIndex::M2 => Button::Middle,
                    _ => Button::Other,
                };
                let action = dialog.handle_button_press(button, x, y, isrelease, self)?;
                match action {
                    Action::Ok => return Ok(State::Ready),
                    Action::Cancel => return Ok(State::Cancelled),
                    Action::Nothing => {}
                    _ => unreachable!(),
                }
            }
            Event::KeyPress(key_press) => {
                let action = dialog.handle_key_press(key_press.detail.into(), self)?;
                trace!("action {action:?}");
                match action {
                    Action::Ok => return Ok(State::Ready),
                    Action::Cancel => return Ok(State::Cancelled),
                    Action::Nothing => {}
                    _ => unreachable!(),
                }
            }
            Event::SelectionNotify(sn) => {
                let Some(value) = self.read_selection(&sn)? else {
                    return Ok(State::Continue);
                };
                match String::from_utf8(value) {
                    Err(err) => {
                        warn!("selection is not valid utf8: {err}");
                        err.into_bytes().zeroize();
                    }
                    Ok(mut val) => {
                        // Like typed input, the passphrase takes no control characters. A NUL
                        // cannot even be shown, and a copied line often ends in a newline.
                        val.retain(|c| !c.is_control());
                        dialog.paste(&val);
                        val.zeroize();
                    }
                }
            }
            Event::FocusIn(fe) => {
                if fe.mode == xproto::NotifyMode::GRAB {
                    self.keyboard_grabbed = true;
                } else if fe.mode == xproto::NotifyMode::UNGRAB {
                    self.keyboard_grabbed = false;
                }
                dialog.set_focused(true);
            }
            Event::FocusOut(fe) => {
                if fe.mode == xproto::NotifyMode::GRAB {
                    self.keyboard_grabbed = true;
                } else if fe.mode == xproto::NotifyMode::UNGRAB {
                    self.keyboard_grabbed = false;
                }
                if fe.mode != xproto::NotifyMode::GRAB
                    && fe.mode != xproto::NotifyMode::WHILE_GRABBED
                {
                    dialog.set_focused(false);
                }
            }
            Event::ClientMessage(mut client_message) => {
                trace!("client message");
                if client_message.type_ == self.config.atoms.WM_PROTOCOLS
                    && client_message.format == 32
                {
                    if client_message.data.as_data32()[0] == self.config.atoms.WM_DELETE_WINDOW {
                        debug!("close requested");
                        return Ok(State::Cancelled);
                    }
                    if client_message.data.as_data32()[0] == self.config.atoms._NET_WM_PING {
                        trace!("ping");
                        client_message.window = self.config.root;
                        self.config.conn().send_event(
                            false,
                            self.config.root,
                            EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
                            client_message,
                        )?;
                    }
                } else {
                    debug!("unknown client message");
                }
            }
            Event::PresentIdleNotify(ev) => {
                self.config.backbuffer.on_idle_notify(&ev);
            }
            Event::PresentCompleteNotify(ev) => {
                self.config.backbuffer.on_vsync_completed(ev);
            }
            Event::XkbStateNotify(key) => {
                self.config.keyboard.update_mask(&key);
                dialog.set_caps_lock(self.config.keyboard.caps_lock());
            }
            // TODO needs more testing
            Event::XkbNewKeyboardNotify(..) => {
                debug!("xkb new keyboard notify");
                self.config.keyboard.reload_keymap();
                dialog.set_caps_lock(self.config.keyboard.caps_lock());
            }
            // TODO needs more testing
            Event::XkbMapNotify(..) => {
                debug!("xkb map notify");
                self.config.keyboard.reload_keymap();
                dialog.set_caps_lock(self.config.keyboard.caps_lock());
            }
            Event::XfixesSelectionNotify(sn) => {
                debug!("selection notify: {sn:?}");
                // The owner can also give the selection up without going away.
                dialog.set_transparency(sn.owner != x11rb::NONE);
            }
            // minimized
            Event::UnmapNotify(..) => {
                debug!("set invisible");
                self.config.backbuffer.visible = false;
            }
            // Nothing draws to a window which is gone, so the dialog would stay there unseen
            // until the input timeout, if there is one.
            Event::DestroyNotify(ev) if ev.window == self.config.window.window() => {
                info!("the window was destroyed");
                return Ok(State::Cancelled);
            }
            // Ignored events:
            // A grabbed keyboard sends these too. They tell the keys of the passphrase like the
            // presses do, so the event is not logged.
            Event::KeyRelease(..) => {
                trace!("ignored key release");
            }
            // unminimized
            Event::MapNotify(..) | Event::ReparentNotify(..) => {
                trace!("ignored event {event:?}");
            }
            event => {
                debug!("unexpected event {event:?}");
            }
        }
        Ok(State::Continue)
    }
}

impl Backend for XContext<'_> {
    fn keyboard(&self) -> &Keyboard {
        &self.config.keyboard
    }

    fn set_default_cursor(&mut self) -> Result<()> {
        self.conn().change_window_attributes(
            self.config.window.window(),
            &xproto::ChangeWindowAttributesAux::new().cursor(x11rb::NONE),
        )?;
        Ok(())
    }

    fn set_input_cursor(&mut self) -> Result<()> {
        trace!("set input cursor");
        if let Some(ref cursor) = self.config.input_cursor {
            self.conn().change_window_attributes(
                self.config.window.window(),
                &xproto::ChangeWindowAttributesAux::new().cursor(cursor.cursor()),
            )?;
            trace!("input cursor set");
        }
        Ok(())
    }

    fn paste_primary(&mut self) -> Result<()> {
        trace!("PRIMARY selection");
        self.convert_selection(xproto::AtomEnum::PRIMARY.into())
    }

    fn paste_clipboard(&mut self) -> Result<()> {
        trace!("CLIPBOARD selection");
        self.convert_selection(self.config.atoms.CLIPBOARD)
    }
}

impl Drop for XContext<'_> {
    fn drop(&mut self) {
        if self.keyboard_grabbed {
            if let Err(err) = self.conn().ungrab_keyboard(x11rb::CURRENT_TIME) {
                debug!("ungrab keyboard failed: {err}");
            }
        }
        if let Some(compositor_atom) = self.config.compositor_atom {
            if let Err(err) = xfixes::select_selection_input(
                self.conn(),
                self.config.window.window(),
                compositor_atom,
                (0_u32).into(),
            ) {
                debug!("clear select selection failed: {err}");
            }
        }
        debug!("dropping XContext");
        if let Err(err) = self.conn().flush() {
            debug!("conn flush failed: {err}");
        }
    }
}
