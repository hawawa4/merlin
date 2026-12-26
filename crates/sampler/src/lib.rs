//! The instrument inside the "Merlin" plugin: SoundFonts and SFZ instruments for other hosts.
//!
//! Everything but the plugin format itself, which `merlin-clap` adds, so this can be tested
//! without a host:
//!
//! - [`Sampler`] is one plugin instance: what it should play, its parameters, its saved state. A
//!   worker thread of its own opens files (a big SoundFont takes seconds), so no call waits.
//! - [`Player`] is its audio-thread half. It takes a loaded instrument whole from a lock-free
//!   queue and lets the one before it ring out; it never allocates, locks or waits (except
//!   while the host renders offline, where waiting for the file is what is wanted).
//! - [`Window`] is its window: a `merlin --plugin-window` process that draws into the host's
//!   window and talks to the instance over a socket ([`proto`]). The graphics stack stays out of
//!   the host's process, and the window is made of the app's own parts (`app/src/plugin_window`).

mod params;
mod player;
pub mod proto;
mod sampler;
mod state;
mod window;

pub use params::{COUNT, Change, FIELDS, Params, default_value, parse, text};
pub use player::{Event, Player};
pub use sampler::{Host, Sampler, Status};
pub use state::{Choice, SavedPreset, State};
pub use window::{RECORDED_APP, Window, find_app};
