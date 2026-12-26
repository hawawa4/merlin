//! What the plugin's window looks like: the library on the left; the instrument, its sounds and
//! the knobs that shape them on the right; a keyboard below.

use std::time::Duration;

use egui::{Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};
use merlin_model::SamplerField;
use merlin_sampler::proto::{self, FromWindow, Preset, ToWindow};
use merlin_sampler::{COUNT, Choice, FIELDS, default_value, text};

use super::library::Library;
use crate::browser::{self, Shelf};
use crate::dialog::{self, Poll, Want};
use crate::hw::{self, Cap, Icon};
use crate::keyboard::{COLORS, is_black};
use crate::tags::Filter;
use crate::ui::{Action, pick_button};

/// The colour of what is ours to turn and light.
const ACCENT: Color32 = COLORS[4];

/// The height of what is in the head.
const HEAD: f32 = 56.0;

/// What the plugin said it plays.
#[derive(Default)]
struct Instrument {
    choice: Option<Choice>,
    loading: bool,
    error: Option<String>,
    presets: Vec<Preset>,
    /// The selected bank and program.
    at: Option<(u16, u8)>,
    /// The selected sound is still being read.
    busy: bool,
}

/// One line of the sound list.
enum Line {
    /// The file the sounds below come from, in a folder of SoundFonts.
    File(String),
    Sounds(Vec<usize>),
}

pub struct View {
    now: Instrument,
    knobs: [f32; COUNT],
    /// Knobs in the user's hand: what the plugin says about them is a moment old.
    held: [bool; COUNT],
    keys: [u64; 2],
    levels: [f32; 2],
    /// The key the pointer holds down.
    pressed: Option<u8>,
    query: String,
    favs_only: bool,
    filter: Filter,
    cache: browser::Cache,
    sound_query: String,
    lines: Vec<Line>,
    /// What `lines` was made for.
    lines_for: Option<(String, usize)>,
    /// Bring the selected sound into view.
    reveal: bool,
    folders: bool,
    picking: Option<dialog::Open>,
    /// The plugin that opened the window is another version, and we cannot talk to it.
    stranger: bool,
}

impl View {
    pub fn new() -> Self {
        Self {
            now: Instrument::default(),
            knobs: FIELDS.map(default_value),
            held: [false; COUNT],
            keys: [0; 2],
            levels: [0.0; 2],
            pressed: None,
            query: String::new(),
            favs_only: false,
            filter: Filter::Any,
            cache: Default::default(),
            sound_query: String::new(),
            lines: Vec::new(),
            lines_for: None,
            reveal: false,
            folders: false,
            picking: None,
            stranger: false,
        }
    }

    /// Takes in what the plugin says.
    pub fn hear(&mut self, message: ToWindow) {
        match message {
            ToWindow::Hello { version } => self.stranger = version != proto::VERSION,
            ToWindow::Instrument {
                choice,
                loading,
                error,
                presets,
            } => {
                if choice != self.now.choice {
                    self.sound_query.clear();
                }
                self.now = Instrument {
                    choice,
                    loading,
                    error,
                    presets,
                    at: None,
                    busy: false,
                };
                self.lines_for = None;
            }
            ToWindow::Playing {
                bank,
                program,
                busy,
            } => {
                self.reveal |= self.now.at != Some((bank, program));
                self.now.at = Some((bank, program));
                self.now.busy = busy;
            }
            ToWindow::Knobs(values) => {
                for (i, v) in values.into_iter().enumerate() {
                    if !self.held[i] {
                        self.knobs[i] = v;
                    }
                }
            }
            ToWindow::Activity { keys, peak } => {
                self.keys = keys;
                for (level, peak) in self.levels.iter_mut().zip(peak) {
                    *level = level.max(peak);
                }
            }
            // The window's own business.
            ToWindow::Size { .. } | ToWindow::Scale(_) | ToWindow::Visible(_) => {}
        }
    }

    pub fn draw(&mut self, ui: &mut Ui, library: &mut Library, out: &mut Vec<FromWindow>) {
        if self.stranger {
            egui::CentralPanel::default().show(ui, |ui| {
                message(
                    ui,
                    "Merlin was updated",
                    "Restart your DAW to use the new version of the plugin. It keeps playing meanwhile.",
                );
            });
            return;
        }
        self.poll_dialog(ui, library, out);
        egui::Panel::top("head")
            .frame(hw::chassis())
            .show(ui, |ui| self.head(ui, out));
        egui::Panel::bottom("keys")
            .frame(hw::chassis())
            .show(ui, |ui| self.keyboard(ui, out));
        egui::Panel::left("library")
            .resizable(true)
            .default_size(290.0)
            .size_range(220.0..=440.0)
            .show(ui, |ui| self.library(ui, library, out));
        egui::CentralPanel::default().show(ui, |ui| {
            if self.folders {
                self.folders(ui, library);
                return;
            }
            self.shape(ui, out);
            ui.add_space(6.0);
            self.sounds(ui, library, out);
        });
    }

