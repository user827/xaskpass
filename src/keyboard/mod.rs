use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt as _;

use log::{debug, trace};
use x11rb::connection::RequestConnection;
use x11rb::protocol::xkb::{self as xkb_x11, ConnectionExt as _};
use x11rb::xcb_ffi::XCBConnection;

use crate::bail;
use crate::errors::Unsupported;

mod ffi;
pub mod ffi_keysyms;
pub mod ffi_names;

pub use ffi::xkb_compose_feed_result;
pub use ffi::xkb_compose_status;
pub use ffi::xkb_state_component;
pub use ffi_keysyms as keysyms;
pub use ffi_names as names;

pub type Keycode = ffi::xkb_keycode_t;
pub type Keysym = ffi::xkb_keysym_t;

use crate::errors::Result;

pub struct Keyboard<'a> {
    state: *mut ffi::xkb_state,
    context: *mut ffi::xkb_context,
    pub compose: Option<Compose>,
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

        let context = unsafe { ffi::xkb_context_new(ffi::xkb_context_flags::XKB_CONTEXT_NO_FLAGS) };
        assert!(!context.is_null(), "xkb context creation failed");

        let compose = match Compose::new(context) {
            Err(err) => {
                debug!("compose: {err}");
                None
            }
            Ok(compose) => Some(compose),
        };

        let state = Self::create_xkb_state(conn, context);

        let me = Self {
            state,
            context,
            map_parts: map_parts.into(),
            events: events.into(),
            compose,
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
        unsafe { ffi::xkb_state_unref(self.state) }
        self.state = Self::create_xkb_state(self.conn, self.context);
    }

    pub fn key_get_utf8(&self, key: Keycode, buf: &mut [u8]) -> usize {
        unsafe {
            ffi::xkb_state_key_get_utf8(self.state, key, buf.as_mut_ptr().cast(), buf.len())
                .try_into()
                .unwrap()
        }
    }

    pub fn key_get_one_sym(&self, key: Keycode) -> Keysym {
        unsafe { ffi::xkb_state_key_get_one_sym(self.state, key) }
    }

    pub fn mod_name_is_active(&self, modifier: &[u8], mod_type: xkb_state_component::Type) -> bool {
        unsafe {
            ffi::xkb_state_mod_name_is_active(
                self.state,
                std::ptr::from_ref(modifier).cast(),
                mod_type,
            ) == 1
        }
    }

    /// Tells if Ctrl is held for a shortcut with the key.
    pub fn key_has_ctrl(&self, key: Keycode) -> bool {
        unsafe { state_key_has_ctrl(self.state, key) }
    }

    /// The keysym of the key which the shortcuts with a letter are matched against.
    pub fn key_get_shortcut_sym(&self, key: Keycode) -> Keysym {
        unsafe { state_key_get_shortcut_sym(self.state, key) }
    }

    pub fn update_mask(&mut self, ev: &xkb_x11::StateNotifyEvent) {
        trace!("update mask");
        unsafe {
            ffi::xkb_state_update_mask(
                self.state,
                u32::from(ev.base_mods),
                u32::from(ev.latched_mods),
                u32::from(ev.locked_mods),
                // The base and latched groups can be negative: xkbcommon expects them wrapped.
                i32::from(ev.base_group) as u32,
                i32::from(ev.latched_group) as u32,
                ev.locked_group.into(),
            );
        };
    }

    pub fn get_direction(&self) -> pango::Direction {
        let range = unsafe {
            let keymap = ffi::xkb_state_get_keymap(self.state);
            assert!(!keymap.is_null());
            ffi::xkb_keymap_min_keycode(keymap)..=ffi::xkb_keymap_max_keycode(keymap)
        };
        let mut ltr_minus_rtl = 0;
        for key in range {
            let ch = unsafe { ffi::xkb_state_key_get_utf32(self.state, key) };
            if ch == 0 {
                continue;
            }
            let ch = std::char::from_u32(ch);
            match ch {
                None => {}
                Some(ch) => {
                    trace!("key ch: {ch}");
                    match pango::unichar_direction(ch) {
                        pango::Direction::Ltr => ltr_minus_rtl += 1,
                        pango::Direction::Rtl => ltr_minus_rtl -= 1,
                        _ => {}
                    }
                }
            }
        }
        match ltr_minus_rtl {
            x if x < 0 => pango::Direction::WeakRtl,
            x if x > 0 => pango::Direction::WeakLtr,
            _ => pango::Direction::Neutral,
        }
    }
}

/// Tells if Ctrl is active and the layout does not use it to choose what the key types.
unsafe fn state_key_has_ctrl(state: *mut ffi::xkb_state, key: Keycode) -> bool {
    let keymap = ffi::xkb_state_get_keymap(state);
    let ctrl = ffi::xkb_keymap_mod_get_index(keymap, names::XKB_MOD_NAME_CTRL.as_ptr().cast());
    ctrl != ffi::XKB_MOD_INVALID
        && ffi::xkb_state_mod_index_is_active(
            state,
            ctrl,
            xkb_state_component::XKB_STATE_MODS_EFFECTIVE,
        ) == 1
        && ffi::xkb_state_mod_index_is_consumed(state, key, ctrl) != 1
}

