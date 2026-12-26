//! `merlin --plugin-window PARENT WIDTHxHEIGHT [SCALE]`: the window of the Merlin plugin in a
//! DAW (`crates/clap`). The plugin starts one process per open window, gives it the DAW's X11
//! window to draw in and a socket as standard input ([`merlin_sampler::proto`]), and closes the
//! socket to end it. The sound is all in the plugin: this only shows it and sends what the user
//! does, so a project plays with no window open and the window can never take the DAW down.

mod library;
mod view;

use std::num::NonZeroU32;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use egui::ViewportId;
use merlin_embed::EmbeddedKeys;
use merlin_sampler::proto::{self, FromWindow, ToWindow};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::x11::{EventLoopBuilderExtX11, WindowAttributesExtX11};
use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use winit::window::{Window, WindowId};

use crate::hw;
use library::Library;
use view::View;

/// The argument that makes the program a plugin's window.
pub const FLAG: &str = "--plugin-window";

/// The least room the controls need, in points. A smaller window shows them smaller.
const LEAST: egui::Vec2 = egui::vec2(940.0, 600.0);
/// The size to ask for on a display with a scale the DAW did not mention.
const SIZE: egui::Vec2 = egui::vec2(1040.0, 680.0);

struct Setup {
    parent: u32,
    size: PhysicalSize<u32>,
    /// The display's scale, if the DAW said.
    scale: Option<f64>,
}

impl Setup {
    fn parse(args: &[String]) -> Option<Self> {
        let (w, h) = args.get(1)?.split_once('x')?;
        Some(Self {
            parent: args.first()?.parse().ok()?,
            size: PhysicalSize::new(w.parse().ok()?, h.parse().ok()?),
            scale: args.get(2).and_then(|s| s.parse().ok()),
        })
    }
}

/// What reaches the main loop from the socket.
enum Event {
    Message(ToWindow),
    /// The plugin closed the window, or is gone.
    Closed,
}

