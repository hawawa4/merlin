//! Everything that is not drawing: the engine and its JACK backend, the loaded plugins, the
//! rig and its persistence, the editor dock. The UI asks it to do things and reads its state.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use merlin_audio_io::{InputRole, JackBackend, JackClient, MidiSource, friendly_name};
use merlin_embed::{EditorManager, PluginLookup};
use merlin_engine::{Command, EngineHandle, Filter};
use merlin_hosting::{EditorSize, HostEvent, MidiEvent, PluginHandle, Waker};
use merlin_model::{
    Format, FxSettings, Insert, MAX_INSERTS, MAX_SLOTS, PluginRef, Rig, SelectMode, Slot,
};
use merlin_sandbox::PluginFailed;
use merlin_scanner::{Cache, Entry, Found, Quarantine, Quarantined};
use std::sync::mpsc;

mod backing;
mod capture;
mod controls;
mod daw;
pub mod daw_plugin;
mod loader;
mod looper;
mod macros;
mod outputs;
mod recording;
mod setlist;
mod snapshots;
mod surface;
mod timeline;
mod transport;
mod update;

pub use looper::{LoopLane, LoopView};

use crate::scan_worker::{self, ScanMsg};
use winit::event_loop::EventLoopProxy;

use crate::guard::{self, Guard, HostInfo};
use crate::settings::Settings;
use crate::system_audio;
use crate::tags::Tag;

/// Slots shown in the rack.
pub const UI_SLOTS: usize = 8;
/// The longest block plugins are told to expect. `MERLIN_MAX_BLOCK=<frames>` overrides it, to
/// find out whether a plugin works differently when told the real block size (an experiment).
fn max_block() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("MERLIN_MAX_BLOCK")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| (16..=4096).contains(n))
            .unwrap_or(4096)
    })
}

/// What plugins and background threads send to the main loop.
#[derive(Debug)]
pub enum UserEvent {
    Host(usize, HostEvent),
    /// The scan worker has news.
    Scan,
    /// A plugin finished loading on a worker thread.
    Loaded,
    /// The Windows plugin installer or sync has news.
    Windows,
    /// A control message arrived from a MIDI device.
    Control,
    /// The update check or install has news.
    Update,
}

/// Progress of the Windows plugin job (installer, sync) running on a worker thread.
enum WindowsMsg {
    Status(String),
    Done(Result<String, String>),
}

/// How a Windows job reports. Every message also wakes the UI: a job runs for minutes (a
/// download, an installer or manager app left open), and its status line has to move meanwhile.
struct WindowsReport {
    tx: mpsc::Sender<WindowsMsg>,
    proxy: EventLoopProxy<UserEvent>,
}

impl WindowsReport {
    fn send(&self, msg: WindowsMsg) -> Result<(), mpsc::SendError<WindowsMsg>> {
        let sent = self.tx.send(msg);
        let _ = self.proxy.send_event(UserEvent::Windows);
        sent
    }
}

/// A MIDI device as the settings list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MidiDeviceRow {
    /// The JACK port name.
    pub port: String,
    /// What a person calls it; what the settings remember it by.
    pub name: String,
    /// The engine input it is connected to, if it is.
    pub input: Option<u8>,
    pub role: crate::settings::DeviceRole,
    pub enabled: bool,
    pub velocity: crate::settings::VelocityCurve,
    /// Sent something in the last moment.
    pub active: bool,
}

/// What to do with each MIDI source: the device's saved role, a keyboard if nothing is saved, or
/// nothing if it was switched off.
fn midi_policy(
    prefs: &[crate::settings::MidiDevicePref],
) -> impl Fn(&str) -> Option<InputRole> + use<> {
    let prefs = prefs.to_vec();
    move |port| {
        let name = friendly_name(port);
        match prefs.iter().find(|p| p.name == name) {
            Some(p) if !p.enabled => None,
            Some(p) => Some(p.role.into()),
            None => Some(default_role(&name).into()),
        }
    }
}

/// What a device is for until the user says otherwise: the DAW port of a controller we know is
/// a controller, everything else a keyboard.
fn default_role(name: &str) -> crate::settings::DeviceRole {
    if crate::drivers::detect(name).is_some() {
        crate::settings::DeviceRole::Controller
    } else {
        crate::settings::DeviceRole::Keyboard
    }
}

/// What a slot costs. The audio part is the share of the block's time budget the slot uses in the
/// engine; the Wine part is the CPU of its yabridge host process (the plugin's own threads and
/// its editor), as a percentage of one core.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct SlotCpu {
    /// Smoothed share of the block budget (0.05 = 5%).
    pub audio: f32,
    /// The worst recent block (decays over a few seconds).
    pub audio_worst: f32,
    /// `None` for a plugin that runs in our own process.
    pub wine: Option<f32>,
}

/// A plugin being created on a worker thread (see [`loader`]).
pub struct Pending {
    pub name: String,
    pub since: Instant,
    generation: u64,
    path: PathBuf,
    plugin_id: String,
    vendor: String,
    then: AfterLoad,
    /// Tells the worker to give up: set when this is dropped (the slot was given something else,
    /// emptied, or the rig replaced), so an abandoned load does not hold a place in the queue.
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

/// What a finished load goes on to do.
enum AfterLoad {
    /// Chosen in the browser: the slot takes it on.
    Browser(Found),
    /// The rig's own plugin (opening the rig, or Retry): the slot already names it.
    Restore { retry: bool },
    /// An effect chosen for an insert.
    InsertBrowser(Found),
    /// The rig's own insert.
    InsertRestore,
}

struct SlotWaker {
    proxy: Mutex<EventLoopProxy<UserEvent>>,
    slot: usize,
}

impl Waker for SlotWaker {
    fn wake(&self, event: HostEvent) {
        let _ = self
            .proxy
            .lock()
            .unwrap()
            .send_event(UserEvent::Host(self.slot, event));
    }
}

pub use backing::{TrackEdit, TrackState};
pub use capture::{MAX_CAPTURE_MINUTES, clock, stamp};
pub use merlin_recorder::TakeState;
pub use recording::MidiFileInfo;
pub use update::{Busy as UpdateBusy, CURRENT as APP_VERSION};

pub struct Loaded {
    pub plugin: Box<dyn PluginHandle>,
}

/// The editor id of an insert: instruments use their slot number, inserts the numbers after.
pub fn insert_id(slot: usize, index: usize) -> usize {
    UI_SLOTS + slot * MAX_INSERTS + index
}

/// Lets the editor manager borrow the plugins of a rack by editor id.
pub struct Lookup<'a> {
    plugins: &'a mut [Option<Loaded>],
    inserts: &'a mut [[Option<Loaded>; MAX_INSERTS]],
}

pub fn lookup<'a>(
    plugins: &'a mut [Option<Loaded>],
    inserts: &'a mut [[Option<Loaded>; MAX_INSERTS]],
) -> Lookup<'a> {
    Lookup { plugins, inserts }
}

impl PluginLookup for Lookup<'_> {
    fn plugin(&mut self, id: usize) -> Option<&mut dyn PluginHandle> {
        let loaded = if id < UI_SLOTS {
            self.plugins.get_mut(id)?.as_mut()
        } else {
            let k = id - UI_SLOTS;
            self.inserts
                .get_mut(k / MAX_INSERTS)?
                .get_mut(k % MAX_INSERTS)?
                .as_mut()
        };
        loaded.map(|l| &mut *l.plugin as &mut dyn PluginHandle)
    }
}

pub struct Session {
    pub rig: Rig,
    pub rig_path: Option<PathBuf>,
    /// The rig changed since it was last saved.
    pub dirty: bool,
    pub plugins: Vec<Option<Loaded>>,
    /// Insert effects, per slot.
    pub inserts: Vec<[Option<Loaded>; MAX_INSERTS]>,
    /// Why a slot's saved plugin could not be loaded; the slot keeps its saved plugin and
    /// state so nothing is lost.
    pub missing: Vec<Option<String>>,
    /// Slots that are keyboard targets, in selection order.
    pub targets: Vec<usize>,
    /// The slot whose editor is on show (or would be, if it has none or it is not allowed).
    pub viewing: Option<usize>,
    /// The editor id on show (the slot's instrument, or one of its inserts).
    pub view_id: Option<usize>,
    /// What to tell the user instead of, or beside, a slot's editor (see `quirks`).
    pub notes: Vec<Option<String>>,
    pub found: Vec<Found>,
    /// [`Session::favorite_key`] of each of `found` (the browser asks for it many times a frame).
    found_keys: Vec<String>,
    /// Bumped whenever what the browser shows may have changed (plugins, tags, favourites).
    pub browser_rev: u64,
    /// Plugins the user hid from the browser (still known, so saved rigs keep loading them).
    pub hidden: Vec<Found>,
    /// What the scanner tags each of `found` as (by `favorite_key`); the user's own tags win.
    auto_tags: std::collections::HashMap<String, Vec<Tag>>,
    /// Effect plugins, for the inserts.
    pub effects: Vec<Found>,
    /// Every plugin file the scanner knows, including the ones that failed to load.
    pub entries: Vec<Entry>,
    /// Where plugins are looked for (standard folders, settings, command line).
    pub plugin_dirs: Vec<PathBuf>,
    cli_dirs: Vec<PathBuf>,
    pub settings: Settings,
    scan_rx: Option<mpsc::Receiver<ScanMsg>>,
    mapper: merlin_control::Mapper,
    /// Controllers with a layout and lights that we drive.
    surfaces: Vec<surface::ActiveSurface>,
    control_rx: mpsc::Receiver<merlin_audio_io::ControlEvent>,
    control_stop: Arc<std::sync::atomic::AtomicBool>,
    /// The action a control is being learned for, while the user is teaching one.
    learn: Option<merlin_model::ControlAction>,
    /// Waiting for the user to touch a knob in a plugin's window (see [`crate::touch`]).
    touch: Option<controls::TouchLearn>,
    last_control: Option<String>,
    /// The snapshot recalled last.
    last_snapshot: Option<usize>,
    /// The song and part entered last.
    position: Option<(usize, usize)>,
    /// The song whose backing tracks are open, and how each of its tracks went.
    armed_song: Option<usize>,
    armed: Vec<backing::Armed>,
    /// The armed tracks were played: arm them again once the transport is idle.
    needs_rearm: bool,
    /// START was pressed while the tracks were still loading.
    pending_start: Option<Instant>,
    /// The text a marker asked to show, and when.
    cue: Option<(String, Instant)>,
    /// When the tempo was last tapped.
    taps: Vec<Instant>,
    /// Where mapped plugin parameters were last put (0..=1 of their range): the plugins cannot
    /// be asked, and a knob that picks up needs to know.
    param_values: std::collections::HashMap<merlin_control::ParamKey, f32>,
    /// The name to keep with the mapping being learned (a plugin parameter's).
    learn_label: Option<String>,
    /// The mapping being learned replaces what the control had (learning by touch), instead of
    /// adding a second source.
    learn_replaces: bool,
    /// MIDI map mode: the controls on screen show what they are mapped to, and clicking one
    /// teaches it.
    pub map_mode: bool,
    /// What each plugin said about its parameters, by (slot, insert).
    param_cache: std::collections::HashMap<(usize, Option<usize>), Vec<merlin_hosting::ParamInfo>>,
    /// MIDI activity: the message count last seen per input, and until when its light stays on.
    midi_seen: [u32; merlin_engine::MAX_INPUTS],
    midi_lit: [Option<Instant>; merlin_engine::MAX_INPUTS],
    /// The latest note-on per engine input and when the app first saw it, for the velocity
    /// curve's dot.
    velocity_seen: [Option<(merlin_audio_io::LastVelocity, Instant)>; merlin_engine::MAX_INPUTS],
    /// What each slot costs, refreshed by [`Session::update_loads`].
    pub slot_cpu: [SlotCpu; UI_SLOTS],
    /// Wine host CPU readings: pid -> (ticks, when), for the delta.
    host_cpu: std::collections::HashMap<u32, (u64, Instant)>,
    last_load_update: Instant,
    /// A scan was asked for while one was running: run it next, forgetting these files.
    scan_again: Option<Vec<PathBuf>>,
    /// The running scan was started because the window got the focus back: it only says
    /// something when it finds a file it had to probe.
    scan_quiet: bool,
    /// The running scan probed at least one new or changed file.
    scan_probed: bool,
    /// When the last focus scan started.
    focus_scan_at: Option<Instant>,
    /// The hint about NI products from Cabinet was given (once a run).
    cabinet_hint_shown: bool,
    windows_rx: Option<mpsc::Receiver<WindowsMsg>>,
    /// The running job is the runtime download: restart into it when it succeeds.
    restart_after_job: bool,
    /// Set by the runtime job when what it installed is not what this process runs with.
    runtime_changed: Arc<std::sync::atomic::AtomicBool>,
    /// Set when the app should restart itself (main does it on its next tick).
    pub restart_requested: bool,
    /// What the Windows job is doing, or how the last one ended (for the Settings tab).
    pub windows_status: String,
    /// Programs installed in the Windows prefix that have a shortcut: the vendors' manager
    /// apps, mostly. Looked up again whenever a Windows job ends.
    pub windows_apps: Vec<merlin_wine::WindowsApp>,
    /// The folders changed while a Windows job ran: sync again when it is done.
    windows_sync_again: bool,
    /// Bridges of the Windows plugins for other plugin hosts.
    pub daw: daw::DawShare,
    /// The Updates tab: what a check found and how an install is going.
    pub update: update::UpdateState,
    loader: loader::Loader,
    apps_tx: mpsc::Sender<Vec<merlin_wine::WindowsApp>>,
    apps_rx: mpsc::Receiver<Vec<merlin_wine::WindowsApp>>,
    /// The Windows apps were listed again since the startup thread began.
    apps_superseded: bool,
    /// The files the running scan has reported: when it ends, entries not among them are gone.
    scan_seen: std::collections::HashSet<PathBuf>,
    /// Plugins being created on worker threads, by editor id (slot, or insert id).
    pub pending: std::collections::HashMap<usize, Pending>,
    load_generation: u64,
    /// The selection of the rig being opened: its slots are selected as they finish loading.
    restore_selection: Vec<usize>,
    /// When the rig being opened started loading its plugins.
    restore_started: Option<Instant>,
    /// Plugin processes being waited for on other threads after they were removed.
    closing: Vec<std::thread::JoinHandle<()>>,
    /// The file the scanner is probing right now.
    pub scan_current: Option<PathBuf>,
    pub quarantine: Quarantine,
    guard: Arc<Guard>,
    pub engine: EngineHandle,
    backend: Option<JackBackend>,
    /// The desktop's default audio output (its description), as WirePlumber said when Merlin
    /// started or when Automatic was last chosen.
    default_output: Option<String>,
    pub midi_sources: Vec<MidiSource>,
    pub editors: EditorManager,
    pub log: Vec<String>,
    /// How many lines were ever said (the log keeps only the last 200).
    pub log_count: u64,
    proxy: EventLoopProxy<UserEvent>,
    pub sample_rate: u32,
    last_autosave: Instant,
    /// What the capture button last did and when (shown beside it for a few seconds).
    capture_notice: Option<(Instant, String)>,
    /// The MIDI file that plays through the rig (one at a time), and the render that is
    /// recording it, if one is.
    midi_file: Option<MidiFileInfo>,
    render: Option<recording::Render>,
    /// A change of the rig's structure wants an autosave soon (not at once: a plugin that has
    /// only just loaded should be left alone for a moment before it is asked for its state).
    autosave_after: Option<Instant>,
}

