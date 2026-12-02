//! What the dialog is painted to and how the picture gets to the compositor.

use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd};

use log::{debug, trace};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::QueueHandle;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

use super::Events;
use crate::dialog::{Dialog, MAX_SIZE};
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

/// The compositor tells its scale in parts of this.
pub const SCALE_UNIT: u32 = 120;

/// A larger scale than this is not followed.
const MAX_SCALE: u32 = 16 * SCALE_UNIT;

/// How the compositor gets to know the scale of the picture.
pub enum Scaling {
    /// It cannot: the picture has a pixel for every unit of the surface, and the compositor
    /// scales it.
    None,
    /// A pixel of the surface is told to be a whole number of pixels of the picture.
    Buffer,
    /// The size of the surface is told, whatever the size of the picture is.
    Viewport(WpViewport),
}

/// The size of the surface which has room for this many pixels with the scale.
fn to_surface(pixels: u16, scale: u32) -> i32 {
    i32::try_from((u32::from(pixels) * SCALE_UNIT).div_ceil(scale)).unwrap_or(i32::MAX)
}

/// How many pixels the picture of a surface of the size has with the scale. This is how the
/// compositor counts it: a half is rounded up.
fn to_pixels(size: i32, scale: u32) -> u16 {
    let pixels = (u64::from(size.unsigned_abs()) * u64::from(scale) + u64::from(SCALE_UNIT / 2))
        / u64::from(SCALE_UNIT);
    // A window larger than what can be drawn to is only drawn in part.
    u16::try_from(pixels).map_or(MAX_SIZE, |pixels| pixels.min(MAX_SIZE))
}

