//! One plugin instance, seen from everywhere but the audio thread.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Result, anyhow};
use merlin_hosting::sfz::SfzPlugin;
use merlin_hosting::soundfont::SoundFontPlugin;
use merlin_hosting::{PluginHandle, PluginProcessor, PresetInfo, SamplerControls};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::params::Params;
use crate::player::{CHUNK, Loaded, Player, Wiring};
use crate::state::{Choice, SavedPreset, State};

/// What an instance asks of its host. Called from any thread but the audio thread.
pub trait Host: Send + Sync {
    /// Something in [`Params::changes`] is waiting to be told.
    fn params_changed(&self);
    /// There is something to play or pick up: call the audio thread even if it was asleep.
    fn wake_audio(&self);
    /// The project changed.
    fn state_changed(&self);
}

/// What the audio thread did lately, for the window.
#[derive(Default)]
pub struct Live {
    keys: [AtomicU64; 2],
    peak: [AtomicU32; 2],
}

impl Live {
    pub(crate) fn report(&self, keys: [u64; 2], peak: [f32; 2]) {
        for (a, v) in self.keys.iter().zip(keys) {
            a.store(v, Ordering::Relaxed);
        }
        for (a, v) in self.peak.iter().zip(peak) {
            // Positive floats sort like their bits.
            a.fetch_max(v.max(0.0).to_bits(), Ordering::Relaxed);
        }
    }

    pub fn keys(&self) -> [u64; 2] {
        [0, 1].map(|i: usize| self.keys[i].load(Ordering::Relaxed))
    }

    /// The loudest sample of each side since the last call.
    pub fn take_peak(&self) -> [f32; 2] {
        [0, 1].map(|i: usize| f32::from_bits(self.peak[i].swap(0, Ordering::Relaxed)))
    }
}

/// What every thread of an instance shares.
pub(crate) struct Shared {
    pub params: Params,
    pub live: Live,
    /// Jobs the worker has not finished: something may still be on its way to the audio thread.
    pub pending: AtomicU32,
    /// The host renders faster (or slower) than time passes.
    pub offline: AtomicBool,
    /// Which [`Job::Load`] is the latest: a user clicking through the library must not wait for
    /// every instrument on the way.
    latest: AtomicU64,
    status: Mutex<Status>,
}

impl Shared {
    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What is loaded, or was asked for.
#[derive(Clone, Default)]
pub struct Status {
    /// Goes up with every change.
    pub version: u64,
    pub choice: Option<Choice>,
    pub loading: bool,
    /// Why `choice` does not play.
    pub error: Option<String>,
    pub presets: Arc<Vec<PresetInfo>>,
    /// The sound to select once it is loaded; kept while a file is missing, so saving the project
    /// again does not lose it.
    wanted: Option<SavedPreset>,
    controls: Option<Arc<dyn SamplerControls>>,
    /// The window's size, in pixels.
    window: Option<(u32, u32)>,
}

impl Status {
    /// The selected `(bank, program)`, and whether it is still being read.
    pub fn playing(&self) -> Option<(u16, u8, bool)> {
        let c = self.controls.as_ref()?;
        let (bank, program) = c.preset();
        Some((bank, program, c.switching()))
    }

