//! `~/.config/merlin/settings.toml`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

use anyhow::Result;
use serde::{Deserialize, Serialize};

pub use merlin_control::velocity::VelocityCurve;

use crate::tags::Tag;

/// What a MIDI device is for (the setting; `InputRole` is the audio side of it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceRole {
    /// Played: its notes go to the instruments.
    #[default]
    Keyboard,
    /// A control surface: never plays instruments.
    Controller,
}

impl From<DeviceRole> for merlin_audio_io::InputRole {
    fn from(r: DeviceRole) -> Self {
        match r {
            DeviceRole::Keyboard => Self::Keyboard,
            DeviceRole::Controller => Self::Controller,
        }
    }
}

/// What the user decided about a MIDI device, remembered by its name so it holds across plugging
/// it in and out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MidiDevicePref {
    pub name: String,
    #[serde(default)]
    pub role: DeviceRole,
    /// Off: the device is left unconnected.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// How hard its keys must be struck for what velocity; as played when unset.
    #[serde(default, skip_serializing_if = "VelocityCurve::is_medium")]
    pub velocity: VelocityCurve,
}

impl MidiDevicePref {
    /// What a device is set to before the user says anything: on, with this role, as played.
    pub fn new(name: &str, role: DeviceRole) -> Self {
        Self {
            name: name.to_owned(),
            role,
            enabled: true,
            velocity: VelocityCurve::default(),
        }
    }
}

fn yes() -> bool {
    true
}

pub use merlin_wine::layout::DEFAULT_RUNTIME_URL;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Extra folders of plugins of any kind (CLAP, VST3, VST2, LV2, Linux or Windows); the
    /// standard ones are always searched.
    pub plugin_dirs: Vec<PathBuf>,
    /// Extra folders to look for SoundFonts (`.sf2`, `.sf3`) and SFZ instruments (`.sfz`); the
    /// standard ones are always searched.
    pub sound_dirs: Vec<PathBuf>,
    /// Per-device MIDI choices (role, on or off, velocity curve), by device name.
    pub midi_devices: Vec<MidiDevicePref>,
    /// Audio buffer size asked of PipeWire.
    pub frames: u32,
    /// Most plugin editors kept alive at once.
    pub editor_cache: usize,
    /// Wine and yabridge for Windows plugins; the bundled runtime fills these in later.
    pub wine_loader: Option<PathBuf>,
    pub yabridge_dir: Option<PathBuf>,
    /// Where Windows plugins are installed; the managed prefix when unset.
    pub wine_prefix: Option<PathBuf>,
    /// The manifest of the Wine + yabridge runtime to download; [`DEFAULT_RUNTIME_URL`] when unset.
    pub runtime_url: Option<String>,
    /// Seconds between autosaves; 0 turns autosave off.
    pub autosave_secs: u64,
    /// Browser favourites, as `Session::favorite_key` makes them.
    pub favorites: Vec<String>,
    /// What the user tagged each plugin as (family and instrument), by the same key as favourites.
    /// A plugin with an entry here, even an empty one, is the user's to tag and the scanner's
    /// automatic tags are not used for it; plugins without one are tagged by the scanner.
    pub tags: BTreeMap<String, Vec<Tag>>,
    /// The two audio outputs of the interface the main mix goes to, as JACK port names; the
    /// system's default output when unset, or when that interface is not there.
    pub main_output: Option<[String; 2]>,
    /// The two audio outputs of the interface the click goes to; the main outputs when unset.
    pub click_output: Option<[String; 2]>,
    /// Older versions kept Windows VST2 folders apart; they are folded into `plugin_dirs` when
    /// the settings load and never written again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub windows_vst2_dirs: Vec<PathBuf>,
    /// Plugin files the user told the scanner to leave alone (broken ones): never loaded,
    /// never listed, never reported as failed.
    pub ignored_files: Vec<PathBuf>,
    /// Plugins the user hid from the browser, by the same key as favourites. They are still
    /// scanned, so a rig that uses one keeps loading.
    pub hidden_plugins: Vec<String>,
    /// Bridge the Windows plugins for other plugin hosts too (Bitwig, REAPER, ...).
    pub share_with_daws: bool,
    /// Minutes of MIDI the capture keeps, always (0: off).
    pub capture_minutes: u32,
    /// Where captures are saved; `~/Music/Merlin` when unset.
    pub capture_dir: Option<PathBuf>,
    /// The folder of backing tracks the Setlist view browses; none until the user picks one.
    pub backing_dir: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            plugin_dirs: Vec::new(),
            sound_dirs: Vec::new(),
            midi_devices: Vec::new(),
            frames: 128,
            editor_cache: 8,
            wine_loader: None,
            yabridge_dir: None,
            wine_prefix: None,
            runtime_url: None,
            autosave_secs: 30,
            favorites: Vec::new(),
            tags: BTreeMap::new(),
            main_output: None,
            click_output: None,
            windows_vst2_dirs: Vec::new(),
            ignored_files: Vec::new(),
            hidden_plugins: Vec::new(),
            share_with_daws: false,
            capture_minutes: 30,
            capture_dir: None,
            backing_dir: None,
        }
    }
}

