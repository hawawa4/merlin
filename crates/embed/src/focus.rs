//! Who gets the keyboard: keeping a new window from taking the focus, and sharing it with the
//! program we are embedded in.

use std::ffi::{c_int, c_long, c_ulong, c_void};

use anyhow::Result;
use x11rb::CURRENT_TIME;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, InputFocus, PropMode};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// Tells the window manager that nobody interacted with `window` yet, by setting its
/// `_NET_WM_USER_TIME` to 0 (EWMH). A window manager then shows the window without giving it
/// the focus, so starting the app never pulls the keyboard away from what the user is typing
/// in. Set it before the window is mapped.
pub fn show_without_focus(window: u32) -> Result<()> {
    let (conn, _) = RustConnection::connect(None)?;
    let atom = conn.intern_atom(false, b"_NET_WM_USER_TIME")?.reply()?.atom;
    conn.change_property32(PropMode::REPLACE, window, atom, AtomEnum::CARDINAL, &[0])?;
    // Wait until the server has it: the caller maps the window right after.
    conn.get_input_focus()?.reply()?;
    Ok(())
}

/// The keyboard of a window of ours that is embedded in another program's (a plugin's window in
/// a DAW).
///
/// X11 sends keys to the window under the pointer when it is inside the focused one, so an
/// embedded window that listens for keys takes every key pressed while the pointer is over it:
/// Space would no longer start the DAW. So it listens only while something in it wants text.
pub struct EmbeddedKeys {
    conn: RustConnection,
    window: u32,
    /// Xlib's `XSelectInput` and `XFlush`: the events are the UI toolkit's, chosen on its own
    /// connection.
    xlib: libloading::Library,
    display: *mut c_void,
    /// The window's events, without the keys.
    mask: u32,
    /// Who had the focus before we took it.
    before: Option<u32>,
}

const KEYS: u32 = 0b11; // KeyPressMask | KeyReleaseMask

impl EmbeddedKeys {
    /// Stops `window` from listening for keys until [`Self::set`].
    ///
    /// # Safety
    /// `display` must be the Xlib `Display` that made `window`, and outlive this value; calls
    /// must come from the thread that uses it.
    pub unsafe fn new(display: *mut c_void, window: u32) -> Result<Self> {
        let (conn, _) = RustConnection::connect(None)?;
        let all = conn.get_window_attributes(window)?.reply()?.all_event_masks;
        // SAFETY: Xlib is loaded already (the display is one of its own).
        let xlib = unsafe { libloading::Library::new("libX11.so.6") }?;
        let keys = Self {
            conn,
            window,
            xlib,
            display,
            mask: u32::from(all) & !KEYS,
            before: None,
        };
        keys.listen(false)?;
        Ok(keys)
    }

    fn listen(&self, on: bool) -> Result<()> {
        let mask = self.mask | if on { KEYS } else { 0 };
        // SAFETY: the signatures are Xlib's; the display is valid (see `new`).
        unsafe {
            let select: libloading::Symbol<
                unsafe extern "C" fn(*mut c_void, c_ulong, c_long) -> c_int,
            > = self.xlib.get(b"XSelectInput")?;
            let flush: libloading::Symbol<unsafe extern "C" fn(*mut c_void) -> c_int> =
                self.xlib.get(b"XFlush")?;
            select(self.display, self.window.into(), mask.into());
            flush(self.display);
        }
        Ok(())
    }

    /// Takes the keyboard for a text field, or gives it back to whoever had it.
    pub fn set(&mut self, on: bool) -> Result<()> {
        if on == self.before.is_some() {
            return Ok(());
        }
        self.listen(on)?;
        if on {
            self.before = Some(self.conn.get_input_focus()?.reply()?.focus);
            self.conn
                .set_input_focus(InputFocus::PARENT, self.window, CURRENT_TIME)?;
        } else if let Some(before) = self.before.take()
            && self.conn.get_input_focus()?.reply()?.focus == self.window
        {
            // (Not if the user has gone to another window since.)
            self.conn
                .set_input_focus(InputFocus::PARENT, before, CURRENT_TIME)?;
        }
        // Wait for the server, and drop its complaint if the other window is gone.
        self.conn.get_input_focus()?.reply()?;
        while let Ok(Some(_)) = self.conn.poll_for_event() {}
        Ok(())
    }
}