impl Session {
    pub fn new(
        xid: u32,
        scale: f64,
        proxy: EventLoopProxy<UserEvent>,
        settings: &Settings,
        cli_dirs: Vec<PathBuf>,
        guard: Arc<Guard>,
    ) -> Result<Self> {
        let client = JackClient::open("merlin", Some(settings.frames))?;
        let sample_rate = client.sample_rate;
        let (engine, handle) = merlin_engine::new(sample_rate as f32, max_block());
        let mut backend = client.start(engine)?;
        let (control_tx, control_rx) = mpsc::channel();
        let control_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if let Some(queue) = backend.take_control() {
            controls::spawn_pump(queue, control_tx, proxy.clone(), control_stop.clone());
        }
        let default_output = system_audio::default_output();
        let wanted = outputs::target(
            &merlin_audio_io::output_pairs(&backend.playback_ports()),
            &settings.main_output,
            default_output.as_deref(),
        );
        let outputs = backend.connect_outputs(outputs::as_strs(&wanted));
        let midi_sources = backend.connect_midi_sources(&midi_policy(&settings.midi_devices));
        let (apps_tx, apps_rx) = mpsc::channel();
        let mut s = Self {
            rig: new_rig("Untitled"),
            rig_path: None,
            dirty: false,
            plugins: (0..UI_SLOTS).map(|_| None).collect(),
            inserts: (0..UI_SLOTS)
                .map(|_| std::array::from_fn(|_| None))
                .collect(),
            missing: vec![None; UI_SLOTS],
            targets: Vec::new(),
            viewing: None,
            view_id: None,
            notes: vec![None; UI_SLOTS],
            found: Vec::new(),
            found_keys: Vec::new(),
            browser_rev: 0,
            hidden: Vec::new(),
            auto_tags: Default::default(),
            effects: Vec::new(),
            entries: Vec::new(),
            plugin_dirs: Vec::new(),
            cli_dirs,
            settings: settings.clone(),
            scan_rx: None,
            mapper: Default::default(),
            surfaces: Vec::new(),
            control_rx,
            control_stop,
            learn: None,
            touch: None,
            last_control: None,
            last_snapshot: None,
            position: None,
            armed_song: None,
            armed: Vec::new(),
            needs_rearm: false,
            pending_start: None,
            cue: None,
            taps: Vec::new(),
            param_values: Default::default(),
            learn_label: None,
            learn_replaces: false,
            map_mode: false,
            param_cache: Default::default(),
            midi_seen: Default::default(),
            midi_lit: Default::default(),
            velocity_seen: Default::default(),
            slot_cpu: [SlotCpu::default(); UI_SLOTS],
            host_cpu: Default::default(),
            last_load_update: Instant::now(),
            scan_again: None,
            scan_quiet: false,
            scan_probed: false,
            focus_scan_at: None,
            cabinet_hint_shown: false,
            windows_rx: None,
            restart_after_job: false,
            runtime_changed: Arc::default(),
            restart_requested: false,
            windows_status: String::new(),
            windows_apps: Vec::new(),
            windows_sync_again: false,
            daw: Default::default(),
            update: Default::default(),
            loader: loader::Loader::new(proxy.clone()),
            apps_tx,
            apps_rx,
            apps_superseded: false,
            scan_seen: Default::default(),
            pending: Default::default(),
            load_generation: 0,
            restore_selection: Vec::new(),
            restore_started: None,
            closing: Vec::new(),
            scan_current: None,
            quarantine: Quarantine::load(&crate::paths::quarantine_file()),
            guard,
            engine: handle,
            backend: Some(backend),
            midi_sources,
            editors: EditorManager::new(xid, scale, settings.editor_cache)?,
            log: Vec::new(),
            log_count: 0,
            default_output,
            proxy,
            sample_rate,
            last_autosave: Instant::now(),
            capture_notice: None,
            midi_file: None,
            render: None,
            autosave_after: None,
        };
        s.rebuild_dirs();
        // Start from what the cache knows, without touching the folders (a network share or a
        // sleeping disk can take seconds to answer); the background scan then checks every file
        // and drops the ones that are gone.
        s.entries = merlin_scanner::remembered_entries(
            &s.plugin_dirs,
            &s.settings.ignored_files,
            &Cache::load(&crate::paths::plugin_cache_file()),
        );
        s.refresh_found();
        s.start_scan(Vec::new());
        // Windows plugins installed in a known prefix are bridged without being asked.
        if s.windows_runtime().is_some() {
            let _ = s.sync_windows_plugins();
        }
        s.refresh_windows_apps_later();
        s.say(format!(
            "JACK at {sample_rate} Hz, outputs {outputs:?}, MIDI {:?}",
            s.midi_sources
                .iter()
                .map(|m| m.device.as_str())
                .collect::<Vec<_>>()
        ));
        s.apply_velocity_curves();
        s.sync_transport();
        s.apply_click_output();
        s.apply_capture_window();
        Ok(s)
    }

    /// The folders to scan: the standard ones, the ones in the settings, and the command line's.
    fn rebuild_dirs(&mut self) {
        let mut dirs = merlin_scanner::default_plugin_dirs();
        dirs.extend(merlin_scanner::default_sound_dirs());
        dirs.extend(self.settings.plugin_dirs.iter().cloned());
        dirs.extend(self.settings.sound_dirs.iter().cloned());
        dirs.extend(self.cli_dirs.iter().cloned());
        // The bridges we make for the Windows plugins installed in our prefix.
        dirs.push(crate::paths::bridges_dir());
        dirs.push(crate::paths::bridges_vst3_dir());
        dirs.push(crate::paths::bridges_vst2_dir());
        dirs.dedup();
        self.plugin_dirs = dirs;
    }

    /// The Wine, yabridge and prefix to use for Windows plugins, if Wine and yabridge are set up.
    pub fn windows_runtime(&self) -> Option<merlin_wine::Runtime> {
        // The settings win; otherwise what the environment already says (`just dev` sets
        // WINELOADER and puts yabridge on the PATH).
        let managed = merlin_wine::runtime::installed(&crate::paths::runtime_dir());
        let wine = self
            .settings
            .wine_loader
            .clone()
            .or_else(|| std::env::var_os("WINELOADER").map(PathBuf::from))
            .or_else(|| managed.as_ref().map(|m| m.wine.clone()))?;
        let yabridge_dir = self
            .settings
            .yabridge_dir
            .clone()
            .or_else(|| {
                let path = std::env::var_os("PATH")?;
                std::env::split_paths(&path)
                    .find(|d| d.join("libyabridge-chainloader-clap.so").is_file())
            })
            .or_else(|| managed.as_ref().map(|m| m.yabridge_dir.clone()))?;
        Some(merlin_wine::Runtime {
            wine,
            yabridge_dir,
            prefix: self
                .settings
                .wine_prefix
                .clone()
                .unwrap_or_else(crate::paths::wine_prefix),
        })
    }

    /// What the plugin hosts and the scanner add to their environment for the app's own bridges:
    /// the Wine and yabridge [`Self::windows_runtime`] names. The app process itself does not set
    /// them (except with `MERLIN_NO_SANDBOX`, see `main`), so bridges other tools made keep their
    /// own Wine.
    pub fn bridge_env(&self) -> crate::sandbox::BridgeEnv {
        crate::sandbox::BridgeEnv {
            root: crate::paths::bridges_root(),
            vars: self
                .windows_runtime()
                .map(|rt| rt.bridge_env())
                .unwrap_or_default(),
        }
    }

