//! "Merlin", the CLAP instrument: play SoundFonts and SFZ instruments from Merlin's library in
//! any host. This crate is only the CLAP side; the instrument is `merlin-sampler`, and its window
//! is drawn by the `merlin` program (`app/src/plugin_window`).

use std::cell::{Cell, RefCell};
use std::ffi::CStr;
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use clack_extensions::audio_ports::{
    AudioPortFlags, AudioPortInfo, AudioPortInfoWriter, AudioPortType, PluginAudioPorts,
    PluginAudioPortsImpl,
};
use clack_extensions::gui::{
    GuiApiType, GuiConfiguration, GuiResizeHints, GuiSize, HostGui, PluginGui, PluginGuiImpl,
    Window as HostWindow,
};
use clack_extensions::note_ports::{
    NoteDialect, NoteDialects, NotePortInfo, NotePortInfoWriter, PluginNotePorts,
    PluginNotePortsImpl,
};
use clack_extensions::params::{
    HostParams, ParamDisplayWriter, ParamInfo, ParamInfoFlags, ParamInfoWriter, ParamRescanFlags,
    PluginAudioProcessorParams, PluginMainThreadParams, PluginParams,
};
use clack_extensions::render::{PluginRender, PluginRenderImpl, RenderMode};
use clack_extensions::state::{HostState, PluginState, PluginStateImpl};
use clack_plugin::events::event_types::{
    ParamGestureBeginEvent, ParamGestureEndEvent, ParamValueEvent,
};
use clack_plugin::events::spaces::CoreEventSpace;
use clack_plugin::events::{Match, Pckn, UnknownEvent};
use clack_plugin::prelude::*;
use clack_plugin::stream::{InputStream, OutputStream};
use merlin_sampler::{
    COUNT, Change, Event, FIELDS, Host, Player, Sampler, Window, default_value, parse, text,
};

/// Never change it: projects find the plugin by it.
const ID: &str = "org.hawawa.merlin";

/// The window's size at scale 1, and the smallest it is any use at.
const WINDOW: (u32, u32) = (1040, 680);
const SMALLEST: (u32, u32) = (640, 420);

pub struct Merlin;

impl Plugin for Merlin {
    type AudioProcessor<'a> = Audible<'a>;
    type Shared<'a> = Shared;
    type MainThread<'a> = MainThread<'a>;

    fn declare_extensions(builder: &mut PluginExtensions<Self>, _: Option<&Shared>) {
        builder
            .register::<PluginAudioPorts>()
            .register::<PluginNotePorts>()
            .register::<PluginParams>()
            .register::<PluginState>()
            .register::<PluginRender>()
            .register::<PluginGui>();
    }
}

impl DefaultPluginFactory for Merlin {
    fn get_descriptor() -> PluginDescriptor {
        use clack_plugin::plugin::features::{INSTRUMENT, SAMPLER, STEREO};
        PluginDescriptor::new(ID, "Merlin")
            .with_vendor("Merlin")
            .with_version(env!("MERLIN_VERSION"))
            .with_description("Plays SoundFonts and SFZ instruments from your Merlin library")
            .with_features([INSTRUMENT, SAMPLER, STEREO])
    }

    fn new_shared(host: HostSharedHandle<'_>) -> Result<Shared, PluginError> {
        let link = Arc::new(Link::new(host));
        let sampler = Sampler::new(link.clone()).map_err(|_| PluginError::Message("no thread"))?;
        Ok(Shared { sampler, link })
    }

    fn new_main_thread<'a>(
        host: HostMainThreadHandle<'a>,
        shared: &'a Shared,
    ) -> Result<MainThread<'a>, PluginError> {
        Ok(MainThread {
            host,
            shared,
            window: RefCell::new(None),
            parent: Cell::new(None),
            scale: Cell::new(None),
            size: Cell::new(None),
        })
    }
}

/// The way from the instance's own threads to the host, for as long as the instance exists.
struct Link {
    /// Taken away when the instance goes: a thread that outlives it (one reading a big file)
    /// must not call a host that has forgotten the plugin.
    host: Mutex<Option<HostSharedHandle<'static>>>,
    params: Option<HostParams>,
    gui: Option<HostGui>,
    /// The project changed; the host is told on its main thread.
    dirty: AtomicBool,
}

impl Link {
    fn new(host: HostSharedHandle<'_>) -> Self {
        let (params, gui) = (host.get_extension(), host.get_extension());
        // SAFETY: only the lifetime changes. The handle is a pointer that is valid until the
        // plugin is destroyed, and `Shared`'s drop takes it away before that.
        let host =
            unsafe { std::mem::transmute::<HostSharedHandle<'_>, HostSharedHandle<'static>>(host) };
        Self {
            host: Mutex::new(Some(host)),
            params,
            gui,
            dirty: AtomicBool::new(false),
        }
    }