    fn preset(&self) -> Option<SavedPreset> {
        let now = self.playing().and_then(|(b, p, _)| {
            self.presets
                .iter()
                .find(|x| (x.bank, x.program) == (b, p))
                .map(SavedPreset::of)
        });
        now.or_else(|| self.wanted.clone())
    }
}

/// Work for the thread that may take its time.
enum Job {
    Load(u64, Choice),
    Activate {
        sample_rate: f64,
        to_audio: Producer<Box<Loaded>>,
        retired: Consumer<Box<Loaded>>,
    },
    Deactivate,
}

/// One instance. Dropping it ends its worker.
pub struct Sampler {
    shared: Arc<Shared>,
    jobs: Sender<Job>,
    host: Arc<dyn Host>,
    /// The on-screen keyboard's way into the audio thread, while there is one.
    keys: Mutex<Option<Producer<[u8; 3]>>>,
}

impl Sampler {
    pub fn new(host: Arc<dyn Host>) -> Result<Arc<Self>> {
        let shared = Arc::new(Shared {
            params: Params::new(),
            live: Live::default(),
            pending: AtomicU32::new(0),
            offline: AtomicBool::new(false),
            latest: AtomicU64::new(0),
            status: Mutex::default(),
        });
        let (jobs, inbox) = mpsc::channel();
        let worker = Worker {
            shared: shared.clone(),
            host: host.clone(),
            source: None,
            active: None,
            undelivered: None,
            out: 0,
        };
        std::thread::Builder::new()
            .name("merlin-loader".into())
            .spawn(move || worker.run(inbox))?;
        Ok(Arc::new(Self {
            shared,
            jobs,
            host,
            keys: Mutex::new(None),
        }))
    }

    pub fn params(&self) -> &Params {
        &self.shared.params
    }

    pub fn live(&self) -> &Live {
        &self.shared.live
    }

    pub fn status(&self) -> Status {
        self.shared.status().clone()
    }

    /// Whether anything is still being read or prepared.
    pub fn busy(&self) -> bool {
        self.shared.pending.load(Ordering::Acquire) != 0
    }

    pub fn set_offline(&self, offline: bool) {
        self.shared.offline.store(offline, Ordering::Relaxed);
    }