/// The whole program, when it was started as a plugin's window.
pub fn run(args: &[String]) -> Result<()> {
    let setup = Setup::parse(args).context("this is started by the Merlin plugin")?;
    let socket = take_socket()?;
    let event_loop = EventLoop::<Event>::with_user_event().with_x11().build()?;
    let proxy = event_loop.create_proxy();
    let mut incoming = socket.try_clone()?;
    std::thread::spawn(move || {
        while let Ok(Some((message, _))) = proto::read_message::<ToWindow>(&mut incoming) {
            if proxy.send_event(Event::Message(message)).is_err() {
                return;
            }
        }
        let _ = proxy.send_event(Event::Closed);
    });
    let mut app = App {
        setup,
        socket,
        run: None,
        failed: None,
    };
    event_loop.run_app(&mut app)?;
    match app.failed {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The socket the plugin passed as standard input, moved to where the programs we start (file
/// dialogs) do not inherit it.
fn take_socket() -> Result<UnixStream> {
    let stdin = std::io::stdin();
    let socket = UnixStream::from(stdin.as_fd().try_clone_to_owned()?);
    let null = std::fs::File::open("/dev/null")?;
    // SAFETY: both are open descriptors; nothing else in this new process uses standard input.
    if unsafe { libc::dup2(null.as_raw_fd(), 0) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(socket)
}

struct App {
    setup: Setup,
    socket: UnixStream,
    run: Option<Running>,
    failed: Option<anyhow::Error>,
}

struct Running {
    window: Arc<Window>,
    egui: egui_winit::State,
    painter: egui_wgpu::winit::Painter,
    keys: Option<EmbeddedKeys>,
    socket: UnixStream,
    scale: Option<f64>,
    view: View,
    library: Library,
    repaint_at: Option<Instant>,
    last_frame: Instant,
    requested: bool,
    /// When to look at the settings file and the running scan again.
    look_at: Instant,
    script: Vec<(Duration, view::Step)>,
    started: Instant,
    quit: bool,
}

/// The shortest time between two frames, as in the app.
const FRAME_MIN: Duration = Duration::from_micros(16_667);
/// How often other processes' changes to the settings are looked for.
const LOOK: Duration = Duration::from_millis(1000);
const LOOK_SCANNING: Duration = Duration::from_millis(100);

impl Running {
    fn start(event_loop: &ActiveEventLoop, setup: &Setup, socket: UnixStream) -> Result<Self> {
        let window = Arc::new(
            event_loop.create_window(
                Window::default_attributes()
                    .with_title("Merlin")
                    .with_name("merlin", "merlin")
                    .with_embed_parent_window(setup.parent)
                    .with_position(PhysicalPosition::new(0, 0))
                    .with_inner_size(setup.size),
            )?,
        );
        let xid = crate::x11_window_id(&window)?;
        let keys = match event_loop.display_handle().map(|d| d.as_raw()) {
            Ok(RawDisplayHandle::Xlib(d)) => d.display.and_then(|display| {
                // SAFETY: the display is the event loop's, which outlives the window; this is
                // its thread.
                unsafe { EmbeddedKeys::new(display.as_ptr(), xid) }
                    .inspect_err(|e| eprintln!("the DAW may miss keys: {e:#}"))
                    .ok()
            }),
            _ => None,
        };
        let ctx = egui::Context::default();
        hw::apply_style(&ctx);
        let config = egui_wgpu::WgpuConfiguration {
            wgpu_setup: egui_wgpu::WgpuSetup::from_display_handle(
                event_loop.owned_display_handle(),
            ),
            ..Default::default()
        };
        let mut painter = pollster::block_on(egui_wgpu::winit::Painter::new(
            ctx.clone(),
            config,
            false,
            Default::default(),
        ));
        pollster::block_on(painter.set_window(ViewportId::ROOT, Some(window.clone())))?;
        let egui = egui_winit::State::new(
            ctx,
            ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            painter.max_texture_side(),
        );
        let mut run = Self {
            window,
            egui,
            painter,
            keys,
            socket,
            scale: setup.scale,
            view: View::new(),
            library: Library::open(),
            repaint_at: None,
            last_frame: Instant::now() - FRAME_MIN,
            requested: false,
            look_at: Instant::now(),
            script: view::parse_script(),
            started: Instant::now(),
            quit: false,
        };
        let display = run.window.scale_factor();
        if setup.scale.is_none() && display > 1.05 {
            let want = |v: f32| (f64::from(v) * display).round() as u32;
            if setup.size.width < want(SIZE.x) {
                run.send(&FromWindow::WantSize {
                    width: want(SIZE.x),
                    height: want(SIZE.y),
                });
            }
        }
        run.fit(run.window.inner_size());
        run.redraw();
        Ok(run)
    }

    /// Draws at the display's scale, or smaller if that does not fit.
    fn fit(&self, size: PhysicalSize<u32>) {
        let scale = self.scale.unwrap_or_else(|| self.window.scale_factor()) as f32;
        let room = (size.width as f32 / LEAST.x).min(size.height as f32 / LEAST.y);
        self.egui
            .egui_ctx()
            .set_pixels_per_point(scale.min(room).max(0.4));
    }

    fn send(&mut self, message: &FromWindow) {
        if let Err(e) = proto::write_message(&mut self.socket, message, &[]) {
            eprintln!("the plugin does not listen: {e:#}");
            self.quit = true;
        }
    }

    fn ask_redraw(&mut self) {
        if self.requested {
            return;
        }
        let earliest = self.last_frame + FRAME_MIN;
        if Instant::now() >= earliest {
            self.requested = true;
            self.window.request_redraw();
        } else {
            self.repaint_at = Some(self.repaint_at.map_or(earliest, |t| t.min(earliest)));
        }
    }

    fn redraw(&mut self) {
        self.requested = false;
        self.last_frame = Instant::now();
        let raw = self.egui.take_egui_input(&self.window);
        let ctx = self.egui.egui_ctx().clone();
        let mut out = Vec::new();
        let drawn = ctx.run_ui(raw, |ui| self.view.draw(ui, &mut self.library, &mut out));
        self.egui
            .handle_platform_output(&self.window, drawn.platform_output);
        let prims = ctx.tessellate(drawn.shapes, drawn.pixels_per_point);
        let mut textures = drawn.textures_delta;
        self.painter.paint_and_update_textures(
            ViewportId::ROOT,
            drawn.pixels_per_point,
            [0.08, 0.08, 0.09, 1.0],
            &prims,
            &mut textures,
            Vec::new(),
            &self.window,
        );
        for message in &out {
            self.send(message);
        }
        let typing = ctx.egui_wants_keyboard_input();
        if let Some(keys) = &mut self.keys
            && let Err(e) = keys.set(typing)
        {
            eprintln!("could not move the keyboard focus: {e:#}");
        }
        let delay = drawn
            .viewport_output
            .get(&ViewportId::ROOT)
            .map_or(Duration::MAX, |v| v.repaint_delay);
        self.repaint_at = Instant::now().checked_add(delay);
        if delay.is_zero() {
            self.ask_redraw();
        }
    }

    fn message(&mut self, message: ToWindow) {
        match message {
            ToWindow::Size { width, height } => {
                let _ = self
                    .window
                    .request_inner_size(PhysicalSize::new(width, height));
            }
            ToWindow::Scale(scale) => {
                self.scale = Some(scale);
                self.fit(self.window.inner_size());
            }
            ToWindow::Visible(on) => self.window.set_visible(on),
            other => {
                if let ToWindow::Instrument { choice, .. } = &other {
                    self.library.playing = choice.clone();
                }
                self.view.hear(other);
            }
        }
        self.ask_redraw();
    }

    fn run_script(&mut self) {
        while let Some((at, _)) = self.script.first()
            && self.started.elapsed() >= *at
        {
            let (_, step) = self.script.remove(0);
            let mut out = Vec::new();
            self.view.step(step, &mut self.library, &mut out);
            for message in &out {
                self.send(message);
            }
            self.ask_redraw();
        }
    }
}

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.run.is_some() {
            return;
        }
        let started = self
            .socket
            .try_clone()
            .map_err(|e| anyhow!(e))
            .and_then(|s| Running::start(event_loop, &self.setup, s));
        match started {
            Ok(run) => self.run = Some(run),
            Err(e) => {
                self.failed = Some(e);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Event) {
        match (event, &mut self.run) {
            (Event::Message(m), Some(run)) => run.message(m),
            (Event::Message(_), None) => {}
            (Event::Closed, _) => {
                self.run = None;
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(run) = self.run.as_mut() else { return };
        let response = run.egui.on_window_event(&run.window, &event);
        match event {
            // The DAW destroyed the window around ours.
            WindowEvent::Destroyed | WindowEvent::CloseRequested => {
                self.run = None;
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let (Some(w), Some(h)) =
                    (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
                {
                    run.painter.on_window_resized(ViewportId::ROOT, w, h);
                    run.fit(size);
                }
                run.ask_redraw();
            }
            WindowEvent::RedrawRequested => run.redraw(),
            _ if response.repaint => run.ask_redraw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(run) = self.run.as_mut() else { return };
        run.run_script();
        let now = Instant::now();
        if now >= run.look_at {
            let refreshed = run.library.refresh();
            if run.library.poll() || refreshed {
                run.ask_redraw();
            }
            run.look_at = now
                + if run.library.scanning() {
                    LOOK_SCANNING
                } else {
                    LOOK
                };
        }
        if run.repaint_at.is_some_and(|t| t <= now) {
            run.repaint_at = None;
            run.ask_redraw();
        }
        if run.quit {
            self.run = None;
            event_loop.exit();
            return;
        }
        let script = run.script.first().map(|(at, _)| run.started + *at);
        let next = [Some(run.look_at), run.repaint_at, script]
            .into_iter()
            .flatten()
            .min();
        event_loop.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plugins_arguments_are_understood() {
        let args = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let s = Setup::parse(&args("77 900x600 1.5")).unwrap();
        assert_eq!((s.parent, s.size.width, s.size.height), (77, 900, 600));
        assert_eq!(s.scale, Some(1.5));
        assert_eq!(Setup::parse(&args("77 900x600")).unwrap().scale, None);
        assert!(Setup::parse(&args("77")).is_none());
        assert!(Setup::parse(&[]).is_none());
    }
}