    fn poll_dialog(&mut self, ui: &Ui, library: &mut Library, out: &mut Vec<FromWindow>) {
        let Some(open) = &self.picking else { return };
        match open.poll() {
            Poll::Waiting => {
                ui.ctx().request_repaint_after(Duration::from_millis(100));
                return;
            }
            Poll::Chosen(Want::SoundFile, paths) => {
                out.push(FromWindow::Load(Choice::of(&paths[0])));
            }
            Poll::Chosen(_, paths) => library.add_dir(paths[0].clone()),
            Poll::Cancelled => {}
            Poll::Failed(e) => library.problem = Some(e),
        }
        self.picking = None;
    }

    // --- The head: what plays ---

    fn head(&mut self, ui: &mut Ui, out: &mut Vec<FromWindow>) {
        let row = vec2(ui.available_width(), HEAD);
        let row_layout = egui::Layout::left_to_right(egui::Align::Center);
        ui.allocate_ui_with_layout(row, row_layout, |ui| {
            let (plate, _) = ui.allocate_exact_size(vec2(118.0, HEAD), Sense::hover());
            nameplate(ui, plate);
            let many = self.now.presets.len() > 1;
            let step = |ui: &mut Ui, icon, hint: &str| {
                ui.add_enabled_ui(many, |ui| {
                    Cap::new("")
                        .icon(icon)
                        .show(ui)
                        .on_hover_text(hint)
                        .clicked()
                })
                .inner
            };
            if step(ui, Icon::ChevronLeft, "The sound before") {
                self.step_sound(-1, out);
            }
            self.display(ui, (ui.available_width() - 216.0).max(160.0));
            if step(ui, Icon::ChevronRight, "The next sound") {
                self.step_sound(1, out);
            }
            ui.allocate_ui(vec2(ui.available_width(), HEAD), |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.spacing_mut().interact_size.y = 12.0;
                    self.meters(ui);
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        ui.add_space(13.0);
                        if Cap::new("ALL NOTES OFF")
                            .flash(hw::RED)
                            .show(ui)
                            .on_hover_text("Silence a note that hangs")
                            .clicked()
                        {
                            out.push(FromWindow::Panic);
                        }
                    });
                });
            });
        });
    }

    /// The lit display: instrument and sound, or what is wrong.
    fn display(&self, ui: &mut Ui, width: f32) {
        let (rect, _) = ui.allocate_exact_size(vec2(width, HEAD), Sense::hover());
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 6.0, hw::WELL);
        p.rect_stroke(
            rect,
            6.0,
            Stroke::new(1.0, Color32::from_black_alpha(200)),
            egui::StrokeKind::Inside,
        );
        let n = &self.now;
        let dim = hw::AMBER.gamma_multiply(0.62);
        let (title, line, lit) = match (&n.choice, &n.error) {
            (None, _) => (
                "No instrument".to_owned(),
                "Click one in the library".to_owned(),
                dim,
            ),
            (Some(c), Some(e)) => (c.name.clone(), e.clone(), hw::RED),
            (Some(c), None) if n.loading => (c.name.clone(), "Loading".to_owned(), hw::AMBER),
            (Some(c), None) => (c.name.clone(), self.sound_name(), hw::AMBER),
        };
        let left = rect.left() + 12.0;
        let right = rect.right() - 12.0;
        let about = if n.loading || n.error.is_some() || n.choice.is_none() {
            String::new()
        } else {
            let kind = match &n.choice {
                Some(c) if c.is_sfz() => "SFZ",
                _ => "SoundFont",
            };
            match n.presets.len() {
                0 | 1 => kind.to_owned(),
                many => format!("{kind}  {many} sounds"),
            }
        };
        let about = p.text(
            pos2(right, rect.top() + 9.0),
            Align2::RIGHT_TOP,
            about,
            FontId::proportional(12.0),
            dim,
        );
        fitted(
            &p,
            pos2(left, rect.top() + 7.0),
            &title,
            19.0,
            about.left() - left - 10.0,
            if n.error.is_some() { hw::AMBER } else { lit },
        );
        fitted(
            &p,
            pos2(left, rect.top() + 32.0),
            &line,
            13.5,
            right - left - 26.0,
            if lit == hw::AMBER {
                hw::AMBER.gamma_multiply(0.85)
            } else {
                lit
            },
        );
        if n.loading || n.busy {
            let at = Rect::from_center_size(
                pos2(right - 8.0, rect.bottom() - 15.0),
                vec2(hw::THROBBER, hw::THROBBER),
            );
            ui.scope_builder(egui::UiBuilder::new().max_rect(at), |ui| {
                hw::throbber(ui, hw::AMBER)
            });
        }
    }

    fn sound_name(&self) -> String {
        let n = &self.now;
        let Some(p) =
            n.at.and_then(|at| n.presets.iter().find(|p| (p.bank, p.program) == at))
        else {
            return String::new();
        };
        match &p.file {
            Some(file) => format!("{}  {}  ({file})", self.number(p), p.name),
            None if n.presets.len() > 1 => format!("{}  {}", self.number(p), p.name),
            None => p.name.clone(),
        }
    }

    /// A sound's number: bank and program in a SoundFont, its place in an SFZ folder.
    fn number(&self, p: &Preset) -> String {
        if self.now.choice.as_ref().is_some_and(Choice::is_sfz) {
            return format!("{:>3}", u32::from(p.program) + 1);
        }
        // In a folder the bank carries the file's number too.
        let bank = if p.file.is_some() {
            p.bank & 0xFF
        } else {
            p.bank
        };
        format!("{bank:>3}:{:<3}", p.program)
    }

    fn step_sound(&self, by: isize, out: &mut Vec<FromWindow>) {
        let n = &self.now;
        let count = n.presets.len() as isize;
        if count == 0 {
            return;
        }
        let here = n
            .presets
            .iter()
            .position(|p| Some((p.bank, p.program)) == n.at)
            .unwrap_or(0) as isize;
        let p = &n.presets[(here + by).rem_euclid(count) as usize];
        out.push(FromWindow::Preset {
            bank: p.bank,
            program: p.program,
        });
    }

    fn meters(&mut self, ui: &mut Ui) {
        let dt = ui.input(|i| i.stable_dt).min(0.1);
        for (level, side) in self.levels.iter_mut().zip(["L", "R"]) {
            let db = 20.0 * level.max(1e-6).log10();
            let colour = if db > -0.1 {
                hw::RED
            } else if db > -9.0 {
                hw::AMBER
            } else {
                hw::GREEN
            };
            hw::meter(ui, (db + 48.0) / 48.0, colour, side);
            // Up at once, down at a steady rate.
            *level *= 10f32.powf(-26.0 * dt / 20.0);
            if *level > 0.003 {
                ui.ctx().request_repaint_after(Duration::from_millis(33));
            } else {
                *level = 0.0;
            }
        }
    }

    // --- The library ---

    fn library(&mut self, ui: &mut Ui, library: &mut Library, out: &mut Vec<FromWindow>) {
        ui.style_mut().interaction.selectable_labels = false;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.strong("LIBRARY");
            if library.scanning() {
                hw::throbber(ui, hw::AMBER).on_hover_text("Looking for new files");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                pick_button(
                    ui,
                    &mut self.picking,
                    "Open file…",
                    Want::SoundFile,
                    self.now.choice.as_ref().and_then(|c| c.path.parent()),
                );
                if Cap::new("Folders")
                    .lit(self.folders.then_some(ACCENT))
                    .show(ui)
                    .on_hover_text("Where Merlin looks for SoundFonts and SFZ instruments")
                    .clicked()
                {
                    self.folders = !self.folders;
                }
            });
        });
        search(ui, &mut self.query, "search instruments…");
        if let Some(n) = hw::selector(
            ui,
            &["All", "Favourites"],
            usize::from(self.favs_only),
            hw::AMBER,
        ) {
            self.favs_only = n == 1;
        }
        browser::tag_filter(ui, &mut self.filter);
        ui.separator();
        if let Some(problem) = library.problem.clone() {
            ui.colored_label(hw::RED, problem);
            if Cap::new("OK").show(ui).clicked() {
                library.problem = None;
            }
        }
        let mut actions = Vec::new();
        browser::list(
            ui,
            library,
            &self.query,
            self.favs_only,
            self.filter,
            &mut self.cache,
            &mut actions,
        );
        for action in actions {
            match action {
                Action::BrowserLoad(k) => out.extend(library.choice(k).map(FromWindow::Load)),
                Action::ToggleFavorite(k) => library.toggle_favorite(k),
                Action::HidePlugin(k) => library.hide(k),
                Action::ToggleTag(k, tag) => library.toggle_tag(k, tag),
                Action::ClearTags(k) => library.set_tags(k, Some(Vec::new())),
                Action::ResetTags(k) => library.set_tags(k, None),
                // The list has no others.
                _ => {}
            }
        }
    }

    fn folders(&mut self, ui: &mut Ui, library: &mut Library) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.heading("Sound folders");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if Cap::new("Done").lit(Some(ACCENT)).show(ui).clicked() {
                    self.folders = false;
                }
            });
        });
        ui.label(
            "Every SoundFont (.sf2, .sf3) and SFZ instrument in these folders, and in the folders inside them, is in the library. A folder with several of them directly inside becomes one instrument with all their sounds. The Merlin app uses the same folders.",
        );
        ui.add_space(6.0);
        let count = |dir: &std::path::Path| {
            let n = library
                .found()
                .iter()
                .filter(|f| f.path.starts_with(dir))
                .count();
            format!("{n} instrument{}", if n == 1 { "" } else { "s" })
        };
        let mut remove = None;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                hw::plate().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for (i, dir) in library.settings.sound_dirs.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if Cap::new("Remove").show(ui).clicked() {
                                remove = Some(i);
                            }
                            ui.label(RichText::new(dir.display().to_string()).monospace());
                            ui.label(RichText::new(count(dir)).weak());
                        });
                    }
                    if library.settings.sound_dirs.is_empty() {
                        ui.label(RichText::new("No folders of yours yet").weak());
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        pick_button(ui, &mut self.picking, "Add folder…", Want::SoundDir, None);
                        ui.add_enabled_ui(!library.scanning(), |ui| {
                            if Cap::new("Look again").show(ui).clicked() {
                                self.cache = Default::default();
                                remove = remove.or(Some(usize::MAX));
                            }
                        });
                    });
                });
                ui.add_space(8.0);
                hw::engraved(ui, "Always searched");
                for dir in merlin_scanner::default_sound_dirs() {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(dir.display().to_string())
                                .monospace()
                                .color(hw::TEXT_DIM),
                        );
                        ui.label(RichText::new(count(&dir)).weak());
                    });
                }
            });
        match remove {
            Some(usize::MAX) => library.start_scan(),
            Some(i) => library.remove_dir(i),
            None => {}
        }
    }

    // --- The sound ---

    /// Knobs an instrument of this kind does not follow.
    fn works(&self, field: SamplerField) -> bool {
        let sfz = self.now.choice.as_ref().is_some_and(Choice::is_sfz);
        !(sfz
            && matches!(
                field,
                SamplerField::Attack | SamplerField::Release | SamplerField::Voices
            ))
    }

    fn shape(&mut self, ui: &mut Ui, out: &mut Vec<FromWindow>) {
        hw::rack(ui, "Shape the sound", "", |ui| {
            ui.horizontal(|ui| {
                let gap = ((ui.available_width() - 64.0 * COUNT as f32 - 66.0) / COUNT as f32)
                    .clamp(2.0, 26.0);
                ui.spacing_mut().item_spacing.x = gap;
                for (i, field) in FIELDS.into_iter().enumerate() {
                    let (lo, hi) = field.range();
                    // Levels are heard in decibels: the lower half of the travel is a square.
                    let at = |v: f32| {
                        let x = ((v - lo) / (hi - lo)).clamp(0.0, 1.0);
                        if field == SamplerField::Level {
                            x.sqrt()
                        } else {
                            x
                        }
                    };
                    let value = |p: f32| {
                        let p = if field == SamplerField::Level {
                            p * p
                        } else {
                            p
                        };
                        let v = lo + (hi - lo) * p;
                        if field == SamplerField::Voices {
                            v.round()
                        } else {
                            v
                        }
                    };
                    let mut position = at(self.knobs[i]);
                    let works = self.works(field);
                    let r = ui
                        .add_enabled_ui(works, |ui| {
                            hw::knob(
                                ui,
                                &mut position,
                                field.name(),
                                &|p| text(field, value(p)),
                                at(default_value(field)),
                                if lo < 0.0 { at(0.0) } else { 0.0 },
                                ACCENT,
                            )
                        })
                        .inner;
                    if r.drag_started() {
                        self.held[i] = true;
                        out.push(FromWindow::Hold {
                            index: i,
                            held: true,
                        });
                    }
                    if r.changed() {
                        self.knobs[i] = if r.double_clicked() {
                            default_value(field)
                        } else {
                            value(position)
                        };
                        out.push(FromWindow::Knob {
                            index: i,
                            value: self.knobs[i],
                        });
                    }
                    if r.drag_stopped() {
                        self.held[i] = false;
                        out.push(FromWindow::Hold {
                            index: i,
                            held: false,
                        });
                    }
                    if works {
                        r.on_hover_text(hint(field));
                    } else {
                        r.on_disabled_hover_text("Set by the SFZ file itself");
                    }
                }
                ui.vertical(|ui| {
                    ui.add_space(20.0);
                    if Cap::new("RESET")
                        .show(ui)
                        .on_hover_text("Back to the sound as its file made it")
                        .clicked()
                    {
                        for (i, field) in FIELDS.into_iter().enumerate() {
                            // The level is the mix, not the sound.
                            if field != SamplerField::Level && self.knobs[i] != default_value(field)
                            {
                                self.knobs[i] = default_value(field);
                                out.push(FromWindow::Knob {
                                    index: i,
                                    value: self.knobs[i],
                                });
                            }
                        }
                    }
                });
            });
        });
    }

    fn sounds(&mut self, ui: &mut Ui, library: &Library, out: &mut Vec<FromWindow>) {
        if self.now.choice.is_none() {
            if library.found().is_empty() && !library.scanning() {
                message(
                    ui,
                    "No SoundFonts or SFZ instruments found",
                    "Press Folders on the left and add the folder you keep them in.",
                );
            } else {
                message(
                    ui,
                    "Choose an instrument",
                    "Click one in the library. Right-click it to tag it, press its star to keep it at hand.",
                );
            }
            return;
        }
        if let Some(e) = &self.now.error {
            message(ui, "This instrument cannot be played", e);
            return;
        }
        if self.now.presets.is_empty() {
            return;
        }
        ui.horizontal(|ui| {
            ui.strong("SOUNDS");
            ui.label(RichText::new(format!("{}", self.now.presets.len())).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.set_max_width(260.0);
                search(ui, &mut self.sound_query, "search sounds…");
            });
        });
        ui.add_space(2.0);
        hw::inset().show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 2.0);
            let width = ui.available_width() - 12.0;
            let columns = ((width / 215.0) as usize).clamp(1, 6);
            self.arrange(columns);
            let cell = vec2(width / columns as f32 - 4.0, 23.0);
            let mut area = egui::ScrollArea::vertical().auto_shrink(false);
            if std::mem::take(&mut self.reveal)
                && let Some(line) = self.line_of_current()
            {
                let y = line as f32 * (cell.y + 2.0) - ui.available_height() / 2.0;
                area = area.vertical_scroll_offset(y.max(0.0));
            }
            let mut chosen = None;
            area.show_rows(ui, cell.y, self.lines.len(), |ui, rows| {
                for line in &self.lines[rows] {
                    match line {
                        Line::File(name) => {
                            let (rect, _) =
                                ui.allocate_exact_size(vec2(width, cell.y), Sense::hover());
                            fitted(
                                ui.painter(),
                                pos2(rect.left() + 4.0, rect.top() + 6.0),
                                &name.to_uppercase(),
                                12.0,
                                width - 8.0,
                                hw::TEXT_DIM,
                            );
                        }
                        Line::Sounds(list) => {
                            ui.horizontal(|ui| {
                                for &k in list {
                                    let p = &self.now.presets[k];
                                    let on = self.now.at == Some((p.bank, p.program));
                                    if sound_key(ui, cell, on, &self.number(p), &p.name) {
                                        chosen = Some((p.bank, p.program));
                                    }
                                }
                            });
                        }
                    }
                }
                if self.lines.is_empty() {
                    ui.label(RichText::new("nothing found").weak());
                }
            });
            if let Some((bank, program)) = chosen {
                self.now.at = Some((bank, program));
                out.push(FromWindow::Preset { bank, program });
            }
        });
    }

    /// Puts the sounds that match the search into lines of `columns`, when that changed.
    fn arrange(&mut self, columns: usize) {
        let key = (self.sound_query.trim().to_lowercase(), columns);
        if self.lines_for.as_ref() == Some(&key) {
            return;
        }
        let q = &key.0;
        let mut lines = Vec::new();
        let mut file: Option<&String> = None;
        for (k, p) in self.now.presets.iter().enumerate() {
            let file_name = p.file.as_deref().unwrap_or_default();
            if !browser::matches(q, &[&p.name, file_name]) {
                continue;
            }
            if p.file.is_some() && p.file.as_ref() != file {
                file = p.file.as_ref();
                lines.push(Line::File(file.cloned().unwrap_or_default()));
            }
            match lines.last_mut() {
                Some(Line::Sounds(list)) if list.len() < columns => list.push(k),
                _ => lines.push(Line::Sounds(vec![k])),
            }
        }
        self.lines = lines;
        self.lines_for = Some(key);
        self.reveal = true;
    }

    fn line_of_current(&self) -> Option<usize> {
        let at = self.now.at?;
        self.lines.iter().position(|l| match l {
            Line::Sounds(list) => list.iter().any(|&k| {
                let p = &self.now.presets[k];
                (p.bank, p.program) == at
            }),
            Line::File(_) => false,
        })
    }

    // --- The keyboard ---

    fn keyboard(&mut self, ui: &mut Ui, out: &mut Vec<FromWindow>) {
        let hit = keys(ui, self.keys);
        let key = hit.map(|(k, _)| k);
        if key != self.pressed {
            if let Some(old) = self.pressed {
                out.push(FromWindow::Key {
                    key: old,
                    velocity: 0,
                });
            }
            if let Some((key, velocity)) = hit {
                out.push(FromWindow::Key { key, velocity });
            }
            self.pressed = key;
        }
    }

    // --- Tests and screenshots ---

    pub fn step(&mut self, step: Step, library: &mut Library, out: &mut Vec<FromWindow>) {
        let (verb, rest) = step.0.split_once(' ').unwrap_or((&step.0, ""));
        match verb {
            "search" => self.query = rest.to_owned(),
            "sounds" => self.sound_query = rest.to_owned(),
            "favourites" => self.favs_only = rest == "on",
            "folders" => self.folders = rest == "on",
            "star" => {
                if let Some(k) = library.current() {
                    library.toggle_favorite(k);
                }
            }
            "load" => {
                let q = rest.to_lowercase();
                let k = library
                    .found()
                    .iter()
                    .position(|f| f.info.name.to_lowercase().contains(&q));
                match k.and_then(|k| library.choice(k)) {
                    Some(c) => out.push(FromWindow::Load(c)),
                    None => eprintln!("no instrument matches '{rest}'"),
                }
            }
            "next" => self.step_sound(1, out),
            "knob" => {
                let mut n = rest.split(' ');
                if let (Some(Ok(index)), Some(Ok(value))) = (
                    n.next().map(str::parse::<usize>),
                    n.next().map(str::parse::<f32>),
                ) {
                    out.push(FromWindow::Knob { index, value });
                }
            }
            "key" => {
                let mut n = rest.split(' ').map(str::parse::<u8>);
                if let (Some(Ok(key)), Some(Ok(velocity))) = (n.next(), n.next()) {
                    out.push(FromWindow::Key { key, velocity });
                }
            }
            _ => eprintln!("unknown step '{}'", step.0),
        }
    }
}

