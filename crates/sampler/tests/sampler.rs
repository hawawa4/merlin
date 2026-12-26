//! An instance end to end without a host: loading in the background, playing, switching while
//! notes sound, automation, saving and restoring, and no allocation on the audio thread.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use merlin_sampler::{Choice, Event, Host, Player, Sampler};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

const RATE: u32 = 48_000;

#[derive(Default)]
struct Calls {
    params: AtomicU32,
    wakes: AtomicU32,
    dirty: AtomicU32,
}

impl Host for Calls {
    fn params_changed(&self) {
        self.params.fetch_add(1, Ordering::Relaxed);
    }
    fn wake_audio(&self) {
        self.wakes.fetch_add(1, Ordering::Relaxed);
    }
    fn state_changed(&self) {
        self.dirty.fetch_add(1, Ordering::Relaxed);
    }
}

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        // Never the folder of another test: they run at the same time.
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d =
            std::env::temp_dir().join(format!("merlin-sampler-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }

    /// An SFZ instrument that plays a sine: `hz` at key 69, following the keyboard.
    fn sine(&self, name: &str, hz: f32) -> Choice {
        let frames = RATE * 4;
        let mut v = Vec::new();
        v.extend(b"RIFF");
        v.extend((36 + frames * 2).to_le_bytes());
        v.extend(b"WAVEfmt ");
        v.extend(16u32.to_le_bytes());
        v.extend(1u16.to_le_bytes());
        v.extend(1u16.to_le_bytes());
        v.extend(RATE.to_le_bytes());
        v.extend((RATE * 2).to_le_bytes());
        v.extend(2u16.to_le_bytes());
        v.extend(16u16.to_le_bytes());
        v.extend(b"data");
        v.extend((frames * 2).to_le_bytes());
        for i in 0..frames {
            let s = (i as f32 / RATE as f32 * hz * std::f32::consts::TAU).sin();
            v.extend(((s * 0.5 * i16::MAX as f32) as i16).to_le_bytes());
        }
        std::fs::write(self.0.join(format!("{name}.wav")), v).unwrap();
        let sfz = self.0.join(format!("{name}.sfz"));
        std::fs::write(
            &sfz,
            format!(
                "<region> sample={name}.wav pitch_keycenter=69 lokey=0 hikey=127 ampeg_release=0.05\n"
            ),
        )
        .unwrap();
        Choice::of(&sfz)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn play(p: &mut Player, frames: usize, events: &[Event]) -> (Vec<f32>, bool) {
    let (mut l, mut r) = (vec![9.0; frames], vec![9.0; frames]);
    let active = assert_no_alloc(|| p.process(&mut l, &mut r, events.iter().copied()));
    (l, active)
}

fn note(time: u32, key: u8, velocity: u8) -> Event {
    Event::Midi {
        time,
        data: [0x90, key, velocity],
    }
}

fn peak(v: &[f32]) -> f32 {
    v.iter().fold(0.0, |m, x| m.max(x.abs()))
}

fn pitch(v: &[f32]) -> f32 {
    let ups = v.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
    ups as f32 * RATE as f32 / v.len() as f32
}

fn settle(s: &Sampler) {
    let until = Instant::now() + Duration::from_secs(20);
    while s.busy() || s.status().loading {
        assert!(Instant::now() < until, "still loading");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[track_caller]
fn assert_pitch(got: f32, want: f32) {
    assert!((got - want).abs() < want * 0.03, "{got} Hz, not {want}");
}

#[test]
fn an_empty_instance_is_silent() {
    let s = Sampler::new(Arc::<Calls>::default()).unwrap();
    let mut p = s.activate(f64::from(RATE));
    let (out, active) = play(&mut p, 300, &[note(0, 60, 100)]);
    assert_eq!(peak(&out), 0.0);
    assert!(!active);
    // Still a project the DAW can save and open.
    let saved = s.save().unwrap();
    s.restore(&saved).unwrap();
    assert!(s.status().choice.is_none());
}

/// A DAW bounces much faster than long samples are streamed from disk: no gaps in it.
#[test]
fn an_offline_render_has_all_of_a_long_sample() {
    let dir = Dir::new("offline");
    let s = Sampler::new(Arc::<Calls>::default()).unwrap();
    s.set_offline(true);
    let mut p = s.activate(f64::from(RATE));
    s.load(dir.sine("long", 440.0));
    for key in [69, 57, 64] {
        let (mut out, _) = play(&mut p, 512, &[note(0, key, 100)]);
        for _ in 0..150 {
            out.extend(play(&mut p, 512, &[]).0);
        }
        let quietest = out[512..].chunks(512).map(peak).fold(1.0, f32::min);
        assert!(quietest > 0.05, "a gap in key {key}: {quietest}");
        play(&mut p, 24_000, &[note(0, key, 0)]);
    }
}

#[test]
fn plays_switches_and_goes_back() {
    let dir = Dir::new("play");
    let (low, high) = (dir.sine("low", 440.0), dir.sine("high", 1760.0));
    let host = Arc::<Calls>::default();
    let s = Sampler::new(host.clone()).unwrap();
    // The blocks here come as fast as they can be rendered, faster than samples are streamed.
    s.set_offline(true);
    let mut p = s.activate(f64::from(RATE));
    s.load(low.clone());
    settle(&s);
    assert!(
        host.wakes.load(Ordering::Relaxed) > 0,
        "told of its arrival"
    );
    assert!(host.dirty.load(Ordering::Relaxed) > 0);

    // A block longer than anything the instrument renders at once, the note inside it.
    let (out, active) = play(&mut p, 9000, &[note(3000, 69, 100)]);
    assert!(active);
    assert_eq!(peak(&out[..2990]), 0.0, "nothing before the note");
    assert!(peak(&out[3100..]) > 0.05);
    assert_pitch(pitch(&out[4000..]), 440.0);
    assert_eq!(s.live().keys(), [0, 1 << (69 - 64)]);
    assert!(s.live().take_peak()[0] > 0.05);

    // Another instrument while the key is down: the old one stops, the new one plays.
    s.load(high.clone());
    settle(&s);
    let (out, _) = play(&mut p, 48_000, &[]);
    assert!(peak(&out[40_000..]) < 0.001, "no stuck note");
    let (out, _) = play(&mut p, 9000, &[note(0, 69, 100)]);
    assert_pitch(pitch(&out[500..]), 1760.0);

    // Saved with the second, restored in another instance.
    s.params().set(0, 0.5);
    let saved = s.save().unwrap();
    let other = Sampler::new(Arc::<Calls>::default()).unwrap();
    other.set_offline(true);
    other.restore(&saved).unwrap();
    let mut q = other.activate(f64::from(RATE));
    settle(&other);
    assert_eq!(other.status().choice, Some(high));
    let (half, _) = play(&mut q, 9000, &[note(0, 69, 100)]);
    assert_pitch(pitch(&half[500..]), 1760.0);
    let ratio = peak(&half[2000..]) / peak(&out[2000..]);
    assert!((ratio - 0.5).abs() < 0.05, "level restored: {ratio}");

    // The audio stops and starts again at another rate, as DAWs do.
    drop(q);
    other.deactivate();
    let mut q = other.activate(f64::from(RATE) * 2.0);
    settle(&other);
    let (out, _) = play(&mut q, 18_000, &[note(0, 69, 100)]);
    assert_pitch(pitch(&out[1000..]) * 2.0, 1760.0);
}

#[test]
fn automation_lands_where_it_was_drawn() {
    let dir = Dir::new("automation");
    let s = Sampler::new(Arc::<Calls>::default()).unwrap();
    s.set_offline(true);
    let mut p = s.activate(f64::from(RATE));
    s.load(dir.sine("a", 440.0));
    settle(&s);
    play(&mut p, 2000, &[note(0, 69, 100)]);
    let (out, _) = play(
        &mut p,
        4096,
        &[Event::Param {
            time: 2048,
            index: 0,
            value: 0.0,
        }],
    );
    assert!(peak(&out[1800..2048]) > 0.05);
    assert!(peak(&out[3072..]) == 0.0, "off a chunk later, gliding");
    s.params().set(0, 1.0);
    // Tuning: 100 cents up.
    s.params().set(5, 100.0);
    let (_, _) = play(&mut p, 1000, &[note(0, 69, 0)]);
    play(&mut p, 12_000, &[]);
    let (out, _) = play(&mut p, 48_000, &[note(0, 69, 100)]);
    assert!((pitch(&out[1000..]) - 466.2).abs() < 3.0, "{}", pitch(&out));
    // Brightness for SFZ: the low-pass takes a high note down.
    s.params().set(5, 0.0);
    play(&mut p, 30_000, &[note(0, 69, 0)]);
    let (open, _) = play(&mut p, 9000, &[note(0, 117, 100)]); // 7 kHz
    play(&mut p, 30_000, &[note(0, 117, 0)]);
    s.params().set(3, -3.0);
    let (dark, _) = play(&mut p, 9000, &[note(0, 117, 100)]);
    assert!(peak(&dark[4000..]) < peak(&open[4000..]) * 0.3);
}

#[test]
fn a_missing_file_is_said_and_stays_in_the_project() {
    let dir = Dir::new("missing");
    let there = dir.sine("there", 440.0);
    let mut gone = there.clone();
    gone.path = dir.0.join("gone.sfz");
    gone.name = "gone".into();
    let s = Sampler::new(Arc::<Calls>::default()).unwrap();
    let mut p = s.activate(f64::from(RATE));
    s.load(there.clone());
    settle(&s);
    play(&mut p, 512, &[]);
    s.load(gone.clone());
    settle(&s);
    let status = s.status();
    assert!(status.error.unwrap().contains("missing"));
    // Not the instrument from before under the missing one's name.
    play(&mut p, 512, &[]);
    let (out, _) = play(&mut p, 9000, &[note(0, 69, 100)]);
    assert_eq!(peak(&out), 0.0);
    let saved = s.save().unwrap();
    assert!(String::from_utf8(saved).unwrap().contains("gone.sfz"));
    // The file comes back: choosing it again works.
    std::fs::copy(&there.path, &gone.path).unwrap();
    s.load(gone);
    settle(&s);
    play(&mut p, 512, &[]);
    assert!(s.status().error.is_none());
    assert!(peak(&play(&mut p, 9000, &[note(0, 69, 100)]).0) > 0.05);
}

#[test]
fn an_offline_render_waits_for_the_file() {
    let dir = Dir::new("offline");
    let c = dir.sine("a", 440.0);
    let s = Sampler::new(Arc::<Calls>::default()).unwrap();
    s.set_offline(true);
    s.load(c);
    let mut p = s.activate(f64::from(RATE));
    // At once: no settling.
    let (mut l, mut r) = (vec![0.0; 9000], vec![0.0; 9000]);
    p.process(&mut l, &mut r, [note(0, 69, 100)]);
    assert!(peak(&l) > 0.05);
}

#[test]
fn clicking_through_the_library_ends_at_the_last_one() {
    let dir = Dir::new("click");
    let all: Vec<Choice> = (0..12)
        .map(|i| dir.sine(&format!("s{i}"), 200.0 + 50.0 * i as f32))
        .collect();
    let s = Sampler::new(Arc::<Calls>::default()).unwrap();
    // With the audio running, and stopped: nothing may be left behind either way.
    for running in [true, false] {
        let mut p = s.activate(f64::from(RATE));
        for c in all.iter().chain(&all) {
            s.load(c.clone());
            if running {
                play(&mut p, 64, &[note(0, 69, 100)]);
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        settle(&s);
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            play(&mut p, 9000, &[note(0, 69, 0)]);
            for _ in 0..20 {
                play(&mut p, 9000, &[]);
            }
            let (out, _) = play(&mut p, 9000, &[note(0, 69, 100)]);
            if (pitch(&out[500..]) - 750.0).abs() < 15.0 {
                break;
            }
            assert!(Instant::now() < until, "{}", pitch(&out[500..]));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(s.status().choice.as_ref(), all.last());
        drop(p);
        s.deactivate();
    }
}

#[test]
fn the_on_screen_keys_play_and_panic_ends_them() {
    let dir = Dir::new("keys");
    let host = Arc::<Calls>::default();
    let s = Sampler::new(host.clone()).unwrap();
    let mut p = s.activate(f64::from(RATE));
    s.load(dir.sine("a", 440.0));
    settle(&s);
    play(&mut p, 64, &[]);
    s.key(69, 100);
    assert!(peak(&play(&mut p, 4000, &[]).0) > 0.05);
    assert_eq!(s.live().keys()[1], 1 << 5);
    s.panic();
    play(&mut p, 9000, &[]);
    assert_eq!(peak(&play(&mut p, 4000, &[]).0), 0.0);
    assert_eq!(s.live().keys(), [0, 0]);
    s.set_knob(2, 1.0);
    assert!(host.params.load(Ordering::Relaxed) > 0);
    // The host's reset, with nothing after it.
    s.key(69, 100);
    play(&mut p, 4000, &[]);
    p.reset();
    play(&mut p, 9000, &[]);
    let (out, active) = play(&mut p, 4000, &[]);
    assert_eq!((peak(&out), active), (0.0, false));
}

/// Needs a system SoundFont; skips quietly where there is none.
#[test]
fn a_soundfont_keeps_its_sound_and_shape() {
    let Some(sf2) = ["TimGM6mb.sf2", "default-GM.sf2", "FluidR3_GM.sf2"]
        .iter()
        .map(|n| Path::new("/usr/share/sounds/sf2").join(n))
        .find(|p| p.exists())
    else {
        println!("skipped: no system SoundFont");
        return;
    };
    let s = Sampler::new(Arc::<Calls>::default()).unwrap();
    let mut p = s.activate(f64::from(RATE));
    s.load(Choice::of(&sf2));
    settle(&s);
    assert!(s.status().presets.len() > 100);
    s.set_preset(0, 40); // Violin
    let saved = s.save().unwrap();
    let t = Sampler::new(Arc::<Calls>::default()).unwrap();
    t.restore(&saved).unwrap();
    settle(&t);
    assert_eq!(t.status().playing(), Some((0, 40, false)));
    play(&mut p, 512, &[]);
    assert!(peak(&play(&mut p, 24_000, &[note(0, 69, 100)]).0) > 0.01);
    // A DAW's undo to another sound of the same file does not read it again.
    s.set_preset(0, 0);
    s.restore(&saved).unwrap();
    assert!(!s.status().loading);
    assert_eq!(s.status().playing(), Some((0, 40, false)));
    // Many notes with a slow attack: quiet at first.
    play(&mut p, 48_000, &[note(0, 69, 0)]);
    s.params().set(1, 8.0);
    let (slow, _) = play(&mut p, 2000, &[note(0, 69, 100)]);
    assert!(peak(&slow) < 0.01, "{}", peak(&slow));
}
