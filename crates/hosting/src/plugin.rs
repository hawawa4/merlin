//! The main-thread half of the plugin abstraction (plan §4.5): lifecycle, parameters, state
//! and editor. The audio half is [`crate::PluginProcessor`].

use std::time::Instant;

use anyhow::Result;
use merlin_model::Format;

use crate::PluginProcessor;

/// What the host knows about a plugin without running it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginInfo {
    pub format: Format,
    /// CLAP plugin id (or VST3 class id).
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub features: Vec<String>,
}

impl PluginInfo {
    pub fn is_instrument(&self) -> bool {
        self.features.iter().any(|f| f == "instrument")
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ParamInfo {
    pub id: u32,
    pub name: String,
    pub module: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub automatable: bool,
    pub stepped: bool,
    pub hidden: bool,
    pub read_only: bool,
}

/// One selectable sound inside an instrument (a SoundFont's bank/program).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresetInfo {
    pub bank: u16,
    pub program: u8,
    pub name: String,
    /// The file it comes from, when the instrument is a folder of SoundFonts. `bank` then
    /// carries the file's number in its high byte and the file's own bank in its low byte.
    pub file: Option<String>,
}

/// How a sampler's sound is shaped on top of its preset, in musical units. All zeros (and the
/// default polyphony) leaves the preset as the file made it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplerTone {
    /// Volume envelope attack, in octaves of time (+1 = twice as slow, -1 = twice as fast). Piano
    /// attacks are about a millisecond, so audible slowing takes many octaves (up to +8 = x256).
    pub attack: f32,
    /// Volume envelope release, in octaves of time.
    pub release: f32,
    /// Filter cutoff, in octaves (+1 = brighter).
    pub cutoff: f32,
    /// Filter resonance added, in dB (0..=24).
    pub resonance: f32,
    /// Tuning, in cents (-100..=100).
    pub fine_tune: f32,
    /// Notes that can sound at once.
    pub polyphony: u16,
}

impl SamplerTone {
    pub const MAX_POLYPHONY: u16 = 128;
    pub const DEFAULT_POLYPHONY: u16 = 64;

    /// Brings every value into its range.
    pub fn clamped(self) -> Self {
        let f = |v: f32, lo: f32, hi: f32| if v.is_finite() { v.clamp(lo, hi) } else { 0.0 };
        Self {
            attack: f(self.attack, -3.0, 8.0),
            release: f(self.release, -3.0, 4.0),
            cutoff: f(self.cutoff, -3.0, 3.0),
            resonance: f(self.resonance, 0.0, 24.0),
            fine_tune: f(self.fine_tune, -100.0, 100.0),
            polyphony: self.polyphony.clamp(4, Self::MAX_POLYPHONY),
        }
    }
}

impl Default for SamplerTone {
    fn default() -> Self {
        Self {
            attack: 0.0,
            release: 0.0,
            cutoff: 0.0,
            resonance: 0.0,
            fine_tune: 0.0,
            polyphony: Self::DEFAULT_POLYPHONY,
        }
    }
}

/// The controls of a sampler while it plays, for threads that do not have its [`PluginHandle`]
/// (an audio thread following automation). Every call is a few atomics: real-time safe.
pub trait SamplerControls: Send + Sync {
    /// The selected `(bank, program)`, MIDI program changes included.
    fn preset(&self) -> (u16, u8);
    /// Selects a sound; ignored if the instrument has none there.
    fn set_preset(&self, bank: u16, program: u8);
    /// Shapes the sound, as far as the sampler can (see [`PluginHandle::tone`]; an SFZ
    /// instrument only follows the tuning).
    fn set_tone(&self, tone: SamplerTone);
    /// The host renders faster than real time: the audio thread may, and has to, wait for the disk.
    fn set_offline(&self, _offline: bool) {}
    /// A chosen sound is still being read from disk; the one before it plays meanwhile.
    fn switching(&self) -> bool {
        false
    }
}

/// Something a plugin asked of the main thread. The app turns these into its own wakeups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HostEvent {
    /// Call [`PluginHandle::on_main_thread`].
    MainThreadCallback,
    /// The plugin wants its editor at this size.
    EditorResize { width: u32, height: u32 },
    /// The plugin closed its editor by itself.
    EditorClosed,
    /// One of the plugin's fds is ready: call [`PluginHandle::on_fd_ready`].
    FdReady,
    /// The plugin's state changed (mark the rig dirty).
    StateDirty,
    /// The plugin's process died or stopped answering (see [`PluginHandle::failure`]). Only
    /// plugins that run in a process of their own send this.
    Crashed,
}

/// How the audio thread of a plugin process got scheduled, compared with the app's own audio
/// thread: a plugin that plays at a lower priority than the thread waiting for it is preempted
/// by anything busy on the machine, and the wait shows up as dropouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioPriority {
    /// Realtime, like the app's audio thread.
    Realtime,
    /// Realtime, granted by the RealtimeKit service (this user has no realtime limit of their own).
    RealtimeByRtkit,
    /// Not realtime, but a raised priority (a lower nice value).
    Raised,
    /// Ordinary priority: it was refused anything better.
    Normal,
    /// Nothing to match: the app's audio thread is not realtime either.
    Unneeded,
}

