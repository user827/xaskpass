use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt as _;

use log::{debug, trace};

use crate::bail;

mod ffi;
pub mod ffi_keysyms;
pub mod ffi_names;
#[cfg(feature = "x11")]
pub mod x11;

pub use ffi::xkb_compose_feed_result;
pub use ffi::xkb_compose_status;
pub use ffi::xkb_state_component;
pub use ffi_keysyms as keysyms;
pub use ffi_names as names;

pub type Keycode = ffi::xkb_keycode_t;
pub type Keysym = ffi::xkb_keysym_t;

use crate::errors::Result;

/// The state of a keyboard: what its keys type with the layout and the modifiers it has now.
pub struct Keyboard {
    state: *mut ffi::xkb_state,
    context: *mut ffi::xkb_context,
    pub compose: Option<Compose>,
}

impl Keyboard {
    /// `new_state` makes the state of the keyboard in the context it is given.
    fn new(
        new_state: impl FnOnce(*mut ffi::xkb_context) -> Result<*mut ffi::xkb_state>,
    ) -> Result<Self> {
        let context = unsafe { ffi::xkb_context_new(ffi::xkb_context_flags::XKB_CONTEXT_NO_FLAGS) };
        assert!(!context.is_null(), "xkb context creation failed");

        let compose = match Compose::new(context) {
            Err(err) => {
                debug!("compose: {err}");
                None
            }
            Ok(compose) => Some(compose),
        };

        let state = match new_state(context) {
            Ok(state) => state,
            Err(err) => {
                // The compose state has to go before the context it was made in.
                drop(compose);
                unsafe { ffi::xkb_context_unref(context) }
                return Err(err);
            }
        };

        Ok(Self {
            state,
            context,
            compose,
        })
    }

    /// Takes another state into use, for example when the layout has changed.
    fn set_state(&mut self, state: *mut ffi::xkb_state) {
        unsafe { ffi::xkb_state_unref(self.state) }
        self.state = state;
    }

    /// The keyboard which has the keymap `keymap`, which is the text of one.
    #[cfg(feature = "wayland")]
    pub fn from_keymap(keymap: &[u8]) -> Result<Self> {
        Self::new(|context| unsafe { state_from_keymap(context, keymap) })
    }

    /// Takes the keymap `keymap` into use, which is the text of one.
    #[cfg(feature = "wayland")]
    pub fn set_keymap(&mut self, keymap: &[u8]) -> Result<()> {
        let state = unsafe { state_from_keymap(self.context, keymap)? };
        self.set_state(state);
        Ok(())
    }

    /// Tells if the key types again and again while it is held.
    #[cfg(feature = "wayland")]
    pub fn key_repeats(&self, key: Keycode) -> bool {
        unsafe { ffi::xkb_keymap_key_repeats(ffi::xkb_state_get_keymap(self.state), key) == 1 }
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

    /// Tells if Caps Lock is on, in a layout where it has not been made something else.
    pub fn caps_lock(&self) -> bool {
        self.mod_name_is_active(
            names::XKB_MOD_NAME_CAPS,
            xkb_state_component::XKB_STATE_MODS_LOCKED,
        )
    }

    /// Tells if Ctrl is held for a shortcut with the key.
    pub fn key_has_ctrl(&self, key: Keycode) -> bool {
        unsafe { state_key_has_ctrl(self.state, key) }
    }

    /// The keysym of the key which the shortcuts with a letter are matched against.
    pub fn key_get_shortcut_sym(&self, key: Keycode) -> Keysym {
        unsafe { state_key_get_shortcut_sym(self.state, key) }
    }

    /// Sets the modifiers and the layout which are in effect. The groups are the layouts, and
    /// a negative one is given wrapped.
    pub fn update_mask(
        &mut self,
        base_mods: u32,
        latched_mods: u32,
        locked_mods: u32,
        base_group: u32,
        latched_group: u32,
        locked_group: u32,
    ) {
        trace!("update mask");
        unsafe {
            ffi::xkb_state_update_mask(
                self.state,
                base_mods,
                latched_mods,
                locked_mods,
                base_group,
                latched_group,
                locked_group,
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

/// The state of a keyboard which has the keymap `keymap`, with no key held.
#[cfg(feature = "wayland")]
unsafe fn state_from_keymap(
    context: *mut ffi::xkb_context,
    keymap: &[u8],
) -> Result<*mut ffi::xkb_state> {
    // The text can end in a NUL, which is not a part of it.
    let len = keymap.iter().position(|c| *c == 0).unwrap_or(keymap.len());
    let keymap = ffi::xkb_keymap_new_from_buffer(
        context,
        keymap.as_ptr().cast(),
        len,
        ffi::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
        ffi::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
    );
    if keymap.is_null() {
        bail!("the keymap is not valid");
    }
    let state = ffi::xkb_state_new(keymap);
    // The state keeps the keymap.
    ffi::xkb_keymap_unref(keymap);
    if state.is_null() {
        bail!("xkb state creation failed");
    }
    Ok(state)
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

impl Drop for Keyboard {
    fn drop(&mut self) {
        debug!("dropping keyboard");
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

    #[cfg(feature = "wayland")]
    #[test]
    fn keyboard_from_keymap() {
        // The text of a keymap, like the one a compositor gives.
        let text = with_mods_held(c"us", &[], |state| unsafe {
            let text = ffi::xkb_keymap_get_as_string(
                ffi::xkb_state_get_keymap(state),
                ffi::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
            );
            assert!(!text.is_null());
            let owned = CStr::from_ptr(text).to_bytes_with_nul().to_vec();
            libc::free(text.cast());
            owned
        });
        let mut keyboard = Keyboard::from_keymap(&text).unwrap();
        assert_eq!(keyboard.key_get_one_sym(KEY_U), keysyms::XKB_KEY_u);
        assert!(keyboard.key_repeats(KEY_U));
        keyboard.set_keymap(&text).unwrap();
        assert_eq!(
            keyboard.key_get_one_sym(KEY_RETURN),
            keysyms::XKB_KEY_Return
        );

        assert!(Keyboard::from_keymap(b"not a keymap\0").is_err());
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
