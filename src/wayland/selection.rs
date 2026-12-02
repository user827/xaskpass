//! Pasting what another program has selected or copied.

use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use log::{debug, trace, warn};
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::time::Instant;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::WlDataDeviceManager;
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, Proxy as _, QueueHandle,
};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1;
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_v1::{
    self, ZwpPrimarySelectionDeviceV1,
};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::{
    self, ZwpPrimarySelectionOfferV1,
};
use zeroize::Zeroize as _;

use super::{Event, Events};
use crate::errors::{Context as _, Result};

/// How long the owner of a selection is waited for before another paste can be tried.
pub const TIMEOUT: Duration = Duration::from_secs(1);

/// The types of text a selection is asked in, the best one first.
const MIME_TYPES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// A selection which has more bytes than this is not read. A passphrase has at most 512
/// characters, which are not more than this even with some other ones around them.
const MAX_LEN: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Clipboard,
    Primary,
}

/// The types of data an offer has. The compositor tells them one by one after the offer.
#[derive(Default)]
pub struct MimeTypes(Mutex<Vec<String>>);

impl MimeTypes {
    fn push(&self, mime_type: String) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(mime_type);
    }

    /// The type to ask the text in, if the offer has text.
    fn text(&self) -> Option<&'static str> {
        let types = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        MIME_TYPES
            .into_iter()
            .find(|wanted| types.iter().any(|mime_type| mime_type == wanted))
    }
}

/// What another program has as a selection.
pub enum Offer {
    Clipboard(WlDataOffer),
    Primary(ZwpPrimarySelectionOfferV1),
}

impl Offer {
    fn mime_types(&self) -> Option<&MimeTypes> {
        match self {
            Self::Clipboard(offer) => offer.data(),
            Self::Primary(offer) => offer.data(),
        }
    }

    /// Asks the owner of the selection to write it to `fd`.
    fn receive(&self, mime_type: &str, fd: BorrowedFd) {
        match self {
            Self::Clipboard(offer) => offer.receive(mime_type.into(), fd),
            Self::Primary(offer) => offer.receive(mime_type.into(), fd),
        }
    }
}

impl Drop for Offer {
    fn drop(&mut self) {
        match self {
            Self::Clipboard(offer) => offer.destroy(),
            Self::Primary(offer) => offer.destroy(),
        }
    }
}

/// How the reading of a selection went on.
pub enum Progress {
    /// The owner has not written everything yet.
    More,
    Done,
    TooLong,
}

/// A selection which is being read from its owner.
pub struct Paste {
    fd: AsyncFd<OwnedFd>,
    /// It is never grown: what was read would stay in the memory it had before.
    data: Vec<u8>,
    pub started: Instant,
}

impl Paste {
    /// Asks the owner of the selection for its text. `None` tells the selection is not text.
    /// The request has to be flushed to the compositor.
    pub fn new(offer: &Offer) -> Result<Option<Self>> {
        let Some(mime_type) = offer.mime_types().and_then(MimeTypes::text) else {
            return Ok(None);
        };
        trace!("asking for the selection as {mime_type}");
        let mut fds = [0; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error()).context("pipe")?;
        }
        // SAFETY: the descriptors were just made and nothing else has them.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        // Only our end: the owner of the selection can write as it likes.
        let flags = unsafe { libc::fcntl(read.as_raw_fd(), libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(read.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) }
                != 0
        {
            return Err(std::io::Error::last_os_error()).context("fcntl")?;
        }
        // The request gets a copy of the descriptor, so ours can be closed here. The end of the
        // text is seen only when nobody but its writer has the pipe open for writing.
        offer.receive(mime_type, write.as_fd());
        drop(write);
        // SAFETY: the descriptor is owned by what is registered, so it stays open and unchanged.
        let fd = unsafe { AsyncFd::register_with_interest(read, Interest::READABLE) }
            .map_err(std::io::Error::from)
            .context("asyncfd failed")?;
        Ok(Some(Self {
            fd,
            data: Vec::with_capacity(MAX_LEN),
            started: Instant::now(),
        }))
    }