    /// The Wine prefixes to look for Windows plugins in: ours first, then the one the
    /// environment names (`WINEPREFIX`) and `~/.wine`, when they exist.
    pub fn windows_prefixes(&self) -> Vec<PathBuf> {
        let mut v = vec![
            self.settings
                .wine_prefix
                .clone()
                .unwrap_or_else(crate::paths::wine_prefix),
        ];
        let others = [
            std::env::var_os("WINEPREFIX").map(PathBuf::from),
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".wine")),
        ];
        for p in others.into_iter().flatten() {
            if p.join("drive_c").is_dir() && !v.contains(&p) {
                v.push(p);
            }
        }
        v
    }

    pub fn windows_busy(&self) -> bool {
        self.windows_rx.is_some()
    }

    /// Runs `job` on a worker thread; its messages come back as [`UserEvent::Windows`].
    fn start_windows_job(
        &mut self,
        job: impl FnOnce(&WindowsReport) -> Result<String> + Send + 'static,
    ) -> Result<()> {
        if self.windows_busy() {
            return Err(anyhow!("a Windows plugin job is already running"));
        }
        let (tx, rx) = mpsc::channel();
        let report = WindowsReport {
            tx,
            proxy: self.proxy.clone(),
        };
        std::thread::Builder::new()
            .name("windows-job".into())
            .spawn(move || {
                let done = job(&report).map_err(|e| format!("{e:#}"));
                let _ = report.send(WindowsMsg::Done(done));
            })
            .context("cannot start the Windows plugin job")?;
        self.windows_rx = Some(rx);
        Ok(())
    }

    /// The downloaded runtime, if there is one.
    pub fn installed_runtime(&self) -> Option<merlin_wine::runtime::Installed> {
        merlin_wine::runtime::installed(&crate::paths::runtime_dir())
    }

    /// Downloads the Wine + yabridge runtime on a worker thread, then restarts the app into it.
    pub fn install_runtime(&mut self) -> Result<()> {
        use merlin_wine::runtime::{self, Progress};
        let url = self
            .settings
            .runtime_url
            .clone()
            .unwrap_or_else(|| crate::settings::DEFAULT_RUNTIME_URL.to_owned());
        self.windows_status = "contacting the download server...".into();
        self.restart_after_job = true;
        let changed = self.runtime_changed.clone();
        let before = self.installed_runtime().map(|r| r.wine);
        // Bridges for the Windows plugins in the user's folders, once it is in place.
        self.windows_sync_again = true;
        let prefix = self
            .settings
            .wine_prefix
            .clone()
            .unwrap_or_else(crate::paths::wine_prefix);
        let started = self.start_windows_job(move |tx| {
            let last = std::cell::Cell::new(String::new());
            let say = |text: String| {
                if last.replace(text.clone()) != text {
                    let _ = tx.send(WindowsMsg::Status(text));
                }
            };
            let mb = |b: u64| b / (1 << 20);
            let installed = runtime::install(&url, &crate::paths::runtime_dir(), &|p| match p {
                Progress::Manifest => say("contacting the download server...".into()),
                Progress::Downloading { done, total } => {
                    say(format!("downloading: {} of {} MB", mb(done), mb(total)))
                }
                Progress::Verifying => say("checking the download...".into()),
                Progress::Unpacking => say("unpacking...".into()),
            })?;
            // Bridges made for other plugin hosts (`merlin-bridge`) use this prefix for
            // plugins that are in no prefix; a new runtime must say so too.
            let _ = installed.set_default_prefix(&prefix);
            // A plugin host takes the runtime that is current when it starts, so a first one is
            // in use at once. A new one replacing another needs a restart: hosts still running
            // the old Wine keep its wineserver, which a different Wine cannot join. Plugins
            // loaded in this process (`MERLIN_NO_SANDBOX`) take Wine from the environment,
            // which is set at startup.
            let in_use = if crate::sandbox::disabled() {
                std::env::var_os("WINELOADER").is_some_and(|w| w == installed.wine)
            } else {
                before.is_none_or(|w| w == installed.wine)
            };
            changed.store(!in_use, Ordering::Relaxed);
            Ok(if in_use {
                format!(
                    "Windows plugin support {} is installed and in use",
                    installed.id
                )
            } else {
                format!(
                    "Windows plugin support {} installed; restarting",
                    installed.id
                )
            })
        });
        if started.is_err() {
            self.restart_after_job = false;
        }
        started
    }

    /// Makes the bridges for the Windows plugins in the prefix, then scans them.
    pub fn sync_windows_plugins(&mut self) -> Result<()> {
        let rt = self
            .windows_runtime()
            .context("set the Wine program and the yabridge folder first")?;
        self.windows_status = "looking for Windows plugins...".into();
        let prefixes = self.windows_prefixes();
        let extra = self.settings.plugin_dirs.clone();
        self.start_windows_job(move |_| sync_report(&rt, &prefixes, &extra))
    }

    /// Installs Cabinet (for vendors' store apps) on a worker thread; the Windows tab and the
    /// installer popup show how far it got.
    pub fn install_cabinet(&mut self) -> Result<()> {
        self.windows_status = "installing Cabinet...".into();
        self.start_windows_job(|tx| {
            crate::cabinet::install(&|text| {
                let _ = tx.send(WindowsMsg::Status(text));
            })?;
            Ok("Cabinet is installed: open it to install your store apps".into())
        })
    }

    /// Shows the Wine prefix in the file manager. When it is not there yet it is made first (in
    /// the background, about a minute), so users can prepare it before installing anything.
    pub fn open_wine_prefix(&mut self) -> Result<()> {
        let rt = self
            .windows_runtime()
            .context("set the Wine program and the yabridge folder first")?;
        if rt.prefix_ready() {
            return crate::dialog::open_folder(&rt.prefix).map_err(|e| anyhow!(e));
        }
        self.windows_status =
            "creating the Windows environment (first time only, about a minute)...".into();
        self.start_windows_job(move |_| {
            rt.ensure_prefix(Duration::from_secs(300))?;
            crate::dialog::open_folder(&rt.prefix).map_err(|e| anyhow!(e))?;
            Ok(format!(
                "the Windows environment is ready: {}",
                rt.prefix.display()
            ))
        })
    }

    /// Runs a plugin installer (`.exe` or `.msi`) in the Windows prefix, then syncs. The
    /// installer's own window opens as usual; this returns at once.
    pub fn install_windows_plugin(&mut self, file: PathBuf) -> Result<()> {
        let rt = self
            .windows_runtime()
            .context("set the Wine program and the yabridge folder first")?;
        let installer = rt.installer_command(&file)?;
        let name = file
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let running =
            format!("running {name}: finish its installer window, then it is picked up here");
        self.run_windows_program(rt, installer, name, running)
    }

    /// Opens a program installed in the Windows prefix (`which` is its name or its path), most
    /// often a vendor's manager app that installs the plugins. When it is closed, the plugins it
    /// installed are picked up. This returns at once.
    pub fn launch_windows_app(&mut self, which: &str) -> Result<()> {
        let rt = self
            .windows_runtime()
            .context("set the Wine program and the yabridge folder first")?;
        let which = which.trim();
        let app = self
            .windows_apps
            .iter()
            .find(|a| a.exe == Path::new(which) || a.name.eq_ignore_ascii_case(which))
            .cloned()
            .with_context(|| format!("no installed Windows program called {which}"))?;
        let command = rt.app_command(&app);
        let running = format!(
            "running {}: plugins it installs are picked up here when you close it",
            app.name
        );
        self.run_windows_program(rt, command, app.name, running)
    }

    /// Looks again for the programs installed in the Windows prefix.
    /// [`Self::refresh_windows_apps`] on a worker thread (at startup: it reads the prefix).
    fn refresh_windows_apps_later(&mut self) {
        let Some(rt) = self.windows_runtime() else {
            return;
        };
        let (tx, proxy) = (self.apps_tx.clone(), self.proxy.clone());
        let _ = std::thread::Builder::new()
            .name("windows-apps".into())
            .spawn(move || {
                let _ = tx.send(rt.installed_apps());
                let _ = proxy.send_event(UserEvent::Windows);
            });
    }

    pub fn refresh_windows_apps(&mut self) {
        // Fresher than what the startup thread may still bring.
        self.apps_rx.try_iter().for_each(drop);
        self.apps_superseded = true;
        self.windows_apps = self
            .windows_runtime()
            .map(|rt| rt.installed_apps())
            .unwrap_or_default();
    }

    /// Runs `program` (an installer or an installed app) in the prefix on a worker thread,
    /// waits for it to end, then makes bridges for whatever plugins are there now. `running` is
    /// what the Settings tab says while it is open.
    fn run_windows_program(
        &mut self,
        rt: merlin_wine::Runtime,
        mut program: std::process::Command,
        name: String,
        running: String,
    ) -> Result<()> {
        self.windows_status = format!("preparing to run {name}...");
        let prefixes = self.windows_prefixes();
        let extra = self.settings.plugin_dirs.clone();
        self.start_windows_job(move |tx| {
            if !rt.prefix_ready() {
                let _ = tx.send(WindowsMsg::Status(
                    "creating the Windows environment (first time only, about a minute)...".into(),
                ));
                rt.ensure_prefix(Duration::from_secs(300))?;
            }
            let _ = tx.send(WindowsMsg::Status(running));
            let status = program
                .spawn()
                .with_context(|| format!("cannot start {name}"))?
                .wait()?;
            if !status.success() {
                // Many installers return odd codes; what matters is whether plugins appeared.
                let _ = tx.send(WindowsMsg::Status(format!(
                    "{name} exited with {status}, looking for plugins anyway..."
                )));
            }
            sync_report(&rt, &prefixes, &extra)
        })
    }

    /// Takes in what the Windows job reported.
    pub fn poll_windows(&mut self) {
        self.poll_daw_bridges();
        if let Some(apps) = self.apps_rx.try_iter().last()
            && !self.apps_superseded
        {
            self.windows_apps = apps;
        }
        let Some(rx) = self.windows_rx.as_ref() else {
            return;
        };
        let mut finished = None;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                WindowsMsg::Status(t) => self.windows_status = t,
                WindowsMsg::Done(r) => finished = Some(r),
            }
        }
        let Some(result) = finished else { return };
        self.windows_rx = None;
        // An installer may have put a manager app in the prefix.
        self.refresh_windows_apps();
        let restart = std::mem::take(&mut self.restart_after_job)
            && self.runtime_changed.load(Ordering::Relaxed);
        match result {
            Ok(text) if restart => {
                self.windows_status = text.clone();
                self.say(text);
                self.restart_requested = true;
            }
            Ok(text) => {
                self.windows_status = text.clone();
                self.say(format!("Windows plugins: {text}"));
                // New bridges are plugin files like any other.
                self.start_scan(Vec::new());
            }
            Err(e) => {
                self.windows_status = format!("failed: {e}");
                self.say(format!("Windows plugins failed: {e}"));
            }
        }
        // A folder was added or removed while that job ran.
        if std::mem::take(&mut self.windows_sync_again) && !self.restart_requested {
            self.request_windows_sync();
        }
    }

    pub fn save_settings(&mut self) {
        self.browser_rev += 1;
        let before = self.settings.clone();
        if let Err(e) = self.settings.save(&crate::paths::settings_file()) {
            self.say(format!("could not save the settings: {e:#}"));
        }
        self.follow_settings(&before);
    }

    /// Picks up what the window of a Merlin plugin in a DAW changed (favourites, tags, folders).
    pub fn refresh_settings(&mut self) {
        let before = self.settings.clone();
        if self.settings.refresh(&crate::paths::settings_file()) {
            self.browser_rev += 1;
            self.follow_settings(&before);
        }
    }

    /// Acts on library settings that came from another process.
    fn follow_settings(&mut self, before: &Settings) {
        let s = &self.settings;
        if s.plugin_dirs != before.plugin_dirs || s.sound_dirs != before.sound_dirs {
            self.rebuild_dirs();
            self.start_scan(Vec::new());
        } else if s.hidden_plugins != before.hidden_plugins {
            self.refresh_found();
        }
    }

    pub fn add_plugin_dir(&mut self, dir: PathBuf) {
        if !dir.as_os_str().is_empty() && !self.settings.plugin_dirs.contains(&dir) {
            self.settings.plugin_dirs.push(dir);
            self.dirs_changed(true);
            self.request_windows_sync();
        }
    }

    pub fn remove_plugin_dir(&mut self, index: usize) {
        if index < self.settings.plugin_dirs.len() {
            self.settings.plugin_dirs.remove(index);
            self.dirs_changed(false);
            self.request_windows_sync();
        }
    }

    /// Bridges the Windows plugins in the user's folders, when Windows plugin support is set
    /// up (without it they are just not found), or as soon as the job running now is done.
    fn request_windows_sync(&mut self) {
        if self.windows_runtime().is_none() {
            return;
        }
        if self.windows_busy() {
            self.windows_sync_again = true;
        } else if let Err(e) = self.sync_windows_plugins() {
            self.say(format!("Windows plugins: {e:#}"));
        }
    }

    /// Takes a plugin out of the browser for good (it is still scanned, so rigs that use it
    /// keep working).
    pub fn hide_plugin(&mut self, f: &Found) {
        let key = Self::favorite_key(f);
        if !self.settings.hidden_plugins.contains(&key) {
            self.settings.hidden_plugins.push(key);
            self.save_settings();
            self.refresh_found();
            self.refresh_daw_bridges();
        }
    }

    pub fn unhide_plugin(&mut self, key: &str) {
        let before = self.settings.hidden_plugins.len();
        self.settings.hidden_plugins.retain(|k| k != key);
        if self.settings.hidden_plugins.len() != before {
            self.save_settings();
            self.refresh_found();
            self.refresh_daw_bridges();
        }
    }

    /// "This file is broken, never look at it again": not loaded, not listed, no error.
    pub fn ignore_file(&mut self, path: PathBuf) {
        if self.settings.ignored_files.contains(&path) {
            return;
        }
        self.settings.ignored_files.push(path.clone());
        self.save_settings();
        self.entries.retain(|e| e.path != path);
        self.refresh_found();
        self.refresh_daw_bridges();
    }

    pub fn unignore_file(&mut self, path: &Path) {
        let before = self.settings.ignored_files.len();
        self.settings.ignored_files.retain(|p| p != path);
        if self.settings.ignored_files.len() != before {
            self.save_settings();
            self.start_scan(Vec::new());
        }
    }

    pub fn add_sound_dir(&mut self, dir: PathBuf) {
        if !dir.as_os_str().is_empty() && !self.settings.sound_dirs.contains(&dir) {
            self.settings.sound_dirs.push(dir);
            self.dirs_changed(true);
        }
    }

    pub fn remove_sound_dir(&mut self, index: usize) {
        if index < self.settings.sound_dirs.len() {
            self.settings.sound_dirs.remove(index);
            self.dirs_changed(false);
        }
    }

    /// The folder lists changed: save, and look again (new folder) or forget what was in the
    /// folders that are no longer scanned.
    fn dirs_changed(&mut self, added: bool) {
        self.save_settings();
        self.rebuild_dirs();
        if added {
            self.start_scan(Vec::new());
        } else {
            let dirs = self.plugin_dirs.clone();
            self.entries
                .retain(|e| dirs.iter().any(|d| e.path.starts_with(d)));
            self.refresh_found();
        }
    }

    /// Probes the plugin files again: only new and changed ones, or all of them.
    pub fn rescan(&mut self, everything: bool) {
        let forget = if everything {
            self.entries.iter().map(|e| e.path.clone()).collect()
        } else {
            Vec::new()
        };
        self.start_scan(forget);
        // New Windows plugins in the folders are bridged first, then scanned.
        self.request_windows_sync();
    }

    /// The window got the focus back: look for plugins that appeared meanwhile (installed by
    /// Cabinet or another tool, which the app is not told about), at most every few seconds, and
    /// without a word unless something new was found.
    pub fn scan_on_focus(&mut self) {
        const EVERY: Duration = Duration::from_secs(5);
        if self.scan_rx.is_some() || self.focus_scan_at.is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        self.focus_scan_at = Some(Instant::now());
        self.start_scan(Vec::new());
        self.scan_quiet = true;
    }

    /// Probes one file again (the "retry" for a file that failed to scan).
    pub fn retry_file(&mut self, path: PathBuf) {
        self.start_scan(vec![path]);
    }

    pub fn remove_from_quarantine(&mut self, path: &Path, id: &str) {
        if self.quarantine.remove(path, id) {
            let _ = self.quarantine.save(&crate::paths::quarantine_file());
        }
    }

    /// A stable key for a browser entry, for favourites.
    pub fn favorite_key(f: &Found) -> String {
        format!(
            "{}:{}{}",
            match f.info.format {
                Format::Vst3 => "vst3",
                Format::Vst2 => "vst2",
                Format::Lv2 => "lv2",
                Format::Sfz => "sfz",
                _ => "clap",
            },
            f.info.id,
            if f.windows { ":win" } else { "" }
        )
    }

    pub fn is_favorite(&self, f: &Found) -> bool {
        self.settings.favorites.contains(&Self::favorite_key(f))
    }

    pub fn toggle_favorite(&mut self, f: &Found) {
        let key = Self::favorite_key(f);
        match self.settings.favorites.iter().position(|k| *k == key) {
            Some(p) => {
                self.settings.favorites.remove(p);
            }
            None => self.settings.favorites.push(key),
        }
        self.save_settings();
    }

    /// [`Self::tags_of`] browser entry `k`, without working out its key again.
    pub fn tags_at(&self, k: usize) -> crate::tags::Tags<'_> {
        match self.found_keys.get(k) {
            Some(key) => {
                crate::tags::effective(self.settings.tags.get(key), self.auto_tags.get(key))
            }
            None => self.tags_of(&self.found[k]),
        }
    }

    /// [`Self::is_favorite`] for browser entry `k`.
    pub fn favorite_at(&self, k: usize) -> bool {
        match self.found_keys.get(k) {
            Some(key) => self.settings.favorites.contains(key),
            None => self.is_favorite(&self.found[k]),
        }
    }

    /// The tags of this plugin: the user's if they ever set any (even none), else the scanner's.
    pub fn tags_of(&self, f: &Found) -> crate::tags::Tags<'_> {
        let key = Self::favorite_key(f);
        crate::tags::effective(self.settings.tags.get(&key), self.auto_tags.get(&key))
    }

    /// Ticks or unticks a tag. The first edit of an automatically tagged plugin starts from its
    /// automatic tags and from then on the list is the user's.
    pub fn toggle_tag(&mut self, f: &Found, tag: Tag) {
        let mut list = self.tags_of(f).list.to_vec();
        crate::tags::toggle(&mut list, tag);
        self.settings.tags.insert(Self::favorite_key(f), list);
        self.save_settings();
    }

    /// "No tags", and the scanner leaves it so.
    pub fn clear_tags(&mut self, f: &Found) {
        self.settings.tags.insert(Self::favorite_key(f), Vec::new());
        self.save_settings();
    }

    /// Gives the plugin back to the scanner.
    pub fn reset_tags(&mut self, f: &Found) {
        if self.settings.tags.remove(&Self::favorite_key(f)).is_some() {
            self.save_settings();
        }
    }

    /// Loads browser entry `k` into the first empty slot (one that is not being loaded into
    /// either, so a quick second double-click lands on the next row).
    pub fn load_into_free_slot(&mut self, k: usize) -> Result<()> {
        let found = self.found.get(k).cloned().context("no such plugin")?;
        let free = (0..UI_SLOTS)
            .find(|&i| self.rig.slots[i].instrument.is_none() && !self.pending.contains_key(&i))
            .context("all slots are in use: drop it on one to replace it")?;
        self.load(free, &found)
    }

    /// Loads a SoundFont or SFZ file (dropped on the window) into the viewed slot if empty, else
    /// the first empty slot. It does not need to be in a scanned folder.
    pub fn load_sound_file(&mut self, path: &Path) -> Result<()> {
        let info = if merlin_hosting::soundfont::is_soundfont(path) {
            merlin_hosting::soundfont::info_for(path)
        } else if merlin_hosting::sfz::is_sfz(path) {
            merlin_hosting::sfz::info_for(path)
        } else {
            return Err(anyhow!("{} is not a SoundFont or SFZ file", path.display()));
        };
        let found = Found {
            path: path.to_owned(),
            windows: false,
            info,
        };
        let free = self
            .viewing
            .filter(|&i| self.rig.slots[i].instrument.is_none() && !self.pending.contains_key(&i))
            .or_else(|| {
                (0..UI_SLOTS).find(|&i| {
                    self.rig.slots[i].instrument.is_none() && !self.pending.contains_key(&i)
                })
            })
            .context("all slots are in use: remove one first")?;
        self.load(free, &found)
    }

    pub fn set_buffer_size(&mut self, frames: u32) -> Result<()> {
        let backend = self.backend.as_ref().context("audio is not running")?;
        let now = backend.set_buffer_size(frames)?;
        self.settings.frames = frames;
        self.save_settings();
        self.say(format!("buffer size {now} frames"));
        Ok(())
    }

    /// Looks for MIDI devices that appeared since the last time and connects them, as the
    /// per-device settings say.
    pub fn refresh_midi(&mut self) {
        let policy = midi_policy(&self.settings.midi_devices);
        if let Some(b) = self.backend.as_ref() {
            self.midi_sources = b.connect_midi_sources(&policy);
        }
        self.apply_velocity_curves();
        self.sync_surfaces();
        self.refresh_interest();
    }

    /// Every MIDI device the system offers, connected or not, for the settings list.
    pub fn midi_devices(&self) -> Vec<MidiDeviceRow> {
        let Some(b) = self.backend.as_ref() else {
            return Vec::new();
        };
        let now = Instant::now();
        b.hardware_midi_sources()
            .into_iter()
            .map(|port| {
                let name = friendly_name(&port);
                let pref = self.midi_pref(&name);
                let connected = self.midi_sources.iter().find(|m| m.device == port);
                MidiDeviceRow {
                    active: connected
                        .and_then(|m| self.midi_lit.get(m.input as usize)?.as_ref())
                        .is_some_and(|t| *t > now),
                    input: connected.map(|m| m.input),
                    role: pref.role,
                    enabled: pref.enabled,
                    velocity: pref.velocity,
                    name,
                    port,
                }
            })
            .collect()
    }

    fn midi_pref(&self, name: &str) -> crate::settings::MidiDevicePref {
        self.settings
            .midi_devices
            .iter()
            .find(|p| p.name == name)
            .cloned()
            .unwrap_or_else(|| crate::settings::MidiDevicePref::new(name, default_role(name)))
    }

    /// Gives every engine input the velocity curve of the device on it (inputs without one
    /// play as played).
    fn apply_velocity_curves(&self) {
        let Some(b) = self.backend.as_ref() else {
            return;
        };
        for input in 1..=merlin_audio_io::HARDWARE_INPUTS as u8 {
            let curve = self
                .midi_sources
                .iter()
                .find(|m| m.input == input)
                .map(|m| self.midi_pref(&friendly_name(&m.device)).velocity)
                .unwrap_or_default();
            b.set_velocity_curve(input, &curve.table());
        }
    }

    /// Remembers a device's velocity curve and plays its notes through it from now on.
    pub fn set_velocity_curve(&mut self, name: &str, curve: crate::settings::VelocityCurve) {
        let curve = curve.simplified();
        let mut pref = self.midi_pref(name);
        if pref.velocity == curve {
            return;
        }
        let said = match &curve {
            crate::settings::VelocityCurve::Drawn(_) => "drawn".to_owned(),
            c => format!("{c:?}").to_lowercase(),
        };
        pref.velocity = curve;
        self.put_midi_pref(pref);
        self.save_settings();
        self.apply_velocity_curves();
        self.say(format!("MIDI device {name}: velocity {said}"));
    }

    fn put_midi_pref(&mut self, pref: crate::settings::MidiDevicePref) {
        match self
            .settings
            .midi_devices
            .iter_mut()
            .find(|p| p.name == pref.name)
        {
            Some(p) => *p = pref,
            None => self.settings.midi_devices.push(pref),
        }
    }

    /// The latest note played on the device on this engine input, and how long ago it came
    /// (as far as the app has looked: it checks every frame it draws).
    pub fn last_velocity(&self, input: u8) -> Option<(merlin_audio_io::LastVelocity, Duration)> {
        let (last, at) = self.velocity_seen.get(input as usize)?.as_ref()?;
        Some((*last, at.elapsed()))
    }

    /// Remembers what a device is for (or that it is off) and applies it now.
    pub fn set_midi_device(
        &mut self,
        name: &str,
        role: crate::settings::DeviceRole,
        enabled: bool,
    ) {
        // The rest of what is remembered about the device (its velocity curve) stays.
        let pref = crate::settings::MidiDevicePref {
            role,
            enabled,
            ..self.midi_pref(name)
        };
        self.put_midi_pref(pref);
        self.save_settings();
        self.refresh_midi();
        self.say(format!(
            "MIDI device {name}: {}",
            if !enabled {
                "off"
            } else if role == crate::settings::DeviceRole::Controller {
                "controller"
            } else {
                "keyboard"
            }
        ));
    }

    /// Is any MIDI input showing activity right now?
    pub fn midi_active(&self) -> bool {
        let now = Instant::now();
        self.midi_lit.iter().flatten().any(|t| *t > now)
    }

    /// Notes which inputs received MIDI since the last call; their lights stay on briefly.
    fn update_midi_activity(&mut self) {
        let Some(b) = self.backend.as_ref() else {
            return;
        };
        let now = Instant::now();
        for (i, seen) in self.midi_seen.iter_mut().enumerate() {
            let count = b.stats.midi_activity[i].load(Ordering::Relaxed);
            if count != *seen {
                *seen = count;
                self.midi_lit[i] = Some(now + Duration::from_millis(150));
            }
        }
        for (i, seen) in self.velocity_seen.iter_mut().enumerate() {
            let word = b.stats.last_velocity[i].load(Ordering::Relaxed);
            let Some(last) = merlin_audio_io::LastVelocity::unpack(word) else {
                continue;
            };
            if seen.as_ref().is_none_or(|(l, _)| *l != last) {
                *seen = Some((last, now));
            }
        }
    }

    /// Hotplug: when ports came or went, reconnects MIDI devices and the main outputs, and says
    /// what changed.
    pub fn poll_midi_hotplug(&mut self) {
        if !self
            .backend
            .as_ref()
            .is_some_and(|b| b.take_ports_changed())
        {
            return;
        }
        // A chosen interface that was unplugged and is back (or is gone) moves the main outputs.
        // Otherwise they stay where they are: a route made by hand in a patchbay is not undone
        // by unrelated ports.
        if self.settings.main_output.is_some() && self.apply_main_output() {
            let devices = self.main_output_devices();
            self.say(format!("main output: {}", devices.join(", ")));
        }
        let before: Vec<String> = self.midi_sources.iter().map(|m| m.device.clone()).collect();
        self.refresh_midi();
        let after: Vec<String> = self.midi_sources.iter().map(|m| m.device.clone()).collect();
        for d in after.iter().filter(|d| !before.contains(d)) {
            self.say(format!("MIDI device connected: {}", friendly_name(d)));
        }
        for d in before.iter().filter(|d| !after.contains(d)) {
            self.say(format!("MIDI device gone: {}", friendly_name(d)));
        }
    }

    fn refresh_found(&mut self) {
        // Folders full of SoundFonts or SFZ files are one instrument each; the system folders
        // keep theirs apart.
        let all = merlin_scanner::group_sound_folders(
            merlin_scanner::with_feature(&self.entries, "instrument"),
            &merlin_scanner::default_sound_dirs(),
        );
        let ours = |f: &Found| f.info.id == daw_plugin::ID;
        let hidden = &self.settings.hidden_plugins;
        (self.hidden, self.found) = all
            .into_iter()
            .filter(|f| !ours(f))
            .partition(|f| hidden.contains(&Self::favorite_key(f)));
        let db = crate::autotag::Database::builtin();
        self.auto_tags = self
            .found
            .iter()
            .map(|f| (Self::favorite_key(f), db.tags_for(&f.info)))
            .filter(|(_, tags)| !tags.is_empty())
            .collect();
        self.effects = merlin_scanner::with_feature(&self.entries, "audio-effect");
        self.found_keys = self.found.iter().map(Self::favorite_key).collect();
        self.browser_rev += 1;
    }

    pub fn scanning(&self) -> bool {
        self.scan_rx.is_some()
    }

    /// Probes new and changed plugin files in the background; `forget` files are probed again
    /// even if the cache has them ("retry").
    pub fn start_scan(&mut self, forget: Vec<PathBuf>) {
        if self.scan_rx.is_some() {
            // One scan at a time; ask for another when this one is done (new files may have
            // appeared since it listed the folders).
            self.scan_again.get_or_insert_with(Vec::new).extend(forget);
            self.scan_quiet = false;
            return;
        }
        self.scan_quiet = false;
        self.scan_probed = false;
        self.scan_seen.clear();
        self.scan_rx = Some(scan_worker::spawn(
            self.plugin_dirs.clone(),
            self.settings.ignored_files.clone(),
            crate::paths::plugin_cache_file(),
            forget,
            self.bridge_env(),
            self.proxy.clone(),
        ));
    }

    /// Takes in what the scan worker has reported.
    pub fn poll_scan(&mut self) {
        let Some(rx) = self.scan_rx.as_ref() else {
            return;
        };
        let mut finished = false;
        let mut changed = false;
        let mut index: Option<std::collections::HashMap<PathBuf, usize>> = None;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ScanMsg::Started(p) => {
                    self.scan_current = Some(p);
                    self.scan_probed = true;
                }
                ScanMsg::Entry(e) => {
                    let index = index.get_or_insert_with(|| {
                        self.entries
                            .iter()
                            .enumerate()
                            .map(|(k, x)| (x.path.clone(), k))
                            .collect()
                    });
                    self.scan_seen.insert(e.path.clone());
                    match index.get(&e.path) {
                        Some(&k) => {
                            if self.entries[k] != e {
                                self.entries[k] = e;
                                changed = true;
                            }
                        }
                        None => {
                            index.insert(e.path.clone(), self.entries.len());
                            self.entries.push(e);
                            changed = true;
                        }
                    }
                }
                ScanMsg::Finished => finished = true,
            }
        }
        if finished {
            // What the cache knew but the folders no longer have.
            let before = self.entries.len();
            let seen = std::mem::take(&mut self.scan_seen);
            self.entries.retain(|e| seen.contains(&e.path));
            changed |= self.entries.len() != before;
        }
        if changed {
            self.refresh_found();
        }
        if finished {
            self.scan_rx = None;
            self.scan_current = None;
            let quiet = self.scan_quiet && !self.scan_probed;
            if let Some(forget) = self.scan_again.take() {
                self.start_scan(forget);
            } else {
                self.refresh_daw_bridges();
            }
            if quiet {
                return;
            }
            let failed = self.entries.iter().filter(|e| e.error.is_some()).count();
            self.say(format!(
                "scan finished: {} plugins{}",
                self.found.len(),
                if failed > 0 {
                    format!(", {failed} files failed")
                } else {
                    String::new()
                }
            ));
        }
    }

    /// The loaded plugin behind an editor id.
    fn plugin_by_id(&mut self, id: usize) -> Option<&mut Loaded> {
        if id < UI_SLOTS {
            self.plugins.get_mut(id)?.as_mut()
        } else {
            let k = id - UI_SLOTS;
            self.inserts
                .get_mut(k / MAX_INSERTS)?
                .get_mut(k % MAX_INSERTS)?
                .as_mut()
        }
    }

    pub fn say(&mut self, line: impl Into<String>) {
        let line = line.into();
        println!("{line}");
        self.log.push(line);
        self.log_count += 1;
        if self.log.len() > 200 {
            self.log.remove(0);
        }
    }

    pub fn backend(&self) -> Option<&JackBackend> {
        self.backend.as_ref()
    }

    fn input_index(&self, name: &str) -> Option<u8> {
        self.midi_sources
            .iter()
            .find(|s| s.device == name)
            .map(|s| s.input)
    }

    // ---- slots ---------------------------------------------------------------------

    /// Sends a slot's filter and mix to the engine.
    fn push_slot_settings(&mut self, i: usize) {
        let s = &self.rig.slots[i];
        let filter = Filter::from_model(&s.filter, |n| self.input_index(n));
        let (volume, pan, mute) = (s.volume, s.pan, s.mute);
        let settings = s.fx;
        let _ = self.engine.send(Command::SetFilter { slot: i, filter });
        let _ = self.engine.send(Command::SetFx { slot: i, settings });
        let _ = self.engine.send(Command::SetMix {
            slot: i,
            volume,
            pan,
            mute,
        });
    }

    /// Starts creating a plugin for editor id `id` (a slot or an insert), on a worker thread.
    /// The slot shows it as loading until [`Session::finish_load`] installs it.
    #[allow(clippy::too_many_arguments)]
    fn start_load(
        &mut self,
        id: usize,
        path: PathBuf,
        plugin_id: String,
        name: String,
        windows: bool,
        state: Option<Vec<u8>>,
        then: AfterLoad,
    ) {
        self.load_generation += 1;
        let generation = self.load_generation;
        let vendor = self
            .found
            .iter()
            .chain(&self.hidden)
            .chain(&self.effects)
            .find(|f| f.info.id == plugin_id)
            .map(|f| f.info.vendor.clone())
            .unwrap_or_default();
        self.guard.register_plugin(HostInfo {
            slot: id,
            path: path.clone(),
            id: plugin_id.clone(),
            name: name.clone(),
        });
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.pending.insert(
            id,
            Pending {
                name,
                since: Instant::now(),
                generation,
                path: path.clone(),
                plugin_id: plugin_id.clone(),
                vendor,
                then,
                cancelled: cancelled.clone(),
            },
        );
        // Plugins in our own process (`MERLIN_NO_SANDBOX`) are made on this thread.
        if crate::sandbox::disabled()
            && !merlin_hosting::soundfont::is_source(&path)
            && !merlin_hosting::sfz::is_source(&path, &plugin_id)
        {
            let t = Instant::now();
            let result = self.create_in_process(id, &path, &plugin_id, windows, state.as_deref());
            self.finish_load(loader::Done {
                id,
                generation,
                result,
                elapsed: t.elapsed(),
            });
            return;
        }
        let env = self.bridge_env().for_file(&path).to_vec();
        let job = loader::Job {
            id,
            generation,
            path,
            plugin_id,
            windows,
            state,
            waker: Arc::new(SlotWaker {
                proxy: Mutex::new(self.proxy.clone()),
                slot: id,
            }),
            sample_rate: f64::from(self.sample_rate),
            max_block: max_block() as u32,
            host: crate::sandbox::plugin_host_exe(),
            env,
            cancelled,
        };
        if let Err(e) = self.loader.start(job) {
            self.finish_load(loader::Done {
                id,
                generation,
                result: Err(e),
                elapsed: Duration::ZERO,
            });
        }
    }

    /// Creates, restores and activates a plugin in our own process (`MERLIN_NO_SANDBOX`).
    fn create_in_process(
        &mut self,
        id: usize,
        path: &Path,
        plugin_id: &str,
        windows: bool,
        state: Option<&[u8]>,
    ) -> Result<loader::Ready> {
        let name = self
            .pending
            .get(&id)
            .map_or_else(|| plugin_id.to_owned(), |p| p.name.clone());
        let _loading = crate::marker::Loading::begin(path, plugin_id, &name);
        // A bridged plugin starts a Wine host process of ours: remember which one, so the
        // watchdog can tell a crash from a normal unload.
        let before = if windows {
            guard::host_children()
        } else {
            Default::default()
        };
        // A cold Wine start is slow; a native plugin that takes this long is stuck.
        let limit = Duration::from_secs(if windows { 120 } else { 40 });
        let guard = self.guard.clone();
        let mut plugin = {
            let _call = guard.call(id, "loading", limit);
            let waker = Arc::new(SlotWaker {
                proxy: Mutex::new(self.proxy.clone()),
                slot: id,
            });
            merlin_hosting::open_plugin(
                path,
                plugin_id,
                waker,
                f64::from(self.sample_rate),
                max_block() as u32,
            )?
        };
        if windows {
            guard::install_socket_hook();
            for pid in guard::host_children().difference(&before) {
                self.guard.register(
                    *pid,
                    HostInfo {
                        slot: id,
                        path: path.to_owned(),
                        id: plugin_id.to_owned(),
                        name: name.clone(),
                    },
                );
            }
        }
        if let Some(state) = state {
            plugin
                .load_state(state)
                .context("restoring the saved state")?;
        }
        let processor = {
            let _call = guard.call(id, "starting up", Duration::from_secs(30));
            plugin.activate(f64::from(self.sample_rate), max_block() as u32)?
        };
        Ok(loader::Ready { plugin, processor })
    }

    /// Installs the plugins whose loads finished.
    pub fn poll_loads(&mut self) {
        for done in self.loader.take() {
            self.finish_load(done);
        }
        self.closing.retain(|h| !h.is_finished());
    }

    /// Puts a finished plugin where it was asked for, or says why it could not load.
    fn finish_load(&mut self, done: loader::Done) {
        let current = self
            .pending
            .get(&done.id)
            .is_some_and(|p| p.generation == done.generation);
        if !current {
            // The slot was given something else, or emptied, meanwhile.
            if let Ok(r) = done.result {
                self.closing
                    .extend(loader::discard(Some(r.processor), r.plugin));
            }
            return;
        }
        let Some(p) = self.pending.remove(&done.id) else {
            return;
        };
        let id = done.id;
        let (slot, insert) = if id < UI_SLOTS {
            (id, None)
        } else {
            let k = id - UI_SLOTS;
            (k / MAX_INSERTS, Some(k % MAX_INSERTS))
        };
        // A plugin that died between being made and being installed (its crash report came
        // while it was in nobody's hands) is a failed load, not a silent slot.
        let result = done.result.and_then(|r| match r.plugin.failure() {
            Some(why) => {
                drop(r.processor);
                self.closing.extend(loader::close(r.plugin));
                Err(PluginFailed(why).into())
            }
            None => Ok(r),
        });
        let ready = match result {
            Ok(r) => r,
            Err(e) => {
                // A plugin that crashes or hangs while it loads would do it at every start.
                if e.downcast_ref::<PluginFailed>().is_some() {
                    self.quarantine_plugin(&p.path, &p.plugin_id, &p.name, &format!("{e}"));
                }
                self.load_failed(slot, insert, &p, &e);
                self.restore_finished();
                return;
            }
        };
        // NI products from Cabinet are activated by NI's background service, which runs while
        // Native Access does; loaded without it, Kontakt opens as a demo.
        if crate::cabinet::is_bridge(&p.path)
            && p.vendor.to_lowercase().contains("native instruments")
            && !std::mem::replace(&mut self.cabinet_hint_shown, true)
        {
            self.say(format!(
                "{} comes from Cabinet: if it opens as a demo, open Native Access in Cabinet \
                 (it activates Native Instruments products while it runs), then load {} again",
                p.name, p.name
            ));
        }
        let loader::Ready { plugin, processor } = ready;
        // Whatever ran there before is gone first; then the watchdog knows the new plugin.
        match insert {
            None => self.remove_runtime(slot),
            Some(index) => self.remove_insert_runtime(slot, index),
        };
        self.guard.register_plugin(HostInfo {
            slot: id,
            path: p.path.clone(),
            id: p.plugin_id.clone(),
            name: p.name.clone(),
        });
        let sent = match insert {
            None => {
                self.plugins[slot] = Some(Loaded { plugin });
                self.push_slot_settings(slot);
                self.engine.send(Command::SetProcessor { slot, processor })
            }
            Some(index) => {
                self.inserts[slot][index] = Some(Loaded { plugin });
                self.engine.send(Command::SetInsert {
                    slot,
                    index,
                    processor,
                })
            }
        };
        if sent.is_err() {
            self.say(format!("error: {}: engine command queue full", p.name));
        }
        let took = format!("{:.1?}", done.elapsed);
        match &p.then {
            AfterLoad::Browser(found) => {
                let s = &mut self.rig.slots[slot];
                s.instrument = Some(PluginRef {
                    format: found.info.format,
                    id: found.info.id.clone(),
                    name: found.info.name.clone(),
                    path: Some(found.path.clone()),
                    windows: found.windows,
                });
                s.state = None;
                if s.name.is_empty() {
                    s.name = found.info.name.clone();
                }
                self.missing[slot] = None;
                self.dirty = true;
                self.say(format!(
                    "slot {} <- {}{} in {took}",
                    slot + 1,
                    found.info.name,
                    if found.windows { " (Windows)" } else { "" },
                ));
                if self.targets.is_empty() {
                    self.select(slot, false);
                }
                // Structural change: save soon, so a crash restarts from this rig.
                self.autosave_soon();
            }
            AfterLoad::Restore { retry } => {
                self.missing[slot] = None;
                if *retry {
                    self.say(format!("slot {}: {} loaded again", slot + 1, p.name));
                    if self.targets.is_empty() {
                        self.select(slot, false);
                    }
                } else if self.restore_selection.contains(&slot) {
                    // The rig's selection comes back slot by slot, as they load. (Any other
                    // selection meanwhile, by the user, a controller or a scene, ends that.)
                    let dirty = self.dirty;
                    let layer = !self.targets.is_empty();
                    self.select_slot(slot, layer);
                    if self
                        .restore_selection
                        .iter()
                        .any(|i| self.pending.contains_key(i))
                    {
                        self.rig.selected = self.restore_selection.clone();
                    }
                    self.dirty = dirty;
                }
            }
            AfterLoad::InsertBrowser(found) => {
                let index = insert.unwrap_or_default();
                self.rig.slots[slot].inserts.resize(MAX_INSERTS, None);
                self.rig.slots[slot].inserts[index] = Some(Insert {
                    plugin: PluginRef {
                        format: found.info.format,
                        id: found.info.id.clone(),
                        name: found.info.name.clone(),
                        path: Some(found.path.clone()),
                        windows: found.windows,
                    },
                    state: None,
                    bypass: false,
                });
                self.dirty = true;
                self.say(format!(
                    "slot {} insert {} <- {} in {took}",
                    slot + 1,
                    index + 1,
                    found.info.name,
                ));
                self.autosave_soon();
            }
            AfterLoad::InsertRestore => {
                // As the rig says now (it can have been switched while the effect loaded).
                let index = insert.unwrap_or_default();
                let bypass = self.rig.slots[slot]
                    .inserts
                    .get(index)
                    .and_then(Option::as_ref)
                    .is_some_and(|ins| ins.bypass);
                let _ = self.engine.send(Command::SetInsertBypass {
                    slot,
                    index,
                    bypass,
                });
            }
        }
        self.restore_finished();
    }

    /// Says why a load failed; a rig's plugin stays in the rig as a "missing" slot.
    fn load_failed(&mut self, slot: usize, insert: Option<usize>, p: &Pending, e: &anyhow::Error) {
        match (&p.then, insert) {
            (AfterLoad::Restore { .. }, _) => {
                let why = format!("{e:#}");
                self.say(format!("slot {}: {} is missing: {why}", slot + 1, p.name));
                self.missing[slot] = Some(why);
            }
            (AfterLoad::InsertRestore, Some(k)) => self.say(format!(
                "slot {} insert {}: {} is missing: {e:#}",
                slot + 1,
                k + 1,
                p.name
            )),
            (_, Some(k)) => self.say(format!(
                "error: slot {} insert {}: {}: {e:#}",
                slot + 1,
                k + 1,
                p.name
            )),
            (_, None) => self.say(format!("error: slot {}: {}: {e:#}", slot + 1, p.name)),
        }
    }

    /// Once the last plugin of an opened rig is in, says how long the rig took.
    fn restore_finished(&mut self) {
        let restoring = self.pending.values().any(|p| {
            matches!(
                p.then,
                AfterLoad::Restore { retry: false } | AfterLoad::InsertRestore
            )
        });
        if !restoring && let Some(t) = self.restore_started.take() {
            self.restore_selection.clear();
            if t.elapsed() > Duration::from_millis(500) {
                self.say(format!(
                    "{}: everything loaded in {:.1?}",
                    self.rig.name,
                    t.elapsed()
                ));
            }
        }
    }

    /// Is a plugin being loaded for this editor id (a slot, or an insert's id)?
    pub fn loading(&self, id: usize) -> Option<&Pending> {
        self.pending.get(&id)
    }

    fn quarantine_plugin(&mut self, path: &Path, id: &str, name: &str, reason: &str) {
        self.quarantine.add(Quarantined {
            path: path.to_owned(),
            id: id.to_owned(),
            name: name.to_owned(),
            reason: reason.to_owned(),
            when: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        });
        if let Err(e) = self.quarantine.save(&crate::paths::quarantine_file()) {
            eprintln!("cannot save the quarantine list: {e:#}");
        }
    }

    /// Loads a plugin chosen in the browser into a slot (replacing what is there). It is
    /// created on a worker thread; the slot says "loading" until it is ready.
    pub fn load(&mut self, i: usize, found: &Found) -> Result<()> {
        if let Some(why) = crate::quirks::lookup(&found.info.id, found.windows).unsupported {
            return Err(anyhow!("{} is not supported: {why}", found.info.name));
        }
        // Loading it by hand is the "retry": it comes off the quarantine list.
        if self.quarantine.remove(&found.path, &found.info.id) {
            let _ = self.quarantine.save(&crate::paths::quarantine_file());
        }
        self.unload(i);
        self.start_load(
            i,
            found.path.clone(),
            found.info.id.clone(),
            found.info.name.clone(),
            found.windows,
            None,
            AfterLoad::Browser(found.clone()),
        );
        Ok(())
    }

    /// Gives a slot a name of its own, so four of the same plugin can be told apart. An empty name
    /// goes back to the plugin's.
    pub fn rename_slot(&mut self, i: usize, name: String) {
        let Some(slot) = self.rig.slots.get_mut(i) else {
            return;
        };
        let name = name.trim().to_owned();
        if slot.name != name {
            slot.name = name;
            self.dirty = true;
            self.autosave_soon();
        }
    }

    /// Takes the plugin out of a slot: editor first, then the engine lets go of the processor,
    /// then the plugin is deactivated and destroyed. The rig slot is cleared.
    pub fn unload(&mut self, i: usize) {
        // A rig's plugin still loading is replaced like a loaded one: the slot keeps its
        // settings and inserts.
        let was_loading = self.pending.remove(&i).is_some();
        if self.remove_runtime(i) || (was_loading && self.rig.slots[i].instrument.is_some()) {
            let slot = &mut self.rig.slots[i];
            slot.instrument = None;
            slot.state = None;
            slot.name.clear();
            self.dirty = true;
        } else if self.rig.slots[i].instrument.is_some() {
            // A missing plugin's placeholder: clearing it is the user's explicit choice. Its
            // inserts go with it, running or loading.
            for k in 0..MAX_INSERTS {
                self.pending.remove(&insert_id(i, k));
                self.remove_insert_runtime(i, k);
            }
            self.rig.slots[i] = Slot::default();
            self.dirty = true;
        }
        self.restore_finished();
        self.missing[i] = None;
        self.targets.retain(|&t| t != i);
        self.rig.selected = self.targets.clone();
        self.notes[i] = None;
        if self.viewing == Some(i) {
            self.viewing = None;
            self.view_id = None;
        }
    }

    /// Removes the running plugin of a slot without touching the rig. Returns whether there was
    /// one.
    fn remove_runtime(&mut self, i: usize) -> bool {
        if self.plugins[i].is_none() {
            return false;
        }
        self.guard.unregister_slot(i);
        self.forget_params(i, None);
        self.guard.begin_close();
        let _ = self
            .editors
            .forget(i, &mut lookup(&mut self.plugins, &mut self.inserts));
        let _ = self.engine.send(Command::ClearProcessor { slot: i });
        self.wait_for_retired();
        if let Some(mut l) = self.plugins[i].take() {
            l.plugin.deactivate();
            self.closing.extend(loader::close(l.plugin));
        }
        self.guard.end_close();
        true
    }

    // ---- selection and mixing ------------------------------------------------------

    /// Exclusive selection, or toggling a layer; shows the slot's editor.
    pub fn select(&mut self, i: usize, layer: bool) {
        // A selection made while a rig is still loading wins over the rig's saved one.
        self.restore_selection.clear();
        self.select_slot(i, layer);
    }

    fn select_slot(&mut self, i: usize, layer: bool) {
        if self.plugins[i].is_none() {
            return;
        }
        let mode = if layer {
            SelectMode::Layer
        } else {
            SelectMode::Exclusive
        };
        let _ = self.engine.send(Command::Select { slot: i, mode });
        if layer {
            if let Some(p) = self.targets.iter().position(|&t| t == i) {
                self.targets.remove(p);
            } else {
                self.targets.push(i);
            }
        } else {
            self.targets = vec![i];
        }
        self.rig.selected = self.targets.clone();
        self.mapper.selection_changed();
        self.dirty = true;
        // The controller's lights first: the editor can take a while to appear.
        self.update_surfaces();
        self.show_editor(i);
    }

    pub fn show_editor(&mut self, i: usize) {
        self.viewing = Some(i);
        self.view_id = Some(i);
        if self.is_sampler(i) {
            // A SoundFont has a preset panel, not an editor window: clear the dock.
            self.notes[i] = None;
            let _ = self
                .editors
                .hide(&mut lookup(&mut self.plugins, &mut self.inserts));
            return;
        }
        // Known problems with this plugin's editor are shown beside it.
        self.notes[i] = self.rig.slots[i]
            .instrument
            .as_ref()
            .and_then(|r| crate::quirks::lookup(&r.id, r.windows).warning)
            .map(str::to_owned);
        let guard = self.guard.clone();
        let result = {
            let _call = guard.call(i, "opening its editor", Duration::from_secs(40));
            self.editors
                .show(i, &mut lookup(&mut self.plugins, &mut self.inserts))
        };
        match result {
            Ok(o) if o.created => self.say(format!("editor {} created in {:?}", i + 1, o.elapsed)),
            Ok(_) => {}
            Err(e) => self.say(format!("slot {}: no editor: {e:#}", i + 1)),
        }
    }

    /// Does this slot hold a sampler with a preset list (a SoundFont, SFZ) instead of an editor?
    pub fn is_sampler(&self, i: usize) -> bool {
        self.plugins[i]
            .as_ref()
            .is_some_and(|l| l.plugin.presets().is_some())
    }

    pub fn presets(&self, i: usize) -> Option<&[merlin_hosting::PresetInfo]> {
        self.plugins[i].as_ref()?.plugin.presets()
    }

    pub fn preset(&self, i: usize) -> Option<(u16, u8)> {
        self.plugins[i].as_ref()?.plugin.preset()
    }

    pub fn set_preset(&mut self, i: usize, bank: u16, program: u8) {
        if let Some(l) = self.plugins[i].as_mut() {
            l.plugin.set_preset(bank, program);
            self.dirty = true;
        }
    }

    pub fn sampler_tone(&self, i: usize) -> Option<merlin_hosting::SamplerTone> {
        self.plugins[i].as_ref()?.plugin.tone()
    }

    pub fn set_sampler_tone(&mut self, i: usize, tone: merlin_hosting::SamplerTone) {
        if let Some(l) = self.plugins[i].as_mut() {
            l.plugin.set_tone(tone);
            self.dirty = true;
        }
    }

    pub fn sampler_gain(&self, i: usize) -> Option<f32> {
        self.plugins[i].as_ref()?.plugin.gain()
    }

    pub fn set_sampler_gain(&mut self, i: usize, gain: f32) {
        if let Some(l) = self.plugins[i].as_mut() {
            l.plugin.set_gain(gain);
            self.dirty = true;
        }
    }

    /// What an editor id is called, for the title of its window.
    fn editor_title(&self, id: usize) -> String {
        let (slot, name) = if id < UI_SLOTS {
            let name = self.plugins[id]
                .as_ref()
                .map(|l| l.plugin.info().name.clone());
            (id, name)
        } else {
            let k = id - UI_SLOTS;
            let name = self.inserts[k / MAX_INSERTS][k % MAX_INSERTS]
                .as_ref()
                .map(|l| l.plugin.info().name.clone());
            (k / MAX_INSERTS, name)
        };
        format!("{} \u{b7} slot {}", name.unwrap_or_default(), slot + 1)
    }

    /// Opens an editor in a window of its own, at its native size.
    pub fn pop_out_editor(&mut self, id: usize) {
        let title = self.editor_title(id);
        if let Err(e) = self.editors.pop_out(
            id,
            &title,
            &mut lookup(&mut self.plugins, &mut self.inserts),
        ) {
            self.say(format!("could not open {title} in its own window: {e:#}"));
        }
    }

    /// Brings an editor's window back into the dock.
    pub fn pop_in_editor(&mut self, id: usize) {
        let _ = self
            .editors
            .pop_in(id, &mut lookup(&mut self.plugins, &mut self.inserts));
        if self.view_id == Some(id) {
            // Show it in the dock again.
            if id < UI_SLOTS {
                self.show_editor(id);
            } else {
                let k = id - UI_SLOTS;
                self.show_insert_editor(k / MAX_INSERTS, k % MAX_INSERTS);
            }
        }
    }

    /// Makes a floating editor's window bigger than its native size (1.0, 1.25, 1.5...).
    pub fn set_float_scale(&mut self, id: usize, k: f64) {
        let result =
            self.editors
                .set_float_scale(id, k, &mut lookup(&mut self.plugins, &mut self.inserts));
        match result {
            Ok(true) => {}
            Ok(false) => {
                let title = self.editor_title(id);
                self.say(format!("{title} cannot be scaled: it keeps its own size"));
            }
            Err(e) => self.say(format!("could not scale the editor window: {e:#}")),
        }
    }

    /// The user closed a floating editor window: it goes back to the dock.
    pub fn poll_floating_editors(&mut self) {
        if !self.editors.any_floating() {
            return;
        }
        for id in self.editors.closed_floats() {
            self.pop_in_editor(id);
        }
    }

    /// Shows an insert's editor in the dock.
    pub fn show_insert_editor(&mut self, slot: usize, index: usize) {
        let id = insert_id(slot, index);
        if self.inserts[slot][index].is_none() {
            return;
        }
        self.viewing = Some(slot);
        self.view_id = Some(id);
        match self
            .editors
            .show(id, &mut lookup(&mut self.plugins, &mut self.inserts))
        {
            Ok(o) if o.created => self.say(format!(
                "insert {}.{} editor created in {:?}",
                slot + 1,
                index + 1,
                o.elapsed
            )),
            Ok(_) => {}
            Err(e) => self.say(format!(
                "insert {}.{}: no editor: {e:#}",
                slot + 1,
                index + 1
            )),
        }
    }

    pub fn toggle_mute(&mut self, i: usize) {
        let s = &mut self.rig.slots[i];
        s.mute = !s.mute;
        self.dirty = true;
        self.push_slot_settings(i);
    }

    pub fn set_zone(&mut self, i: usize, lo: u8, hi: u8) {
        let f = &mut self.rig.slots[i].filter;
        (f.key_lo, f.key_hi) = (lo.min(hi), lo.max(hi));
        self.dirty = true;
        self.push_slot_settings(i);
    }

    /// The MIDI channel (0-15) a slot listens to; `None` is every channel.
    pub fn set_channel(&mut self, i: usize, channel: Option<u8>) {
        self.rig.slots[i].filter.channel = channel.map(|c| c.min(15));
        self.dirty = true;
        self.push_slot_settings(i);
    }

    pub fn set_volume(&mut self, i: usize, volume: f32) {
        self.rig.slots[i].volume = volume;
        self.dirty = true;
        self.push_slot_settings(i);
    }

    /// A slot's built-in effects.
    pub fn set_fx(&mut self, i: usize, mut fx: FxSettings) {
        fx.clamp();
        self.rig.slots[i].fx = fx;
        self.dirty = true;
        self.push_slot_settings(i);
    }

    pub fn set_master_volume(&mut self, volume: f32) {
        self.rig.master_volume = volume.clamp(0.0, 1.5);
        self.dirty = true;
        let _ = self
            .engine
            .send(Command::SetMasterVolume(self.rig.master_volume));
    }

    pub fn set_transpose(&mut self, i: usize, semitones: i8) {
        self.rig.slots[i].filter.transpose = semitones;
        self.dirty = true;
        self.push_slot_settings(i);
    }

    pub fn panic(&mut self) {
        let _ = self.engine.send(Command::Panic);
        self.say("panic");
    }

    /// A note from the on-screen keyboard.
    pub fn note(&mut self, key: u8, on: bool) {
        if let Some(b) = self.backend.as_mut() {
            let ev = if on {
                MidiEvent::note_on(0, 0, key, 100)
            } else {
                MidiEvent::note_off(0, 0, key)
            };
            let _ = b.virtual_midi.push(ev);
        }
    }

    // ---- host events and housekeeping ----------------------------------------------

    /// Takes in what a plugin or a background thread reported. Returns whether the window has
    /// to be drawn again: plugin housekeeping (timers, fds, edits that only mark the rig dirty
    /// again) changes nothing on screen, and some plugins ask for it many times a second.
    pub fn handle_event(&mut self, event: UserEvent) -> bool {
        let (i, e) = match event {
            UserEvent::Host(i, e) => (i, e),
            UserEvent::Scan => {
                self.poll_scan();
                return true;
            }
            UserEvent::Loaded => {
                self.poll_loads();
                return true;
            }
            UserEvent::Windows => {
                self.poll_windows();
                return true;
            }
            UserEvent::Control => {
                self.poll_control();
                return true;
            }
            UserEvent::Update => {
                self.poll_update();
                return true;
            }
        };
        match e {
            HostEvent::MainThreadCallback => {
                if let Some(l) = self.plugin_by_id(i) {
                    l.plugin.on_main_thread();
                }
                false
            }
            HostEvent::FdReady => {
                if let Some(l) = self.plugin_by_id(i) {
                    l.plugin.on_fd_ready();
                }
                false
            }
            HostEvent::EditorResize { width, height } => {
                let _ = self.editors.plugin_resized(
                    i,
                    EditorSize { width, height },
                    &mut lookup(&mut self.plugins, &mut self.inserts),
                );
                true
            }
            HostEvent::EditorClosed => {
                self.say(format!("editor {}: plugin closed its editor", i + 1));
                true
            }
            HostEvent::StateDirty => !std::mem::replace(&mut self.dirty, true),
            HostEvent::Crashed => {
                self.plugin_crashed(i);
                true
            }
        }
    }

    /// A plugin's process died or stopped answering. Its slot goes quiet and shows "crashed" with
    /// a Retry button; the saved plugin and state stay in the rig, and everything else plays on.
    fn plugin_crashed(&mut self, id: usize) {
        // The event can outlive the plugin it was about (the slot was reloaded meanwhile).
        let Some(reason) = self.plugin_by_id(id).and_then(|l| l.plugin.failure()) else {
            return;
        };
        if id < UI_SLOTS {
            let name = self.rig.slots[id]
                .instrument
                .as_ref()
                .map_or_else(|| "plugin".to_owned(), |r| r.name.clone());
            self.remove_runtime(id);
            if self.viewing == Some(id) {
                self.viewing = None;
                self.view_id = None;
            }
            self.say(format!(
                "slot {}: {name} {reason}. The rest of the rig keeps playing; Retry loads it again.",
                id + 1
            ));
            self.missing[id] = Some(format!("crashed: {reason}"));
        } else {
            let k = id - UI_SLOTS;
            let (slot, index) = (k / MAX_INSERTS, k % MAX_INSERTS);
            let name = self.rig.slots[slot]
                .inserts
                .get(index)
                .and_then(Option::as_ref)
                .map_or_else(|| "insert".to_owned(), |i| i.plugin.name.clone());
            self.remove_insert_runtime(slot, index);
            self.say(format!(
                "slot {} insert {}: {name} {reason}. It stays out of the signal path until it is loaded again.",
                slot + 1,
                index + 1
            ));
        }
    }

    /// Plugin timers, editor eviction, retired processors. Returns when to run again.
    pub fn service(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let guard = self.guard.clone();
        let limit = Duration::from_secs(15);
        for (i, l) in self.plugins.iter_mut().enumerate() {
            if let Some(l) = l {
                let _call = guard.call(i, "running its timers", limit);
                l.plugin.service(now);
            }
        }
        for (i, row) in self.inserts.iter_mut().enumerate() {
            for (k, l) in row.iter_mut().enumerate() {
                if let Some(l) = l {
                    let _call = guard.call(insert_id(i, k), "running its timers", limit);
                    l.plugin.service(now);
                }
            }
        }
        let evict = self
            .editors
            .tick(now, &mut lookup(&mut self.plugins, &mut self.inserts));
        // Processors the engine let go of without being asked (none today) are just dropped.
        drop(self.engine.take_retired());
        let timers = self
            .plugins
            .iter()
            .flatten()
            .chain(self.inserts.iter().flatten().flatten())
            .filter_map(|l| l.plugin.next_deadline())
            .min();
        self.service_backing();
        let recording = self.service_recording();
        // What plugins may ask the host about time.
        let transport = &self.engine.shared.transport;
        merlin_hosting::host_time::set_tempo(transport.tempo());
        merlin_hosting::host_time::set_playing(transport.running());
        merlin_hosting::host_time::set_beats_per_bar(u32::from(transport.beats_per_bar()));
        merlin_hosting::host_time::set_beat_unit(u32::from(transport.beat_unit()));
        // While backing tracks are being re-armed or waited for, look again soon.
        let backing = (self.needs_rearm || self.pending_start.is_some())
            .then(|| now + Duration::from_millis(50));
        [timers, evict, backing, recording]
            .into_iter()
            .flatten()
            .min()
    }

    // ---- persistence -----------------------------------------------------------------

    /// Copies every plugin's current state into the rig (so it gets saved).
    fn capture_states(&mut self) {
        let guard = self.guard.clone();
        let limit = Duration::from_secs(15);
        for i in 0..UI_SLOTS {
            if let Some(l) = self.plugins[i].as_mut() {
                let saved = {
                    let _call = guard.call(i, "saving its state", limit);
                    l.plugin.save_state()
                };
                match saved {
                    Ok(state) => self.rig.slots[i].state = Some(state),
                    Err(e) => {
                        let line = format!("slot {}: cannot save state: {e:#}", i + 1);
                        self.log.push(line);
                    }
                }
            }
            for k in 0..MAX_INSERTS {
                if let Some(l) = self.inserts[i][k].as_mut() {
                    let saved = {
                        let _call = guard.call(insert_id(i, k), "saving its state", limit);
                        l.plugin.save_state()
                    };
                    if let Ok(state) = saved
                        && let Some(Some(ins)) = self.rig.slots[i].inserts.get_mut(k)
                    {
                        ins.state = Some(state);
                    }
                }
            }
        }
    }

    pub fn save_rig(&mut self, path: &Path) -> Result<()> {
        self.capture_states();
        self.rig.validate()?;
        // What the file held goes to the backups first: a save never loses a rig.
        crate::backup::before_overwrite(path);
        write_rig(&self.rig, path)?;
        self.rig_path = Some(path.to_owned());
        self.dirty = false;
        self.say(format!("saved {}", path.display()));
        Ok(())
    }

    /// Writes the autosave if it is due (or `force`).
    pub fn autosave(&mut self, every: Duration, force: bool) {
        let due = self.autosave_after.is_some_and(|t| Instant::now() >= t);
        if due {
            self.autosave_after = None;
        }
        let force = force || due;
        if every.is_zero() && !force {
            return;
        }
        if !force && self.last_autosave.elapsed() < every {
            return;
        }
        self.last_autosave = Instant::now();
        if self.plugins.iter().all(Option::is_none)
            && self.rig.slots.iter().all(|s| s.instrument.is_none())
        {
            return;
        }
        self.capture_states();
        let about = AutosaveInfo {
            path: self.rig_path.clone(),
            dirty: self.dirty,
        };
        if let Err(e) = write_autosave(&self.rig, &about, &crate::paths::autosave_file()) {
            self.say(format!("autosave failed: {e:#}"));
        }
    }

    /// Asks for an autosave in a moment (several changes in a row share one).
    fn autosave_soon(&mut self) {
        self.autosave_after
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
    }

    pub fn new_rig(&mut self) {
        self.clear();
        self.rig = new_rig("Untitled");
        self.last_snapshot = None;
        self.position = None;
        self.sync_transport();
        self.sync_mappings();
        let _ = self.engine.send(Command::SetMasterVolume(1.0));
        self.rig_path = None;
        self.dirty = false;
    }

    fn clear(&mut self) {
        for i in 0..UI_SLOTS {
            for k in 0..MAX_INSERTS {
                self.remove_insert_runtime(i, k);
            }
            self.remove_runtime(i);
        }
        let _ = self
            .editors
            .hide(&mut lookup(&mut self.plugins, &mut self.inserts));
        // Loads still under way are dropped when they finish.
        self.pending.clear();
        self.restore_selection.clear();
        self.restore_started = None;
        self.missing = vec![None; UI_SLOTS];
        self.notes = vec![None; UI_SLOTS];
        self.targets.clear();
        self.viewing = None;
        self.view_id = None;
    }

    pub fn open_rig(&mut self, path: &Path) -> Result<()> {
        let rig = read_rig(path)?;
        self.apply_rig(rig);
        // An autosave is never the rig's own file: Save goes to the file it came from, or to a
        // new one, never into the autosave (which the next autosave would overwrite).
        match read_autosave_info(path) {
            Some(about) => {
                self.rig_path = about.path;
                self.dirty = about.dirty;
            }
            None if is_autosave(path) => {
                self.rig_path = None;
                self.dirty = true;
            }
            None => {
                self.rig_path = Some(path.to_owned());
                self.dirty = false;
            }
        }
        self.say(format!("opened {}", path.display()));
        Ok(())
    }

    /// Replaces everything with this rig: loads each slot's plugin and restores its state. A
    /// plugin that cannot be found or loaded stays in the rig as a "missing" slot.
    pub fn apply_rig(&mut self, mut rig: Rig) {
        self.clear();
        rig.slots.resize_with(UI_SLOTS, Slot::default);
        for slot in &mut rig.slots {
            slot.fx.clamp();
            slot.inserts.resize(MAX_INSERTS, None);
        }
        self.rig = rig;
        self.last_snapshot = None;
        self.position = None;
        self.sync_transport();
        self.sync_mappings();
        let _ = self
            .engine
            .send(Command::SetMasterVolume(self.rig.master_volume));
        let _ = self
            .engine
            .send(Command::SetInheritPedal(self.rig.inherit_pedal));
        // Every plugin loads on a worker thread, a few side by side; the window stays live and
        // each slot shows it is loading. The selected slots go first.
        self.restore_selection = self.rig.selected.clone();
        self.restore_selection.retain(|&i| i < UI_SLOTS);
        // Set once every load has started (a plugin in our own process is done at once, and the
        // rig must not count as loaded after the first).
        self.restore_started = None;
        let started = Instant::now();
        let mut order: Vec<usize> = self.restore_selection.clone();
        order.extend((0..UI_SLOTS).filter(|i| !self.restore_selection.contains(i)));
        for i in order {
            let Some(r) = self.rig.slots[i].instrument.clone() else {
                continue;
            };
            let state = self.rig.slots[i].state.clone();
            if let Err(e) = self.restore_slot(i, &r, state, false) {
                let why = format!("{e:#}");
                self.say(format!("slot {}: {} is missing: {why}", i + 1, r.name));
                self.missing[i] = Some(why);
            }
        }
        for i in 0..UI_SLOTS {
            for k in 0..MAX_INSERTS {
                let Some(ins) = self.rig.slots[i].inserts[k].clone() else {
                    continue;
                };
                if let Err(e) = self.restore_insert(i, k, &ins) {
                    self.say(format!(
                        "slot {} insert {}: {} is missing: {e:#}",
                        i + 1,
                        k + 1,
                        ins.plugin.name
                    ));
                }
            }
        }
        self.restore_started = Some(started);
        self.restore_finished();
        self.dirty = false;
    }

    /// Finds the file for a saved plugin: by id in what was scanned (a path alone can go stale
    /// after a reinstall), else by the saved path. Refuses unsupported and quarantined plugins.
    fn locate(&self, r: &PluginRef) -> Result<(PathBuf, bool)> {
        // Hidden plugins are hidden from the browser only: a saved rig still finds them.
        let known = || self.found.iter().chain(&self.hidden).chain(&self.effects);
        let found = known()
            .find(|f| f.info.id == r.id && f.windows == r.windows)
            .or_else(|| known().find(|f| f.info.id == r.id));
        if let Some(why) = crate::quirks::lookup(&r.id, r.windows).unsupported {
            return Err(anyhow!("not supported: {why}"));
        }
        let path = match found {
            Some(f) => f.path.clone(),
            None => r
                .path
                .clone()
                .filter(|p| p.exists())
                .context("plugin not found")?,
        };
        if let Some(q) = self.quarantine.get(&path, &r.id) {
            return Err(anyhow!("quarantined: {}", q.reason));
        }
        Ok((path, found.map_or(r.windows, |f| f.windows)))
    }

    /// Starts loading a slot's saved plugin with its saved state.
    fn restore_slot(
        &mut self,
        i: usize,
        r: &PluginRef,
        state: Option<Vec<u8>>,
        retry: bool,
    ) -> Result<()> {
        let (path, windows) = self.locate(r)?;
        self.start_load(
            i,
            path,
            r.id.clone(),
            r.name.clone(),
            windows,
            state,
            AfterLoad::Restore { retry },
        );
        Ok(())
    }

    // ---- insert effects -------------------------------------------------------------

    /// Puts an effect plugin into position `index` of a slot's insert chain (on a worker
    /// thread; the insert says "loading" until it is ready).
    pub fn load_insert(&mut self, slot: usize, index: usize, found: &Found) -> Result<()> {
        if let Some(why) = crate::quirks::lookup(&found.info.id, found.windows).unsupported {
            return Err(anyhow!("{} is not supported: {why}", found.info.name));
        }
        if self.quarantine.remove(&found.path, &found.info.id) {
            let _ = self.quarantine.save(&crate::paths::quarantine_file());
        }
        self.unload_insert(slot, index);
        self.start_load(
            insert_id(slot, index),
            found.path.clone(),
            found.info.id.clone(),
            found.info.name.clone(),
            found.windows,
            None,
            AfterLoad::InsertBrowser(found.clone()),
        );
        Ok(())
    }

    fn restore_insert(&mut self, slot: usize, index: usize, ins: &Insert) -> Result<()> {
        let (path, windows) = self.locate(&ins.plugin)?;
        self.start_load(
            insert_id(slot, index),
            path,
            ins.plugin.id.clone(),
            ins.plugin.name.clone(),
            windows,
            ins.state.clone(),
            AfterLoad::InsertRestore,
        );
        Ok(())
    }

    pub fn unload_insert(&mut self, slot: usize, index: usize) {
        self.pending.remove(&insert_id(slot, index));
        self.restore_finished();
        self.remove_insert_runtime(slot, index);
        if let Some(entry) = self.rig.slots[slot].inserts.get_mut(index)
            && entry.take().is_some()
        {
            self.dirty = true;
        }
        if self.view_id == Some(insert_id(slot, index)) {
            self.view_id = Some(slot);
        }
    }

    fn remove_insert_runtime(&mut self, slot: usize, index: usize) -> bool {
        if self.inserts[slot][index].is_none() {
            return false;
        }
        let id = insert_id(slot, index);
        self.guard.unregister_slot(id);
        self.forget_params(slot, Some(index));
        self.guard.begin_close();
        let _ = self
            .editors
            .forget(id, &mut lookup(&mut self.plugins, &mut self.inserts));
        let _ = self.engine.send(Command::ClearInsert { slot, index });
        self.wait_for_retired();
        if let Some(mut l) = self.inserts[slot][index].take() {
            l.plugin.deactivate();
            self.closing.extend(loader::close(l.plugin));
        }
        self.guard.end_close();
        true
    }

    pub fn toggle_insert_bypass(&mut self, slot: usize, index: usize) {
        if let Some(Some(ins)) = self.rig.slots[slot].inserts.get_mut(index) {
            ins.bypass = !ins.bypass;
            let bypass = ins.bypass;
            self.dirty = true;
            let _ = self.engine.send(Command::SetInsertBypass {
                slot,
                index,
                bypass,
            });
        }
    }

    /// Waits (briefly) for the audio thread to hand a removed processor back, so its plugin can
    /// be deactivated. The audio thread answers within a cycle.
    fn wait_for_retired(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut retired = Vec::new();
        while retired.is_empty() && Instant::now() < deadline {
            retired = self.engine.take_retired();
            if retired.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        drop(retired);
    }

    /// Tries a missing or quarantined slot again from its saved plugin and state.
    pub fn retry(&mut self, i: usize) -> Result<()> {
        let r = self.rig.slots[i]
            .instrument
            .clone()
            .context("nothing to retry in this slot")?;
        if let Some(path) = r.path.clone().or_else(|| {
            self.found
                .iter()
                .find(|f| f.info.id == r.id)
                .map(|f| f.path.clone())
        }) && self.quarantine.remove(&path, &r.id)
        {
            let _ = self.quarantine.save(&crate::paths::quarantine_file());
        }
        let state = self.rig.slots[i].state.clone();
        self.remove_runtime(i);
        self.restore_slot(i, &r, state, true)?;
        self.missing[i] = None;
        Ok(())
    }

    /// Orderly shutdown: autosave, editors, engine, plugins.
    pub fn shutdown(&mut self) {
        self.release_surfaces();
        self.control_stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.guard.disarm();
        self.autosave(Duration::ZERO, true);
        self.editors
            .shutdown(&mut lookup(&mut self.plugins, &mut self.inserts));
        if let Some(b) = self.backend.take() {
            let engine = b.stop();
            drop(engine);
        }
        // The engine (and the processors inside) is gone; the plugins can be deactivated.
        drop(self.engine.take_retired());
        // Loads under way are told to stop; the ones that finished go with the rest.
        self.pending.clear();
        self.poll_loads();
        // Every host is told at once and waited for side by side: quitting takes as long as the
        // slowest plugin, not all of them in turn.
        let all = self
            .plugins
            .iter_mut()
            .chain(self.inserts.iter_mut().flatten())
            .filter_map(Option::take);
        let mut closing = std::mem::take(&mut self.closing);
        for mut l in all.collect::<Vec<_>>() {
            l.plugin.deactivate();
            closing.extend(loader::close(l.plugin));
        }
        for h in closing {
            let _ = h.join();
        }
    }

    /// Refreshes [`Session::slot_cpu`] (call a few times a second).
    pub fn update_loads(&mut self) {
        self.update_midi_activity();
        let now = Instant::now();
        let dt = now.duration_since(self.last_load_update);
        // Once a second: the numbers are read by a person, and each reading of the Wine hosts
        // walks `/proc`.
        if dt < Duration::from_secs(1) {
            return;
        }
        self.last_load_update = now;
        let shared = &self.engine.shared;
        for i in 0..UI_SLOTS {
            let avg = f32::from_bits(shared.load[i].load(Ordering::Relaxed));
            let worst = f32::from_bits(shared.load_max[i].swap(0, Ordering::Relaxed));
            let c = &mut self.slot_cpu[i];
            c.audio = avg;
            c.audio_worst = worst.max(c.audio_worst * 0.65);
        }
        // Wine hosts: CPU time since the last reading, per slot (inserts count for their slot).
        let ticks_per_s = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f32;
        let mut wine: [Option<f32>; UI_SLOTS] = [None; UI_SLOTS];
        let mut seen = std::collections::HashSet::new();
        // The Wine hosts of in-process plugins, and the host processes of sandboxed Windows ones.
        let mut hosts: Vec<(usize, u32)> = self.guard.host_pids();
        for (i, l) in self.plugins.iter().enumerate() {
            let windows = self.rig.slots[i]
                .instrument
                .as_ref()
                .is_some_and(|r| r.windows);
            hosts.extend(
                l.iter()
                    .filter(|_| windows)
                    .filter_map(|l| Some((i, l.plugin.process_id()?))),
            );
        }
        for (i, row) in self.inserts.iter().enumerate() {
            for (k, l) in row.iter().enumerate() {
                let windows = self.rig.slots[i]
                    .inserts
                    .get(k)
                    .and_then(Option::as_ref)
                    .is_some_and(|ins| ins.plugin.windows);
                hosts.extend(
                    l.iter()
                        .filter(|_| windows)
                        .filter_map(|l| Some((i, l.plugin.process_id()?))),
                );
            }
        }
        let pids: Vec<u32> = hosts.iter().map(|&(_, pid)| pid).collect();
        let readings = guard::tree_cpu_ticks(&pids);
        for ((id, pid), ticks) in hosts.into_iter().zip(readings) {
            let slot = if id < UI_SLOTS {
                id
            } else {
                (id - UI_SLOTS) / MAX_INSERTS
            };
            let Some(ticks) = ticks else {
                continue;
            };
            seen.insert(pid);
            let pct = match self.host_cpu.insert(pid, (ticks, now)) {
                Some((before, t0)) if now > t0 => {
                    ticks.saturating_sub(before) as f32
                        / ticks_per_s
                        / now.duration_since(t0).as_secs_f32()
                        * 100.0
                }
                _ => 0.0,
            };
            if slot < UI_SLOTS {
                *wine[slot].get_or_insert(0.0) += pct;
            }
        }
        self.host_cpu.retain(|pid, _| seen.contains(pid));
        for (c, w) in self.slot_cpu.iter_mut().zip(wine) {
            c.wine = w;
        }
    }

    /// How the audio thread of each plugin that runs in a process of its own is scheduled
    /// (instruments and inserts), for the performance check.
    pub fn plugin_priorities(&self) -> Vec<merlin_hosting::AudioPriority> {
        self.plugins
            .iter()
            .flatten()
            .chain(self.inserts.iter().flatten().flatten())
            .filter_map(|l| l.plugin.audio_priority())
            .collect()
    }

    /// Peaks since the last call, per slot.
    /// The main outputs' peak (left, right) since the last call: what the header's meter shows.
    pub fn take_meter(&self) -> (f32, f32) {
        let read =
            |i: usize| f32::from_bits(self.engine.shared.meter[i].swap(0, Ordering::Relaxed));
        (read(0), read(1))
    }

    pub fn take_peaks(&self) -> [f32; UI_SLOTS] {
        std::array::from_fn(|i| {
            f32::from_bits(self.engine.shared.peaks[i].swap(0, Ordering::Relaxed))
        })
    }
}

