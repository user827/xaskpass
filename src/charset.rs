//! Conversions between UTF-8, which the dialog works in, and the character set of the locale,
//! which the one who started the dialog works in.

use std::ffi::{CStr, CString, OsStr};
use std::os::unix::ffi::OsStrExt as _;

const UTF8: &CStr = c"UTF-8";

/// The character set of the locale when it is not UTF-8.
pub fn of_locale() -> Option<CString> {
    // SAFETY: the string is valid until the next call, and it is copied before that.
    let codeset = unsafe { CStr::from_ptr(libc::nl_langinfo(libc::CODESET)) };
    let name = codeset.to_bytes();
    if name.eq_ignore_ascii_case(b"UTF-8") || name.eq_ignore_ascii_case(b"UTF8") {
        None
    } else {
        Some(codeset.to_owned())
    }
}

/// Converts `input` into `output` and returns the length of the result. `None` tells that the
/// input cannot be given exactly in the other character set, or that the output is too small.
fn convert(to: &CStr, from: &CStr, input: &[u8], output: &mut [u8]) -> Option<usize> {
    // SAFETY: the pointers and the lengths are those of the slices, and iconv does not write
    // to its input.
    unsafe {
        let cd = libc::iconv_open(to.as_ptr(), from.as_ptr());
        if cd as isize == -1 {
            return None;
        }
        let mut inbuf = input.as_ptr().cast_mut().cast::<libc::c_char>();
        let mut inleft = input.len();
        let mut outbuf = output.as_mut_ptr().cast::<libc::c_char>();
        let mut outleft = output.len();
        // Anything but zero is an error or a character which was replaced with another.
        let mut converted = libc::iconv(
            cd,
            &raw mut inbuf,
            &raw mut inleft,
            &raw mut outbuf,
            &raw mut outleft,
        ) == 0;
        // A character set with shift states has to be left in the initial one.
        converted = converted
            && libc::iconv(
                cd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut outbuf,
                &raw mut outleft,
            ) == 0;
        libc::iconv_close(cd);
        (converted && inleft == 0).then(|| output.len() - outleft)
    }
}

/// Converts UTF-8 to `codeset`. See `convert`.
pub fn from_utf8(codeset: &CStr, utf8: &[u8], output: &mut [u8]) -> Option<usize> {
    convert(codeset, UTF8, utf8, output)
}

/// Text from the one who started the dialog as UTF-8. It is in the character set of the locale,
/// but what is not valid there is taken as UTF-8, as that is what it is when the locale is not
/// set. The characters which are not valid in either are replaced.
pub fn to_utf8_lossy(text: &OsStr) -> String {
    let text = text.as_bytes();
    if let Some(codeset) = of_locale() {
        // A character can become several, each of them of several bytes.
        let mut utf8 = vec![0; text.len() * 16];
        if let Some(len) = convert(UTF8, &codeset, text, &mut utf8) {
            utf8.truncate(len);
            if let Ok(utf8) = String::from_utf8(utf8) {
                return utf8;
            }
        }
    }
    String::from_utf8_lossy(text).into_owned()
}

/// Text in ISO 8859-1, which is the character set of an X property of the type STRING. `None`
/// tells that the text has characters which are not in it.
#[cfg(feature = "x11")]
pub fn to_latin1(text: &str) -> Option<Vec<u8>> {
    text.chars().map(|c| u8::try_from(c).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATIN1: &CStr = c"ISO-8859-1";

    #[cfg(feature = "x11")]
    #[test]
    fn latin1_of_text() {
        assert_eq!(
            to_latin1("p\u{e4}\u{e4}").as_deref(),
            Some(&b"p\xe4\xe4"[..])
        );
        assert_eq!(to_latin1(""), Some(Vec::new()));
        assert_eq!(to_latin1("5 \u{20ac}"), None);
    }

    #[test]
    fn utf8_to_another_character_set() {
        let mut output = [0; 8];
        let len = from_utf8(LATIN1, "pää".as_bytes(), &mut output).unwrap();
        assert_eq!(&output[..len], b"p\xe4\xe4");
    }

    #[test]
    fn character_missing_from_the_character_set() {
        let mut output = [0; 8];
        assert_eq!(from_utf8(LATIN1, "пя".as_bytes(), &mut output), None);
        // It is not replaced with a similar one either.
        assert_eq!(from_utf8(LATIN1, "€".as_bytes(), &mut output), None);
    }

    #[test]
    fn output_too_small() {
        let mut output = [0; 2];
        assert_eq!(from_utf8(LATIN1, b"abc", &mut output), None);
    }

    #[test]
    fn another_character_set_to_utf8() {
        let mut output = [0; 8];
        let len = convert(UTF8, LATIN1, b"p\xe4\xe4", &mut output).unwrap();
        assert_eq!(&output[..len], "pää".as_bytes());
    }

    #[test]
    fn unknown_character_set() {
        let mut output = [0; 8];
        assert_eq!(from_utf8(c"no such set", b"abc", &mut output), None);
    }

    #[test]
    fn text_which_is_not_valid_is_kept_readable() {
        // The tests run in the C locale, where a byte like this is not valid.
        assert_eq!(
            to_utf8_lossy(OsStr::from_bytes(b"key \xe4")),
            "key \u{fffd}"
        );
        assert_eq!(to_utf8_lossy(OsStr::new("avain ä")), "avain ä");
    }
}
