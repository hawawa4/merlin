//! What a project saves of an instance: which file, which of its sounds, the knobs, the window's
//! size. JSON, so a newer version can add to it and an older one can ignore what it does not know.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Result, bail};
use merlin_hosting::{PresetInfo, sfz, soundfont};
use merlin_model::Format;
use serde::{Deserialize, Serialize};

use crate::params::{FIELDS, Params, default_value};

/// The version written into [`State::merlin_sampler`].
const VERSION: u32 = 1;

/// An instrument from the library: a `.sf2`/`.sf3`/`.sfz` file, or a folder of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub path: PathBuf,
    /// The id the library gives it (tells an SFZ folder from a SoundFont folder).
    pub id: String,
    pub name: String,
    pub format: Format,
}

impl Choice {
    pub fn is_sfz(&self) -> bool {
        sfz::is_source(&self.path, &self.id)
    }

    /// The instrument at `path`, for a file given by name alone.
    pub fn of(path: &std::path::Path) -> Self {
        let folder_of_sfz = path.is_dir() && soundfont::files_of(path).is_empty();
        let info = match (path.is_dir(), folder_of_sfz || sfz::is_sfz(path)) {
            (true, true) => sfz::collection_info(path),
            (true, false) => soundfont::collection_info(path),
            (false, true) => sfz::info_for(path),
            (false, false) => soundfont::info_for(path),
        };
        Self {
            path: path.to_owned(),
            id: info.id,
            name: info.name,
            format: info.format,
        }
    }
}

/// A sound of an instrument, with enough to find it again when files were added to or removed
/// from its folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPreset {
    pub bank: u16,
    pub program: u8,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl SavedPreset {
    pub fn of(p: &PresetInfo) -> Self {
        Self {
            bank: p.bank,
            program: p.program,
            name: p.name.clone(),
            file: p.file.clone(),
        }
    }

    /// Where the sound is now. In a folder its number moves with the other files, so it is
    /// looked for by file (SoundFonts) or name (SFZ) first.
    pub fn find(&self, presets: &[PresetInfo], sfz: bool) -> Option<(u16, u8)> {
        let at = |p: &PresetInfo| (p.bank, p.program);
        let exact = |p: &&PresetInfo| at(p) == (self.bank, self.program);
        let same = |p: &&PresetInfo| match &self.file {
            _ if sfz => p.name == self.name,
            Some(file) => {
                p.file.as_ref() == Some(file)
                    && p.program == self.program
                    && p.bank & 0xFF == self.bank & 0xFF
            }
            None => at(p) == (self.bank, self.program),
        };
        presets
            .iter()
            .find(same)
            .or_else(|| presets.iter().find(exact))
            .map(at)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// Marks the data as ours, and its version.
    merlin_sampler: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument: Option<Choice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<SavedPreset>,
    /// By name, in the units of [`merlin_model::SamplerField::range`].
    #[serde(default)]
    pub knobs: BTreeMap<String, f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<(u32, u32)>,
}

impl State {
    pub fn new(
        instrument: Option<Choice>,
        preset: Option<SavedPreset>,
        params: &Params,
        window: Option<(u32, u32)>,
    ) -> Self {
        Self {
            merlin_sampler: VERSION,
            instrument,
            preset,
            knobs: FIELDS
                .iter()
                .enumerate()
                .map(|(i, f)| (f.name().to_lowercase(), params.get(i)))
                .collect(),
            window,
        }
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let s: Self = serde_json::from_slice(data)?;
        if s.merlin_sampler == 0 {
            bail!("not a Merlin instrument state");
        }
        Ok(s)
    }

    /// Knobs the state does not have go to where they rest.
    pub fn apply_knobs(&self, params: &Params) {
        for (i, f) in FIELDS.into_iter().enumerate() {
            let v = self.knobs.get(&f.name().to_lowercase()).copied();
            params.set(i, v.unwrap_or(default_value(f)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(bank: u16, program: u8, name: &str, file: Option<&str>) -> PresetInfo {
        PresetInfo {
            bank,
            program,
            name: name.into(),
            file: file.map(Into::into),
        }
    }

    #[test]
    fn a_state_survives_the_round_trip_and_junk_is_refused() {
        let params = Params::new();
        params.set(1, 2.5);
        let s = State::new(
            Some(Choice {
                path: "/x/Grand.sf2".into(),
                id: "Grand.sf2".into(),
                name: "Grand".into(),
                format: Format::SoundFont,
            }),
            Some(SavedPreset::of(&preset(8, 4, "Tine", None))),
            &params,
            Some((900, 600)),
        );
        let back = State::from_bytes(&s.to_bytes().unwrap()).unwrap();
        assert_eq!(back, s);
        let other = Params::new();
        other.set(4, 12.0);
        back.apply_knobs(&other);
        assert_eq!(other.all(), params.all());
        assert!(State::from_bytes(b"").is_err());
        assert!(State::from_bytes(b"{}").is_err());
        // What a newer version might write.
        let newer = br#"{"merlin_sampler":9,"reverb":{"size":3},"knobs":{"level":0.5,"width":1}}"#;
        let s = State::from_bytes(newer).unwrap();
        s.apply_knobs(&other);
        assert_eq!(other.get(0), 0.5);
    }

    #[test]
    fn sounds_are_found_again_after_a_folder_changes() {
        // SoundFonts: the file's number is the bank's high byte.
        let saved = SavedPreset::of(&preset(0x0100, 5, "Tine", Some("b")));
        let now = [
            preset(0x0000, 5, "Grand", Some("a")),
            preset(0x0100, 5, "Organ", Some("aa")),
            preset(0x0200, 5, "Tine", Some("b")),
        ];
        assert_eq!(saved.find(&now, false), Some((0x0200, 5)));
        // The file is gone: whatever has its number.
        assert_eq!(saved.find(&now[..2], false), Some((0x0100, 5)));
        let saved = SavedPreset::of(&preset(0, 1, "soft", None));
        let now = [
            preset(0, 0, "bright", None),
            preset(0, 1, "hard", None),
            preset(0, 2, "soft", None),
        ];
        assert_eq!(saved.find(&now, true), Some((0, 2)));
        assert_eq!(saved.find(&[], true), None);
    }
}