/// The keysym of the key in the active layout, or when that is not an ASCII one, the ASCII
/// keysym the key has in another layout. The shortcuts are bound to Latin letters, which a
/// Cyrillic or a Greek layout does not have. xkbcommon finds the control characters the same
/// way.
///
/// A letter is given in lower case, as Caps Lock and Shift do not make it another shortcut.
unsafe fn state_key_get_shortcut_sym(state: *mut ffi::xkb_state, key: Keycode) -> Keysym {
    let sym = ffi::xkb_state_key_get_one_sym(state, key);
    if sym <= 0x7f {
        return ffi::xkb_keysym_to_lower(sym);
    }
    let keymap = ffi::xkb_state_get_keymap(state);
    for layout in 0..ffi::xkb_keymap_num_layouts_for_key(keymap, key) {
        let level = ffi::xkb_state_key_get_level(state, key, layout);
        if level == ffi::XKB_LEVEL_INVALID {
            continue;
        }
        let mut syms = std::ptr::null();
        let count = ffi::xkb_keymap_key_get_syms_by_level(
            keymap,
            key,
            layout,
            level,
            std::ptr::addr_of_mut!(syms),
        );
        if count == 1 && *syms <= 0x7f {
            return ffi::xkb_keysym_to_lower(*syms);
        }
    }
    sym
}

impl Drop for Keyboard<'_> {
    fn drop(&mut self) {
        debug!("dropping keyboard");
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
        unsafe { ffi::xkb_state_unref(self.state) }
        unsafe { ffi::xkb_context_unref(self.context) }
    }
}

pub struct Compose {
    state: *mut ffi::xkb_compose_state,
}

impl Compose {
    fn new(context: *mut ffi::xkb_context) -> Result<Self> {
        debug!("loading compose table");
        // The locale which got taken into use. The one in the environment is not always there.
        let locale = crate::dialog::get_character_locale()
            .ok()
            .and_then(|locale| CString::new(locale.as_bytes()).ok());
        let locale = locale.as_deref().unwrap_or(c"C");
        let table = |locale: &CStr| unsafe {
            ffi::xkb_compose_table_new_from_locale(
                context,
                locale.as_ptr(),
                ffi::xkb_compose_compile_flags::XKB_COMPOSE_COMPILE_NO_FLAGS,
            )
        };
        // xkbcommon reads the compose files as UTF-8 and gives the composed characters in it,
        // so the file of a locale with another character set loses its other than ASCII
        // characters. The same locale with UTF-8 has them.
        let mut compose_table = std::ptr::null_mut();
        if crate::charset::of_locale().is_some() {
            if let Some(utf8_locale) = utf8_locale(locale) {
                // The locale is a guess, and it is not an error if it does not exist.
                unsafe {
                    let level = ffi::xkb_context_get_log_level(context);
                    ffi::xkb_context_set_log_level(
                        context,
                        ffi::xkb_log_level::XKB_LOG_LEVEL_CRITICAL,
                    );
                    compose_table = table(&utf8_locale);
                    ffi::xkb_context_set_log_level(context, level);
                }
            }
        }
        if compose_table.is_null() {
            compose_table = table(locale);
        }
        if compose_table.is_null() {
            bail!("xkb_compose_table_new_from_locale failed");
        }

        let state = unsafe {
            ffi::xkb_compose_state_new(
                compose_table,
                ffi::xkb_compose_state_flags::XKB_COMPOSE_STATE_NO_FLAGS,
            )
        };
        if state.is_null() {
            bail!("xkb_compose_state_new failed");
        }

        unsafe { ffi::xkb_compose_table_unref(compose_table) }
        debug!("compose table loaded");

        Ok(Self { state })
    }

    pub fn state_feed(&self, key_sym: Keysym) -> xkb_compose_feed_result::Type {
        unsafe { ffi::xkb_compose_state_feed(self.state, key_sym) }
    }

    pub fn state_get_status(&self) -> xkb_compose_status::Type {
        unsafe { ffi::xkb_compose_state_get_status(self.state) }
    }

    pub fn state_get_one_sym(&self) -> Keysym {
        unsafe { ffi::xkb_compose_state_get_one_sym(self.state) }
    }

    pub fn state_reset(&self) {
        unsafe { ffi::xkb_compose_state_reset(self.state) }
    }

    pub fn compose_state_get_utf8(&self, buf: &mut [u8]) -> usize {
        unsafe {
            ffi::xkb_compose_state_get_utf8(self.state, buf.as_mut_ptr().cast(), buf.len())
                .try_into()
                .unwrap()
        }
    }
}

/// The name of the locale with UTF-8 as its character set. The C locale has no such.
fn utf8_locale(locale: &CStr) -> Option<CString> {
    let locale = locale.to_bytes();
    if locale == b"C" || locale == b"POSIX" {
        return None;
    }
    // language[_territory][.codeset][@modifier]
    let end = locale
        .iter()
        .position(|c| matches!(c, b'.' | b'@'))
        .unwrap_or(locale.len());
    CString::new([&locale[..end], b".UTF-8"].concat()).ok()
}

