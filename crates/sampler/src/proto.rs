//! What an instance and its window say to each other, framed by [`merlin_sandbox::proto`].
//!
//! The window can be of another version than the plugin that opened it (the package was updated
//! while the DAW ran), so [`VERSION`] goes first and a window that does not know it says so
//! instead of guessing.

use serde::{Deserialize, Serialize};

use crate::params::COUNT;
use crate::state::Choice;

pub use merlin_sandbox::proto::{read_message, write_message};

/// Change it whenever a message changes.
pub const VERSION: u32 = 1;

/// A sound of the loaded instrument.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preset {
    pub bank: u16,
    pub program: u8,
    pub name: String,
    pub file: Option<String>,
}

/// Plugin to window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ToWindow {
    /// Always the first message, and the only one whose shape never changes.
    Hello {
        version: u32,
    },
    /// What is loaded, or being loaded.
    Instrument {
        choice: Option<Choice>,
        loading: bool,
        error: Option<String>,
        presets: Vec<Preset>,
    },
    /// The sound that is selected, and whether it is still being read from disk.
    Playing {
        bank: u16,
        program: u8,
        busy: bool,
    },
    Knobs([f32; COUNT]),
    /// Keys down now (one bit each), and the loudest sample of each side since the last one.
    Activity {
        keys: [u64; 2],
        peak: [f32; 2],
    },
    Size {
        width: u32,
        height: u32,
    },
    Scale(f64),
    Visible(bool),
}

/// Window to plugin.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FromWindow {
    Load(Choice),
    Preset {
        bank: u16,
        program: u8,
    },
    /// The user moved knob `index`.
    Knob {
        index: usize,
        value: f32,
    },
    /// ... takes hold of it, or lets go.
    Hold {
        index: usize,
        held: bool,
    },
    /// The on-screen keyboard; velocity 0 lets go.
    Key {
        key: u8,
        velocity: u8,
    },
    /// Every note off, at once.
    Panic,
    /// The window would like to be this big, in pixels.
    WantSize {
        width: u32,
        height: u32,
    },
}