/// Something the window does by itself, for tests (see [`View::step`] for the verbs).
pub struct Step(String);

/// `MERLIN_WINDOW_SCRIPT="1:load rhodes; 2:knob 1 3.5"`, in seconds since the window opened: the
/// plugin window's `MERLIN_SCRIPT`.
pub fn parse_script() -> Vec<(Duration, Step)> {
    let script = std::env::var("MERLIN_WINDOW_SCRIPT").unwrap_or_default();
    let mut steps: Vec<_> = script
        .split(';')
        .filter_map(|s| {
            let (at, step) = s.trim().split_once(':')?;
            let at = Duration::try_from_secs_f64(at.parse().ok()?).ok()?;
            Some((at, Step(step.trim().to_owned())))
        })
        .collect();
    steps.sort_by_key(|(at, _)| *at);
    steps
}

fn hint(field: SamplerField) -> &'static str {
    match field {
        SamplerField::Level => "How loud. Double-click a knob to put it back.",
        SamplerField::Attack => "How slowly notes come in",
        SamplerField::Release => "How long notes ring after the key goes up",
        SamplerField::Brightness => "Opens or closes the filter",
        SamplerField::Resonance => "Emphasis at the filter's edge",
        SamplerField::Tuning => "Up or down by as much as a semitone",
        SamplerField::Voices => "How many notes can sound at once",
    }
}

