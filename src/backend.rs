//! What the dialog needs from the window system it is shown with.

use crate::errors::Result;
use crate::keyboard::Keyboard;

/// A button of the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    /// A button the dialog does nothing with.
    Other,
}

pub trait Backend {
    fn keyboard(&self) -> &Keyboard<'_>;

    fn set_default_cursor(&mut self) -> Result<()>;

    /// Shows the cursor of a text input.
    fn set_input_cursor(&mut self) -> Result<()>;

    /// Asks for the primary selection. It gets pasted to the dialog when it arrives.
    fn paste_primary(&mut self) -> Result<()>;

    /// Asks for the clipboard. It gets pasted to the dialog when it arrives.
    fn paste_clipboard(&mut self) -> Result<()>;
}