    fn send(&self, job: Job) {
        self.shared.pending.fetch_add(1, Ordering::AcqRel);
        if self.jobs.send(job).is_err() {
            self.shared.pending.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Loads an instrument from the library, with its default sound.
    pub fn load(&self, choice: Choice) {
        self.load_with(choice, None);
        self.host.state_changed();
    }

    fn load_with(&self, choice: Choice, preset: Option<SavedPreset>) {
        {
            let mut s = self.shared.status();
            s.version += 1;
            // The same file again (undo in the DAW, a preset of the DAW's): it is loaded.
            let same = s.choice.as_ref().is_some_and(|c| {
                c.path == choice.path && c.is_sfz() == choice.is_sfz() && s.error.is_none()
            });
            if same {
                if let (Some(controls), Some(p)) = (&s.controls, &preset)
                    && let Some((bank, program)) = p.find(&s.presets, choice.is_sfz())
                {
                    controls.set_preset(bank, program);
                }
                if preset.is_some() {
                    s.wanted = preset;
                }
                return;
            }
            s.choice = Some(choice.clone());
            s.loading = true;
            s.error = None;
            s.wanted = preset;
            s.presets = Arc::default();
            s.controls = None;
        }
        let n = self.shared.latest.fetch_add(1, Ordering::AcqRel) + 1;
        self.send(Job::Load(n, choice));
    }

    pub fn set_preset(&self, bank: u16, program: u8) {
        if let Some(c) = &self.shared.status().controls {
            c.set_preset(bank, program);
        }
        // An SFZ switch arrives through the audio thread.
        self.host.wake_audio();
        self.host.state_changed();
    }

    /// The user moved a knob in the window.
    pub fn set_knob(&self, index: usize, value: f32) {
        self.shared.params.set_by_user(index, value);
        self.host.params_changed();
    }

    pub fn hold_knob(&self, index: usize, held: bool) {
        self.shared.params.hold(index, held);
        self.host.params_changed();
    }

    /// The on-screen keyboard; velocity 0 lets go.
    pub fn key(&self, key: u8, velocity: u8) {
        self.midi([0x90, key & 127, velocity & 127]);
    }

    pub fn panic(&self) {
        for cc in [64, 120, 123] {
            self.midi([0xB0, cc, 0]);
        }
        for key in 0..128 {
            let held = self.shared.live.keys()[usize::from(key >> 6)] >> (key & 63) & 1 == 1;
            if held {
                self.key(key, 0);
            }
        }
    }

    fn midi(&self, data: [u8; 3]) {
        if let Some(keys) = &mut *self.keys.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = keys.push(data);
        }
        self.host.wake_audio();
    }

    pub fn window_size(&self) -> Option<(u32, u32)> {
        self.shared.status().window
    }

    pub fn set_window_size(&self, width: u32, height: u32) {
        self.shared.status().window = Some((width, height));
    }

    /// The audio half, for a host that starts its audio. What is loaded reaches it by itself.
    pub fn activate(&self, sample_rate: f64) -> Player {
        let (to_audio, incoming) = RingBuffer::new(1);
        let (retire, retired) = RingBuffer::new(4);
        let (keys_in, keys) = RingBuffer::new(256);
        *self.keys.lock().unwrap_or_else(|e| e.into_inner()) = Some(keys_in);
        self.send(Job::Activate {
            sample_rate,
            to_audio,
            retired,
        });
        Player::new(Wiring {
            shared: self.shared.clone(),
            incoming,
            retire,
            keys,
            sample_rate,
        })
    }

    /// Call after dropping the [`Player`].
    pub fn deactivate(&self) {
        *self.keys.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.shared.live.report([0; 2], [0.0; 2]);
        self.send(Job::Deactivate);
    }

    pub fn save(&self) -> Result<Vec<u8>> {
        let s = self.status();
        State::new(s.choice.clone(), s.preset(), &self.shared.params, s.window).to_bytes()
    }

    /// Goes back to a saved state. Returns at once; a file is read in the background.
    pub fn restore(&self, data: &[u8]) -> Result<()> {
        let state = State::from_bytes(data)?;
        state.apply_knobs(&self.shared.params);
        if let Some((w, h)) = state.window {
            self.set_window_size(w, h);
        }
        match state.instrument {
            Some(choice) => self.load_with(choice, state.preset),
            // An empty instance: nothing is unloaded, there is nothing to hear differently.
            None => self.host.wake_audio(),
        }
        Ok(())
    }
}

/// An opened instrument.
enum Source {
    Font(SoundFontPlugin),
    Sfz(SfzPlugin),
}

impl Source {
    fn open(choice: &Choice) -> Result<Self> {
        if !choice.path.exists() {
            return Err(anyhow!("{} is missing", choice.path.display()));
        }
        if choice.is_sfz() {
            Ok(Self::Sfz(SfzPlugin::open(&choice.path)?))
        } else {
            Ok(Self::Font(SoundFontPlugin::open(&choice.path)?))
        }
    }

    fn handle(&mut self) -> &mut dyn PluginHandle {
        match self {
            Self::Font(p) => p,
            Self::Sfz(p) => p,
        }
    }

    fn controls(&self) -> Arc<dyn SamplerControls> {
        match self {
            Self::Font(p) => p.controls(),
            Self::Sfz(p) => p.controls(),
        }
    }

