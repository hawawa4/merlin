//! Bridges for other plugin hosts (Bitwig, REAPER, ...): a runtime folder they find without any
//! environment, and [`publish`], which gives them the Windows plugins the app itself plays.
//!
//! A host loads a library once per *file*, whatever name it is asked for: two bridges that are
//! links to one chainloader are one library to it, and the second plugin the user adds is the
//! first one again. So every bridge has a chainloader file of its own. That file also has to sit
//! beside yabridge (see `vendor/yabridge/PATCHES.md`), so they are all kept in one folder, the
//! *store*, which has links to the current runtime's files; the bridge in `~/.vst` is a link to
//! its file in there.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::layout::DawBridgeDirs;
use crate::runtime::{CURRENT_LINK, DEFAULT_PREFIX_FILE};
use crate::{Chainloader, Placement, WIN_LINK};

/// The subfolder of `~/.vst/merlin-bridges` (and the others) for what the app publishes. The
/// `merlin-bridge` tool's own folders sit beside it.
pub const APP_TAG: &str = "app";

/// How deep bridges are looked for: a user's folders, five deep, and a VST3 bundle's own three.
const DEPTH: usize = 9;

/// The store's yabridge folder in `runtime_root`, made or repaired: everything in the current
/// runtime's `yabridge/`, as links through `current` (so a runtime update reaches it), with its
/// `wine/` beside it.
pub fn store(runtime_root: &Path) -> Result<PathBuf> {
    let dir = runtime_root.join("daw");
    let yabridge = dir.join("yabridge");
    std::fs::create_dir_all(&yabridge)
        .with_context(|| format!("cannot make {}", yabridge.display()))?;
    link(
        &Path::new("..").join(CURRENT_LINK).join("wine"),
        &dir.join("wine"),
    )?;
    let current = Path::new("../..").join(CURRENT_LINK).join("yabridge");
    let from = runtime_root.join(CURRENT_LINK).join("yabridge");
    let files = std::fs::read_dir(&from)
        .with_context(|| format!("no yabridge in {}", from.display()))?
        .flatten()
        .map(|e| e.file_name());
    for name in files.chain([DEFAULT_PREFIX_FILE.into()]) {
        link(&current.join(&name), &yabridge.join(&name))?;
    }
    Ok(yabridge)
}

/// Makes `at` a link to `target`, unless it is one. Returns whether it changed.
fn link(target: &Path, at: &Path) -> Result<bool> {
    if std::fs::read_link(at).is_ok_and(|t| t == target) {
        return Ok(false);
    }
    let _ = std::fs::remove_file(at);
    if let Some(dir) = at.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::os::unix::fs::symlink(target, at)
        .with_context(|| format!("cannot link {}", at.display()))?;
    Ok(true)
}

/// The chainloader file `bridge` has to itself, beside the shared one.
pub(crate) fn own_chainloader(shared: &Path, bridge: &Path) -> PathBuf {
    // FNV-1a: stable across runs and Rust versions, unlike `DefaultHasher`.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bridge.as_os_str().as_encoded_bytes() {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
    }
    let name = shared.file_name().unwrap_or_default().to_string_lossy();
    shared.with_file_name(format!("{h:016x}-{name}"))
}

fn is_own_chainloader(name: &str) -> bool {
    name.split_once('-')
        .is_some_and(|(h, _)| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Every link below `dir` (links to folders are listed, not entered).
fn links(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        match e.file_type() {
            Ok(t) if t.is_symlink() => out.push(e.path()),
            Ok(t) if t.is_dir() && depth < DEPTH => links(&e.path(), depth + 1, out),
            _ => {}
        }
    }
}

/// Is this link the one that names a bridge's Windows plugin?
fn is_windows_link(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == WIN_LINK || e == "dll")
        || p.parent()
            .and_then(Path::file_name)
            .is_some_and(|d| d == "x86_64-win")
}