pub fn new_rig(name: &str) -> Rig {
    Rig {
        name: name.into(),
        slots: (0..UI_SLOTS).map(|_| Slot::default()).collect(),
        ..Rig::default()
    }
}

pub fn write_rig(rig: &Rig, path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(rig)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn read_rig(path: &Path) -> Result<Rig> {
    let bytes = std::fs::read(path)?;
    let (rig, migrated) =
        Rig::from_json(&bytes).with_context(|| format!("reading {}", path.display()))?;
    if migrated {
        // Keep the old file as it was, in case the upgrade is a mistake.
        crate::backup::keep_bytes(path, &bytes, "before upgrade");
    }
    Ok(rig)
}

/// What the autosave remembers besides the rig: the file the rig belongs to and whether it had
/// changes not saved there. Written into the autosave as a `session` key the model ignores, so
/// the two are always written together.
#[derive(Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AutosaveInfo {
    pub path: Option<PathBuf>,
    pub dirty: bool,
}

const AUTOSAVE_KEY: &str = "session";

pub fn write_autosave(rig: &Rig, about: &AutosaveInfo, path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut value = serde_json::to_value(rig)?;
    value[AUTOSAVE_KEY] = serde_json::to_value(about)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The [`AutosaveInfo`] in a rig file, if it is an autosave that has one.
pub fn read_autosave_info(path: &Path) -> Option<AutosaveInfo> {
    let bytes = std::fs::read(path).ok()?;
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let about = value.get_mut(AUTOSAVE_KEY)?.take();
    let mut about: AutosaveInfo = serde_json::from_value(about).ok()?;
    // A rig file that is gone (deleted, renamed) is saved anew rather than recreated there.
    let had = about.path.is_some();
    about.path = about.path.filter(|p| p.is_file() && !is_autosave(p));
    about.dirty |= had && about.path.is_none();
    Some(about)
}

fn is_autosave(path: &Path) -> bool {
    let auto = crate::paths::autosave_file();
    path == auto
        || std::fs::canonicalize(path)
            .ok()
            .is_some_and(|p| std::fs::canonicalize(&auto).is_ok_and(|a| a == p))
}

/// Makes the bridges (CLAP and VST3) for every prefix and says what happened, in a sentence.
/// A plugin that is in two prefixes is bridged from the first.
fn sync_report(
    rt: &merlin_wine::Runtime,
    prefixes: &[PathBuf],
    extra_dirs: &[PathBuf],
) -> Result<String> {
    let (mut ready, mut new, mut removed) = (0, 0, 0);
    let (mut skipped, mut problems) = (Vec::new(), Vec::new());
    let mut looked = Vec::new();
    for (n, prefix) in prefixes.iter().enumerate() {
        let rt = merlin_wine::Runtime {
            prefix: prefix.clone(),
            ..rt.clone()
        };
        // The folders the user named are bridged once, with the first prefix.
        let extra = if n == 0 { extra_dirs } else { &[] };
        let copy = merlin_wine::Placement::Copy;
        let (clap, vst3) = (
            rt.sync_clap_bridges_in(extra, &crate::paths::bridges_dir(), copy),
            rt.sync_vst3_bridges_in(extra, &crate::paths::bridges_vst3_dir(), copy),
        );
        let vst2 = rt.sync_vst2_bridges(extra, &crate::paths::bridges_vst2_dir());
        if n == 0 {
            // A broken yabridge shows on the first prefix; say so instead of "0 plugins".
            if let (Err(a), Err(b)) = (&clap, &vst3) {
                return Err(anyhow!("{a:#}; {b:#}"));
            }
        }
        let mut here = 0;
        for r in [clap, vst3, vst2] {
            match r {
                Ok(r) => {
                    here += r.created.len() + r.unchanged;
                    new += r.created.len();
                    removed += r.removed.len();
                    skipped.extend(r.skipped);
                }
                Err(e) => problems.push(format!("{e:#}")),
            }
        }
        ready += here;
        looked.push(format!(
            "{} ({})",
            prefix.display(),
            if !prefix.join("drive_c").is_dir() {
                "not created yet".to_owned()
            } else if here == 0 {
                "no plugins in its CLAP, VST3 or VST2 folders".to_owned()
            } else {
                format!("{here} plugin{}", if here == 1 { "" } else { "s" })
            }
        ));
    }
    let mut text = format!(
        "{ready} Windows plugin{} ready ({new} new, {removed} removed)",
        if ready == 1 { "" } else { "s" }
    );
    if ready == 0 {
        text.push_str(&format!("; looked in {}", looked.join(", ")));
    }
    if !skipped.is_empty() {
        let list: Vec<String> = skipped
            .iter()
            .map(|(p, why)| {
                format!(
                    "{} ({why})",
                    p.file_name()
                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
                )
            })
            .collect();
        text.push_str(&format!("; skipped: {}", list.join(", ")));
    }
    if !problems.is_empty() {
        text.push_str(&format!("; {}", problems.join("; ")));
    }
    Ok(text)
}

const _: () = assert!(UI_SLOTS <= MAX_SLOTS);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{DeviceRole, MidiDevicePref};

    #[test]
    fn the_autosave_remembers_the_rigs_file_and_stays_a_rig() {
        let d = std::env::temp_dir().join(format!("merlin-autosave-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let own = d.join("Gig.mrig");
        std::fs::write(&own, "{}").unwrap();
        let auto = d.join("autosave.mrig");
        let rig = new_rig("Gig");
        let about = AutosaveInfo {
            path: Some(own.clone()),
            dirty: true,
        };
        write_autosave(&rig, &about, &auto).unwrap();
        assert_eq!(
            read_rig(&auto).unwrap(),
            rig,
            "any version reads it as a rig"
        );
        assert_eq!(read_autosave_info(&auto), Some(about));

        // The rig's file is gone: it is saved anew, and counts as unsaved.
        std::fs::remove_file(&own).unwrap();
        let gone = read_autosave_info(&auto).unwrap();
        assert_eq!(gone.path, None);
        assert!(gone.dirty);

        // A saved rig (or an autosave from before) has none.
        write_rig(&rig, &own).unwrap();
        assert_eq!(read_autosave_info(&own), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn pref(name: &str, role: DeviceRole, enabled: bool) -> MidiDevicePref {
        MidiDevicePref {
            enabled,
            ..MidiDevicePref::new(name, role)
        }
    }

    #[test]
    fn midi_devices_follow_their_saved_choices_by_name() {
        let policy = midi_policy(&[
            pref("Launchpad", DeviceRole::Controller, true),
            pref("Old Keys", DeviceRole::Keyboard, false),
        ]);
        // The names a person reads, from the port names the system uses.
        assert_eq!(
            policy("Midi-Bridge:Launchpad (capture)"),
            Some(InputRole::Controller)
        );
        assert_eq!(policy("Old Keys:out"), None, "switched off: not connected");
        // Nothing saved: a keyboard, so a new device just works.
        assert_eq!(
            policy("Midi-Bridge:Brand New (capture)"),
            Some(InputRole::Keyboard)
        );
    }

    #[test]
    fn device_prefs_survive_the_settings_file() {
        let s = Settings {
            midi_devices: vec![pref("Launchpad", DeviceRole::Controller, false)],
            ..Settings::default()
        };
        let text = toml::to_string_pretty(&s).unwrap();
        assert!(text.contains("role = \"controller\""), "{text}");
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(back.midi_devices, s.midi_devices);
        // Older settings files without any device choices still load.
        let old: Settings = toml::from_str("frames = 64\n").unwrap();
        assert!(old.midi_devices.is_empty());
        // And a device entry that only names the device means "keyboard, on".
        let sparse: Settings = toml::from_str("[[midi_devices]]\nname = \"X\"\n").unwrap();
        assert_eq!(
            sparse.midi_devices,
            vec![pref("X", DeviceRole::Keyboard, true)]
        );
    }

    #[test]
    fn velocity_curves_survive_the_settings_file() {
        use crate::settings::VelocityCurve;
        let mut drawn = VelocityCurve::Medium.to_drawn();
        drawn[64] = 100;
        let s = Settings {
            midi_devices: vec![
                MidiDevicePref {
                    velocity: VelocityCurve::Hard,
                    ..pref("Heavy Keys", DeviceRole::Keyboard, true)
                },
                MidiDevicePref {
                    velocity: VelocityCurve::Drawn(drawn),
                    ..pref("Pads", DeviceRole::Controller, true)
                },
                pref("Plain", DeviceRole::Keyboard, true),
            ],
            ..Settings::default()
        };
        let text = toml::to_string_pretty(&s).unwrap();
        assert!(text.contains("velocity = \"hard\""), "{text}");
        assert_eq!(
            text.matches("velocity").count(),
            2,
            "as played is not written: {text}"
        );
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(back.midi_devices, s.midi_devices);
    }
}