impl Drop for Compose {
    fn drop(&mut self) {
        debug!("dropping compose");
        unsafe { ffi::xkb_compose_state_unref(self.state) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The evdev keycodes of the keys which have U and Return in the US layout.
    const KEY_U: Keycode = 30;
    const KEY_RETURN: Keycode = 36;

    /// Runs `test` with the state of a keyboard which has the layouts and Ctrl held.
    fn with_ctrl_held<T>(layouts: &CStr, test: impl FnOnce(*mut ffi::xkb_state) -> T) -> T {
        with_mods_held(layouts, &[names::XKB_MOD_NAME_CTRL], test)
    }

    /// Runs `test` with the state of a keyboard which has the layouts and the modifiers held.
    fn with_mods_held<T>(
        layouts: &CStr,
        mods: &[&[u8]],
        test: impl FnOnce(*mut ffi::xkb_state) -> T,
    ) -> T {
        unsafe {
            let context = ffi::xkb_context_new(ffi::xkb_context_flags::XKB_CONTEXT_NO_FLAGS);
            assert!(!context.is_null());
            let names = ffi::xkb_rule_names {
                rules: c"evdev".as_ptr(),
                model: c"pc105".as_ptr(),
                layout: layouts.as_ptr(),
                variant: std::ptr::null(),
                options: std::ptr::null(),
            };
            let keymap = ffi::xkb_keymap_new_from_names(
                context,
                &raw const names,
                ffi::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            );
            assert!(!keymap.is_null(), "keymap for {layouts:?}");
            let state = ffi::xkb_state_new(keymap);
            assert!(!state.is_null());
            let mask = mods.iter().fold(0, |mask, name| {
                let index = ffi::xkb_keymap_mod_get_index(keymap, name.as_ptr().cast());
                assert!(index != ffi::XKB_MOD_INVALID);
                mask | 1 << index
            });
            ffi::xkb_state_update_mask(state, mask, 0, 0, 0, 0, 0);
            let ret = test(state);
            ffi::xkb_state_unref(state);
            ffi::xkb_keymap_unref(keymap);
            ffi::xkb_context_unref(context);
            ret
        }
    }

    fn shortcut_sym(layouts: &CStr, key: Keycode) -> Keysym {
        with_ctrl_held(layouts, |state| unsafe {
            state_key_get_shortcut_sym(state, key)
        })
    }

    #[test]
    fn shortcut_sym_of_latin_layout() {
        assert_eq!(shortcut_sym(c"us", KEY_U), keysyms::XKB_KEY_u);
    }

    #[test]
    fn shortcut_sym_from_another_layout() {
        assert_eq!(shortcut_sym(c"ru,us", KEY_U), keysyms::XKB_KEY_u);
        assert_eq!(shortcut_sym(c"gr,us", KEY_U), keysyms::XKB_KEY_u);
    }

    #[test]
    fn shortcut_sym_is_in_lower_case() {
        let shortcut_sym = |layouts: &CStr, modifier: &[u8]| {
            with_mods_held(
                layouts,
                &[names::XKB_MOD_NAME_CTRL, modifier],
                |state| unsafe {
                    // The modifier has to change the keysym for the test to tell anything.
                    assert_ne!(
                        ffi::xkb_state_key_get_one_sym(state, KEY_U),
                        keysyms::XKB_KEY_u
                    );
                    state_key_get_shortcut_sym(state, KEY_U)
                },
            )
        };
        assert_eq!(
            shortcut_sym(c"us", names::XKB_MOD_NAME_CAPS),
            keysyms::XKB_KEY_u
        );
        assert_eq!(
            shortcut_sym(c"us", names::XKB_MOD_NAME_SHIFT),
            keysyms::XKB_KEY_u
        );
        assert_eq!(
            shortcut_sym(c"ru,us", names::XKB_MOD_NAME_CAPS),
            keysyms::XKB_KEY_u
        );
    }

    #[test]
    fn shortcut_sym_without_latin_layout() {
        assert_eq!(shortcut_sym(c"ru", KEY_U), keysyms::XKB_KEY_Cyrillic_ghe);
    }

    #[test]
    fn shortcut_sym_of_other_than_letter() {
        assert_eq!(shortcut_sym(c"ru,us", KEY_RETURN), keysyms::XKB_KEY_Return);
    }

    #[test]
    fn utf8_locale_of_locale() {
        let utf8 = |locale: &CStr| utf8_locale(locale);
        assert_eq!(utf8(c"fi_FI.ISO-8859-1").as_deref(), Some(c"fi_FI.UTF-8"));
        assert_eq!(utf8(c"fi_FI@euro").as_deref(), Some(c"fi_FI.UTF-8"));
        assert_eq!(utf8(c"fi_FI").as_deref(), Some(c"fi_FI.UTF-8"));
        assert_eq!(utf8(c"C"), None);
        assert_eq!(utf8(c"POSIX"), None);
    }

    #[test]
    fn ctrl_is_held() {
        assert!(with_ctrl_held(c"ru", |state| unsafe {
            state_key_has_ctrl(state, KEY_U)
        }));
    }
}
