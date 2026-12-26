//! The Merlin plugin for DAWs (`crates/clap`, `Merlin.clap`) as this app sees it. The .deb puts it
//! where every DAW looks; the tarball and the AppImage carry it beside the app, and the user
//! installs it from Settings, a copy in `~/.clap` that follows the app's updates.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::Session;
use crate::paths;

/// The plugin's id, to leave it out of our own browser: Merlin in Merlin is only confusing.
pub const ID: &str = "org.hawawa.merlin";

const FILE: &str = "Merlin.clap";

/// How the plugin stands on this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Installed with the system package.
    System,
    /// Our copy is in the user's plugin folder.
    Installed,
    /// This app has it to install.
    Available,
    /// It did not come with this app.
    Missing,
}

struct Places {
    system: PathBuf,
    own: PathBuf,
    /// Where the plugin reads which program draws its window.
    recorded: PathBuf,
    /// The running program, and how to start it again.
    exe: PathBuf,
    app: PathBuf,
}

impl Places {
    fn of_this_app() -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        // The program inside an AppImage is gone when the app is closed; the image is not.
        let image = std::env::var_os("APPIMAGE").filter(|a| !a.is_empty());
        Some(Self {
            system: Path::new("/usr/lib/clap").join(FILE),
            own: PathBuf::from(std::env::var_os("HOME")?)
                .join(".clap")
                .join(FILE),
            recorded: paths::data_dir().join(merlin_sampler::RECORDED_APP),
            app: image.map_or_else(|| exe.clone(), PathBuf::from),
            exe,
        })
    }

    /// The plugin that came with the app.
    fn carried(&self) -> Option<PathBuf> {
        Some(self.exe.parent()?.join(FILE)).filter(|p| p.is_file())
    }

    /// The one a developer just built.
    fn built(&self) -> Option<PathBuf> {
        Some(self.exe.parent()?.join("libmerlin_clap.so")).filter(|p| p.is_file())
    }

    fn standing(&self) -> Standing {
        if self.system.is_file() {
            Standing::System
        } else if self.own.is_file() {
            Standing::Installed
        } else if self.carried().or_else(|| self.built()).is_some() {
            Standing::Available
        } else {
            Standing::Missing
        }
    }

    fn install(&self, from: &Path) -> Result<()> {
        let app = self.app.to_str().context("the app's path is not text")?;
        replace(&self.own, |new| std::fs::copy(from, new).map(drop))?;
        replace(&self.recorded, |new| std::fs::write(new, app))
    }

    fn remove(&self) -> Result<()> {
        for file in [&self.own, &self.recorded] {
            match std::fs::remove_file(file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("cannot remove {}", file.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Brings the user's copy in line with the app, if they have one.
    fn refresh(&self) -> Result<()> {
        if !self.own.is_file() {
            return Ok(());
        }
        if self.system.is_file() && self.exe.starts_with("/usr") {
            // They changed to the package: two of it would be in every DAW's list.
            return self.remove();
        }
        let Some(from) = self.carried() else {
            return Ok(());
        };
        let recorded = std::fs::read_to_string(&self.recorded).unwrap_or_default();
        if Path::new(recorded.trim()) == self.app && same(&from, &self.own)? {
            return Ok(());
        }
        self.install(&from)
    }
}

/// Writes a file beside `to` and puts it in its place: a DAW that runs the old one keeps that.
fn replace(to: &Path, write: impl Fn(&Path) -> std::io::Result<()>) -> Result<()> {
    let dir = to.parent().context("no folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let new = dir.join(format!(".merlin-new-{}", std::process::id()));
    write(&new)
        .and_then(|()| std::fs::rename(&new, to))
        .inspect_err(|_| drop(std::fs::remove_file(&new)))
        .with_context(|| format!("cannot write {}", to.display()))
}

/// Do two files hold the same?
fn same(a: &Path, b: &Path) -> std::io::Result<bool> {
    let (mut a, mut b) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let length = a.metadata()?.len();
    if length != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut x, mut y) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    let mut left = length as usize;
    while left > 0 {
        let n = left.min(x.len());
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
        left -= n;
    }
    Ok(true)
}

/// After an update of the app, updates the copy in `~/.clap` too.
pub fn refresh_in_background() {
    let _ = std::thread::Builder::new()
        .name("daw-plugin".into())
        .spawn(|| {
            if let Some(Err(e)) = Places::of_this_app().map(|p| p.refresh()) {
                eprintln!("the Merlin plugin for DAWs could not be updated: {e:#}");
            }
        });
}

/// How the plugin stands: a few looks at the disk, so not for every frame.
pub fn standing() -> Standing {
    Places::of_this_app().map_or(Standing::Missing, |p| p.standing())
}

impl Session {
    /// Installs the Merlin plugin for DAWs, or removes it again.
    pub fn install_daw_plugin(&mut self, on: bool) {
        let done = Places::of_this_app()
            .context("no home folder")
            .and_then(|p| {
                if !on {
                    return p.remove();
                }
                let from = p.carried().or_else(|| p.built());
                p.install(&from.context("this copy of Merlin came without it")?)
            });
        self.say(match done {
            Ok(()) if on => "Merlin is in ~/.clap: rescan plugins in your DAW".into(),
            Ok(()) => "The Merlin plugin is removed from ~/.clap".into(),
            Err(e) => format!("The Merlin plugin: {e:#}"),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_users_copy_follows_the_app() {
        let root = std::env::temp_dir().join(format!("merlin-daw-plugin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let at = |s: &str| root.join(s);
        std::fs::create_dir_all(at("app")).unwrap();
        let mut p = Places {
            system: at("usr/lib/clap/Merlin.clap"),
            own: at("home/.clap/Merlin.clap"),
            recorded: at("data/app-path"),
            exe: at("app/merlin"),
            app: at("app/merlin"),
        };
        let read = |f: &Path| std::fs::read_to_string(f).unwrap();
        assert_eq!(p.standing(), Standing::Missing);
        std::fs::write(at("app/Merlin.clap"), "one").unwrap();
        assert_eq!(p.standing(), Standing::Available);
        p.refresh().unwrap();
        assert_eq!(p.standing(), Standing::Available, "only when asked for");

        p.install(&p.carried().unwrap()).unwrap();
        assert_eq!(p.standing(), Standing::Installed);
        assert_eq!(read(&p.own), "one");
        assert_eq!(Path::new(&read(&p.recorded)), p.app);

        // The app is updated, then moved.
        std::fs::write(at("app/Merlin.clap"), "two").unwrap();
        p.refresh().unwrap();
        assert_eq!(read(&p.own), "two");
        p.app = at("elsewhere/Merlin.AppImage");
        p.refresh().unwrap();
        assert_eq!(Path::new(&read(&p.recorded)), p.app);
        assert_eq!(std::fs::read_dir(at("home/.clap")).unwrap().count(), 1);

        p.remove().unwrap();
        p.remove().unwrap();
        assert_eq!(p.standing(), Standing::Available);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn it_is_the_plugin_we_leave_out() {
        let source = include_str!("../../../crates/clap/src/lib.rs");
        assert!(source.contains(&format!("const ID: &str = \"{ID}\";")));
    }
}