impl Settings {
    /// Missing file: defaults. A file that does not parse is an error the caller reports,
    /// because silently ignoring it would hide the user's own configuration.
    pub fn load(path: &Path) -> Result<Self> {
        let s = Self::read(path)?;
        known().insert(path.to_owned(), s.table()?);
        Ok(s)
    }

    fn read(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let mut s: Self = toml::from_str(&text)?;
                for d in std::mem::take(&mut s.windows_vst2_dirs) {
                    if !s.plugin_dirs.contains(&d) {
                        s.plugin_dirs.push(d);
                    }
                }
                Ok(s)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Writes what changed here since the last load or save into the file, and takes over what
    /// another process changed in it meanwhile: the app and the windows of the Merlin plugin in
    /// a DAW all have these settings open.
    pub fn save(&mut self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let _lock = FileLock::take(&path.with_extension("lock"));
        let mut known = known();
        // A file that cannot be read has nothing to take over; the app said so when it started.
        if let (Some(base), Ok(theirs)) = (known.get(path), Self::read(path)) {
            *self = merge(base, &self.table()?, &theirs.table()?).try_into()?;
        }
        // Written beside the target and renamed, so nobody ever reads half a file. A link (kept
        // in someone's dotfiles) stays a link.
        let target = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let tmp = target.with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        if let Err(e) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        known.insert(path.to_owned(), self.table()?);
        Ok(())
    }

    /// Takes over what other processes changed in the file since the last load or save. False
    /// when there was nothing, or the file cannot be read now.
    pub fn refresh(&mut self, path: &Path) -> bool {
        let mut known = known();
        let Some(base) = known.get(path) else {
            return false;
        };
        let merged = || -> Result<Option<(Self, toml::Table)>> {
            let theirs = Self::read(path)?.table()?;
            if theirs == *base {
                return Ok(None);
            }
            Ok(Some((
                merge(base, &self.table()?, &theirs).try_into()?,
                theirs,
            )))
        };
        match merged() {
            Ok(Some((new, theirs))) => {
                let changed = new != *self;
                *self = new;
                known.insert(path.to_owned(), theirs);
                changed
            }
            _ => false,
        }
    }

    fn table(&self) -> Result<toml::Table> {
        Ok(toml::Table::try_from(self)?)
    }
}

/// What each settings file said when this process last read or wrote it: the base of the merge.
fn known() -> MutexGuard<'static, HashMap<PathBuf, toml::Table>> {
    static KNOWN: LazyLock<Mutex<HashMap<PathBuf, toml::Table>>> = LazyLock::new(Mutex::default);
    KNOWN.lock().unwrap_or_else(|e| e.into_inner())
}

/// `mine` with what changed from `base` to `theirs`. Where both changed the same setting, mine
/// wins; in the lists and tables the user adds to and removes from, both changes count.
fn merge(base: &toml::Table, mine: &toml::Table, theirs: &toml::Table) -> toml::Table {
    const LISTS: [&str; 5] = [
        "plugin_dirs",
        "sound_dirs",
        "favorites",
        "ignored_files",
        "hidden_plugins",
    ];
    let mut out = toml::Table::new();
    let keys: std::collections::BTreeSet<&String> = mine.keys().chain(theirs.keys()).collect();
    for key in keys {
        let (b, m, t) = (base.get(key), mine.get(key), theirs.get(key));
        let value = if m == b {
            t.cloned()
        } else if t == b {
            m.cloned()
        } else {
            use toml::Value::{Array, Table};
            match (m, t) {
                (Some(Array(m)), Some(Array(t))) if LISTS.contains(&key.as_str()) => {
                    let b = b.and_then(|b| b.as_array().cloned()).unwrap_or_default();
                    let mut list: Vec<_> = t
                        .iter()
                        .filter(|x| m.contains(x) || !b.contains(x))
                        .cloned()
                        .collect();
                    for x in m {
                        if !b.contains(x) && !list.contains(x) {
                            list.push(x.clone());
                        }
                    }
                    Some(Array(list))
                }
                (Some(Table(m)), Some(Table(t))) if key == "tags" => {
                    let none = toml::Table::new();
                    let b = b.and_then(|b| b.as_table()).unwrap_or(&none);
                    Some(Table(merge(b, m, t)))
                }
                _ => m.cloned(),
            }
        };
        if let Some(v) = value {
            out.insert(key.clone(), v);
        }
    }
    out
}

