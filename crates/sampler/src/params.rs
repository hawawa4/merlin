//! The knobs, as the host automates them: one parameter per [`SamplerField`], numbered by its
//! place in [`FIELDS`] (saved in projects, so the order must never change; add at the end).

use std::sync::atomic::{AtomicU32, Ordering};

use merlin_hosting::SamplerTone;
use merlin_model::SamplerField;

pub const FIELDS: [SamplerField; COUNT] = SamplerField::ALL;
pub const COUNT: usize = 7;

/// Where a knob rests: the sound as its file made it.
pub fn default_value(field: SamplerField) -> f32 {
    match field {
        SamplerField::Level => 1.0,
        SamplerField::Voices => f32::from(SamplerTone::DEFAULT_POLYPHONY),
        _ => 0.0,
    }
}

/// A value as the host and the window write it.
pub fn text(field: SamplerField, v: f32) -> String {
    match field {
        SamplerField::Level if v < 0.001 => "-inf dB".into(),
        SamplerField::Level => format!("{:+.1} dB", plain_zero(20.0 * v.log10(), 0.05)),
        SamplerField::Attack | SamplerField::Release => format!("x{:.2}", 2f32.powf(v)),
        SamplerField::Brightness => format!("{:+.1} oct", plain_zero(v, 0.05)),
        SamplerField::Resonance => format!("{v:.0} dB"),
        SamplerField::Tuning => format!("{:+.0} ct", plain_zero(v, 0.5)),
        SamplerField::Voices => format!("{v:.0}"),
    }
}

/// Zero for what would be written as "-0".
fn plain_zero(v: f32, step: f32) -> f32 {
    if v.abs() < step { 0.0 } else { v }
}

/// What [`text`] wrote, or a number typed by the user, back to a value.
pub fn parse(field: SamplerField, text: &str) -> Option<f32> {
    let text = text.trim();
    if field == SamplerField::Level && text.starts_with("-inf") {
        return Some(0.0);
    }
    let end = text
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_digit() || "+-.x×".contains(*c)))
        .map_or(text.len(), |(i, _)| i);
    let n: f32 = text[..end].trim_start_matches(['x', '×']).parse().ok()?;
    let v = match field {
        SamplerField::Level => 10f32.powf(n / 20.0),
        SamplerField::Attack | SamplerField::Release if n > 0.0 => n.log2(),
        SamplerField::Attack | SamplerField::Release => return None,
        _ => n,
    };
    Some(clamp(field, v))
}

fn clamp(field: SamplerField, v: f32) -> f32 {
    let (lo, hi) = field.range();
    let v = if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        default_value(field)
    };
    if field == SamplerField::Voices {
        v.round()
    } else {
        v
    }
}

/// Something the user did in the window that the host has to hear about.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    /// The user took hold of the knob ...
    Begin(usize),
    Value(usize, f32),
    /// ... and let go.
    End(usize),
}

/// The values, shared by every thread. No call locks or allocates.
#[derive(Default)]
pub struct Params {
    values: [AtomicU32; COUNT],
    /// One bit per knob: moved in the window since the host was last told.
    moved: AtomicU32,
    /// One bit per knob: held in the window now.
    held: AtomicU32,
    /// One bit per knob: the host has been told it is held.
    told: AtomicU32,
}

impl Params {
    pub fn new() -> Self {
        let p = Self::default();
        p.reset();
        p
    }

    pub fn reset(&self) {
        for (i, f) in FIELDS.into_iter().enumerate() {
            self.set(i, default_value(f));
        }
    }

    pub fn get(&self, index: usize) -> f32 {
        self.values
            .get(index)
            .map_or(0.0, |v| f32::from_bits(v.load(Ordering::Relaxed)))
    }

    pub fn all(&self) -> [f32; COUNT] {
        std::array::from_fn(|i| self.get(i))
    }

    /// A value from the host (automation) or a saved state.
    pub fn set(&self, index: usize, value: f32) {
        if let (Some(slot), Some(&f)) = (self.values.get(index), FIELDS.get(index)) {
            slot.store(clamp(f, value).to_bits(), Ordering::Relaxed);
        }
    }

    /// A value from the window: the host is told by the next [`Self::changes`].
    pub fn set_by_user(&self, index: usize, value: f32) {
        if index < COUNT {
            self.set(index, value);
            self.moved.fetch_or(1 << index, Ordering::Release);
        }
    }