    fn with(&self, f: impl FnOnce(&HostSharedHandle<'static>)) {
        if let Some(host) = &*self.host.lock().unwrap_or_else(|e| e.into_inner()) {
            f(host);
        }
    }
}

impl Host for Link {
    fn params_changed(&self) {
        self.with(|host| {
            if let Some(p) = &self.params {
                p.request_flush(host);
            }
            self.dirty.store(true, Ordering::Relaxed);
            host.request_callback();
        });
    }

    fn wake_audio(&self) {
        self.with(HostSharedHandle::request_process);
    }

    fn state_changed(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.with(HostSharedHandle::request_callback);
    }
}

pub struct Shared {
    sampler: Arc<Sampler>,
    link: Arc<Link>,
}

impl PluginShared<'_> for Shared {}

impl Drop for Shared {
    fn drop(&mut self) {
        *self.link.host.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

pub struct MainThread<'a> {
    host: HostMainThreadHandle<'a>,
    shared: &'a Shared,
    window: RefCell<Option<Window>>,
    parent: Cell<Option<u32>>,
    /// What the host said the display's scale is.
    scale: Cell<Option<f64>>,
    /// The window's size in pixels, once anything decided it.
    size: Cell<Option<(u32, u32)>>,
}

impl<'a> PluginMainThread<'a, Shared> for MainThread<'a> {
    fn on_main_thread(&self) {
        if self.shared.link.dirty.swap(false, Ordering::Relaxed)
            && let Some(state) = self.host.get_extension::<HostState>()
        {
            state.mark_dirty(&self.host);
        }
    }
}

impl MainThread<'_> {
    fn window_size(&self) -> (u32, u32) {
        let scale = self.scale.get().unwrap_or(1.0);
        let scaled = |v: u32| (f64::from(v) * scale).round() as u32;
        self.size
            .get()
            .or_else(|| self.shared.sampler.window_size())
            .unwrap_or((scaled(WINDOW.0), scaled(WINDOW.1)))
    }

    fn set_window_size(&self, size: (u32, u32)) {
        self.size.set(Some(size));
        self.shared.sampler.set_window_size(size.0, size.1);
        if let Some(w) = &*self.window.borrow() {
            w.resize(size.0, size.1);
        }
    }
}

// --- Sound ---

pub struct Audible<'a> {
    player: Player,
    shared: &'a Shared,
}

impl<'a> PluginAudioProcessor<'a, Shared, MainThread<'a>> for Audible<'a> {
    fn activate(
        _host: HostAudioProcessorHandle<'a>,
        _main: &MainThread<'a>,
        shared: &'a Shared,
        config: PluginAudioConfiguration,
    ) -> Result<Self, PluginError> {
        Ok(Self {
            player: shared.sampler.activate(config.sample_rate),
            shared,
        })
    }

    fn deactivate(self, _main: &MainThread<'a>) {
        let Self { player, shared } = self;
        drop(player);
        shared.sampler.deactivate();
    }

    fn reset(&mut self) {
        self.player.reset();
    }

    fn process(
        &mut self,
        _process: Process,
        mut audio: Audio,
        events: Events,
    ) -> Result<ProcessStatus, PluginError> {
        tell_host(&self.shared.sampler, events.output);
        let Some(mut port) = audio.output_port(0) else {
            return Ok(ProcessStatus::Sleep);
        };
        let Some(mut channels) = port.channels()?.into_f32() else {
            return Err(PluginError::Message("the host sent 64-bit buffers"));
        };
        let (mut left, mut right) = channels.split_at_mut(1);
        let (Some(left), Some(right)) = (left.channel_mut(0), right.channel_mut(0)) else {
            return Err(PluginError::Message("the output is not stereo"));
        };
        let active = self
            .player
            .process(left, right, events.input.iter().filter_map(translate));
        Ok(if active {
            ProcessStatus::Continue
        } else {
            ProcessStatus::Sleep
        })
    }
}

/// A host's event as the instrument understands it.
fn translate(event: &UnknownEvent) -> Option<Event> {
    let time = event.header().time();
    let key = |p: Pckn| match p.key {
        Match::Specific(k) => u8::try_from(k).ok().filter(|k| *k < 128),
        Match::All => None,
    };
    let midi = |data| Some(Event::Midi { time, data });
    match event.as_core_event()? {
        CoreEventSpace::NoteOn(e) => {
            // A note of velocity 0 is a note; in MIDI it would be its end.
            let velocity = (e.velocity() * 127.0).round().clamp(1.0, 127.0) as u8;
            midi([0x90, key(e.pckn())?, velocity])
        }
        CoreEventSpace::NoteOff(e) => match key(e.pckn()) {
            Some(k) => midi([
                0x80,
                k,
                (e.velocity() * 127.0).round().clamp(0.0, 127.0) as u8,
            ]),
            None => midi([0xB0, 123, 0]),
        },
        CoreEventSpace::NoteChoke(e) => match key(e.pckn()) {
            Some(k) => midi([0x80, k, 127]),
            None => midi([0xB0, 120, 0]),
        },
        CoreEventSpace::Midi(e) => midi(e.data()),
        CoreEventSpace::ParamValue(e) => Some(Event::Param {
            time,
            index: e.param_id()?.get() as usize,
            value: e.value() as f32,
        }),
        _ => None,
    }
}

