//! Sharing the Windows plugins with other plugin hosts (Bitwig, REAPER, ...): when the setting is
//! on, every scan ends by giving them a bridge for each Windows plugin the browser offers. Hidden,
//! ignored, quarantined, unsupported and broken plugins are left out, so what a DAW lists is what works here.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc;

use anyhow::{Context, Result};
use merlin_wine::daw::{self, AppBridges, Published};
use merlin_wine::layout::DawBridgeDirs;

use super::{Session, UserEvent};
use crate::paths;

/// How the sharing stands, for the Settings tab.
#[derive(Default)]
pub struct DawShare {
    rx: Option<mpsc::Receiver<Result<Published>>>,
    /// The plugins or the setting changed while a round was running.
    again: bool,
    /// How the last round went.
    pub last: Option<Result<Published, String>>,
}

impl DawShare {
    pub fn busy(&self) -> bool {
        self.rx.is_some()
    }
}

impl Session {
    pub fn set_share_with_daws(&mut self, on: bool) {
        if self.settings.share_with_daws != on {
            self.settings.share_with_daws = on;
            self.save_settings();
            self.start_daw_round(on);
        }
    }

    /// Brings the other hosts' bridges up to date, if they are wanted.
    pub(super) fn refresh_daw_bridges(&mut self) {
        if self.settings.share_with_daws {
            self.start_daw_round(true);
        }
    }

    /// The Windows plugin files other hosts get, by the path of the app's own bridge.
    fn shared_plugins(&self) -> HashSet<PathBuf> {
        let hidden: HashSet<&PathBuf> = self.hidden.iter().map(|f| &f.path).collect();
        self.entries
            .iter()
            .filter(|e| e.windows && e.error.is_none() && !e.plugins.is_empty())
            .filter(|e| !hidden.contains(&e.path) && !self.settings.ignored_files.contains(&e.path))
            .filter(|e| {
                let bad = |id: &str| {
                    self.quarantine.get(&e.path, id).is_some()
                        || crate::quirks::lookup(id, true).unsupported.is_some()
                };
                !e.plugins.iter().any(|p| bad(&p.id))
            })
            .map(|e| e.path.clone())
            .collect()
    }

    /// Makes the bridges, or takes them all back, on a worker thread (the plugins may be on a
    /// disk that is asleep).
    fn start_daw_round(&mut self, on: bool) {
        if self.daw.busy() {
            self.daw.again = true;
            return;
        }
        let wanted = self.shared_plugins();
        let prefix = self
            .settings
            .wine_prefix
            .clone()
            .unwrap_or_else(paths::wine_prefix);
        let (tx, rx) = mpsc::channel();
        let proxy = self.proxy.clone();
        let started = std::thread::Builder::new()
            .name("daw-bridges".into())
            .spawn(move || {
                let _ = tx.send(round(on, &wanted, &prefix));
                let _ = proxy.send_event(UserEvent::Windows);
            });
        match started {
            Ok(_) => self.daw.rx = Some(rx),
            Err(e) => self.daw.last = Some(Err(e.to_string())),
        }
    }

    /// Takes in how a round went.
    pub(super) fn poll_daw_bridges(&mut self) {
        let Some(done) = self.daw.rx.as_ref().and_then(|rx| rx.try_recv().ok()) else {
            return;
        };
        self.daw.rx = None;
        match &done {
            Ok(p) if p.new + p.removed > 0 => self.say(format!(
                "Windows plugins for other DAWs: {} shared ({} new, {} removed)",
                p.plugins, p.new, p.removed
            )),
            Ok(_) => {}
            Err(e) => self.say(format!("Windows plugins for other DAWs: {e:#}")),
        }
        self.daw.last = Some(done.map_err(|e| format!("{e:#}")));
        if std::mem::take(&mut self.daw.again) {
            self.start_daw_round(self.settings.share_with_daws);
        }
    }
}

fn round(on: bool, wanted: &HashSet<PathBuf>, prefix: &std::path::Path) -> Result<Published> {
    let root = paths::runtime_dir();
    let dirs = DawBridgeDirs::standard();
    if !on {
        daw::unpublish(&root, &dirs)?;
        return Ok(Published::default());
    }
    let runtime = merlin_wine::runtime::ensure_current(&root)?
        .context("download Windows plugin support first: other DAWs use it too")?;
    runtime.set_default_prefix(prefix)?;
    let from = AppBridges {
        clap: paths::bridges_dir(),
        vst3: paths::bridges_vst3_dir(),
        vst2: paths::bridges_vst2_dir(),
    };
    daw::publish(&root, &from, &dirs, &|p| !wanted.contains(p))
}