/// The name on the chassis, between two screws.
fn nameplate(ui: &Ui, rect: Rect) {
    let p = ui.painter();
    p.rect_filled(rect, 5.0, hw::PLATE);
    p.rect_stroke(
        rect,
        5.0,
        Stroke::new(1.0, Color32::from_white_alpha(18)),
        egui::StrokeKind::Inside,
    );
    hw::screw(p, rect.left_center() + vec2(11.0, 0.0));
    hw::screw(p, rect.right_center() - vec2(11.0, 0.0));
    let font = FontId::proportional(17.0);
    p.text(
        rect.center() + vec2(0.0, 1.0),
        Align2::CENTER_CENTER,
        "MERLIN",
        font.clone(),
        Color32::BLACK,
    );
    p.text(rect.center(), Align2::CENTER_CENTER, "MERLIN", font, ACCENT);
}

/// Text cut off with an ellipsis where it would pass `width`.
fn fitted(p: &egui::Painter, at: Pos2, text: &str, size: f32, width: f32, colour: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_owned(),
        FontId::proportional(size),
        colour,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(10.0));
    p.galley(at, p.layout_job(job), colour);
}

/// A search field with a key that clears it.
fn search(ui: &mut Ui, text: &mut String, hint: &str) {
    let row = vec2(ui.available_width(), 26.0);
    let row_layout = egui::Layout::right_to_left(egui::Align::Center);
    ui.allocate_ui_with_layout(row, row_layout, |ui| {
        let clear = !text.is_empty() && Cap::new("×").show(ui).on_hover_text("Clear").clicked();
        ui.add(
            egui::TextEdit::singleline(text)
                // Its own: one counted from the widgets before it changes when the key that
                // clears it appears, and the field would drop the focus.
                .id(ui.scope_id().with(hint))
                .hint_text(hint)
                .desired_width(f32::INFINITY),
        );
        if clear {
            text.clear();
        }
    });
}