    fn activate(&mut self, sample_rate: f64) -> Result<Box<dyn PluginProcessor>> {
        self.handle().activate(sample_rate, CHUNK as u32)
    }
}

struct Active {
    sample_rate: f64,
    to_audio: Producer<Box<Loaded>>,
    retired: Consumer<Box<Loaded>>,
}

struct Worker {
    shared: Arc<Shared>,
    host: Arc<dyn Host>,
    source: Option<Source>,
    active: Option<Active>,
    /// Loaded, but the audio thread has not taken the one before it yet.
    undelivered: Option<Box<Loaded>>,
    /// Instruments the audio thread has that will come back.
    out: usize,
}

impl Worker {
    fn run(mut self, inbox: Receiver<Job>) {
        let mut queue = VecDeque::new();
        loop {
            // Awake only while the audio thread owes something back or has to take something.
            let job = if self.undelivered.is_some() || self.out > 1 {
                match inbox.recv_timeout(Duration::from_millis(50)) {
                    Ok(job) => Some(job),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match inbox.recv() {
                    Ok(job) => Some(job),
                    Err(_) => return,
                }
            };
            queue.extend(job);
            queue.extend(inbox.try_iter());
            while let Some(job) = queue.pop_front() {
                self.work(job);
                self.shared.pending.fetch_sub(1, Ordering::AcqRel);
                queue.extend(inbox.try_iter());
            }
            self.collect();
        }
    }

    fn work(&mut self, job: Job) {
        match job {
            Job::Load(n, choice) => {
                if self.is_latest(n) {
                    self.load(n, &choice);
                }
            }
            Job::Activate {
                sample_rate,
                to_audio,
                retired,
            } => {
                self.out = 0;
                self.undelivered = None;
                self.active = Some(Active {
                    sample_rate,
                    to_audio,
                    retired,
                });
                if let Err(e) = self.deliver() {
                    self.failed(&e);
                }
            }
            Job::Deactivate => {
                self.active = None;
                self.undelivered = None;
                self.out = 0;
                if let Some(s) = &mut self.source {
                    s.handle().deactivate();
                }
            }
        }
    }

    fn is_latest(&self, n: u64) -> bool {
        self.shared.latest.load(Ordering::Acquire) == n
    }

    fn load(&mut self, n: u64, choice: &Choice) {
        let opened = Source::open(choice);
        // Something else was chosen while this one was read.
        if !self.is_latest(n) {
            return;
        }
        let mut source = match opened {
            Ok(s) => s,
            Err(e) => {
                self.failed(&e);
                return;
            }
        };
        let presets: Vec<PresetInfo> = source.handle().presets().unwrap_or_default().to_vec();
        let wanted = self.shared.status().wanted.clone();
        let find = |p: &Option<SavedPreset>| p.as_ref()?.find(&presets, choice.is_sfz());
        if let Some((bank, program)) = find(&wanted) {
            source.handle().set_preset(bank, program);
        }
        let controls = source.controls();
        self.source = Some(source);
        if let Err(e) = self.deliver() {
            if self.is_latest(n) {
                self.failed(&e);
            }
            return;
        }
        let mut s = self.shared.status();
        if self.is_latest(n) {
            // Another sound was asked for while this was loading.
            if s.wanted != wanted
                && let Some((bank, program)) = find(&s.wanted)
            {
                controls.set_preset(bank, program);
            }
            s.version += 1;
            s.loading = false;
            s.error = None;
            s.presets = Arc::new(presets);
            s.controls = Some(controls);
        }
    }

    /// The chosen instrument cannot play: neither may the one before it, which is no longer
    /// what the window and the project say.
    fn failed(&mut self, e: &anyhow::Error) {
        eprintln!("merlin: {e:#}");
        self.source = None;
        if self.active.is_some() {
            self.undelivered = Some(Box::new(Loaded::silence()));
            self.collect();
        }
        let mut s = self.shared.status();
        s.version += 1;
        s.loading = false;
        s.error = Some(format!("{e:#}"));
        s.controls = None;
    }

    /// Gets the instrument ready to play and hands it to the audio thread, if there is one.
    fn deliver(&mut self) -> Result<()> {
        let (Some(source), Some(active)) = (&mut self.source, &self.active) else {
            return Ok(());
        };
        self.undelivered = Some(Box::new(Loaded {
            processor: source.activate(active.sample_rate)?,
            controls: source.controls(),
            sfz: matches!(source, Source::Sfz(_)),
        }));
        self.collect();
        Ok(())
    }

    /// Passes on what waits, and frees what came back.
    fn collect(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        while active.retired.pop().is_ok() {
            self.out = self.out.saturating_sub(1);
        }
        if active.to_audio.is_abandoned() {
            self.undelivered = None;
            self.out = 0;
        } else if !active.to_audio.is_full()
            && let Some(new) = self.undelivered.take()
        {
            let _ = active.to_audio.push(new);
            self.out += 1;
            self.host.wake_audio();
        }
    }
}