    pub fn hold(&self, index: usize, held: bool) {
        if index < COUNT {
            if held {
                self.held.fetch_or(1 << index, Ordering::Release);
            } else {
                self.held.fetch_and(!(1 << index), Ordering::Release);
            }
        }
    }

    /// Reports what happened in the window since the last call, in an order hosts accept: a
    /// value is always between a `Begin` and an `End`.
    pub fn changes(&self, mut out: impl FnMut(Change)) {
        let held = self.held.load(Ordering::Acquire);
        let moved = self.moved.swap(0, Ordering::Acquire);
        let told = self.told.load(Ordering::Relaxed);
        if held == told && moved == 0 {
            return;
        }
        for i in 0..COUNT {
            let bit = 1 << i;
            let (held, moved, told) = (held & bit != 0, moved & bit != 0, told & bit != 0);
            if !told && (held || moved) {
                out(Change::Begin(i));
            }
            if moved {
                out(Change::Value(i, self.get(i)));
            }
            if !held && (told || moved) {
                out(Change::End(i));
            }
        }
        self.told.store(held, Ordering::Relaxed);
    }

    pub fn tone(&self) -> SamplerTone {
        let v = |f: SamplerField| {
            FIELDS
                .iter()
                .position(|x| *x == f)
                .map_or(0.0, |i| self.get(i))
        };
        SamplerTone {
            attack: v(SamplerField::Attack),
            release: v(SamplerField::Release),
            cutoff: v(SamplerField::Brightness),
            resonance: v(SamplerField::Resonance),
            fine_tune: v(SamplerField::Tuning),
            polyphony: v(SamplerField::Voices) as u16,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(p: &Params) -> Vec<Change> {
        let mut v = Vec::new();
        p.changes(|c| v.push(c));
        v
    }

    #[test]
    fn there_is_no_minus_zero() {
        assert_eq!(text(SamplerField::Level, 0.999_99), "+0.0 dB");
        assert_eq!(text(SamplerField::Level, 0.5), "-6.0 dB");
        assert_eq!(text(SamplerField::Tuning, -0.2), "+0 ct");
    }

    #[test]
    fn numbers_never_move() {
        // Saved in DAW projects as automation lanes.
        assert_eq!(
            FIELDS.map(SamplerField::name),
            [
                "Level",
                "Attack",
                "Release",
                "Brightness",
                "Resonance",
                "Tuning",
                "Voices"
            ]
        );
    }

    #[test]
    fn every_value_the_host_hears_is_inside_a_gesture() {
        let p = Params::new();
        assert!(drain(&p).is_empty());
        p.hold(1, true);
        assert_eq!(drain(&p), [Change::Begin(1)]);
        p.set_by_user(1, 2.0);
        p.set_by_user(1, 3.0);
        assert_eq!(drain(&p), [Change::Value(1, 3.0)]);
        p.hold(1, false);
        assert_eq!(drain(&p), [Change::End(1)]);
        assert!(drain(&p).is_empty());
        // A double-click: over before the host asks.
        p.set_by_user(5, 10.0);
        assert_eq!(
            drain(&p),
            [Change::Begin(5), Change::Value(5, 10.0), Change::End(5)]
        );
        // The host's own automation is not echoed.
        p.set(2, 1.0);
        assert!(drain(&p).is_empty());
    }

    #[test]
    fn values_stay_in_range_and_read_back() {
        let p = Params::new();
        p.set(0, 99.0);
        assert_eq!(p.get(0), 2.0);
        p.set(6, 33.4);
        assert_eq!(p.get(6), 33.0);
        p.set(3, f32::NAN);
        assert_eq!(p.get(3), 0.0);
        p.set(99, 1.0);
        for f in FIELDS {
            let (lo, hi) = f.range();
            for v in [lo, default_value(f), hi, lo + (hi - lo) * 0.3] {
                let v = clamp(f, v);
                let back = parse(f, &text(f, v)).unwrap();
                let step = (hi - lo) * 0.011;
                assert!((back - v).abs() <= step, "{f:?} {v} -> {back}");
            }
        }
        assert_eq!(parse(SamplerField::Tuning, "nonsense"), None);
        assert_eq!(parse(SamplerField::Attack, "0"), None);
    }
}
