//! An instance's window: starting the `merlin --plugin-window` process and talking to it.

use std::io::{ErrorKind, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

use crate::proto::{self, FromWindow, Preset, ToWindow};
use crate::sampler::Sampler;

/// How often the window hears what changed.
const TICK: Duration = Duration::from_millis(33);
/// How long a window that was told to close may take.
const CLOSE_TIME: Duration = Duration::from_secs(2);

/// The file, in the app's data folder, where a Merlin that put the plugin into `~/.clap` itself
/// (the tarball and the AppImage) wrote where it is.
pub const RECORDED_APP: &str = "app-path";

/// An open window. Dropping it closes the window.
pub struct Window {
    out: Sender<ToWindow>,
}

impl Window {
    /// Opens the window inside the X11 window `parent`. `scale` is what the host said, if it did;
    /// `on_size` is called (from another thread) when the window wants another size.
    pub fn open(
        sampler: Arc<Sampler>,
        parent: u32,
        size: (u32, u32),
        scale: Option<f64>,
        on_size: impl Fn(u32, u32) + Send + 'static,
    ) -> Result<Self> {
        let app = find_app().ok_or_else(|| {
            anyhow!("the merlin program, which draws the window, is not installed")
        })?;
        let (mine, theirs) = UnixStream::pair()?;
        let mut cmd = Command::new(&app);
        cmd.arg("--plugin-window")
            .arg(parent.to_string())
            .arg(format!("{}x{}", size.0, size.1));
        if let Some(s) = scale {
            cmd.arg(s.to_string());
        }
        // The socket is its standard input. What the DAW set up for its own libraries is not
        // meant for this program.
        cmd.stdin(Stdio::from(OwnedFd::from(theirs)))
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("LD_PRELOAD");
        let child = cmd
            .spawn()
            .with_context(|| format!("cannot start {}", app.display()))?;
        // `cmd` still holds the window's end; the window's death must be seen on ours.
        drop(cmd);
        mine.set_write_timeout(Some(Duration::from_secs(2)))?;

        let reader = mine.try_clone()?;
        let for_reader = sampler.clone();
        std::thread::Builder::new()
            .name("merlin-window-in".into())
            .spawn(move || listen(reader, &for_reader, &on_size))?;
        let (out, inbox) = mpsc::channel();
        std::thread::Builder::new()
            .name("merlin-window-out".into())
            .spawn(move || {
                tell(&mine, &sampler, &inbox);
                let _ = mine.shutdown(Shutdown::Both);
                reap(child);
            })?;
        Ok(Self { out })
    }

    pub fn resize(&self, width: u32, height: u32) {
        let _ = self.out.send(ToWindow::Size { width, height });
    }

    pub fn set_scale(&self, scale: f64) {
        let _ = self.out.send(ToWindow::Scale(scale));
    }

    pub fn show(&self, visible: bool) {
        let _ = self.out.send(ToWindow::Visible(visible));
    }
}

/// Waits for the process to end by itself, and ends it if it does not.
fn reap(mut child: Child) {
    let until = Instant::now() + CLOSE_TIME;
    while Instant::now() < until {
        match child.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            _ => return,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Does what the window says, until it is gone.
fn listen(mut socket: UnixStream, sampler: &Sampler, on_size: &dyn Fn(u32, u32)) {
    while let Ok(Some((message, _))) = proto::read_message::<FromWindow>(&mut socket) {
        match message {
            FromWindow::Load(choice) => sampler.load(choice),
            FromWindow::Preset { bank, program } => sampler.set_preset(bank, program),
            FromWindow::Knob { index, value } => sampler.set_knob(index, value),
            FromWindow::Hold { index, held } => sampler.hold_knob(index, held),
            FromWindow::Key { key, velocity } => sampler.key(key, velocity),
            FromWindow::Panic => sampler.panic(),
            FromWindow::WantSize { width, height } => on_size(width, height),
        }
    }
    // The host must not wait for a knob nobody holds any more.
    for i in 0..crate::COUNT {
        sampler.hold_knob(i, false);
    }
}

/// Keeps the window up to date, until it is closed (from either side).
fn tell(socket: &UnixStream, sampler: &Sampler, inbox: &Receiver<ToWindow>) {
    let send = |m: &ToWindow| proto::write_message(&mut NoSignal(socket), m, &[]).is_ok();
    if !send(&ToWindow::Hello {
        version: proto::VERSION,
    }) {
        return;
    }
    let mut status_seen = None;
    let mut playing_seen = None;
    let mut knobs_seen = None;
    let mut activity_seen = None;
    loop {
        let status = sampler.status();
        if status_seen != Some(status.version) {
            status_seen = Some(status.version);
            let presets = status
                .presets
                .iter()
                .map(|p| Preset {
                    bank: p.bank,
                    program: p.program,
                    name: p.name.clone(),
                    file: p.file.clone(),
                })
                .collect();
            if !send(&ToWindow::Instrument {
                choice: status.choice.clone(),
                loading: status.loading,
                error: status.error.clone(),
                presets,
            }) {
                return;
            }
            playing_seen = None;
        }
        let playing = status.playing();
        if playing_seen != playing {
            playing_seen = playing;
            if let Some((bank, program, busy)) = playing
                && !send(&ToWindow::Playing {
                    bank,
                    program,
                    busy,
                })
            {
                return;
            }
        }
        let knobs = sampler.params().all();
        if knobs_seen != Some(knobs) {
            knobs_seen = Some(knobs);
            if !send(&ToWindow::Knobs(knobs)) {
                return;
            }
        }
        let activity = (sampler.live().keys(), sampler.live().take_peak());
        if activity_seen != Some(activity) {
            activity_seen = Some(activity);
            let (keys, peak) = activity;
            if !send(&ToWindow::Activity { keys, peak }) {
                return;
            }
        }
        match inbox.recv_timeout(TICK) {
            Ok(m) => {
                if !send(&m) {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // Nothing may have been sent for a while: is the window still there?
                if gone(socket) {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Writes without `SIGPIPE`: this is the DAW's process, and a window that just closed must not
/// end it (Rust programs ignore that signal, other programs may not).
struct NoSignal<'a>(&'a UnixStream);

impl Write for NoSignal<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        // SAFETY: the buffer is valid for its length, the socket is open while borrowed.
        let n = unsafe {
            libc::send(
                self.0.as_raw_fd(),
                data.as_ptr().cast(),
                data.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        usize::try_from(n).map_err(|_| std::io::Error::last_os_error())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Whether the other end of the socket is closed.
fn gone(socket: &UnixStream) -> bool {
    let mut p = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: one valid pollfd, no waiting.
    let n = loop {
        let n = unsafe { libc::poll(&mut p, 1, 0) };
        if n >= 0 || std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
            break n;
        }
    };
    n > 0 && p.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
}

/// The plugin file this code was loaded from (or the program, when it is not in a plugin).
fn own_file() -> Option<PathBuf> {
    let mut info = std::mem::MaybeUninit::<libc::Dl_info>::uninit();
    // SAFETY: `dladdr` fills `info` when it returns non-zero, with a path that stays valid while
    // this code is loaded.
    unsafe {
        if libc::dladdr(own_file as *const libc::c_void, info.as_mut_ptr()) == 0 {
            return None;
        }
        let name = info.assume_init().dli_fname;
        if name.is_null() {
            return None;
        }
        let bytes = std::ffi::CStr::from_ptr(name).to_bytes();
        let path = Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes));
        path.canonicalize().ok()
    }
}

fn data_dir() -> Option<PathBuf> {
    match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Some(d) => Some(PathBuf::from(d)),
        None => Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")),
    }
}

/// The `merlin` program that draws the window: `MERLIN_APP`, else the one that belongs to this
/// plugin file, else any that is installed.
pub fn find_app() -> Option<PathBuf> {
    static OWN: OnceLock<Option<PathBuf>> = OnceLock::new();
    let runs = |p: &PathBuf| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if let Some(p) = std::env::var_os("MERLIN_APP").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let own = OWN.get_or_init(own_file).as_deref().and_then(Path::parent);
    let mut places = Vec::new();
    if let Some(dir) = own {
        // Beside it (a build folder, the tarball), or /usr/bin for /usr/lib/clap.
        places.push(dir.join("merlin"));
        if dir.ends_with("lib/clap") {
            places.push(dir.join("../../bin/merlin"));
        }
    }
    places.extend(data_dir().and_then(|d| {
        let recorded = std::fs::read_to_string(d.join("merlin").join(RECORDED_APP)).ok()?;
        Some(PathBuf::from(recorded.trim()))
    }));
    places.push("/usr/bin/merlin".into());
    if let Some(path) = std::env::var_os("PATH") {
        places.extend(std::env::split_paths(&path).map(|d| d.join("merlin")));
    }
    places.into_iter().find(runs)
}