#[allow(clippy::struct_excessive_bools)]
pub struct Backbuffer {
    /// The dialog is painted here and not to the buffers: it paints only what has changed, and
    /// the compositor can have the buffer which has the last picture.
    surface: cairo::ImageSurface,
    pub(super) cr: cairo::Context,
    /// The size of the picture in pixels.
    width: u16,
    height: u16,
    buffers: Vec<Buffer>,
    scaling: Scaling,
    /// How many pixels of the picture a unit of the surface is, in parts of `SCALE_UNIT`.
    scale: u32,
    /// The scale has changed after the dialog was painted.
    rescaled: bool,
    /// The size the compositor gave for the window, in the units of the surface. With none
    /// the window has the size of the dialog.
    window: Option<(i32, i32)>,
    /// The size of the surface which shows the picture.
    surface_size: (i32, i32),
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
    /// `damage_buffer` tells if the compositor knows `wl_surface.damage_buffer`. `scale` is
    /// what the compositor is known to want, in parts of `SCALE_UNIT`.
    pub fn new(damage_buffer: bool, scaling: Scaling, scale: u32) -> Result<Self> {
        let (surface, cr) = Self::surface(1, 1)?;
        let mut me = Self {
            surface,
            cr,
            width: 1,
            height: 1,
            buffers: Vec::with_capacity(MAX_BUFFERS),
            scaling,
            scale: SCALE_UNIT,
            rescaled: false,
            window: None,
            surface_size: (1, 1),
            configured: false,
            dirty: false,
            forced: false,
            frame: None,
            damage_buffer,
        };
        me.set_scale(scale);
        Ok(me)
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

    /// How many pixels of the picture a unit of the surface is.
    pub fn scale(&self) -> f64 {
        f64::from(self.scale) / f64::from(SCALE_UNIT)
    }

    /// Takes the scale the compositor wants into use. The dialog gets painted with it the next
    /// time. Tells if the scale changed.
    pub fn set_scale(&mut self, scale: u32) -> bool {
        let scale = match self.scaling {
            Scaling::None => return false,
            // Only a whole number can be told. A picture which is too large gets scaled down.
            Scaling::Buffer => scale.min(MAX_SCALE).next_multiple_of(SCALE_UNIT),
            Scaling::Viewport(..) => scale,
        };
        if scale == self.scale {
            return false;
        }
        if !(1..=MAX_SCALE).contains(&scale) {
            debug!("not a scale: {scale}");
            return false;
        }
        debug!("scale {}", f64::from(scale) / f64::from(SCALE_UNIT));
        // The scale of the configuration stays. The place of the dialog on the surface is set
        // when it is painted.
        let ratio = f64::from(scale) / f64::from(self.scale);
        let matrix = self.cr.matrix();
        self.cr.set_matrix(cairo::Matrix::new(
            matrix.xx() * ratio,
            matrix.yx() * ratio,
            matrix.xy() * ratio,
            matrix.yy() * ratio,
            0.0,
            0.0,
        ));
        self.scale = scale;
        self.rescaled = true;
        self.dirty = true;
        true
    }

    /// The size of the surface which the dialog fits in.
    pub fn dialog_size(&self, dialog: &Dialog) -> (i32, i32) {
        let (width, height) = dialog.window_size(&self.cr);
        (
            to_surface(width, self.scale),
            to_surface(height, self.scale),
        )
    }

    /// Paints the whole dialog if the picture it has is not of the size or of the scale the
    /// window has now.
    fn layout(&mut self, dialog: &mut Dialog) -> Result<()> {
        let size = self.window.unwrap_or_else(|| self.dialog_size(dialog));
        let (width, height) = (to_pixels(size.0, self.scale), to_pixels(size.1, self.scale));
        self.surface_size = size;
        if (width, height) == (self.width, self.height) && !self.rescaled {
            return Ok(());
        }
        debug!(
            "painting {width}x{height} pixels for a surface of {}x{}",
            size.0, size.1
        );
        if (width, height) != (self.width, self.height) {
            self.set_size(width, height)?;
        }
        dialog.resize(&self.cr, width, height, true);
        dialog.set_painted();
        self.rescaled = false;
        self.dirty = true;
        Ok(())
    }

    /// Paints the dialog for the first time, in the size it has by itself.
    pub fn init(&mut self, dialog: &mut Dialog) -> Result<()> {
        trace!("init");
        self.rescaled = true;
        self.layout(dialog)
    }

    /// The compositor told the size of the window, or with `None` left it to us. It waits for
    /// a picture of that size.
    pub fn configure(&mut self, window: Option<(i32, i32)>) {
        self.window = window;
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
        self.layout(dialog)?;
        if dialog.dirty() {
            trace!("repaint");
            dialog.repaint(&self.cr);
            dialog.set_painted();
            self.dirty = true;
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
        match &self.scaling {
            Scaling::None => {}
            Scaling::Buffer => {
                wl_surface.set_buffer_scale(i32::try_from(self.scale / SCALE_UNIT).unwrap_or(1));
            }
            Scaling::Viewport(viewport) => {
                viewport.set_destination(self.surface_size.0, self.surface_size.1);
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixels_of_surface() {
        assert_eq!(to_pixels(247, SCALE_UNIT), 247);
        assert_eq!(to_pixels(247, 2 * SCALE_UNIT), 494);
        // 1.5: a half is rounded up.
        assert_eq!(to_pixels(247, 180), 371);
        assert_eq!(to_pixels(248, 180), 372);
        // 1.25
        assert_eq!(to_pixels(252, 150), 315);
        assert_eq!(to_pixels(i32::MAX, 2 * SCALE_UNIT), MAX_SIZE);
    }

    #[test]
    fn surface_has_room_for_pixels() {
        assert_eq!(to_surface(247, SCALE_UNIT), 247);
        assert_eq!(to_surface(494, 2 * SCALE_UNIT), 247);
        assert_eq!(to_surface(493, 2 * SCALE_UNIT), 247);
        for scale in [SCALE_UNIT, 150, 160, 180, 200, 2 * SCALE_UNIT, 300] {
            for pixels in 1..2000 {
                let surface = to_surface(pixels, scale);
                assert!(to_pixels(surface, scale) >= pixels, "{pixels} with {scale}");
            }
        }
    }
}
