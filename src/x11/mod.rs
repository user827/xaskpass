//! Showing the dialog with an X server.

use std::os::unix::ffi::OsStrExt as _;

use log::{debug, warn};
use tokio::io::unix::AsyncFd;
use tokio::time::Instant;
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::xproto::{
    self, ColormapWrapper, ConnectionExt as _, CursorWrapper, Window, WindowWrapper,
};
use x11rb::{atom_manager, properties};
// for change_propertyN()
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::render::{self, ConnectionExt as _, PictType};
use x11rb::resource_manager::Database;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::xcb_ffi::XCBConnection;

mod backbuffer;
mod event;

use crate::dialog::{self, Answer, Prompt};
use crate::errors::{Context as _, Result};
use crate::{charset, config, keyboard, Opts, CLASS};

// A collection of the atoms we will need.
atom_manager! {
    pub AtomCollection: AtomCollectionCookie {
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        WM_LOCALE_NAME,
        _NET_WM_ICON_NAME,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_PING,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_STATE,
        _NET_WM_STATE_ABOVE,
        UTF8_STRING,
        CLIPBOARD,
        XSEL_DATA,
        INCR,
    }
}

pub type XId = u32;

pub type Connection = XCBConnection;

fn get_deadline(conn: &Connection, window: Window) -> Result<u128> {
    let has_randr = conn
        .extension_information(randr::X11_EXTENSION_NAME)?
        .is_some();
    let mut min_cycle_deadline = None;
    if has_randr {
        let (major, minor) = randr::X11_XML_VERSION;
        let version = conn.randr_query_version(major, minor)?.reply()?;
        debug!(
            "randr version {}.{}",
            version.major_version, version.minor_version
        );
        // TODO parse error
        // let randr_conf = conn.randr_get_screen_info(screen.root)?.reply().context("randr_get_screen_info_reply")?;
        //debug!("current refresh rate: {}", randr_conf.rate);
        //(1_000_000.0/f64::from(randr_conf.rate).floor()) as u128
        // The server can be older than the version asked for.
        let has_current = (version.major_version, version.minor_version) >= (1, 3);
        let (modes, crtcs, config_timestamp) = if has_current {
            debug!("using current screen resources");
            let screen_resources = conn.randr_get_screen_resources_current(window)?.reply()?;
            (
                screen_resources.modes,
                screen_resources.crtcs,
                screen_resources.config_timestamp,
            )
        } else {
            let screen_resources = conn.randr_get_screen_resources(window)?.reply()?;
            (
                screen_resources.modes,
                screen_resources.crtcs,
                screen_resources.config_timestamp,
            )
        };
        debug!("found {} modes and {} crtcs", modes.len(), crtcs.len());
        for crtc in crtcs {
            let crtc_info = conn.randr_get_crtc_info(crtc, config_timestamp)?.reply()?;
            if crtc_info.mode == x11rb::NONE {
                continue;
            }
            for mode in &modes {
                if mode.id == crtc_info.mode {
                    if mode.dot_clock != 0 {
                        let vblank_time = (f64::from(mode.htotal) * f64::from(mode.vtotal))
                            / (f64::from(mode.dot_clock) / 1_000_000.0);
                        debug!(
                            "crtc {} (width {}, height {}): vblank_time: {}μs, dot_clock: {}, htotal: {}, vtotal: {}",
                            crtc, crtc_info.width, crtc_info.height, vblank_time, mode.dot_clock, mode.htotal, mode.vtotal
                        );
                        if let Some(min) = min_cycle_deadline {
                            if vblank_time < min {
                                min_cycle_deadline = Some(vblank_time);
                            }
                        } else {
                            min_cycle_deadline = Some(vblank_time);
                        }
                    }
                    break;
                }
            }
        }
    }
    Ok(min_cycle_deadline.map_or(8000, |f| (f / 2.0).floor() as u128))
}

