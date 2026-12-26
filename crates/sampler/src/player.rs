//! The audio-thread half of an instance.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use merlin_dsp::{Biquad, Coeffs};
use merlin_hosting::{
    Io, MidiEvent, MidiKind, PluginProcessor, ProcessStatus, SamplerControls, SamplerTone,
};
use rtrb::{Consumer, Producer};

use crate::params::COUNT;
use crate::sampler::Shared;

/// Longest block an instrument renders at once; the host's blocks are cut to it.
pub(crate) const CHUNK: usize = 1024;
/// A knob that moves inside a block splits it, but never into pieces shorter than this.
const MIN_SPLIT: usize = 32;
/// Events that fit into one chunk; more cut it.
const MAX_EVENTS: usize = 512;
/// How long the previous instrument's notes ring on after a switch.
const TAIL_SECONDS: f64 = 2.0;
/// The longest an offline render waits for a file.
const OFFLINE_WAIT: Duration = Duration::from_secs(120);

/// A loaded instrument on its way to the audio thread, and later back to be freed.
pub(crate) struct Loaded {
    pub processor: Box<dyn PluginProcessor>,
    pub controls: Arc<dyn SamplerControls>,
    /// An SFZ instrument: brightness and resonance are filtered here.
    pub sfz: bool,
}

impl Loaded {
    /// What plays when there is nothing to play.
    pub fn silence() -> Self {
        struct Silence;
        impl PluginProcessor for Silence {
            fn process(&mut self, _: &mut Io, _: &[MidiEvent]) -> ProcessStatus {
                ProcessStatus::Sleep
            }
        }
        impl SamplerControls for Silence {
            fn preset(&self) -> (u16, u8) {
                (0, 0)
            }
            fn set_preset(&self, _: u16, _: u8) {}
            fn set_tone(&self, _: SamplerTone) {}
        }
        Self {
            processor: Box::new(Silence),
            controls: Arc::new(Silence),
            sfz: false,
        }
    }
}

/// What the host sends into a block, in time order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    Midi { time: u32, data: [u8; 3] },
    Param { time: u32, index: usize, value: f32 },
}

pub(crate) struct Wiring {
    pub shared: Arc<Shared>,
    pub incoming: Consumer<Box<Loaded>>,
    pub retire: Producer<Box<Loaded>>,
    pub keys: Consumer<[u8; 3]>,
    pub sample_rate: f64,
}

pub struct Player {
    wiring: Wiring,
    current: Option<Box<Loaded>>,
    /// The instrument before it, and the frames it may still ring.
    fading: Option<(Box<Loaded>, u64)>,
    scratch: [Box<[f32]>; 2],
    events: Vec<MidiEvent>,
    /// Keys down, one bit each.
    held: [u64; 2],
    gain: f32,
    filter: Filter,
}

impl Player {
    pub(crate) fn new(wiring: Wiring) -> Self {
        let rate = wiring.sample_rate as f32;
        let gain = wiring.shared.params.get(0);
        Self {
            wiring,
            current: None,
            fading: None,
            scratch: [
                vec![0.0; CHUNK].into_boxed_slice(),
                vec![0.0; CHUNK].into_boxed_slice(),
            ],
            events: Vec::with_capacity(MAX_EVENTS),
            held: [0; 2],
            gain,
            filter: Filter::new(rate),
        }
    }