/// Tells the host what the user did in the window.
fn tell_host(sampler: &Sampler, out: &mut OutputEvents) {
    let id = |i: usize| ClapId::new(i as u32);
    sampler.params().changes(|change| {
        let _ = match change {
            Change::Begin(i) => out.try_push(ParamGestureBeginEvent::new(0, id(i))),
            Change::Value(i, v) => {
                out.try_push(ParamValueEvent::new(0, id(i), Pckn::match_all(), v.into()))
            }
            Change::End(i) => out.try_push(ParamGestureEndEvent::new(0, id(i))),
        };
    });
}

/// Parameter events outside a block.
fn flush(sampler: &Sampler, input: &InputEvents, output: &mut OutputEvents) {
    for event in input {
        if let Some(Event::Param { index, value, .. }) = translate(event) {
            sampler.params().set(index, value);
        }
    }
    tell_host(sampler, output);
}

impl PluginAudioProcessorParams for Audible<'_> {
    fn flush(&mut self, input: &InputEvents, output: &mut OutputEvents) {
        flush(&self.shared.sampler, input, output);
    }
}

// --- What the host asks ---

impl PluginAudioPortsImpl for MainThread<'_> {
    fn count(&self, is_input: bool) -> u32 {
        u32::from(!is_input)
    }

    fn get(&self, index: u32, is_input: bool, writer: &mut AudioPortInfoWriter) {
        if index == 0 && !is_input {
            writer.set(&AudioPortInfo {
                id: ClapId::new(0),
                name: b"Main",
                channel_count: 2,
                flags: AudioPortFlags::IS_MAIN,
                port_type: Some(AudioPortType::STEREO),
                in_place_pair: None,
            });
        }
    }
}

impl PluginNotePortsImpl for MainThread<'_> {
    fn count(&self, is_input: bool) -> u32 {
        u32::from(is_input)
    }

    fn get(&self, index: u32, is_input: bool, writer: &mut NotePortInfoWriter) {
        if index == 0 && is_input {
            writer.set(&NotePortInfo {
                id: ClapId::new(0),
                name: b"Notes",
                supported_dialects: NoteDialects::CLAP | NoteDialects::MIDI,
                // SoundFonts and SFZ files are made for MIDI: pedals, wheels and program changes
                // only exist there.
                preferred_dialect: Some(NoteDialect::Midi),
            });
        }
    }
}

impl PluginRenderImpl for MainThread<'_> {
    fn has_hard_realtime_requirement(&self) -> bool {
        false
    }

    fn set(&self, mode: RenderMode) -> Result<(), PluginError> {
        self.shared.sampler.set_offline(mode == RenderMode::Offline);
        Ok(())
    }
}

impl PluginStateImpl for MainThread<'_> {
    fn save(&self, output: &mut OutputStream) -> Result<(), PluginError> {
        let state = self
            .shared
            .sampler
            .save()
            .map_err(|_| PluginError::Message("cannot write the state"))?;
        output.write_all(&state)?;
        Ok(())
    }

    fn load(&self, input: &mut InputStream) -> Result<(), PluginError> {
        let mut data = Vec::new();
        input.read_to_end(&mut data)?;
        self.shared
            .sampler
            .restore(&data)
            .map_err(|_| PluginError::Message("not a state of this plugin"))?;
        if let Some(params) = self.host.get_extension::<HostParams>() {
            params.rescan(&self.host, ParamRescanFlags::VALUES);
        }
        Ok(())
    }
}