/// The width of the narrowest monitor, as the dialog can show up on any of them. When the
/// monitors are not known it is the width of the whole screen.
fn monitor_width(
    monitors: Option<x11rb::cookie::Cookie<'_, Connection, randr::GetMonitorsReply>>,
    screen: &xproto::Screen,
) -> u16 {
    let width = monitors.and_then(|monitors| match monitors.reply() {
        Ok(reply) => reply
            .monitors
            .iter()
            .map(|monitor| monitor.width)
            .filter(|width| *width > 0)
            .min(),
        Err(err) => {
            // A server older than RandR 1.5 does not know the request.
            debug!("could not get the monitors: {err}");
            None
        }
    });
    debug!(
        "monitor width: {width:?}, screen width: {}",
        screen.width_in_pixels
    );
    width.unwrap_or(screen.width_in_pixels)
}

/// Modified from <https://github.com/psychon/x11rb/blob/master/cairo-example/src/main.rs>
/// Choose a visual to use. This function tries to find a depth=32 visual and falls back to the
/// screen's default visual.
fn choose_visual(conn: &Connection, screen_num: usize) -> Result<(u8, xproto::Visualid)> {
    let depth = 32;
    let screen = &conn.setup().roots[screen_num];

    // Try to use XRender to find a visual with alpha support
    let has_render = conn
        .extension_information(render::X11_EXTENSION_NAME)?
        .is_some();
    if has_render {
        let (major, minor) = render::X11_XML_VERSION;
        let version = conn.render_query_version(major, minor)?;
        if log::log_enabled!(log::Level::Debug) {
            let version = version.reply()?;
            debug!(
                "render version {}.{}",
                version.major_version, version.minor_version
            );
        }
        let formats = conn.render_query_pict_formats()?.reply()?;
        // Find the ARGB32 format that must be supported.
        let format = formats
            .formats
            .iter()
            .filter(|info| (info.type_, info.depth) == (PictType::DIRECT, depth))
            .filter(|info| {
                let d = info.direct;
                (d.red_mask, d.green_mask, d.blue_mask, d.alpha_mask) == (0xff, 0xff, 0xff, 0xff)
            })
            .find(|info| {
                let d = info.direct;
                (d.red_shift, d.green_shift, d.blue_shift, d.alpha_shift) == (16, 8, 0, 24)
            });
        if let Some(format) = format {
            debug!("found pict format");
            // Now we need to find the visual that corresponds to this format
            if let Some(visual) = formats.screens[screen_num]
                .depths
                .iter()
                .flat_map(|d| &d.visuals)
                .find(|v| v.format == format.id)
            {
                debug!("found visual");
                return Ok((format.depth, visual.visual));
            }
        }
    }
    Ok((screen.root_depth, screen.root_visual))
}

/// Find a `xcb_visualtype_t` based on its ID number
fn find_xcb_visualtype(conn: &Connection, visual_id: u32) -> Option<xproto::Visualtype> {
    for root in &conn.setup().roots {
        for depth in &root.allowed_depths {
            for visual in &depth.visuals {
                if visual.visual_id == visual_id {
                    debug!("visual class: {:?}", visual.class);
                    return Some(*visual);
                }
            }
        }
    }
    None
}

/// The resolution the sizes of the dialog are for. This is the one the X programs take as
/// having no scale.
const DPI: f64 = 96.0;

/// A resolution which would make the dialog larger or smaller than this many times is not
/// followed: it is a mistake rather than a monitor.
const MAX_DPI_SCALE: f64 = 16.0;

/// How many times larger the dialog is to be for the resolution the user has set for the
/// fonts. That is what the other programs scale themselves with. `None` tells there is nothing
/// to scale.
fn dpi_scale(resource_db: &Database) -> Option<f64> {
    let dpi = resource_db.get_string("Xft.dpi", "")?;
    let scale = dpi.trim().parse::<f64>().ok().map(|dpi| dpi / DPI);
    match scale {
        Some(scale) if (1.0 / MAX_DPI_SCALE..=MAX_DPI_SCALE).contains(&scale) =>
        {
            #[allow(clippy::float_cmp)]
            (scale != 1.0).then_some(scale)
        }
        _ => {
            warn!("Xft.dpi is not a resolution: {dpi}");
            None
        }
    }
}