/// Words in the middle of an empty space.
fn message(ui: &mut Ui, title: &str, text: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() / 2.0 - 50.0).max(10.0));
        ui.heading(title);
        ui.add_space(4.0);
        ui.set_max_width(460.0);
        ui.label(RichText::new(text).weak());
    });
}

/// One sound in the list: a lamp, its number and its name.
fn sound_key(ui: &mut Ui, size: egui::Vec2, on: bool, number: &str, name: &str) -> bool {
    let (rect, r) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let fill = match (on, r.hovered()) {
            (true, _) => hw::mix(hw::PLATE, ACCENT, 0.32),
            (false, true) => hw::mix(hw::PLATE, Color32::WHITE, 0.08),
            (false, false) => hw::CHASSIS,
        };
        p.rect_filled(rect, 4.0, fill);
        let lamp = rect.left_center() + vec2(10.0, 0.0);
        p.circle_filled(lamp, 4.0, Color32::BLACK);
        p.circle_filled(
            lamp,
            2.8,
            if on {
                ACCENT
            } else {
                hw::mix(Color32::BLACK, ACCENT, 0.18)
            },
        );
        let number = p.text(
            rect.left_center() + vec2(20.0, 0.0),
            Align2::LEFT_CENTER,
            number,
            FontId::monospace(11.0),
            hw::TEXT_DIM,
        );
        let left = number.right() + 7.0;
        fitted(
            p,
            pos2(left, rect.top() + 4.0),
            name,
            13.5,
            rect.right() - left - 6.0,
            if on { Color32::WHITE } else { hw::TEXT },
        );
    }
    r.on_hover_text(name).clicked()
}