    /// Waits for the owner to write and reads what it wrote.
    pub async fn read(&mut self) -> Result<Progress> {
        let mut ready = self.fd.readable().await.context("reading the selection")?;
        loop {
            let mut chunk = [0_u8; 512];
            let len =
                unsafe { libc::read(self.fd.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) };
            let Ok(len) = usize::try_from(len) else {
                let err = std::io::Error::last_os_error();
                match err.kind() {
                    std::io::ErrorKind::WouldBlock => {
                        ready.clear_ready();
                        return Ok(Progress::More);
                    }
                    std::io::ErrorKind::Interrupted => continue,
                    _ => return Err(err).context("reading the selection")?,
                }
            };
            if len == 0 {
                return Ok(Progress::Done);
            }
            let fits = self.data.len() + len <= self.data.capacity();
            if fits {
                self.data.extend_from_slice(&chunk[..len]);
            }
            chunk.zeroize();
            if !fits {
                return Ok(Progress::TooLong);
            }
        }
    }

    /// What was read as text. `None` tells that it is not text.
    pub fn into_text(mut self) -> Option<String> {
        match String::from_utf8(std::mem::take(&mut self.data)) {
            Err(err) => {
                warn!("selection is not valid utf8: {err}");
                err.into_bytes().zeroize();
                None
            }
            Ok(mut text) => {
                // Like typed input, the passphrase takes no control characters. A NUL cannot
                // even be shown, and a copied line often ends in a newline.
                text.retain(|c| !c.is_control());
                Some(text)
            }
        }
    }
}

impl Drop for Paste {
    fn drop(&mut self) {
        self.data.zeroize();
    }
}

/// Asks the compositor to tell what the selections of the seat are. It tells them when the
/// window has the keyboard.
pub fn listen(globals: &GlobalList, qh: &QueueHandle<Events>, seat: &WlSeat) {
    if let Ok(manager) = globals.bind::<WlDataDeviceManager, _, _>(qh, 1..=3, ()) {
        manager.get_data_device(seat, qh, ());
    } else {
        debug!("the compositor has no clipboard");
    }
    if let Ok(manager) = globals.bind::<ZwpPrimarySelectionDeviceManagerV1, _, _>(qh, 1..=1, ()) {
        manager.get_device(seat, qh, ());
    } else {
        debug!("the compositor has no primary selection");
    }
}

delegate_noop!(Events: WlDataDeviceManager);
delegate_noop!(Events: ZwpPrimarySelectionDeviceManagerV1);

impl Dispatch<WlDataDevice, ()> for Events {
    fn event(
        events: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Selection { id } => events.push(Event::Selection {
                selection: Selection::Clipboard,
                offer: id.map(Offer::Clipboard),
            }),
            // Something is dragged over the window. Nothing can be dropped on it.
            wl_data_device::Event::Enter { id: Some(id), .. } => id.destroy(),
            _ => {}
        }
    }

    event_created_child!(Events, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, MimeTypes::default()),
    ]);
}

impl Dispatch<WlDataOffer, MimeTypes> for Events {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        mime_types: &MimeTypes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            mime_types.push(mime_type);
        }
    }
}

impl Dispatch<ZwpPrimarySelectionDeviceV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &ZwpPrimarySelectionDeviceV1,
        event: zwp_primary_selection_device_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_device_v1::Event::Selection { id } = event {
            events.push(Event::Selection {
                selection: Selection::Primary,
                offer: id.map(Offer::Primary),
            });
        }
    }

    event_created_child!(Events, ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (ZwpPrimarySelectionOfferV1, MimeTypes::default()),
    ]);
}

impl Dispatch<ZwpPrimarySelectionOfferV1, MimeTypes> for Events {
    fn event(
        _: &mut Self,
        _: &ZwpPrimarySelectionOfferV1,
        event: zwp_primary_selection_offer_v1::Event,
        mime_types: &MimeTypes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event {
            mime_types.push(mime_type);
        }
    }
}
