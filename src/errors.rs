use std::fmt::{Display, Formatter};

pub use anyhow::Context;

#[macro_export]
macro_rules! bail {
    ($msg:literal $(,)?) => {
        return Err($crate::errors::Error::Generic(anyhow::anyhow!($msg)))
    };
    ($err:expr $(,)?) => {
        return Err($crate::errors::Error::Generic(anyhow::anyhow!($err)))
    };
    ($fmt:expr, $($arg:tt)*) => {
        return Err($crate::errors::Error::Generic(anyhow::anyhow!($fmt, $($arg)*)))
    };
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(thiserror::Error, Debug)]
#[error("Unsupported: {0}")]
pub struct Unsupported(pub String);

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[cfg(feature = "x11")]
    X11(x11rb::x11_utils::X11Error),
    #[cfg(feature = "x11")]
    Connection(#[from] x11rb::errors::ConnectionError),
    #[cfg(feature = "x11")]
    ReplyOrId(#[from] x11rb::errors::ReplyOrIdError),
    #[cfg(feature = "x11")]
    Reply(#[from] x11rb::errors::ReplyError),
    #[cfg(feature = "wayland")]
    Wayland(#[from] wayland_client::backend::WaylandError),
    #[cfg(feature = "wayland")]
    WaylandDispatch(#[from] wayland_client::DispatchError),
    Unsupported(#[from] Unsupported),
    #[error(transparent)]
    Generic(#[from] anyhow::Error),
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Generic(err) => write!(f, "{err:#}"),
            #[cfg(feature = "x11")]
            Self::Connection(err) => write!(f, "X11 connection: {err} ({err:?})"),
            #[cfg(feature = "x11")]
            Self::Reply(x11rb::errors::ReplyError::ConnectionError(err))
            | Self::ReplyOrId(x11rb::errors::ReplyOrIdError::ConnectionError(err)) => {
                write!(f, "X11 connection: {err} ({err:?})")
            }
            #[cfg(feature = "x11")]
            Self::Reply(err) => write!(f, "{err}"),
            #[cfg(feature = "x11")]
            Self::ReplyOrId(err) => write!(f, "{err}"),
            #[cfg(feature = "x11")]
            Self::X11(err) => write!(f, "{err:?}"),
            #[cfg(feature = "wayland")]
            Self::Wayland(err) => write!(f, "Wayland connection: {err}"),
            #[cfg(feature = "wayland")]
            Self::WaylandDispatch(err) => write!(f, "Wayland connection: {err}"),
            Self::Unsupported(err) => write!(f, "{err}"),
        }
    }
}