/// Draws the piano, `down` lit. Returns the key under a pressed pointer and how hard it was hit:
/// harder nearer the front edge.
fn keys(ui: &mut Ui, down: [u64; 2]) -> Option<(u8, u8)> {
    const FIRST: u8 = 21; // A0
    const LAST: u8 = 108; // C8
    let whites: Vec<u8> = (FIRST..=LAST).filter(|k| !is_black(*k)).collect();
    let size = vec2(ui.available_width(), 74.0);
    let (rect, r) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let w = size.x / whites.len() as f32;
    let place = |key: u8| {
        let before = whites.partition_point(|&k| k < key) as f32;
        if is_black(key) {
            Rect::from_min_size(
                pos2(rect.left() + before * w - w * 0.31, rect.top()),
                vec2(w * 0.62, size.y * 0.61),
            )
        } else {
            Rect::from_min_size(
                pos2(rect.left() + before * w, rect.top()),
                vec2(w - 1.0, size.y),
            )
        }
    };
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 2.0, Color32::BLACK);
    for black in [false, true] {
        for key in (FIRST..=LAST).filter(|k| is_black(*k) == black) {
            let at = place(key);
            let on = down[usize::from(key >> 6)] >> (key & 63) & 1 == 1;
            let base = if black {
                Color32::from_gray(26)
            } else {
                Color32::from_gray(228)
            };
            let fill = if on {
                hw::mix(base, ACCENT, 0.75)
            } else {
                base
            };
            let round = egui::CornerRadius {
                nw: 0,
                ne: 0,
                sw: 3,
                se: 3,
            };
            p.rect_filled(at, round, fill);
            if black && !on {
                // The light on its top edge.
                let top = at.shrink2(vec2(at.width() * 0.2, 0.0));
                p.rect_filled(
                    Rect::from_min_max(top.min, pos2(top.right(), top.bottom() - 7.0)),
                    2.0,
                    Color32::from_gray(48),
                );
            }
            if key % 12 == 0 {
                p.text(
                    pos2(at.center().x, at.bottom() - 4.0),
                    Align2::CENTER_BOTTOM,
                    format!("C{}", i32::from(key) / 12 - 1),
                    FontId::proportional(9.5),
                    Color32::from_gray(110),
                );
            }
        }
    }
    if !r.is_pointer_button_down_on() {
        return None;
    }
    let at = r.interact_pointer_pos()?;
    let hit = |black: bool| {
        (FIRST..=LAST)
            .filter(|k| is_black(*k) == black)
            .find(|k| place(*k).contains(at))
    };
    let key = hit(true).or_else(|| hit(false))?;
    let depth = (at.y - rect.top()) / place(key).height();
    Some((key, (40.0 + 80.0 * depth.clamp(0.0, 1.0)) as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(bank: u16, program: u8, name: &str, file: Option<&str>) -> Preset {
        Preset {
            bank,
            program,
            name: name.into(),
            file: file.map(Into::into),
        }
    }

    fn view(presets: Vec<Preset>) -> View {
        let mut v = View::new();
        v.hear(ToWindow::Instrument {
            choice: Some(Choice::of(std::path::Path::new("/x/a.sf2"))),
            loading: false,
            error: None,
            presets,
        });
        v
    }

    #[test]
    fn sounds_are_laid_out_under_their_files() {
        let mut v = view(vec![
            preset(0, 0, "Grand", Some("a")),
            preset(0, 1, "Bright", Some("a")),
            preset(0, 2, "Honky", Some("a")),
            preset(256, 0, "Rhodes", Some("b")),
        ]);
        v.arrange(2);
        let shown = |v: &View| -> Vec<String> {
            v.lines
                .iter()
                .map(|l| match l {
                    Line::File(f) => f.clone(),
                    Line::Sounds(s) => format!("{s:?}"),
                })
                .collect()
        };
        assert_eq!(shown(&v), ["a", "[0, 1]", "[2]", "b", "[3]"]);
        v.hear(ToWindow::Playing {
            bank: 256,
            program: 0,
            busy: false,
        });
        assert_eq!(v.line_of_current(), Some(4));
        v.sound_query = "rho".into();
        v.arrange(2);
        assert_eq!(shown(&v), ["b", "[3]"]);
        v.sound_query = "A".into(); // the file "a", and "Grand"
        v.arrange(3);
        assert_eq!(shown(&v), ["a", "[0, 1, 2]"]);
        v.sound_query = "b rho".into();
        v.arrange(3);
        assert_eq!(shown(&v), ["b", "[3]"]);
    }

    #[test]
    fn stepping_goes_round() {
        let mut v = view(vec![preset(0, 3, "a", None), preset(8, 1, "b", None)]);
        let step = |v: &View, by| {
            let mut out = Vec::new();
            v.step_sound(by, &mut out);
            out
        };
        v.now.at = Some((8, 1));
        let first = FromWindow::Preset {
            bank: 0,
            program: 3,
        };
        assert_eq!(step(&v, 1), std::slice::from_ref(&first));
        assert_eq!(step(&v, -1), [first]);
        assert!(step(&View::new(), 1).is_empty());
    }

    #[test]
    fn a_knob_in_the_hand_does_not_jump_back() {
        let mut v = View::new();
        v.held[1] = true;
        v.knobs[1] = 3.0;
        let mut old = FIELDS.map(default_value);
        old[2] = 1.0;
        v.hear(ToWindow::Knobs(old));
        assert_eq!((v.knobs[1], v.knobs[2]), (3.0, 1.0));
        v.hear(ToWindow::Hello { version: 99 });
        assert!(v.stranger);
    }
}