impl AudioPriority {
    /// Does the plugin play at the priority of the thread that waits for it?
    pub fn is_matched(self) -> bool {
        !matches!(self, Self::Raised | Self::Normal)
    }
}

/// How a plugin reaches the main thread. Called from any thread, so keep it cheap and
/// non-blocking (the app implements it with an event-loop proxy).
pub trait Waker: Send + Sync {
    fn wake(&self, event: HostEvent);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EditorSize {
    pub width: u32,
    pub height: u32,
}

/// A plugin's GUI, embedded into an X11 window we own.
pub trait PluginEditor {
    /// Creates the editor inside the X11 window `parent` (an XID) and returns its size.
    fn attach(&mut self, parent: u32, scale: f64) -> Result<EditorSize>;
    fn is_attached(&self) -> bool;
    fn show(&mut self);
    fn hide(&mut self);
    fn size(&self) -> EditorSize;
    fn can_resize(&self) -> bool;
    /// The size the plugin would accept closest to `want`.
    fn adjust_size(&mut self, want: EditorSize) -> EditorSize;
    /// Resizes the editor; false if the plugin refused. Only call with sizes from
    /// [`adjust_size`](Self::adjust_size) (JUCE logs misbehaviour otherwise).
    fn set_size(&mut self, size: EditorSize) -> bool;
    /// The plugin asked for a new size and we accepted it without calling `set_size`.
    fn note_size(&mut self, size: EditorSize);
    /// Asks the plugin to draw itself at this content scale (1 = its normal size times the
    /// display's scale) and returns the size it then has, if it can. Unlike a resize this makes
    /// the plugin's picture bigger or smaller, not just its window.
    fn set_zoom(&mut self, _scale: f64) -> Option<EditorSize> {
        None
    }
    /// Destroys the editor.
    fn detach(&mut self);
}

/// Main-thread side of a plugin instance.
pub trait PluginHandle {
    fn info(&self) -> &PluginInfo;

    /// What happened to the plugin ("crashed (SIGSEGV)", "stopped responding while playing"), if
    /// it crashed or hung. A plugin that failed does nothing any more: its processor is silent
    /// and every call returns at once.
    fn failure(&self) -> Option<String> {
        None
    }

    /// The process the plugin runs in, when it is not ours.
    fn process_id(&self) -> Option<u32> {
        None
    }

    /// How the thread that plays the plugin is scheduled, for plugins in a process of their own
    /// (`None` before that thread has run, and for plugins that play on our audio thread).
    fn audio_priority(&self) -> Option<AudioPriority> {
        None
    }

    /// Activates the plugin and returns the audio-thread half. Drop that (after the engine
    /// hands it back) and then call [`deactivate`](Self::deactivate).
    fn activate(&mut self, sample_rate: f64, max_block: u32) -> Result<Box<dyn PluginProcessor>>;
    fn deactivate(&mut self);

    /// Starts ending a plugin that runs in a process of its own, and returns what is left to
    /// do (waiting for the process to end, killing it if it does not), for another thread, so
    /// the main thread does not wait seconds for it. Dropping the plugin afterwards is then
    /// instant. `None` for plugins whose drop does all of it (ours, in our own process).
    fn begin_close(&mut self) -> Option<Box<dyn FnOnce() + Send>> {
        None
    }

    fn params(&mut self) -> Vec<ParamInfo>;
    /// Sets a parameter from the main thread (reaches the plugin on the next block).
    fn set_param(&mut self, id: u32, value: f64);
    /// Where a parameter is now, in the same units as [`set_param`](Self::set_param), including
    /// what the user did in the plugin's own window. `None` if the plugin cannot say. Main thread.
    fn param_value(&mut self, _id: u32) -> Option<f64> {
        None
    }

    fn save_state(&mut self) -> Result<Vec<u8>>;
    fn load_state(&mut self, data: &[u8]) -> Result<()>;

    /// The sounds this instrument can switch between, for instruments that have a preset list
    /// instead of an editor (SoundFonts). `None` for everything else.
    fn presets(&self) -> Option<&[PresetInfo]> {
        None
    }
    /// The selected `(bank, program)`.
    fn preset(&self) -> Option<(u16, u8)> {
        None
    }
    /// Selects a sound; takes effect on the next audio block.
    fn set_preset(&mut self, _bank: u16, _program: u8) {}
    /// Output gain of a sampler, 0..=2 (1 = the instrument's own level).
    fn gain(&self) -> Option<f32> {
        None
    }
    fn set_gain(&mut self, _gain: f32) {}
    /// The sound-shaping controls of a sampler.
    fn tone(&self) -> Option<SamplerTone> {
        None
    }
    fn set_tone(&mut self, _tone: SamplerTone) {}

    /// The plugin's GUI, if it has an embeddable one.
    fn editor(&mut self) -> Option<&mut dyn PluginEditor>;

    /// Run what the plugin asked for with [`HostEvent::MainThreadCallback`].
    fn on_main_thread(&mut self);
    /// Run due plugin timers and pick up fd changes. Call after any wakeup.
    fn service(&mut self, now: Instant);
    /// When [`service`](Self::service) next has timer work.
    fn next_deadline(&self) -> Option<Instant>;
    /// Run what the plugin's ready fds need ([`HostEvent::FdReady`]).
    fn on_fd_ready(&mut self);
}