/// One process at a time reads and writes the file. Held while the value lives.
struct FileLock(#[allow(dead_code)] std::fs::File);

impl FileLock {
    /// `None` when the folder does not support locks: then saving goes on without one.
    fn take(path: &Path) -> Option<Self> {
        let file = std::fs::File::create(path).ok()?;
        file.lock().ok()?;
        Some(Self(file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_missing_and_partial_files_fill_in() {
        let d = std::env::temp_dir().join(format!("instr-settings-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(
            Settings::load(&d.join("none.toml")).unwrap(),
            Settings::default()
        );

        std::fs::write(d.join("a.toml"), "frames = 64\nplugin_dirs = [\"/x\"]\n").unwrap();
        let mut s = Settings::load(&d.join("a.toml")).unwrap();
        assert_eq!(s.frames, 64);
        assert_eq!(s.plugin_dirs, vec![PathBuf::from("/x")]);
        assert_eq!(s.editor_cache, 8);

        std::fs::write(
            d.join("old.toml"),
            "plugin_dirs = [\"/x\"]\nwindows_vst2_dirs = [\"/x\", \"/y\"]\n",
        )
        .unwrap();
        let old = Settings::load(&d.join("old.toml")).unwrap();
        assert_eq!(
            old.plugin_dirs,
            vec![PathBuf::from("/x"), PathBuf::from("/y")]
        );
        assert!(old.windows_vst2_dirs.is_empty());

        std::fs::write(d.join("bad.toml"), "frames = [").unwrap();
        assert!(Settings::load(&d.join("bad.toml")).is_err());

        let out = d.join("sub/s.toml");
        s.save(&out).unwrap();
        assert_eq!(Settings::load(&out).unwrap(), s);
    }

    /// Two processes with the same settings, as the app and a plugin window are. (One process
    /// here has one base per path, so each "process" has a path of its own to the same file.)
    #[test]
    fn two_processes_keep_each_others_changes() {
        let d = std::env::temp_dir().join(format!("merlin-settings-two-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("real")).unwrap();
        std::os::unix::fs::symlink("real", d.join("link")).unwrap();
        let (app_path, window_path) = (d.join("real/s.toml"), d.join("link/s.toml"));
        std::fs::write(
            &app_path,
            "frames = 64\nfavorites = [\"clap:a\", \"clap:b\"]\n",
        )
        .unwrap();
        let mut app = Settings::load(&app_path).unwrap();
        let mut window = Settings::load(&window_path).unwrap();

        // The window: a favourite more, one less, a tag, a folder.
        window.favorites = vec!["clap:b".into(), "sfz:c".into()];
        window
            .tags
            .insert("sfz:c".into(), vec![Tag::new("Keys", None)]);
        window.sound_dirs.push("/sounds".into());
        window.save(&window_path).unwrap();
        // The app, which has seen none of it.
        app.frames = 256;
        app.favorites.push("clap:d".into());
        app.tags
            .insert("clap:a".into(), vec![Tag::new("Brass", None)]);
        app.save(&app_path).unwrap();
        assert_eq!(app.frames, 256);
        assert_eq!(app.favorites, ["clap:b", "sfz:c", "clap:d"]);
        assert_eq!(app.tags.len(), 2);
        assert_eq!(app.sound_dirs, [PathBuf::from("/sounds")]);
        assert_eq!(Settings::load(&app_path).unwrap(), app);

        assert!(window.refresh(&window_path));
        assert_eq!(window, app);
        assert!(!window.refresh(&window_path), "nothing new");
        // Taking something away again is a change too.
        window.sound_dirs.clear();
        window.save(&window_path).unwrap();
        assert!(app.refresh(&app_path));
        assert!(app.sound_dirs.is_empty());

        // The same setting on both sides: the last to save wins, whole.
        window.main_output = Some(["a:1".into(), "a:2".into()]);
        window.save(&window_path).unwrap();
        app.main_output = Some(["b:1".into(), "b:2".into()]);
        app.save(&app_path).unwrap();
        assert_eq!(app.main_output.as_ref().unwrap()[0], "b:1");
        // A half-written or broken file is not taken over.
        std::fs::write(&app_path, "frames = [").unwrap();
        assert!(!window.refresh(&window_path));
        assert_eq!(window.frames, 256);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tags_survive_the_settings_file_and_old_files_have_none() {
        let mut s = Settings::default();
        s.tags.insert(
            "clap:com.example.keys".into(),
            vec![Tag::new("Keys", Some("Piano")), Tag::new("Synth", None)],
        );
        // "No tags" is a choice the scanner must respect, so an empty list is kept in the file.
        s.tags.insert("clap:com.example.none".into(), Vec::new());
        // Settings written after the tags: the file must stay valid TOML.
        s.frames = 64;
        let text = toml::to_string_pretty(&s).unwrap();
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(back, s, "{text}");
        assert!(
            toml::from_str::<Settings>("frames = 64\n")
                .unwrap()
                .tags
                .is_empty()
        );
    }

    #[test]
    fn the_chosen_outputs_survive_the_file_and_default_to_automatic() {
        let mut s = Settings::default();
        s.tags.insert("clap:a".into(), vec![Tag::new("Keys", None)]);
        s.main_output = Some([
            "Scarlett 2i2:playback_AUX0".into(),
            "Scarlett 2i2:playback_AUX1".into(),
        ]);
        s.click_output = Some(["Onboard:playback_FL".into(), "Onboard:playback_FR".into()]);
        // The values sit after the `tags` table in the struct: the file must stay valid TOML.
        let text = toml::to_string_pretty(&s).unwrap();
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(back, s, "{text}");
        // A file from before this setting: the safe default, the first outputs found.
        assert_eq!(
            toml::from_str::<Settings>("frames = 64\n")
                .unwrap()
                .main_output,
            None
        );
    }
}
