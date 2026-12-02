#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(dead_code)]
#![allow(deref_nullptr)]
#![allow(unnecessary_transmutes)]
#![allow(clippy::all, clippy::pedantic)]

// The file build.rs writes with the feature x11 has the X11 part of xkbcommon too.
#[cfg(feature = "x11")]
include!(concat!(
    env!("XASKPASS_BUILD_HEADER_DIR"),
    "/xkbcommon-x11.rs"
));
#[cfg(not(feature = "x11"))]
include!(concat!(env!("XASKPASS_BUILD_HEADER_DIR"), "/xkbcommon.rs"));
