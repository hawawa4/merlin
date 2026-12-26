//! The instruments the plugin's window offers: the same sound folders, favourites and tags as
//! the app's browser, from the same settings file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use merlin_hosting::{sfz, soundfont};
use merlin_model::Format;
use merlin_sampler::Choice;
use merlin_scanner::{Cache, Entry, Found};

use crate::autotag::Database;
use crate::browser::Shelf;
use crate::paths;
use crate::session::Session;
use crate::settings::Settings;
use crate::tags::{self, Tag, Tags};

pub struct Library {
    pub settings: Settings,
    found: Vec<Found>,
    /// Each entry's key in the settings.
    keys: Vec<String>,
    auto_tags: HashMap<String, Vec<Tag>>,
    revision: u64,
    scan: Option<Receiver<Vec<Entry>>>,
    /// Asked for while one was running.
    scan_again: bool,
    /// The instrument the plugin plays, for the light in the list.
    pub playing: Option<Choice>,
    /// Something went wrong that the user should know.
    pub problem: Option<String>,
}

fn is_sound(path: &Path) -> bool {
    soundfont::is_soundfont(path) || sfz::is_sfz(path)
}

/// Lists a sound file. The folders can hold plugins too; nothing here ever loads one.
fn load(path: &Path, _windows: bool) -> anyhow::Result<Vec<merlin_hosting::PluginInfo>> {
    if is_sound(path) {
        merlin_scanner::load_any(path, false)
    } else {
        Ok(Vec::new())
    }
}

/// The plugin windows' own list of files: the app's has its plugins in it, and each rewrites its
/// file as a whole.
fn cache_file() -> PathBuf {
    paths::cache_dir().join("sounds.json")
}

impl Library {
    /// What was found last time, at once; a scan then brings it up to date.
    pub fn open() -> Self {
        let mut problem = None;
        let settings = Settings::load(&paths::settings_file()).unwrap_or_else(|e| {
            problem = Some(format!("cannot read Merlin's settings: {e:#}"));
            Settings::default()
        });
        let mut lib = Self {
            settings,
            found: Vec::new(),
            keys: Vec::new(),
            auto_tags: HashMap::new(),
            revision: 0,
            scan: None,
            scan_again: false,
            playing: None,
            problem,
        };
        let mut cache = Cache::load(&cache_file());
        if cache.is_empty() {
            // The first window ever: the app may know the files already.
            cache = Cache::load(&paths::plugin_cache_file());
        }
        let mut entries =
            merlin_scanner::remembered_entries(&lib.dirs(), &lib.settings.ignored_files, &cache);
        entries.retain(|e| is_sound(&e.path));
        lib.show(&entries);
        lib.start_scan();
        lib
    }

    fn dirs(&self) -> Vec<PathBuf> {
        let mut dirs = merlin_scanner::default_sound_dirs();
        dirs.extend(self.settings.plugin_dirs.iter().cloned());
        dirs.extend(self.settings.sound_dirs.iter().cloned());
        dirs
    }

    pub fn scanning(&self) -> bool {
        self.scan.is_some()
    }

    pub fn start_scan(&mut self) {
        if self.scan.is_some() {
            self.scan_again = true;
            return;
        }
        let (dirs, ignored) = (self.dirs(), self.settings.ignored_files.clone());
        let (tx, rx) = mpsc::channel();
        self.scan = Some(rx);
        std::thread::spawn(move || {
            let mut cache = Cache::load(&cache_file());
            let entries =
                merlin_scanner::scan_ignoring(&dirs, &ignored, &mut cache, &load, |_| {}, |_| {});
            if let Err(e) = cache.save(&cache_file()) {
                eprintln!("could not remember the sounds found: {e:#}");
            }
            let _ = tx.send(entries);
        });
    }