impl PluginMainThreadParams for MainThread<'_> {
    fn count(&self) -> u32 {
        COUNT as u32
    }

    fn get_info(&self, index: u32, info: &mut ParamInfoWriter) {
        let Some(&field) = FIELDS.get(index as usize) else {
            return;
        };
        let (lo, hi) = field.range();
        let mut flags = ParamInfoFlags::IS_AUTOMATABLE;
        if field == FIELDS[COUNT - 1] {
            flags |= ParamInfoFlags::IS_STEPPED;
        }
        info.set(&ParamInfo {
            id: ClapId::new(index),
            flags,
            cookie: Default::default(),
            name: field.name().as_bytes(),
            module: b"",
            min_value: lo.into(),
            max_value: hi.into(),
            default_value: default_value(field).into(),
        });
    }

    fn get_value(&self, id: ClapId) -> Option<f64> {
        let index = id.get() as usize;
        (index < COUNT).then(|| self.shared.sampler.params().get(index).into())
    }

    fn value_to_text(
        &self,
        id: ClapId,
        value: f64,
        writer: &mut ParamDisplayWriter,
    ) -> std::fmt::Result {
        let field = FIELDS.get(id.get() as usize).ok_or(std::fmt::Error)?;
        writer.write_str(&text(*field, value as f32))
    }

    fn text_to_value(&self, id: ClapId, text: &CStr) -> Option<f64> {
        let field = FIELDS.get(id.get() as usize)?;
        parse(*field, text.to_str().ok()?).map(f64::from)
    }

    fn flush(&self, input: &InputEvents, output: &mut OutputEvents) {
        flush(&self.shared.sampler, input, output);
    }
}

// --- The window ---

impl PluginGuiImpl for MainThread<'_> {
    fn is_api_supported(&self, c: GuiConfiguration) -> bool {
        c.api_type == GuiApiType::X11 && !c.is_floating
    }

    fn get_preferred_api(&self) -> Option<GuiConfiguration<'_>> {
        Some(GuiConfiguration {
            api_type: GuiApiType::X11,
            is_floating: false,
        })
    }

    fn create(&self, c: GuiConfiguration) -> Result<(), PluginError> {
        if self.is_api_supported(c) {
            Ok(())
        } else {
            Err(PluginError::Message("only X11 windows can be embedded"))
        }
    }

    fn destroy(&self) {
        // Closes the process at the other end; see `Window`.
        self.window.replace(None);
        self.parent.set(None);
    }

    fn set_scale(&self, scale: f64) -> Result<(), PluginError> {
        if !(0.25..=8.0).contains(&scale) {
            return Err(PluginError::Message("an impossible scale"));
        }
        // An open window keeps showing what it showed, bigger or smaller.
        if let (Some(old), Some((w, h)), true) = (
            self.scale.get(),
            self.size.get(),
            self.window.borrow().is_some(),
        ) {
            let f = |v: u32| (f64::from(v) * scale / old).round() as u32;
            self.size.set(Some((f(w), f(h))));
        }
        self.scale.set(Some(scale));
        if let Some(w) = &*self.window.borrow() {
            w.set_scale(scale);
        }
        Ok(())
    }

    fn get_size(&self) -> Option<GuiSize> {
        let (width, height) = self.window_size();
        Some(GuiSize { width, height })
    }

    fn can_resize(&self) -> bool {
        true
    }

    fn get_resize_hints(&self) -> Option<GuiResizeHints> {
        Some(GuiResizeHints {
            can_resize_horizontally: true,
            can_resize_vertically: true,
            strategy: clack_extensions::gui::AspectRatioStrategy::Disregard,
        })
    }

    fn adjust_size(&self, size: GuiSize) -> Option<GuiSize> {
        Some(GuiSize {
            width: size.width.max(SMALLEST.0),
            height: size.height.max(SMALLEST.1),
        })
    }

    fn set_size(&self, size: GuiSize) -> Result<(), PluginError> {
        self.set_window_size((size.width.max(1), size.height.max(1)));
        Ok(())
    }

    fn set_parent(&self, window: HostWindow) -> Result<(), PluginError> {
        let xid = window
            .as_x11_handle()
            .and_then(|x| u32::try_from(x).ok())
            .ok_or(PluginError::Message("not an X11 window"))?;
        if self.parent.get() == Some(xid) && self.window.borrow().is_some() {
            return Ok(());
        }
        let link = self.shared.link.clone();
        let opened = Window::open(
            self.shared.sampler.clone(),
            xid,
            self.window_size(),
            self.scale.get(),
            move |width, height| {
                link.with(|host| {
                    if let Some(gui) = &link.gui {
                        let _ = gui.request_resize(host, width, height);
                    }
                });
            },
        );
        match opened {
            Ok(w) => {
                self.parent.set(Some(xid));
                self.window.replace(Some(w));
                Ok(())
            }
            Err(e) => {
                eprintln!("merlin: cannot open the window: {e:#}");
                Err(PluginError::Message("cannot open the window"))
            }
        }
    }

    fn set_transient(&self, _window: HostWindow) -> Result<(), PluginError> {
        Err(PluginError::Message("not a floating window"))
    }

    fn show(&self) -> Result<(), PluginError> {
        if let Some(w) = &*self.window.borrow() {
            w.show(true);
        }
        Ok(())
    }

    fn hide(&self) -> Result<(), PluginError> {
        if let Some(w) = &*self.window.borrow() {
            w.show(false);
        }
        Ok(())
    }
}

clack_export_entry!(SinglePluginEntry<Merlin>);