/// Removes the chainloader files in the store that no bridge in `dirs` uses.
pub fn tidy(runtime_root: &Path, dirs: &DawBridgeDirs) {
    let mut found = Vec::new();
    for d in dirs.all() {
        links(d, 0, &mut found);
    }
    let used: HashSet<PathBuf> = found
        .iter()
        .filter_map(|l| std::fs::canonicalize(l).ok())
        .collect();
    let Ok(rd) = std::fs::read_dir(runtime_root.join("daw/yabridge")) else {
        return;
    };
    for e in rd.flatten() {
        if is_own_chainloader(&e.file_name().to_string_lossy())
            && std::fs::canonicalize(e.path()).is_ok_and(|p| !used.contains(&p))
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The app's own bridges, one folder per format (their chainloaders need an environment the app
/// gives its plugin hosts, so other hosts cannot use them as they are).
#[derive(Clone, Debug)]
pub struct AppBridges {
    pub clap: PathBuf,
    pub vst3: PathBuf,
    pub vst2: PathBuf,
}

/// What [`publish`] left in place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Published {
    pub plugins: usize,
    pub new: usize,
    pub removed: usize,
}

/// One of the app's bridges.
struct Source {
    /// The file or bundle, as the app's scanner knows it.
    path: PathBuf,
    /// The Windows plugin.
    module: PathBuf,
    /// The links to make, below the output folder: the chainloader's, the Windows plugin's, and
    /// any other with its target.
    chainloader: PathBuf,
    windows: PathBuf,
    resources: Option<(PathBuf, PathBuf)>,
}

fn sources(root: &Path) -> Vec<Source> {
    let mut found = Vec::new();
    links(root, 0, &mut found);
    found.sort();
    let mut out = Vec::new();
    for l in found.into_iter().filter(|l| is_windows_link(l)) {
        let (Ok(module), Ok(rel)) = (std::fs::read_link(&l), l.strip_prefix(root)) else {
            continue;
        };
        let ext = l.extension().unwrap_or_default();
        let source = if ext == WIN_LINK || ext == "dll" {
            let bridge = if ext == "dll" { "so" } else { "clap" };
            Source {
                path: l.with_extension(bridge),
                module,
                chainloader: rel.with_extension(bridge),
                windows: rel.to_owned(),
                resources: None,
            }
        } else {
            // X.vst3/Contents/x86_64-win/X.vst3
            let (Some(bundle), Some(rel_bundle), Some(name)) =
                (l.ancestors().nth(3), rel.ancestors().nth(3), l.file_name())
            else {
                continue;
            };
            let so = Path::new(name).with_extension("so");
            Source {
                path: bundle.to_owned(),
                module,
                chainloader: rel_bundle.join("Contents/x86_64-linux").join(so),
                windows: rel.to_owned(),
                resources: std::fs::read_link(bundle.join("Contents/Resources"))
                    .ok()
                    .map(|t| (rel_bundle.join("Contents/Resources"), t)),
            }
        };
        out.push(source);
    }
    out
}

/// Gives other plugin hosts a bridge for each of the app's, except those `skip` (asked with the
/// path the app's scanner knows the bridge by) turns down, and removes the ones made earlier that
/// are not wanted any more. A plugin whose file is away (a disk that is not mounted) keeps what
/// it has. Plugins `merlin-bridge` bridges already are left to it.
pub fn publish(
    runtime_root: &Path,
    from: &AppBridges,
    to: &DawBridgeDirs,
    skip: &dyn Fn(&Path) -> bool,
) -> Result<Published> {
    let store = store(runtime_root)?;
    let mut done = Published::default();
    for (kind, from, to) in [
        ("clap", &from.clap, &to.clap),
        ("vst3", &from.vst3, &to.vst3),
        ("vst2", &from.vst2, &to.vst2),
    ] {
        let shared = store.join(format!("libyabridge-chainloader-{kind}.so"));
        let chainloader = Chainloader::new(&shared, Placement::Link, kind)?;
        let out = to.join(APP_TAG);
        let mut all = Vec::new();
        links(to, 0, &mut all);
        let theirs: HashSet<PathBuf> = all
            .iter()
            .filter(|l| !l.starts_with(&out) && is_windows_link(l))
            .filter_map(|l| std::fs::canonicalize(l).ok())
            .collect();
        let mut wanted = HashSet::new();
        for s in sources(from) {
            let (bridge, windows) = (out.join(&s.chainloader), out.join(&s.windows));
            let away = !s.module.exists();
            if away && !bridge.is_symlink() {
                continue;
            }
            if !away
                && (skip(&s.path)
                    || std::fs::canonicalize(&s.module).is_ok_and(|m| theirs.contains(&m)))
            {
                continue;
            }
            let mut changed = link(&s.module, &windows)?;
            if let Some((at, target)) = &s.resources {
                link(target, &out.join(at))?;
                wanted.insert(out.join(at));
            }
            if !chainloader.is_placed(&bridge) {
                if let Some(dir) = bridge.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                chainloader.place(&bridge)?;
                changed = true;
            }
            done.plugins += 1;
            done.new += usize::from(changed);
            wanted.extend([bridge, windows]);
        }
        done.removed += remove_links(&out, &wanted);
    }
    tidy(runtime_root, to);
    Ok(done)
}

/// Takes back everything [`publish`] made.
pub fn unpublish(runtime_root: &Path, dirs: &DawBridgeDirs) -> Result<()> {
    for d in dirs.all() {
        let out = d.join(APP_TAG);
        remove_links(&out, &HashSet::new());
        if out.exists() {
            bail!("{} holds files that are not bridges", out.display());
        }
    }
    tidy(runtime_root, dirs);
    Ok(())
}

/// Removes the links below `dir` that are not in `keep`, and the folders that leaves empty. Other
/// files are not ours and stay. Returns how many plugins went.
fn remove_links(dir: &Path, keep: &HashSet<PathBuf>) -> usize {
    let mut found = Vec::new();
    links(dir, 0, &mut found);
    let mut plugins = 0;
    for l in found.iter().filter(|l| !keep.contains(*l)) {
        plugins += usize::from(is_windows_link(l) && std::fs::remove_file(l).is_ok());
        let _ = std::fs::remove_file(l);
    }
    remove_empty_dirs(dir, 0);
    plugins
}

fn remove_empty_dirs(dir: &Path, depth: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if depth < DEPTH && e.file_type().is_ok_and(|t| t.is_dir()) {
            remove_empty_dirs(&e.path(), depth + 1);
        }
    }
    // Fails, as it should, when something is left in it.
    let _ = std::fs::remove_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    struct Fixture {
        root: PathBuf,
        runtime: PathBuf,
        from: AppBridges,
        to: DawBridgeDirs,
    }

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A runtime, and an app that bridges two CLAPs, a VST2 and a VST3.
    fn fixture(name: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!("merlin-daw-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let runtime = root.join("runtime");
        for f in ["clap", "vst3", "vst2"] {
            let file = format!("wine-1/yabridge/libyabridge-chainloader-{f}.so");
            write(&runtime.join(file), "ELF");
        }
        write(&runtime.join("wine-1/yabridge/yabridge-host.exe"), "host");
        write(&runtime.join("wine-1/wine/bin/wine"), "wine");
        symlink("wine-1", runtime.join(CURRENT_LINK)).unwrap();
        let from = AppBridges {
            clap: root.join("app/clap"),
            vst3: root.join("app/vst3"),
            vst2: root.join("app/vst2"),
        };
        let bridge = |so: PathBuf, win: PathBuf, plugin: &str| {
            write(&so, "copy");
            let real = root.join("windows").join(plugin);
            write(&real, plugin);
            std::fs::create_dir_all(win.parent().unwrap()).unwrap();
            symlink(real, win).unwrap();
        };
        for n in ["Surge XT", "u-he/Diva"] {
            bridge(
                from.clap.join(format!("{n}.clap")),
                from.clap.join(format!("{n}.clap-win")),
                &format!("{n}.clap"),
            );
        }
        bridge(
            from.vst2.join("Plugins/Kontakt.so"),
            from.vst2.join("Plugins/Kontakt.dll"),
            "Kontakt.dll",
        );
        let contents = from.vst3.join("Tyrell.vst3/Contents");
        bridge(
            contents.join("x86_64-linux/Tyrell.so"),
            contents.join("x86_64-win/Tyrell.vst3"),
            "Tyrell.vst3",
        );
        let to = DawBridgeDirs::below(&root.join("home"));
        Fixture {
            root,
            runtime,
            from,
            to,
        }
    }

    impl Fixture {
        fn publish(&self, skip: &dyn Fn(&Path) -> bool) -> Published {
            publish(&self.runtime, &self.from, &self.to, skip).unwrap()
        }

        fn store_files(&self) -> usize {
            std::fs::read_dir(self.runtime.join("daw/yabridge"))
                .unwrap()
                .flatten()
                .filter(|e| is_own_chainloader(&e.file_name().to_string_lossy()))
                .count()
        }
    }

    #[test]
    fn every_plugin_is_a_library_of_its_own_beside_a_whole_runtime() {
        let f = fixture("own");
        let done = f.publish(&|_| false);
        assert_eq!((done.plugins, done.new, done.removed), (4, 4, 0));
        let bridges = [
            f.to.clap.join("app/Surge XT.clap"),
            f.to.clap.join("app/u-he/Diva.clap"),
            f.to.vst2.join("app/Plugins/Kontakt.so"),
            f.to.vst3
                .join("app/Tyrell.vst3/Contents/x86_64-linux/Tyrell.so"),
        ];
        // What the dynamic loader tells libraries apart by.
        let ids: HashSet<(u64, u64)> = bridges
            .iter()
            .map(|b| std::fs::metadata(b).map(|m| (m.dev(), m.ino())).unwrap())
            .collect();
        assert_eq!(ids.len(), bridges.len());
        for b in &bridges {
            // What a bridge looks for next to its real file (vendor/yabridge/PATCHES.md).
            let real = std::fs::canonicalize(b).unwrap();
            let dir = real.parent().unwrap();
            assert!(dir.join("yabridge-host.exe").exists());
            assert!(dir.parent().unwrap().join("wine/bin/wine").exists());
        }
        assert!(f.to.clap.join("app/Surge XT.clap-win").exists());
        assert!(f.to.vst2.join("app/Plugins/Kontakt.dll").exists());
        let win = "app/Tyrell.vst3/Contents/x86_64-win/Tyrell.vst3";
        assert!(f.to.vst3.join(win).exists());

        assert_eq!(f.publish(&|_| false).new, 0, "nothing to do the next time");
    }

    #[test]
    fn unwanted_plugins_go_and_the_users_own_files_stay() {
        let f = fixture("skip");
        f.publish(&|_| false);
        let mine = f.to.clap.join("app/u-he/Mine.clap");
        write(&mine, "native");
        let diva = f.from.clap.join("u-he/Diva.clap");
        let tyrell = f.from.vst3.join("Tyrell.vst3");
        let done = f.publish(&|p| p == diva || p == tyrell);
        assert_eq!((done.plugins, done.removed), (2, 2));
        assert!(!f.to.clap.join("app/u-he/Diva.clap").is_symlink());
        assert!(!f.to.vst3.join("app/Tyrell.vst3").exists());
        assert!(mine.exists());
        assert_eq!(f.store_files(), 2, "their chainloaders go too");

        assert!(
            unpublish(&f.runtime, &f.to).is_err(),
            "it says what is left"
        );
        std::fs::remove_file(&mine).unwrap();
        unpublish(&f.runtime, &f.to).unwrap();
        assert!(!f.to.clap.join("app").exists() && !f.to.vst2.join("app").exists());
        assert_eq!(f.store_files(), 0);
    }

    #[test]
    fn a_plugin_on_a_disk_that_is_away_keeps_its_bridge() {
        let f = fixture("away");
        f.publish(&|_| false);
        std::fs::rename(f.root.join("windows"), f.root.join("unmounted")).unwrap();
        let done = f.publish(&|_| true);
        assert_eq!((done.plugins, done.removed), (4, 0));
    }

    #[test]
    fn a_runtime_update_reaches_the_bridges() {
        let f = fixture("update");
        f.publish(&|_| false);
        std::fs::rename(f.runtime.join("wine-1"), f.runtime.join("wine-2")).unwrap();
        std::fs::remove_file(f.runtime.join(CURRENT_LINK)).unwrap();
        symlink("wine-2", f.runtime.join(CURRENT_LINK)).unwrap();
        // Before any publish: the store follows `current`.
        let host = f.runtime.join("daw/yabridge/yabridge-host.exe");
        assert_eq!(std::fs::read_to_string(host).unwrap(), "host");
        let loader = "wine-2/yabridge/libyabridge-chainloader-clap.so";
        write(&f.runtime.join(loader), "ELF newer");
        assert_eq!(f.publish(&|_| false).new, 2, "new chainloaders are copied");
        let bridge = f.to.clap.join("app/Surge XT.clap");
        assert_eq!(std::fs::read_to_string(bridge).unwrap(), "ELF newer");
    }

    #[test]
    fn a_plugin_the_command_line_tool_bridges_is_not_listed_twice() {
        let f = fixture("twice");
        let theirs = f.to.clap.join("wine-prefix/Surge XT.clap-win");
        std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
        symlink(f.root.join("windows/Surge XT.clap"), &theirs).unwrap();
        assert_eq!(f.publish(&|_| false).plugins, 3);
        assert!(!f.to.clap.join("app/Surge XT.clap").is_symlink());
        assert!(theirs.exists());
    }
}