    /// Fills one block (both sides have the same length, any length). Returns whether there may
    /// be more to hear: false means silence until the next event.
    pub fn process(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: impl IntoIterator<Item = Event>,
    ) -> bool {
        self.wait_if_offline();
        self.take_new();
        let frames = left.len().min(right.len());
        let mut pos = 0;
        let mut active = false;
        while let Ok(data) = self.wiring.keys.pop() {
            self.push(0, data);
        }
        for event in events {
            let time = match event {
                Event::Midi { time, .. } | Event::Param { time, .. } => {
                    (time as usize).min(frames.saturating_sub(1))
                }
            };
            while time.saturating_sub(pos) >= CHUNK {
                active |= self.render(&mut left[pos..pos + CHUNK], &mut right[pos..pos + CHUNK]);
                pos += CHUNK;
            }
            match event {
                Event::Midi { data, .. } => {
                    if self.events.len() == MAX_EVENTS {
                        active |= self.render(&mut left[pos..time], &mut right[pos..time]);
                        pos = pos.max(time);
                    }
                    self.push(time.saturating_sub(pos) as u32, data);
                }
                Event::Param { index, value, .. } => {
                    if time.saturating_sub(pos) >= MIN_SPLIT {
                        active |= self.render(&mut left[pos..time], &mut right[pos..time]);
                        pos = time;
                    }
                    self.wiring.shared.params.set(index, value);
                }
            }
        }
        while pos < frames {
            let end = frames.min(pos + CHUNK);
            active |= self.render(&mut left[pos..end], &mut right[pos..end]);
            pos = end;
        }
        active
    }

    /// Everything off, at once (the host's reset, the window's panic key).
    pub fn reset(&mut self) {
        self.events.clear();
        self.all_off();
        self.filter.clear();
        if let Some((_, left)) = &mut self.fading {
            *left = 0;
        }
    }

    fn all_off(&mut self) {
        for data in [[0xB0, 64, 0], [0xB0, 120, 0], [0xB0, 123, 0]] {
            self.push(0, data);
        }
        for key in 0..128u8 {
            if self.is_held(key) {
                self.push(0, [0x80, key, 0]);
            }
        }
    }

    fn is_held(&self, key: u8) -> bool {
        self.held[usize::from(key >> 6)] >> (key & 63) & 1 == 1
    }

    /// Queues an event for the chunk being gathered; hundreds at one instant are more than it holds.
    fn push(&mut self, time: u32, data: [u8; 3]) {
        let event = MidiEvent::new(time, 0, data);
        let set = |held: &mut [u64; 2], key: u8, down: bool| {
            let (word, bit) = (usize::from(key >> 6 & 1), 1u64 << (key & 63));
            if down {
                held[word] |= bit;
            } else {
                held[word] &= !bit;
            }
        };
        if self.events.len() == self.events.capacity() {
            return;
        }
        match event.kind() {
            MidiKind::NoteOn { key, .. } => set(&mut self.held, key, true),
            MidiKind::NoteOff { key, .. } => set(&mut self.held, key, false),
            _ => {}
        }
        self.events.push(event);
    }

