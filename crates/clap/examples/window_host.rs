//! A DAW in miniature, to look at the plugin's window without one: opens it in a plain X11
//! window and runs the plugin, silently, at real-time speed.
//!
//! `window_host Merlin.clap [SECONDS] [STATE.json] [SECONDS:WIDTHxHEIGHT | SECONDS:reopen ...]`
//!
//! Prints the X11 window (for `import -window ID x.png`), what the plugin asks for, and at the
//! end its state and the loudest sample.

use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use merlin_hosting::clap::ClapLibrary;
use merlin_hosting::{EditorSize, HostEvent, Io, PluginHandle, Waker};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

struct Tell(mpsc::Sender<HostEvent>);
impl Waker for Tell {
    fn wake(&self, event: HostEvent) {
        let _ = self.0.send(event);
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let file = args.first().context("which plugin?")?;
    let seconds: f32 = args.get(1).map_or(Ok(10.0), |s| s.parse())?;
    let mut steps: Vec<(f32, &str)> = args
        .iter()
        .skip(3)
        .filter_map(|s| s.split_once(':'))
        .map(|(at, what)| Ok((at.parse()?, what)))
        .collect::<Result<_>>()?;

    let (tx, events) = mpsc::channel();
    let lib = ClapLibrary::load(Path::new(file))?;
    let id = lib.plugins()?[0].id.clone();
    let mut plugin = lib.create(&id, Arc::new(Tell(tx)))?;
    if let Some(state) = args.get(2).filter(|s| !s.is_empty()) {
        plugin.load_state(&std::fs::read(state)?)?;
    }

    let (x, screen) = x11rb::connect(None)?;
    let root = &x.setup().roots[screen];
    let window = x.generate_id()?;
    x.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root.root,
        0,
        0,
        800,
        600,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .background_pixel(0x0050_2020)
            .event_mask(EventMask::KEY_PRESS),
    )?;
    x.change_property8(
        x11rb::protocol::xproto::PropMode::REPLACE,
        window,
        x11rb::protocol::xproto::AtomEnum::WM_NAME,
        x11rb::protocol::xproto::AtomEnum::STRING,
        b"window_host",
    )?;
    let fit = |s: EditorSize| -> Result<()> {
        x.configure_window(
            window,
            &ConfigureWindowAux::new().width(s.width).height(s.height),
        )?;
        x.flush()?;
        Ok(())
    };
    let editor = plugin.editor().context("the plugin has no window")?;
    x.map_window(window)?;
    x.sync()?;
    let began = Instant::now();
    fit(editor.attach(window, 1.0)?)?;
    editor.show();
    println!("window {window} opened in {:?}", began.elapsed());

    let mut processor = plugin.activate(48_000.0, 480)?;
    let (mut l, mut r) = ([0f32; 480], [0f32; 480]);
    let mut peak = 0f32;
    let start = Instant::now();
    let mut due = start;
    while start.elapsed().as_secs_f32() < seconds {
        processor.process(
            &mut Io {
                input: None,
                out_l: &mut l,
                out_r: &mut r,
            },
            &[],
        );
        peak = l.iter().chain(&r).fold(peak, |m, x| m.max(x.abs()));
        for event in events.try_iter() {
            match event {
                HostEvent::EditorResize { width, height } => {
                    println!("the plugin asks for {width}x{height}");
                    let size = EditorSize { width, height };
                    fit(size)?;
                    if let Some(e) = plugin.editor() {
                        e.note_size(size);
                    }
                }
                HostEvent::EditorClosed => println!("the plugin closed its window"),
                _ => plugin.on_main_thread(),
            }
        }
        while let Some(event) = x.poll_for_event()? {
            if let x11rb::protocol::Event::KeyPress(k) = event {
                println!("the host got key {}", k.detail);
            }
        }
        plugin.service(Instant::now());
        steps.retain(|(at, what)| {
            if start.elapsed().as_secs_f32() < *at {
                return true;
            }
            let Some(editor) = plugin.editor() else {
                return false;
            };
            println!("{what}");
            if *what == "reopen" {
                editor.detach();
                let size = editor.attach(window, 1.0).expect("opens again");
                let _ = fit(size);
                editor.show();
            } else if let Some((w, h)) = what.split_once('x') {
                let size = editor.adjust_size(EditorSize {
                    width: w.parse().expect("a width"),
                    height: h.parse().expect("a height"),
                });
                let _ = fit(size);
                println!("resized: {}", editor.set_size(size));
            }
            false
        });
        due += Duration::from_millis(10);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    println!("{}", String::from_utf8_lossy(&plugin.save_state()?));
    println!("loudest sample {peak}");
    if let Some(e) = plugin.editor() {
        e.detach();
    }
    drop(processor);
    plugin.deactivate();
    Ok(())
}
