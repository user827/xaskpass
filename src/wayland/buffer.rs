//! What the dialog is painted to and how the picture gets to the compositor.

use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd};

use log::{debug, trace};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::QueueHandle;

use super::Events;
use crate::dialog::Dialog;
use crate::errors::{Context as _, Result};

/// A compositor can keep the buffer it shows until it gets the next one, so one buffer is not
/// always enough. With more than two a compositor which never gives them back would get
/// a new one for every frame.
const MAX_BUFFERS: usize = 2;

const BYTES_PER_PIXEL: usize = 4;

/// Memory which is shared with the compositor.
struct Shm {
    fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
}

impl Shm {
    fn new(len: usize) -> Result<Self> {
        let os_error = std::io::Error::last_os_error;
        let fd = unsafe { libc::memfd_create(c"xaskpass".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(os_error()).context("memfd_create")?;
        }
        // SAFETY: the descriptor was just made and nothing else has it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let size = libc::off_t::try_from(len).context("the size of a buffer")?;
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size) } != 0 {
            return Err(os_error()).context("ftruncate")?;
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(os_error()).context("mmap")?;
        }
        Ok(Self {
            fd,
            ptr: ptr.cast(),
            len,
        })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: the memory is mapped for as long as this lives and it is `len` bytes. The
        // compositor only reads it.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// A picture of the dialog which the compositor can show.
struct Buffer {
    proxy: WlBuffer,
    shm: Shm,
    width: u16,
    height: u16,
    /// The compositor has it and has not told that it does not read it anymore.
    busy: bool,
}

impl Buffer {
    fn new(shm: &WlShm, qh: &QueueHandle<Events>, width: u16, height: u16) -> Result<Self> {
        trace!("new buffer {width}x{height}");
        let stride = usize::from(width) * BYTES_PER_PIXEL;
        let len = stride * usize::from(height);
        let memory = Shm::new(len)?;
        let pool = shm.create_pool(
            memory.fd.as_fd(),
            i32::try_from(len).context("the size of a buffer")?,
            qh,
            (),
        );
        let proxy = pool.create_buffer(
            0,
            width.into(),
            height.into(),
            i32::try_from(stride).context("the size of a buffer")?,
            // The same as the format of the surface the dialog is painted to.
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        // The buffer keeps the memory.
        pool.destroy();
        Ok(Self {
            proxy,
            shm: memory,
            width,
            height,
            busy: false,
        })
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

#[allow(clippy::struct_excessive_bools)]
pub struct Backbuffer {
    /// The dialog is painted here and not to the buffers: it paints only what has changed, and
    /// the compositor can have the buffer which has the last picture.
    surface: cairo::ImageSurface,
    pub(super) cr: cairo::Context,
    width: u16,
    height: u16,
    buffers: Vec<Buffer>,
    /// The size the compositor asked the window to have.
    resize_requested: Option<(u16, u16)>,
    /// The window has a size and can be shown.
    configured: bool,
    /// The compositor does not have the picture which is on the surface.
    dirty: bool,
    /// The compositor waits for a picture: it must not be held back until the next frame.
    forced: bool,
    /// Tells when the compositor wants the next picture.
    frame: Option<WlCallback>,
    /// The compositor knows the request which tells what has changed in pixels.
    damage_buffer: bool,
}

impl Backbuffer {
    /// `damage_buffer` tells if the compositor knows `wl_surface.damage_buffer`.
    pub fn new(damage_buffer: bool) -> Result<Self> {
        let (surface, cr) = Self::surface(1, 1)?;
        Ok(Self {
            surface,
            cr,
            width: 1,
            height: 1,
            buffers: Vec::with_capacity(MAX_BUFFERS),
            resize_requested: None,
            configured: false,
            dirty: false,
            forced: false,
            frame: None,
            damage_buffer,
        })
    }

    fn surface(width: u16, height: u16) -> Result<(cairo::ImageSurface, cairo::Context)> {
        let surface =
            cairo::ImageSurface::create(cairo::Format::ARgb32, width.into(), height.into())
                .with_context(|| format!("cairo surface of {width}x{height} pixels"))?;
        let cr = cairo::Context::new(&surface).context("cairo context")?;
        Ok((surface, cr))
    }

    /// Makes a surface of another size. Nothing is painted on it.
    fn set_size(&mut self, width: u16, height: u16) -> Result<()> {
        let (surface, cr) = Self::surface(width, height)?;
        // The dialog has set its scale there.
        cr.set_matrix(self.cr.matrix());
        self.surface = surface;
        self.cr = cr;
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Paints the dialog for the first time, in the size it has by itself.
    pub fn init(&mut self, dialog: &mut Dialog) -> Result<()> {
        trace!("init");
        let (width, height) = dialog.window_size(&self.cr);
        self.set_size(width, height)?;
        dialog.cairo_context_changed(&self.cr);
        dialog.init(&self.cr);
        dialog.set_painted();
        self.dirty = true;
        Ok(())
    }

    /// The compositor told the size of the window. It waits for a picture of that size.
    pub fn configure(&mut self, width: u16, height: u16) {
        self.resize_requested = Some((width, height));
        self.configured = true;
        self.dirty = true;
        self.forced = true;
    }

    /// Paints what has changed in the dialog and gives the picture to the compositor when it
    /// takes one.
    pub fn commit(
        &mut self,
        dialog: &mut Dialog,
        wl_surface: &WlSurface,
        shm: &WlShm,
        qh: &QueueHandle<Events>,
    ) -> Result<()> {
        trace!("commit");
        if !self.configured {
            trace!("not configured");
            return Ok(());
        }
        match self.resize_requested.take() {
            Some((width, height)) if (width, height) != (self.width, self.height) => {
                debug!("resizing to {width}x{height}");
                self.set_size(width, height)?;
                dialog.resize(&self.cr, width, height, true);
                dialog.set_painted();
                self.dirty = true;
            }
            _ => {
                if dialog.dirty() {
                    trace!("repaint");
                    dialog.repaint(&self.cr);
                    dialog.set_painted();
                    self.dirty = true;
                }
            }
        }
        if !self.dirty {
            return Ok(());
        }
        if self.frame.is_some() && !self.forced {
            trace!("the compositor does not want a frame yet");
            return Ok(());
        }
        self.present(dialog, wl_surface, shm, qh)
    }

    /// The buffer the next picture can be put to, if there is one.
    fn free_buffer(&mut self, shm: &WlShm, qh: &QueueHandle<Events>) -> Result<Option<usize>> {
        let (width, height) = (self.width, self.height);
        let fits = |buffer: &Buffer| (buffer.width, buffer.height) == (width, height);
        // The ones the compositor still has are let go when it gives them back.
        self.buffers.retain(|buffer| buffer.busy || fits(buffer));
        if let Some(i) = self
            .buffers
            .iter()
            .position(|buffer| !buffer.busy && fits(buffer))
        {
            return Ok(Some(i));
        }
        if self.buffers.iter().filter(|buffer| fits(buffer)).count() >= MAX_BUFFERS {
            return Ok(None);
        }
        self.buffers.push(Buffer::new(shm, qh, width, height)?);
        Ok(Some(self.buffers.len() - 1))
    }

    fn present(
        &mut self,
        dialog: &mut Dialog,
        wl_surface: &WlSurface,
        shm: &WlShm,
        qh: &QueueHandle<Events>,
    ) -> Result<()> {
        trace!("present");
        let Some(i) = self.free_buffer(shm, qh)? else {
            // Getting one back brings us here again.
            trace!("the compositor has all the buffers");
            return Ok(());
        };
        let buffer = &mut self.buffers[i];

        let row = usize::from(self.width) * BYTES_PER_PIXEL;
        let stride = usize::try_from(self.surface.stride()).context("cairo stride")?;
        let pixels = buffer.shm.as_mut_slice();
        self.surface
            .with_data(|data| {
                for (to, from) in pixels.chunks_exact_mut(row).zip(data.chunks_exact(stride)) {
                    to.copy_from_slice(&from[..row]);
                }
            })
            .context("cairo surface data")?;

        wl_surface.attach(Some(&buffer.proxy), 0, 0);
        if self.damage_buffer {
            wl_surface.damage_buffer(0, 0, self.width.into(), self.height.into());
        } else {
            // This one is in the coordinates of the surface, which a buffer covers whatever
            // its scale is.
            wl_surface.damage(0, 0, i32::MAX, i32::MAX);
        }
        self.frame = Some(wl_surface.frame(qh, ()));
        wl_surface.commit();
        buffer.busy = true;
        self.dirty = false;
        self.forced = false;

        dialog.set_next_frame();
        Ok(())
    }

    /// The compositor is ready for the next frame.
    pub fn on_frame_done(&mut self, callback: &WlCallback) {
        // A forced frame leaves the callback of the frame before it without an owner.
        if self.frame.as_ref() == Some(callback) {
            trace!("frame done");
            self.frame = None;
        }
    }

    /// The compositor does not read the buffer anymore.
    pub fn on_release(&mut self, released: &WlBuffer) {
        trace!("buffer released");
        if let Some(buffer) = self
            .buffers
            .iter_mut()
            .find(|buffer| buffer.proxy == *released)
        {
            buffer.busy = false;
        }
    }
}