    /// In an offline render a file still being read is waited for: the alternative is a bounce
    /// that starts with silence.
    fn wait_if_offline(&mut self) {
        let shared = &self.wiring.shared;
        if !shared.offline.load(Ordering::Relaxed) || shared.pending.load(Ordering::Acquire) == 0 {
            return;
        }
        let until = Instant::now() + OFFLINE_WAIT;
        while shared.pending.load(Ordering::Acquire) != 0
            && self.wiring.incoming.is_empty()
            && Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Takes a newly loaded instrument, if one came; the one playing rings out.
    fn take_new(&mut self) {
        // Room for both that may have to go.
        if self.wiring.retire.slots() < 2 {
            return;
        }
        let Ok(new) = self.wiring.incoming.pop() else {
            return;
        };
        if let Some((old, _)) = self.fading.take() {
            let _ = self.wiring.retire.push(old);
        }
        // The new instrument never saw these keys go down; the old one hears them go up.
        if let Some(mut old) = self.current.replace(new) {
            self.events.clear();
            for key in 0..128u8 {
                if self.is_held(key) {
                    self.events.push(MidiEvent::new(0, 0, [0x80, key, 0]));
                }
            }
            self.events.push(MidiEvent::new(0, 0, [0xB0, 64, 0]));
            let [l, r] = &mut self.scratch;
            // One frame, to deliver them.
            old.processor.process(
                &mut Io {
                    input: None,
                    out_l: &mut l[..1],
                    out_r: &mut r[..1],
                },
                &self.events,
            );
            self.events.clear();
            let tail = (TAIL_SECONDS * self.wiring.sample_rate) as u64;
            self.fading = Some((old, tail));
        }
        self.held = [0; 2];
    }

    /// Renders one chunk with the events gathered for it.
    fn render(&mut self, l: &mut [f32], r: &mut [f32]) -> bool {
        let n = l.len();
        if n == 0 {
            return false;
        }
        l.fill(0.0);
        r.fill(0.0);
        let shared = &self.wiring.shared;
        let tone = shared.params.tone();
        let mut active = false;
        let mut sfz = false;
        if let Some(c) = &mut self.current {
            sfz = c.sfz;
            c.controls.set_tone(tone);
            c.controls
                .set_offline(shared.offline.load(Ordering::Relaxed));
            let mut io = Io {
                input: None,
                out_l: l,
                out_r: r,
            };
            active |= c.processor.process(&mut io, &self.events) == ProcessStatus::Continue;
        }
        self.events.clear();
        if sfz {
            self.filter.process(tone, l, r);
        }
        if let Some((old, left)) = &mut self.fading {
            let [sl, sr] = &mut self.scratch;
            let (sl, sr) = (&mut sl[..n], &mut sr[..n]);
            sl.fill(0.0);
            sr.fill(0.0);
            let mut io = Io {
                input: None,
                out_l: sl,
                out_r: sr,
            };
            let status = old.processor.process(&mut io, &[]);
            // The last quarter fades out, so the end of the time is not a click.
            let quarter = (TAIL_SECONDS * self.wiring.sample_rate / 4.0) as f32;
            for i in 0..n {
                let g = ((*left as f32 - i as f32) / quarter).clamp(0.0, 1.0);
                l[i] += sl[i] * g;
                r[i] += sr[i] * g;
            }
            *left = left.saturating_sub(n as u64);
            active = true;
            if *left == 0 || status == ProcessStatus::Sleep {
                if self.wiring.retire.is_full() {
                    *left = 0;
                } else if let Some((old, _)) = self.fading.take() {
                    let _ = self.wiring.retire.push(old);
                }
            }
        }
        // A moved level glides over the chunk.
        let target = shared.params.get(0);
        let step = (target - self.gain) / n as f32;
        let mut peak = [0.0f32; 2];
        for i in 0..n {
            self.gain += step;
            l[i] *= self.gain;
            r[i] *= self.gain;
            peak[0] = peak[0].max(l[i].abs());
            peak[1] = peak[1].max(r[i].abs());
        }
        self.gain = target;
        shared.live.report(self.held, peak);
        active
    }
}

/// Brightness and resonance for SFZ instruments, whose own filters cannot be offset as a
/// SoundFont's can: a low-pass that comes down from 20 kHz, and a high shelf above rest.
struct Filter {
    sample_rate: f32,
    set: [f32; 2],
    stages: [Biquad; 2],
}

impl Filter {
    fn new(sample_rate: f32) -> Self {
        Self {
            sample_rate,
            set: [0.0; 2],
            stages: Default::default(),
        }
    }

    fn clear(&mut self) {
        self.stages.iter_mut().for_each(Biquad::reset);
    }

    fn process(&mut self, tone: SamplerTone, l: &mut [f32], r: &mut [f32]) {
        let want = [tone.cutoff, tone.resonance];
        if want == [0.0; 2] {
            if self.set != want {
                self.set = want;
                self.clear();
            }
            return;
        }
        if want != self.set {
            self.set = want;
            let [cutoff, resonance] = want;
            let c = if cutoff <= 0.0 {
                // The resonance has to be somewhere audible to be heard at rest.
                let top = if resonance > 0.0 { 12_000.0 } else { 20_000.0 };
                let q = std::f32::consts::FRAC_1_SQRT_2 * merlin_dsp::db_to_lin(resonance);
                Coeffs::low_pass(self.sample_rate, top * 2f32.powf(cutoff), q)
            } else {
                Coeffs::high_shelf(self.sample_rate, 3_000.0, cutoff * 4.0 + resonance * 0.25)
            };
            self.stages.iter_mut().for_each(|s| s.c = c);
        }
        let [sl, sr] = &mut self.stages;
        l.iter_mut().for_each(|x| *x = sl.process(*x));
        r.iter_mut().for_each(|x| *x = sr.process(*x));
    }
}

const _: () = assert!(COUNT <= 32, "parameters are bits of a u32");
