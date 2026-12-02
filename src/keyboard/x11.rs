//! The keyboard of an X server.

use std::ops::{Deref, DerefMut};

use log::debug;
use x11rb::connection::RequestConnection;
use x11rb::protocol::xkb::{self as xkb_x11, ConnectionExt as _};
use x11rb::xcb_ffi::XCBConnection;

use super::ffi;
use crate::bail;
use crate::errors::{Result, Unsupported};

/// The core keyboard of the server. The events which tell that it changed are selected for as
/// long as this lives.
pub struct Keyboard<'a> {
    core: super::Keyboard,
    map_parts: u16,
    events: u16,
    conn: &'a XCBConnection,
}

impl<'a> Keyboard<'a> {
    pub fn new(conn: &'a XCBConnection) -> Result<Self> {
        conn.extension_information(xkb_x11::X11_EXTENSION_NAME)?
            .ok_or_else(|| Unsupported("x11 xkb extension required".into()))?;
        let xkb_use = conn
            .xkb_use_extension(
                ffi::XKB_X11_MIN_MAJOR_XKB_VERSION as u16,
                ffi::XKB_X11_MIN_MINOR_XKB_VERSION as u16,
            )?
            .reply()?;
        if !xkb_use.supported {
            bail!(Unsupported("too old xkb?".into()));
        }

        let map_parts = xkb_x11::MapPart::KEY_TYPES
            | xkb_x11::MapPart::KEY_SYMS
            | xkb_x11::MapPart::MODIFIER_MAP
            | xkb_x11::MapPart::EXPLICIT_COMPONENTS
            | xkb_x11::MapPart::KEY_ACTIONS
            | xkb_x11::MapPart::KEY_BEHAVIORS
            | xkb_x11::MapPart::VIRTUAL_MODS
            | xkb_x11::MapPart::VIRTUAL_MOD_MAP;

        let events = xkb_x11::EventType::NEW_KEYBOARD_NOTIFY
            | xkb_x11::EventType::MAP_NOTIFY
            | xkb_x11::EventType::STATE_NOTIFY;
        //let events = 0xFFF; //XkbAllEventsMask

        conn.xkb_select_events(
            xkb_x11::ID::USE_CORE_KBD.into(),
            (0_u16).into(),
            events,
            map_parts,
            map_parts,
            &xkb_x11::SelectEventsAux::new(),
        )?;

        let core = super::Keyboard::new(|context| Ok(Self::create_xkb_state(conn, context)))?;

        let me = Self {
            core,
            map_parts: map_parts.into(),
            events: events.into(),
            conn,
        };
        Ok(me)
    }

    fn create_xkb_state(
        conn: &XCBConnection,
        context: *mut ffi::xkb_context,
    ) -> *mut ffi::xkb_state {
        let device_id = unsafe {
            ffi::xkb_x11_get_core_keyboard_device_id(conn.get_raw_xcb_connection().cast())
        };
        assert!(device_id != -1, "xkb get core keyboard device id failed");
        let keymap = unsafe {
            ffi::xkb_x11_keymap_new_from_device(
                context,
                conn.get_raw_xcb_connection().cast(),
                device_id,
                ffi::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            )
        };
        assert!(!keymap.is_null(), "xkb keymap creation failed");
        let state = unsafe {
            ffi::xkb_x11_state_new_from_device(
                keymap,
                conn.get_raw_xcb_connection().cast(),
                device_id,
            )
        };

        // xkb_keymap is no longer referenced directly
        unsafe { ffi::xkb_keymap_unref(keymap) }

        assert!(!state.is_null(), "xkb state creation failed");

        state
    }

    pub fn reload_keymap(&mut self) {
        let state = Self::create_xkb_state(self.conn, self.core.context);
        self.core.set_state(state);
    }

    pub fn update_mask(&mut self, ev: &xkb_x11::StateNotifyEvent) {
        self.core.update_mask(
            u32::from(ev.base_mods),
            u32::from(ev.latched_mods),
            u32::from(ev.locked_mods),
            // The base and latched groups can be negative: xkbcommon expects them wrapped.
            i32::from(ev.base_group) as u32,
            i32::from(ev.latched_group) as u32,
            ev.locked_group.into(),
        );
    }
}

impl Deref for Keyboard<'_> {
    type Target = super::Keyboard;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl DerefMut for Keyboard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

impl Drop for Keyboard<'_> {
    fn drop(&mut self) {
        debug!("dropping x11 keyboard");
        if let Err(err) = self.conn.xkb_select_events(
            xkb_x11::ID::USE_CORE_KBD.into(),
            (!0_u16).into(),                  // clear
            self.events.into(),               // select_all
            self.map_parts.into(),            // affect_map
            self.map_parts.into(),            // map
            &xkb_x11::SelectEventsAux::new(), // details TODO like affect (a mask) except automatically set to include the flags in select_all and clear
        ) {
            debug!("clear xkb_select_events failed: {err}");
        }
    }
}
