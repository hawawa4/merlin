//! The built plugin file, loaded the way a host loads it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use merlin_hosting::clap::ClapLibrary;
use merlin_hosting::{HostEvent, Io, MidiEvent, PluginHandle, PluginProcessor, Waker};

struct Quiet;
impl Waker for Quiet {
    fn wake(&self, _: HostEvent) {}
}

/// Cargo builds the library before this test but does not say where: beside the test program, or
/// (newer versions) in a folder beside the test's, one per build. The newest is this one.
fn plugin_file() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let name = "libmerlin_clap.so";
    let here = exe.parent().unwrap();
    let builds = here.ancestors().nth(2).unwrap();
    let mut found: Vec<PathBuf> = vec![here.join(name)];
    found.extend(
        std::fs::read_dir(builds)
            .into_iter()
            .flatten()
            .flatten()
            .map(|d| d.path().join("out").join(name)),
    );
    found
        .into_iter()
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .max()
        .unwrap_or_else(|| panic!("no {name} near {}", exe.display()))
        .1
}

fn open(lib: &ClapLibrary) -> Box<dyn PluginHandle> {
    let info = &lib.plugins().unwrap()[0];
    Box::new(lib.create(&info.id, Arc::new(Quiet)).unwrap())
}

fn block(p: &mut dyn PluginProcessor, events: &[MidiEvent]) -> f32 {
    let (mut l, mut r) = ([0.0; 512], [0.0; 512]);
    p.process(
        &mut Io {
            input: None,
            out_l: &mut l,
            out_r: &mut r,
        },
        events,
    );
    l.iter().chain(&r).fold(0.0, |m, x| m.max(x.abs()))
}

/// The state of an instance that plays the oscillator in `dir`, at `level`.
fn state(dir: &Path, name: &str, level: f32) -> Vec<u8> {
    let sfz = dir.join(format!("{name}.sfz"));
    // sfizz's own oscillator: no sample file needed.
    std::fs::write(&sfz, "<region> sample=*saw lokey=0 hikey=127\n").unwrap();
    serde_json::to_vec(&serde_json::json!({
        "merlin_sampler": 1,
        "instrument": { "path": sfz, "id": format!("{name}.sfz"), "name": name, "format": "sfz" },
        "knobs": { "level": level },
    }))
    .unwrap()
}

/// Plays until something is heard (files are read in the background); its peak.
fn wait_for_sound(p: &mut dyn PluginProcessor) -> f32 {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        block(p, &[MidiEvent::note_on(0, 0, 60, 100)]);
        let peak = (0..8).map(|_| block(p, &[])).fold(0.0, f32::max);
        block(p, &[MidiEvent::note_off(0, 0, 60)]);
        if peak > 0.0 || Instant::now() > until {
            return peak;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_host_finds_it_plays_it_and_saves_it() {
    let dir = std::env::temp_dir().join(format!("merlin-clap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let lib = ClapLibrary::load(&plugin_file()).unwrap();
    let info = lib.plugins().unwrap().remove(0);
    assert_eq!(
        (info.id.as_str(), info.name.as_str()),
        ("org.hawawa.merlin", "Merlin"),
        "projects find it by this id"
    );
    assert!(info.is_instrument());
    assert_ne!(info.version, "0.0.0");

    // Two instances, different instruments, in one process.
    let (mut a, mut b) = (open(&lib), open(&lib));
    let params = a.params();
    assert_eq!(params.len(), 7);
    assert_eq!((params[0].name.as_str(), params[0].id), ("Level", 0));
    assert!(params.iter().all(|p| p.automatable));
    let mut pa = a.activate(48_000.0, 512).unwrap();
    assert_eq!(
        block(&mut *pa, &[MidiEvent::note_on(0, 0, 60, 100)]),
        0.0,
        "empty, silent"
    );
    a.load_state(&state(&dir, "one", 1.0)).unwrap();
    b.load_state(&state(&dir, "two", 0.25)).unwrap();
    let mut pb = b.activate(48_000.0, 512).unwrap();
    let (loud, soft) = (wait_for_sound(&mut *pa), wait_for_sound(&mut *pb));
    assert!(loud > 0.01);
    assert!((soft / loud - 0.25).abs() < 0.03, "{soft} / {loud}");

    // Automation, and what the project then saves.
    a.set_param(0, 0.5);
    block(&mut *pa, &[]);
    assert_eq!(a.param_value(0), Some(0.5));
    let saved = String::from_utf8(a.save_state().unwrap()).unwrap();
    assert!(
        saved.contains("one.sfz") && saved.contains("\"level\":0.5"),
        "{saved}"
    );
    assert!(a.load_state(b"rubbish").is_err());
    assert_eq!(a.save_state().unwrap(), saved.into_bytes());

    // Closed in the middle of playing, and while a file is being read.
    drop(pa);
    a.deactivate();
    drop(a);
    b.load_state(&state(&dir, "three", 1.0)).unwrap();
    drop(pb);
    b.deactivate();
    drop(b);
    let mut c = open(&lib);
    c.load_state(&state(&dir, "one", 1.0)).unwrap();
    let mut pc = c.activate(44_100.0, 512).unwrap();
    assert!(wait_for_sound(&mut *pc) > 0.01);
    drop(pc);
    c.deactivate();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn it_exports_the_plugin_and_nothing_else() {
    // A symbol of ours (or sfizz's) that a host or another plugin also has could be mixed up
    // with theirs.
    let Ok(out) = std::process::Command::new("nm")
        .args(["-D", "--defined-only"])
        .arg(plugin_file())
        .output()
    else {
        println!("skipped: no nm");
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let names: Vec<&str> = text
        .lines()
        .filter_map(|l| l.split_whitespace().last())
        .collect();
    assert_eq!(names, ["clap_entry"]);
}