    /// Picks up a finished scan. True if there is something new to show.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.scan else { return false };
        match rx.try_recv() {
            Ok(entries) => {
                self.scan = None;
                self.show(&entries);
            }
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => self.scan = None,
        }
        if std::mem::take(&mut self.scan_again) {
            self.start_scan();
        }
        true
    }

    fn show(&mut self, entries: &[Entry]) {
        let all = merlin_scanner::group_sound_folders(
            merlin_scanner::with_feature(entries, "instrument"),
            &merlin_scanner::default_sound_dirs(),
        );
        self.found = all
            .into_iter()
            .filter(|f| matches!(f.info.format, Format::SoundFont | Format::Sfz))
            .filter(|f| {
                !self
                    .settings
                    .hidden_plugins
                    .contains(&Session::favorite_key(f))
            })
            .collect();
        self.keys = self.found.iter().map(Session::favorite_key).collect();
        let db = Database::builtin();
        self.auto_tags = self
            .keys
            .iter()
            .zip(&self.found)
            .map(|(k, f)| (k.clone(), db.tags_for(&f.info)))
            .filter(|(_, tags)| !tags.is_empty())
            .collect();
        self.revision += 1;
    }

    pub fn choice(&self, k: usize) -> Option<Choice> {
        let f = self.found.get(k)?;
        Some(Choice {
            path: f.path.clone(),
            id: f.info.id.clone(),
            name: f.info.name.clone(),
            format: f.info.format,
        })
    }

    /// The entry that plays now.
    pub fn current(&self) -> Option<usize> {
        let c = self.playing.as_ref()?;
        self.found
            .iter()
            .position(|f| f.path == c.path && f.info.format == c.format)
    }

    fn save(&mut self) {
        self.revision += 1;
        let dirs = self.settings.sound_dirs.clone();
        if let Err(e) = self.settings.save(&paths::settings_file()) {
            self.problem = Some(format!("could not save the settings: {e:#}"));
        }
        if self.settings.sound_dirs != dirs {
            self.start_scan();
        }
    }

    /// Takes over what the app, or another window, changed.
    pub fn refresh(&mut self) -> bool {
        if !self.settings.refresh(&paths::settings_file()) {
            return false;
        }
        self.revision += 1;
        self.start_scan();
        true
    }

    pub fn toggle_favorite(&mut self, k: usize) {
        let Some(key) = self.keys.get(k) else { return };
        let list = &mut self.settings.favorites;
        match list.iter().position(|f| f == key) {
            Some(p) => {
                list.remove(p);
            }
            None => list.push(key.clone()),
        }
        self.save();
    }

    pub fn hide(&mut self, k: usize) {
        if k < self.found.len() {
            self.found.remove(k);
            self.settings.hidden_plugins.push(self.keys.remove(k));
            self.save();
        }
    }

    pub fn toggle_tag(&mut self, k: usize, tag: Tag) {
        let mut list = self.tags_at(k).list.to_vec();
        tags::toggle(&mut list, tag);
        self.set_tags(k, Some(list));
    }

    /// The user's tags for an entry; `None` gives it back to the automatic ones.
    pub fn set_tags(&mut self, k: usize, tags: Option<Vec<Tag>>) {
        let Some(key) = self.keys.get(k).cloned() else {
            return;
        };
        match tags {
            Some(list) => self.settings.tags.insert(key, list),
            None => self.settings.tags.remove(&key),
        };
        self.save();
    }

    pub fn add_dir(&mut self, dir: PathBuf) {
        if !dir.as_os_str().is_empty() && !self.settings.sound_dirs.contains(&dir) {
            self.settings.sound_dirs.push(dir);
            self.save();
            self.start_scan();
        }
    }

    pub fn remove_dir(&mut self, k: usize) {
        if k < self.settings.sound_dirs.len() {
            self.settings.sound_dirs.remove(k);
            self.save();
            self.start_scan();
        }
    }
}

impl Shelf for Library {
    fn found(&self) -> &[Found] {
        &self.found
    }
    fn revision(&self) -> u64 {
        self.revision
    }
    fn tags_at(&self, k: usize) -> Tags<'_> {
        let key = self.keys.get(k).map_or("", String::as_str);
        tags::effective(self.settings.tags.get(key), self.auto_tags.get(key))
    }
    fn favorite_at(&self, k: usize) -> bool {
        self.keys
            .get(k)
            .is_some_and(|key| self.settings.favorites.contains(key))
    }
    fn playing(&self, k: usize) -> bool {
        self.playing
            .as_ref()
            .is_some_and(|c| self.found[k].path == c.path && self.found[k].info.format == c.format)
    }
    fn click_loads(&self) -> bool {
        true
    }
}