#[allow(clippy::too_many_lines)]
pub async fn run(
    config: config::Config,
    opts: Opts,
    prompt: Prompt,
    startup_time: Instant,
) -> Result<Option<Answer>> {
    let (conn, screen_num) = XCBConnection::connect(None).context("X11 connect")?;
    // SAFETY: the connection owns its file descriptor and keeps it open and unchanged for as
    // long as it lives, and `xfd` owns the connection until both are dropped together.
    let xfd = unsafe { AsyncFd::register(conn) }
        .map_err(std::io::Error::from)
        .context("asyncfd failed")?;
    let conn = xfd.get_ref();

    debug!("connected X server");
    // The label is what the one who started the dialog wrote, in the way it writes text.
    let label = opts.label.as_deref().map(charset::to_utf8_lossy);
    let atoms = AtomCollection::new(conn)?;

    conn.prefetch_extension_information(x11rb::protocol::present::X11_EXTENSION_NAME)?;
    conn.prefetch_extension_information(x11rb::protocol::xkb::X11_EXTENSION_NAME)?;
    conn.prefetch_extension_information(x11rb::protocol::render::X11_EXTENSION_NAME)?;
    conn.prefetch_extension_information(x11rb::protocol::randr::X11_EXTENSION_NAME)?;

    conn.flush()?;

    let setup = conn.setup();
    let screen = setup.roots.get(screen_num).expect("unknown screen");
    debug!(
        "screen {screen_num} root depth: {}, root visual {}",
        screen.root_depth, screen.root_visual
    );
    debug!(
        "screen px height: {}, width {}",
        screen.height_in_pixels, screen.width_in_pixels
    );
    debug!(
        "screen mm height: {}, width {}",
        screen.height_in_millimeters, screen.width_in_millimeters
    );

    // Asked for these early so that the answers are there when the dialog gets laid out.
    // The resources are always in the root window of the first screen.
    let request = Database::GET_RESOURCE_DATABASE;
    let resources = conn.get_property(
        request.delete,
        setup.roots.first().unwrap_or(screen).root,
        request.property,
        request.type_,
        request.long_offset,
        request.long_length,
    )?;
    let monitors = if conn
        .extension_information(randr::X11_EXTENSION_NAME)?
        .is_some()
    {
        Some(conn.randr_get_monitors(screen.root, true)?)
    } else {
        None
    };

    let (depth, visualid) = if config.depth == 32 {
        choose_visual(conn, screen_num)?
    } else {
        (screen.root_depth, screen.root_visual)
    };
    debug!("window depth: {depth}, visualid: {visualid}");

    let compositor_atom = if depth == 32 {
        conn.prefetch_extension_information(x11rb::protocol::xfixes::X11_EXTENSION_NAME)?;
        let compositor_atom = format!("_NET_WM_CM_S{screen_num}");
        Some(conn.intern_atom(false, compositor_atom.as_bytes())?)
    } else {
        None
    };

    let visual_type = find_xcb_visualtype(conn, visualid).unwrap();

    let surface = backbuffer::XcbSurface::new(conn, screen.root, depth, &visual_type, 1, 1)?;
    let backbuffer = backbuffer::Backbuffer::new(conn, screen.root, surface)?;
    conn.flush()?;
    debug!("loading x11 resources");
    let resource_db = Database::new_from_default(&resources.reply()?, gethostname::gethostname());
    if config.dialog.scale.is_some() {
        // A scale which is set is the whole scale. One which was set before the dialog
        // followed Xft.dpi was set for the same monitor, and the two would be too much.
        debug!("the scale of the configuration is used instead of Xft.dpi");
    } else if let Some(scale) = dpi_scale(&resource_db) {
        debug!("scale {scale} from Xft.dpi");
        backbuffer.cr.scale(scale, scale);
    }
    let mut dialog = dialog::Dialog::new(
        config.dialog,
        // TODO should be private
        &backbuffer.cr,
        label.as_deref(),
        prompt,
        monitor_width(monitors, screen),
        opts.debug,
    )?;
    let (window_width, window_height) = dialog.checked_window_size(&backbuffer.cr)?;

    let colormap = if visual_type.visual_id == screen.root_visual {
        None
    } else {
        debug!("visualId requires a new colormap");
        let colormap = ColormapWrapper::create_colormap(
            conn,
            xproto::ColormapAlloc::NONE,
            screen.root,
            visual_type.visual_id,
        )?;
        Some(colormap)
    };

    let window_wrapper = WindowWrapper::create_window(
        conn,
        depth,
        screen.root,
        0, // x
        0, // y
        window_width,
        window_height,
        0, // border_width
        xproto::WindowClass::INPUT_OUTPUT,
        visual_type.visual_id,
        &xproto::CreateWindowAux::new()
            .event_mask(
                xproto::EventMask::EXPOSURE
                    | xproto::EventMask::KEY_PRESS
                    | xproto::EventMask::STRUCTURE_NOTIFY
                    | xproto::EventMask::BUTTON_PRESS
                    | xproto::EventMask::BUTTON_RELEASE
                    | xproto::EventMask::POINTER_MOTION
                    | xproto::EventMask::ENTER_WINDOW
                    | xproto::EventMask::LEAVE_WINDOW
                    | xproto::EventMask::FOCUS_CHANGE,
            )
            .background_pixmap(xproto::PixmapEnum::NONE)
            .border_pixel(screen.black_pixel)
            .colormap(
                colormap
                    .as_ref()
                    .map_or(screen.default_colormap, ColormapWrapper::colormap),
            ),
    )?;
    let window = window_wrapper.window();

    let atoms = atoms.reply()?;

    let hostname = crate::hostname();
    let title = crate::window_title(config.title, config.show_hostname, &hostname);
    // A STRING is in ISO 8859-1. A title which has other characters is given in UTF-8 here too,
    // as the window managers which read these instead of the _NET ones know that type better
    // than they know compound text.
    let (legacy_type, legacy_title) = match charset::to_latin1(&title) {
        Some(latin1) => (xproto::AtomEnum::STRING.into(), latin1),
        None => (atoms.UTF8_STRING, title.clone().into_bytes()),
    };
    conn.change_property8(
        xproto::PropMode::REPLACE,
        window,
        xproto::AtomEnum::WM_NAME,
        legacy_type,
        &legacy_title,
    )?;
    conn.change_property8(
        xproto::PropMode::REPLACE,
        window,
        xproto::AtomEnum::WM_ICON_NAME,
        legacy_type,
        &legacy_title,
    )?;
    conn.change_property8(
        xproto::PropMode::REPLACE,
        window,
        atoms._NET_WM_NAME,
        atoms.UTF8_STRING,
        title.as_bytes(),
    )?;
    conn.change_property8(
        xproto::PropMode::REPLACE,
        window,
        atoms._NET_WM_ICON_NAME,
        atoms.UTF8_STRING,
        title.as_bytes(),
    )?;
    conn.change_property8(
        xproto::PropMode::REPLACE,
        window,
        xproto::AtomEnum::WM_CLASS,
        xproto::AtomEnum::STRING,
        // Both the instance and the class end in a NUL.
        [opts.name.as_bytes(), b"\0", CLASS.as_bytes(), b"\0"]
            .concat()
            .as_slice(),
    )?;
    conn.change_property8(
        xproto::PropMode::REPLACE,
        window,
        xproto::AtomEnum::WM_CLIENT_MACHINE,
        xproto::AtomEnum::STRING,
        hostname.as_bytes(),
    )?;
    let locale_os = dialog::get_character_locale().context("get_character_locale")?;
    debug!("LC_CTYPE locale: {}", locale_os.to_string_lossy());
    conn.change_property8(
        xproto::PropMode::REPLACE,
        window,
        atoms.WM_LOCALE_NAME,
        xproto::AtomEnum::STRING,
        locale_os.as_bytes(),
    )?;
    conn.change_property32(
        xproto::PropMode::REPLACE,
        window,
        atoms._NET_WM_PID,
        xproto::AtomEnum::CARDINAL,
        &[std::process::id()],
    )?;
    conn.change_property32(
        xproto::PropMode::REPLACE,
        window,
        atoms._NET_WM_WINDOW_TYPE,
        xproto::AtomEnum::ATOM,
        &[atoms._NET_WM_WINDOW_TYPE_DIALOG],
    )?;
    // be above of other windows
    conn.change_property32(
        xproto::PropMode::REPLACE,
        window,
        atoms._NET_WM_STATE,
        xproto::AtomEnum::ATOM,
        &[atoms._NET_WM_STATE_ABOVE],
    )?;
    // get a client message instead of connection error when the user closes the window
    conn.change_property32(
        xproto::PropMode::REPLACE,
        window,
        atoms.WM_PROTOCOLS,
        xproto::AtomEnum::ATOM,
        &[atoms.WM_DELETE_WINDOW, atoms._NET_WM_PING],
    )?;

    // NOTE cannot set urgent with _NET_WM_STATE_ABOVE
    let wm_hints = properties::WmHints {
        input: Some(true),
        initial_state: Some(properties::WmHintsState::Normal),
        ..properties::WmHints::default()
    };
    // TODO icon?
    wm_hints.set(conn, window)?;

    let mut size_hints = properties::WmSizeHints {
        min_size: Some((window_width.into(), window_height.into())),
        ..properties::WmSizeHints::default()
    };
    if !config.resizable {
        debug!("trying to disable resizing");
        size_hints.max_size = Some((window_width.into(), window_height.into()));
    }
    size_hints.set_normal_hints(conn, window)?;

    debug!("map window");
    conn.map_window(window)?;
    debug!("flush");
    conn.flush()?;

    // Load the slow ones after we have mapped the window

    let (transparency, compositor_atom) = if let Some(compositor_atom) = compositor_atom {
        let compositor_atom = compositor_atom.reply()?.atom;
        let selection = conn.get_selection_owner(compositor_atom)?;
        (
            selection.reply()?.owner != x11rb::NONE,
            Some(compositor_atom),
        )
    } else {
        (false, None)
    };

    let cursor_handle = if dialog.uses_cursor() {
        debug!("initializing cursor handle");
        Some(x11rb::cursor::Handle::new(conn, screen_num, &resource_db)?)
    } else {
        None
    };

    debug!("compositor detected: {transparency}");
    dialog.set_transparency(transparency);

    debug!("keyboard init");
    let keyboard = keyboard::x11::Keyboard::new(conn)?;
    dialog.set_keyboard(&keyboard);
    dialog.set_caps_lock(keyboard.caps_lock());

    let input_cursor = if let Some(cursor_handle) = cursor_handle {
        debug!("cursor init");
        let cursor_handle = cursor_handle.reply()?;
        Some(CursorWrapper::for_cursor(
            conn,
            cursor_handle.load_cursor(conn, "xterm").unwrap(),
        ))
    } else {
        None
    };

    let cycle_deadline = get_deadline(conn, window)?;
    debug!("cycle_deadline: {cycle_deadline}μs");

    debug!("dialog init");
    let mut backbuffer = backbuffer.reply()?;
    backbuffer.init(window, &mut dialog)?;

    let mut xcontext = event::XContext::new(event::Config {
        keyboard,
        xfd: &xfd,
        backbuffer,
        window: window_wrapper,
        atoms,
        width: window_width,
        height: window_height,
        // Only a passphrase is worth keeping from the other windows. Grabbing would also make
        // a key typed elsewhere answer a question.
        grab_keyboard: config.grab_keyboard && prompt == Prompt::Entry,
        startup_time,
        input_cursor,
        compositor_atom,
        debug: opts.debug,
        cycle_deadline,
        root: screen.root,
    })?;
    debug!("init took {}ms", startup_time.elapsed().as_millis());

    xcontext.run_events(dialog).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scale(resources: &str) -> Option<f64> {
        dpi_scale(&Database::new_from_data(resources.as_bytes()))
    }

    #[test]
    fn scale_from_dpi() {
        assert_eq!(scale("Xft.dpi: 144\n"), Some(1.5));
        assert_eq!(scale("Xft.dpi:\t192.0 \n"), Some(2.0));
        assert_eq!(scale("Xft.dpi: 72\n"), Some(0.75));
        assert_eq!(scale("*dpi: 120\n"), Some(1.25));
    }

    #[test]
    fn no_scale_from_dpi() {
        assert_eq!(scale(""), None);
        assert_eq!(scale("Xft.dpi: 96\n"), None);
        assert_eq!(scale("Xcursor.size: 48\n"), None);
        for dpi in ["", "0", "-144", "big", "nan", "inf", "1", "96000"] {
            assert_eq!(scale(&format!("Xft.dpi: {dpi}\n")), None, "{dpi}");
        }
    }
}
