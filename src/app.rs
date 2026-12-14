//! The window: text field, preview, printer, keys.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::i18n::{Language, t, tf};
use egui::text::{CCursor, CCursorRange};
use egui::{Color32, CornerRadius, Key, Modifiers, RichText, Ui};
use ql_raster::job::Resolution;
use ql_raster::label::{Length, Run, TextLabel, Typeface};
use ql_raster::{Brand, Media};

use crate::printer::{Link, Outcome, State};
use crate::settings::{self, Cut, Layout, Settings};
use crate::{markdown, numbering, resident, style};
use ql_raster::PrinterStatus;

/// Tape assumed for the preview while no printer reports one.
const DEFAULT_MEDIA: &str = "62";

/// How long a success message shows before it fades (in [`MESSAGE_FADE`]).
const MESSAGE_SHOWN: Duration = Duration::from_secs(5);
const MESSAGE_FADE: Duration = Duration::from_millis(600);

/// The length limits offered for continuous tape: times the tape's width; 0: none.
const LENGTHS: [u8; 4] = [0, 1, 2, 3];

/// The most copies in one go.
const MAX_COPIES: u16 = 99;

/// The number of labels' field (Ctrl+N), for focus.
const COPIES_FIELD: &str = "copies";

/// The text field's id, for focus and its cursor.
const FIELD: &str = "quicklabel_text";

/// The preview: the label at full resolution as a texture, shown filtered at any smaller size.
struct Preview {
    /// Tape, layout and text it was made for.
    key: String,
    /// The label, a pixel per dot.
    image: image::GrayImage,
    /// Shrunk to the screen pixels shown (Catmull-Rom: sharp), with that size.
    texture: Option<([u32; 2], egui::TextureHandle)>,
}

struct App {
    settings: Settings,
    printers: Vec<Link>,
    /// The printer picked by a click; else the first that can print.
    chosen: Option<usize>,
    text: String,
    preview: Option<Preview>,
    message: Option<Result<String, String>>,
    /// The message last seen and since when: a success fades after [`MESSAGE_SHOWN`].
    message_since: Option<(Result<String, String>, Instant)>,
    printing: bool,
    /// Automatic: the printers this print was tried on and didn't take it (nothing sent), so
    /// it goes to the next ready one.
    tried: Vec<usize>,
    /// How many labels Print makes; back to 1 each start.
    copies: u16,
    /// The number of labels as being typed (Ctrl+N or a click on it).
    copies_typed: Option<String>,
    /// Whether the resident process runs, and when that was asked.
    resident_running: Option<(bool, Instant)>,
    /// Why switching resident mode failed.
    resident_error: Option<String>,
    /// The printer search running, and its outcome: the networks searched and what answered.
    search: Option<std::sync::mpsc::Receiver<Vec<Found>>>,
    /// USB printers plugged in (address, brand), and when that was looked at.
    usb_found: Option<(Instant, Vec<(String, Brand)>)>,
    searched: Option<(Vec<String>, Vec<Found>)>,
    close_at: Option<Instant>,
    focused: bool,
    show_printers: bool,
    new_printer: String,
    screenshot: Option<(PathBuf, Instant)>,
}

/// A printer the search found: its address (`usb:<serial>` on USB) and what it is (its own
/// name and model).
type Found = (String, String);

/// Runs the window until it closes.
/// `theme` overrides the system's light or dark.
pub fn run(
    text: Option<String>,
    screenshot: Option<PathBuf>,
    theme: Option<egui::Theme>,
    window: Option<std::net::TcpListener>,
) -> eframe::Result {
    let viewport = egui::ViewportBuilder::default()
        .with_title("Quick label")
        .with_icon(std::sync::Arc::new(style::window_icon()))
        .with_inner_size([760.0, 600.0])
        .with_min_inner_size([620.0, 440.0]);
    let native = eframe::NativeOptions {
        viewport,
        centered: true,
        persist_window: false,
        ..Default::default()
    };

    eframe::run_native(
        "quicklabel",
        native,
        Box::new(move |creation| {
            style::install(&creation.egui_ctx);
            let settings = Settings::load();
            let saved = match settings.theme.as_str() {
                "light" => Some(egui::Theme::Light),
                "dark" => Some(egui::Theme::Dark),
                _ => None,
            };
            if let Some(theme) = theme.or(saved) {
                creation.egui_ctx.set_theme(theme);
            }
            crate::i18n::set_language(if settings.language.is_empty() {
                settings::system_language()
            } else {
                Language::from_code(&settings.language)
            });

            let ctx = creation.egui_ctx.clone();
            if let Some(listener) = window {
                let ctx = ctx.clone();
                resident::serve(listener, move |message| {
                    if message == "show" {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        ctx.request_repaint();
                    }
                });
            }
            let printers = settings
                .printers
                .iter()
                .map(|host| start_link(host, &ctx))
                .collect();
            let show_printers = settings.printers.is_empty();
            let chosen = settings
                .printers
                .iter()
                .position(|host| *host == settings.chosen_printer);
            let text = text.unwrap_or_else(|| settings.last_text.clone());

            Ok(Box::new(App {
                settings,
                printers,
                chosen,
                tried: Vec::new(),
                text,
                preview: None,
                message: None,
                message_since: None,
                printing: false,
                copies: 1,
                copies_typed: None,
                resident_running: None,
                resident_error: None,
                search: None,
                usb_found: None,
                searched: None,
                close_at: None,
                focused: false,
                show_printers,
                new_printer: String::new(),
                screenshot: screenshot.map(|path| (path, Instant::now())),
            }))
        }),
    )
}

fn start_link(host: &str, ctx: &egui::Context) -> Link {
    let ctx = ctx.clone();
    Link::start(host.to_owned(), move || ctx.request_repaint())
}

impl App {
    /// The printer to use and its tape, when it can print.
    fn target(&self) -> Option<(usize, &'static Media)> {
        let ready = |index: usize| {
            if self.chosen.is_none() && self.tried.contains(&index) {
                return None;
            }
            let link = &self.printers[index];
            crate::printer::ready_media(&link.state(), &self.settings, &link.host)
                .map(|media| (index, media))
        };
        match self.chosen {
            Some(index) if index < self.printers.len() => ready(index),
            _ => (0..self.printers.len()).find_map(ready),
        }
    }

    /// The tape the label is laid out for: the target's, else 62 mm.
    /// The `QUICKLABEL_TAPE` variable (a media id such as `62x29`) overrides the 62 mm, for
    /// screenshots of other tapes.
    fn media(&self) -> &'static Media {
        self.target().map(|(_, media)| media).unwrap_or_else(|| {
            std::env::var("QUICKLABEL_TAPE")
                .ok()
                .and_then(|id| Media::by_id(&id))
                .unwrap_or_else(|| {
                    Media::by_id(DEFAULT_MEDIA).expect("62 mm is in the media table")
                })
        })
    }

    /// The layout kept for `media`'s tape.
    fn layout(&self, media: &Media) -> Layout {
        self.settings
            .layouts
            .get(media.id)
            .copied()
            .unwrap_or_default()
    }

    fn set_layout(&mut self, media: &Media, layout: Layout) {
        self.settings.layouts.insert(media.id.to_owned(), layout);
        self.save();
    }

    /// The raster of label `index` of the run (`{n}` filled in).
    fn render(
        &self,
        media: &Media,
        index: u16,
        resolution: Resolution,
    ) -> ql_raster::label::Bitmap {
        let layout = self.layout(media);
        let (length, run) = shape(media, layout);
        let label = TextLabel::new(&numbering::fill(&self.text, index))
            .fill_lines(layout.fill_lines)
            .margin(layout.margin_dots(media))
            .typeface(self.settings.typeface());
        let across = u32::from(media.print_pins);
        match resolution {
            Resolution::Normal => label.render(across, length, run),
            Resolution::High => label.render_fine(across, length, run),
        }
    }

    /// Every label of the run.
    fn render_all(&self, media: &Media, resolution: Resolution) -> Vec<ql_raster::label::Bitmap> {
        (0..self.copies)
            .map(|index| self.render(media, index, resolution))
            .collect()
    }

    /// The printer `index`'s resolution: high when set (the default) and its model has it.
    fn resolution(&self, index: usize) -> Resolution {
        let link = &self.printers[index];
        if self.settings.printer(&link.host).high_resolution && link.has_high_resolution() {
            Resolution::High
        } else {
            Resolution::Normal
        }
    }

    fn print(&mut self) {
        if TextLabel::new(&self.text).is_empty() || self.printing {
            return;
        }
        self.keep_text();
        self.tried.clear();
        self.send();
    }

    /// Sends the label to the target (Automatic: one not tried yet for this print).
    fn send(&mut self) {
        if self.printers.is_empty() {
            let labels = self.render_all(self.media(), Resolution::Normal);
            let dir = Settings::labels_dir();
            let stamp = jiff::Zoned::now().strftime("%Y-%m-%d_%H.%M.%S").to_string();
            let mut saved = std::fs::create_dir_all(&dir)
                .map_err(|error| error.to_string())
                .map(|()| dir.join(format!("label_{stamp}.png")));
            for (index, bitmap) in labels.iter().enumerate() {
                let name = if labels.len() > 1 {
                    format!("label_{stamp}_{}.png", index + 1)
                } else {
                    format!("label_{stamp}.png")
                };
                let path = dir.join(name);
                saved = saved.and_then(|_| {
                    bitmap
                        .to_gray_image()
                        .save(&path)
                        .map(|()| path.clone())
                        .map_err(|error| error.to_string())
                });
            }
            self.message = Some(
                saved.map(|path| tf("No printer: saved as {path}", &[("path", &path.display())])),
            );
            return;
        }

        let Some((index, media)) = self.target() else {
            self.message = Some(Err(t("No printer ready with tape loaded").to_owned()));
            self.tried.clear();
            return;
        };
        self.tried.push(index);
        let resolution = self.resolution(index);
        let labels = self.render_all(media, resolution);
        let cut = self.layout(media).cut.job();
        let options = self
            .settings
            .job_options(&self.printers[index].host, cut, resolution);
        self.printers[index].print(labels, media, options);
        self.printing = true;
        self.message = None;
    }

    /// Inserts `text` at the cursor (replacing a selection).
    fn insert(&mut self, ctx: &egui::Context, text: &str) {
        let id = egui::Id::unique(FIELD);
        let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
        let end = self.text.chars().count();
        let range = state
            .cursor
            .char_range()
            .unwrap_or_else(|| CCursorRange::one(CCursor::new(end)));
        let (start, stop) = (
            range.primary.index.0.min(range.secondary.index.0),
            range.primary.index.0.max(range.secondary.index.0),
        );
        let byte = |index: usize| {
            self.text
                .char_indices()
                .nth(index)
                .map_or(self.text.len(), |(byte, _)| byte)
        };
        let (from, to) = (byte(start), byte(stop));
        self.text.replace_range(from..to, text);
        let caret = CCursor::new(start + text.chars().count());
        state.cursor.set_char_range(Some(CCursorRange::one(caret)));
        state.store(ctx, id);
    }

    /// Bold or italic on or off around the field's selection (Ctrl+B, Ctrl+I).
    fn emphasis(&mut self, ctx: &egui::Context, style: markdown::Style) {
        let id = egui::Id::unique(FIELD);
        let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
        let end = self.text.chars().count();
        let range = state
            .cursor
            .char_range()
            .unwrap_or_else(|| CCursorRange::one(CCursor::new(end)));
        let (start, stop) = (
            range.primary.index.0.min(range.secondary.index.0),
            range.primary.index.0.max(range.secondary.index.0),
        );
        let (text, selected) = markdown::toggle(&self.text, start..stop, style);
        self.text = text;
        state.cursor.set_char_range(Some(CCursorRange::two(
            CCursor::new(selected.start),
            CCursor::new(selected.end),
        )));
        state.store(ctx, id);
        ctx.memory_mut(|memory| memory.request_focus(id));
    }

    /// The number of labels into its field, selected: typing replaces it.
    fn type_copies(&mut self, ctx: &egui::Context) {
        let typed = self.copies.to_string();
        let id = egui::Id::unique(COPIES_FIELD);
        let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
        state.cursor.set_char_range(Some(CCursorRange::two(
            CCursor::new(0),
            CCursor::new(typed.len()),
        )));
        state.store(ctx, id);
        self.copies_typed = Some(typed);
        ctx.memory_mut(|memory| memory.request_focus(id));
    }

    fn keys(&mut self, ctx: &egui::Context) {
        // "/" with nothing focused: back to the text (on any keyboard layout: the typed
        // character counts, not the key).
        let nothing_focused = ctx.memory(|memory| memory.focused().is_none());
        if nothing_focused {
            let slash = ctx.input_mut(|input| {
                let typed =
                    |event: &egui::Event| matches!(event, egui::Event::Text(text) if text == "/");
                let found = input.events.iter().any(typed);
                input.events.retain(|event| !typed(event));
                found
            });
            if slash {
                ctx.memory_mut(|memory| memory.request_focus(egui::Id::unique(FIELD)));
            }
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::B)) {
            self.emphasis(ctx, markdown::Style::Bold);
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::I)) {
            self.emphasis(ctx, markdown::Style::Italic);
        }

        // Before the text field, which would take Enter.
        if ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::Enter)) {
            self.print();
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::N)) {
            self.type_copies(ctx);
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
            // Typing the number: back to the text, else close.
            if self.copies_typed.is_some() {
                self.copies_typed = None;
                ctx.memory_mut(|memory| memory.request_focus(egui::Id::unique(FIELD)));
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::D)) {
            let today = jiff::Zoned::now().strftime("%d-%m-%Y").to_string();
            self.insert(ctx, &today);
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::ArrowUp)) {
            self.copies = (self.copies + 1).min(MAX_COPIES);
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::ArrowDown)) {
            self.copies = self.copies.saturating_sub(1).max(1);
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::R)) {
            let media = self.media();
            let layout = self.layout(media);
            self.set_layout(
                media,
                Layout {
                    sideways: !layout.sideways,
                    ..layout
                },
            );
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::F)) {
            let media = self.media();
            let layout = self.layout(media);
            self.set_layout(
                media,
                Layout {
                    fill_lines: !layout.fill_lines,
                    ..layout
                },
            );
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::T)) {
            let now = jiff::Zoned::now().strftime("%H:%M").to_string();
            self.insert(ctx, &now);
        }
    }

    fn results(&mut self, ctx: &egui::Context) {
        let outcomes: Vec<Outcome> = self.printers.iter().flat_map(Link::results).collect();
        for outcome in outcomes {
            self.printing = false;
            match outcome {
                Outcome::Printed(printer) => {
                    self.tried.clear();
                    self.message = Some(Ok(if self.copies > 1 {
                        tf(
                            "Printed {copies} × on {printer}",
                            &[("copies", &self.copies), ("printer", &printer)],
                        )
                    } else {
                        tf("Printed on {printer}", &[("printer", &printer)])
                    }));
                    if self.settings.close_after_print {
                        self.close_at = Some(Instant::now() + Duration::from_millis(600));
                    }
                }
                // Automatic: the next ready printer, if there is one; else this reason.
                Outcome::NotSent(reason) if self.chosen.is_none() => {
                    if self.target().is_some() {
                        self.send();
                    } else {
                        self.tried.clear();
                        self.message = Some(Err(reason));
                    }
                }
                Outcome::NotSent(reason) | Outcome::Failed(reason) => {
                    self.tried.clear();
                    self.message = Some(Err(reason));
                }
            }
        }
        if let Some(at) = self.close_at {
            if Instant::now() >= at {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }
    }

    /// The label as it comes out: white paper on a tray, with its size under it; the last
    /// print's outcome as a pill on the tray.
    fn preview(&mut self, ui: &mut Ui) {
        let c = style::palette(ui.ctx());
        let media = self.media();
        let layout = self.layout(media);
        let typeface = self.settings.typeface();
        let label = TextLabel::new(&numbering::fill(&self.text, 0))
            .fill_lines(layout.fill_lines)
            .margin(layout.margin_dots(media))
            .typeface(typeface);
        let (length, run) = shape(media, layout);
        let key = format!("{}|{layout:?}|{typeface:?}|{}", media.id, self.text);
        if self
            .preview
            .as_ref()
            .is_none_or(|preview| preview.key != key)
        {
            let image = label
                .landscape(u32::from(media.print_pins), length, run)
                .to_gray_image();
            self.preview = Some(Preview {
                key,
                image,
                texture: None,
            });
        }
        let Some((w, h)) = self
            .preview
            .as_ref()
            .map(|preview| (preview.image.width() as f32, preview.image.height() as f32))
        else {
            return;
        };

        let tray = ui.available_rect_before_wrap();
        ui.allocate_rect(tray, egui::Sense::hover());
        let painter = ui.painter_at(tray);
        painter.rect_filled(tray, CornerRadius::same(12), c.tray);
        let own_row = self.layout_bar(ui, tray, media, layout);

        // The paper: the print area plus the tape's unprinted edges and the feed (or the
        // die-cut label's edge), in dots; the tape runs left to right along it, else down.
        let continuous = media.is_continuous();
        let edge = f32::from(media.left_pins.min(media.right_pins)).max(12.0);
        let feed = if continuous {
            f32::from(media.feed_dots())
        } else {
            18.0
        };
        let along_tape = run == Run::AlongTape;
        let (print_along, print_across) = if along_tape { (w, h) } else { (h, w) };
        let across = print_across + 2.0 * edge;
        let along = if label.is_empty() {
            // Nothing typed: the longest the label gets, or a square-ish one.
            match length {
                Length::Fixed(lines) | Length::AtMost(lines) => lines as f32 + 2.0 * feed,
                Length::Free => across * 1.4,
            }
        } else {
            print_along + 2.0 * feed
        };
        let paper_dots = if along_tape {
            egui::vec2(along, across)
        } else {
            egui::vec2(across, along)
        };
        // Room for the dimension lines: under the paper and right of it (and as much on the
        // left, so the paper stays centred).
        let (below, beside) = (26.0, 32.0);
        // As large as the tray allows, but never a dot larger than a screen pixel.
        let pixels_per_point = ui.ctx().pixels_per_point();
        let room = tray.shrink(14.0);
        // Under the layout bar (and the text size's row), with some air.
        let below_bar = if own_row { 74.0 } else { 46.0 };
        let room = egui::Rect::from_min_max(room.min + egui::vec2(0.0, below_bar), room.max);
        let scale = ((room.width() - 2.0 * beside) / paper_dots.x)
            .min((room.height() - below) / paper_dots.y)
            .min(1.0 / pixels_per_point);
        let paper_size = paper_dots * scale;
        let paper =
            egui::Rect::from_center_size(room.center() - egui::vec2(0.0, below / 2.0), paper_size);
        let corner = if continuous {
            1
        } else {
            (paper_size.min_elem() * 0.04).clamp(3.0, 10.0) as u8
        };
        let shadow = egui::Shadow {
            offset: [0, 4],
            blur: 16,
            spread: 0,
            color: Color32::from_black_alpha(if c.dark { 120 } else { 38 }),
        };
        painter.add(shadow.as_shape(paper, CornerRadius::same(corner)));
        painter.rect_filled(paper, CornerRadius::same(corner), Color32::WHITE);

        if label.is_empty() {
            painter.text(
                paper.center(),
                egui::Align2::CENTER_CENTER,
                t("Your text appears here"),
                style::regular((paper_size.min_elem() * 0.12).clamp(13.0, 22.0)),
                style::LIGHT.faint,
            );
        } else {
            // Shrunk on the CPU to whole screen pixels and drawn 1:1 on the pixel grid: sharper
            // than the GPU's filtering.
            let pixels = [
                ((w * scale * pixels_per_point).round() as u32).max(1),
                ((h * scale * pixels_per_point).round() as u32).max(1),
            ];
            let points = egui::vec2(pixels[0] as f32, pixels[1] as f32) / pixels_per_point;
            let corner = paper.center() - points / 2.0;
            let corner = egui::pos2(
                (corner.x * pixels_per_point).round() / pixels_per_point,
                (corner.y * pixels_per_point).round() / pixels_per_point,
            );
            if let Some(preview) = &mut self.preview {
                if preview
                    .texture
                    .as_ref()
                    .is_none_or(|(made, _)| *made != pixels)
                {
                    let small = image::imageops::resize(
                        &preview.image,
                        pixels[0],
                        pixels[1],
                        image::imageops::FilterType::CatmullRom,
                    );
                    let color = egui::ColorImage::from_gray(
                        [small.width() as usize, small.height() as usize],
                        small.as_raw(),
                    );
                    let texture = ui.ctx().load_texture(
                        "quicklabel_preview",
                        color,
                        egui::TextureOptions::NEAREST,
                    );
                    preview.texture = Some((pixels, texture));
                }
                if let Some((_, texture)) = &preview.texture {
                    egui::Image::from_texture((texture.id(), points))
                        .paint_at(ui, egui::Rect::from_min_size(corner, points));
                }
            }
        }

        // The sizes as dimension lines: the tape's width across it, the label's length along
        // it (none for an empty label on free tape: it has no length yet).
        let length_mm = if continuous {
            (label.is_empty() && length == Length::Free)
                .then_some(())
                .map_or_else(
                    || Some((along / media.dpi().dots_per_mm()).round()),
                    |()| None,
                )
        } else {
            Some(f32::from(media.length_mm))
        };
        let width_mm = f32::from(media.width_mm);
        let (horizontal, vertical) = if along_tape {
            (length_mm, Some(width_mm))
        } else {
            (Some(width_mm), length_mm)
        };
        let ink = c.muted;
        if let Some(mm) = horizontal {
            let y = paper.bottom() + 14.0;
            dimension(
                &painter,
                [egui::pos2(paper.left(), y), egui::pos2(paper.right(), y)],
                &format!("{mm} mm"),
                ink,
                c.tray,
            );
        }
        if let Some(mm) = vertical {
            let x = paper.right() + 16.0;
            dimension(
                &painter,
                [egui::pos2(x, paper.top()), egui::pos2(x, paper.bottom())],
                &format!("{mm} mm"),
                ink,
                c.tray,
            );
        }

        // The resolution it prints at, subtly in the tray's corner: the head's dots per inch,
        // and along the tape when a QL prints in HQ (600). Under the pill, if that is wide.
        let dpi = media.dpi().0.round();
        let high = self
            .target()
            .is_some_and(|(index, _)| self.resolution(index) == Resolution::High);
        let resolution = if high {
            format!("{dpi} × 600 dpi")
        } else {
            format!("{dpi} dpi")
        };
        painter.text(
            tray.right_bottom() - egui::vec2(14.0, 10.0),
            egui::Align2::RIGHT_BOTTOM,
            resolution,
            style::regular(12.5),
            c.muted,
        );

        // The outcome, as a pill at the tray's foot; a success fades after a few seconds.
        let opacity = self.message_opacity(ui.ctx());
        let pill = match &self.message {
            Some(Ok(text)) if opacity > 0.0 => Some((text.clone(), c.green, c.green_ink, true)),
            Some(Ok(_)) => None,
            Some(Err(text)) => Some((text.clone(), c.alarm, Color32::WHITE, false)),
            None if self.printing => Some((t("Printing…").to_owned(), c.plate, c.text, false)),
            None => None,
        };
        if let Some((text, fill, colour, check)) = pill {
            let (fill, colour) = (fill.gamma_multiply(opacity), colour.gamma_multiply(opacity));
            let galley = painter.layout(text, style::medium(15.0), colour, tray.width() - 60.0);
            let mark = if check { 20.0 } else { 0.0 };
            let size = galley.size() + egui::vec2(28.0 + mark, 12.0);
            let rect = egui::Rect::from_center_size(
                egui::pos2(tray.center().x, tray.bottom() - 12.0 - size.y / 2.0),
                size,
            );
            let shadow = egui::Shadow {
                color: shadow.color.gamma_multiply(opacity),
                ..shadow
            };
            painter.add(shadow.as_shape(rect, CornerRadius::same(16)));
            painter.rect_filled(rect, CornerRadius::same(16), fill);
            if check {
                // Drawn: the font has no check mark.
                let at = egui::pos2(rect.left() + 15.0, rect.center().y);
                painter.line(
                    vec![
                        at + egui::vec2(0.0, 0.5),
                        at + egui::vec2(4.0, 4.5),
                        at + egui::vec2(11.0, -4.5),
                    ],
                    egui::Stroke::new(2.2, colour),
                );
            }
            painter.galley(rect.min + egui::vec2(14.0 + mark, 6.0), galley, colour);
        }
    }

    /// How visible the message is: 1, fading to 0 from [`MESSAGE_SHOWN`] after a success
    /// appeared. An error stays.
    fn message_opacity(&mut self, ctx: &egui::Context) -> f32 {
        let Some(message) = &self.message else {
            self.message_since = None;
            return 1.0;
        };
        if self
            .message_since
            .as_ref()
            .is_none_or(|(seen, _)| seen != message)
        {
            self.message_since = Some((message.clone(), Instant::now()));
        }
        if message.is_err() {
            return 1.0;
        }
        let age = self
            .message_since
            .as_ref()
            .map_or(Duration::ZERO, |(_, since)| since.elapsed());
        let Some(fading) = age.checked_sub(MESSAGE_SHOWN) else {
            ctx.request_repaint_after(MESSAGE_SHOWN - age);
            return 1.0;
        };
        if fading >= MESSAGE_FADE {
            return 0.0;
        }
        ctx.request_repaint();
        1.0 - fading.as_secs_f32() / MESSAGE_FADE.as_secs_f32()
    }

    /// How many labels: − n +, Ctrl+Up / Ctrl+Down.
    fn copies_stepper(&mut self, ui: &mut Ui) {
        let c = style::palette(ui.ctx());
        let hint = t(
            "Number of labels (Ctrl+N to type it, Ctrl+Up / Ctrl+Down). {n} in the text numbers them, {n+12} from 13.",
        );
        egui::Frame::new()
            .fill(c.plate)
            .stroke(egui::Stroke::new(1.0, c.rule))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(4, 4))
            .show(ui, |ui| {
                ui.set_height(40.0);
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if style::step(ui, "+", self.copies < MAX_COPIES)
                        .on_hover_text(hint)
                        .clicked()
                    {
                        self.copies += 1;
                    }
                    ui.allocate_ui_with_layout(
                        egui::vec2(34.0, 40.0),
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                            ui.add_space(1.0);
                            if let Some(typed) = &mut self.copies_typed {
                                let field = ui.add(
                                    egui::TextEdit::singleline(typed)
                                        .id(egui::Id::unique(COPIES_FIELD))
                                        .font(style::semibold(19.0))
                                        .align(egui::Align2::CENTER_CENTER)
                                        .char_limit(2)
                                        .frame(egui::Frame::NONE)
                                        .margin(egui::Margin::ZERO)
                                        .desired_width(34.0),
                                );
                                typed.retain(|c| c.is_ascii_digit());
                                if let Ok(copies) = typed.parse::<u16>() {
                                    self.copies = copies.clamp(1, MAX_COPIES);
                                }
                                // Enter or a click elsewhere: done, back to the text.
                                if field.lost_focus() {
                                    self.copies_typed = None;
                                    ui.ctx().memory_mut(|memory| {
                                        memory.request_focus(egui::Id::unique(FIELD));
                                    });
                                }
                            } else if ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(self.copies.to_string())
                                            .font(style::semibold(19.0)),
                                    )
                                    .sense(egui::Sense::click()),
                                )
                                .on_hover_text(hint)
                                .clicked()
                            {
                                self.type_copies(ui.ctx());
                            }
                            ui.add_space(-6.0);
                            ui.label(
                                RichText::new(t("labels"))
                                    .font(style::regular(11.5))
                                    .color(c.muted),
                            );
                        },
                    );
                    if style::step(ui, "−", self.copies > 1)
                        .on_hover_text(hint)
                        .clicked()
                    {
                        self.copies -= 1;
                    }
                });
            });
    }

    /// The typeface: a drop-down of the three.
    fn typeface_menu(&mut self, ui: &mut Ui) {
        let current = self.settings.typeface();
        let mut chosen = current;
        egui::ComboBox::from_id_salt("typeface")
            .selected_text(RichText::new(current.name()).font(style::medium(14.0)))
            .width(78.0)
            .show_ui(ui, |ui| {
                for typeface in Typeface::ALL {
                    ui.selectable_value(
                        &mut chosen,
                        typeface,
                        RichText::new(typeface.name()).font(style::medium(15.0)),
                    );
                }
            })
            .response
            .on_hover_text(t("Typeface of the label"));
        if chosen != current {
            self.settings.typeface = chosen.code().to_owned();
            self.save();
        }
    }

    /// The layout chips over the preview: direction, fill lines and the text size (the
    /// margin) on the left, length and cut on the right. Whether the text size went on a row
    /// of its own under them (a narrow window).
    fn layout_bar(
        &mut self,
        ui: &mut Ui,
        tray: egui::Rect,
        media: &'static Media,
        layout: Layout,
    ) -> bool {
        let c = style::palette(ui.ctx());
        let bar = egui::Rect::from_min_size(
            tray.min + egui::vec2(14.0, 12.0),
            egui::vec2(tray.width() - 28.0, 26.0),
        );
        let mut changed = layout;
        let mut own_row = false;

        let left_edge = {
            let mut left_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(bar)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            let ui = &mut left_ui;
            ui.spacing_mut().item_spacing.x = 4.0;

            // One chip that turns: the way the text runs now.
            let direction = if layout.sideways {
                t("Sideways")
            } else {
                t("Lengthwise")
            };
            if style::direction_chip(ui, direction, layout.sideways, media.is_continuous())
                .on_hover_text(t("Click or Ctrl+R turns the text"))
                .clicked()
            {
                changed.sideways = !layout.sideways;
            }
            if style::chip(ui, t("Fill lines"), layout.fill_lines, None)
                .on_hover_text(t("Every line as large as fits the width (Ctrl+F)"))
                .clicked()
            {
                changed.fill_lines = !layout.fill_lines;
            }

            left_ui.min_rect().right()
        };

        // On the right, from the right: length (continuous tape only), cut, then the text size
        // when there is room for it (else on a row of its own below, on the right too).
        let mut right_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(bar)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        {
            let ui = &mut right_ui;
            ui.spacing_mut().item_spacing.x = 4.0;
            if media.is_continuous() {
                for times in LENGTHS.into_iter().rev() {
                    let name = if times == 0 {
                        t("free").to_owned()
                    } else {
                        format!("{times}×")
                    };
                    let hint = if times == 0 {
                        t("As long as the text needs").to_owned()
                    } else {
                        tf(
                            "At most {length} mm: {times} × the tape's width",
                            &[
                                ("length", &(u32::from(media.width_mm) * u32::from(times))),
                                ("times", &times),
                            ],
                        )
                    };
                    if style::chip(ui, &name, layout.length == times, None)
                        .on_hover_text(hint)
                        .clicked()
                    {
                        changed.length = times;
                    }
                }
                ui.label(
                    RichText::new(t("Length"))
                        .font(style::regular(14.0))
                        .color(c.muted),
                );
                ui.add_space(12.0);
            }

            // A Zebra has no cutter: its labels are torn off.
            if media.has_cutter() {
                for (cut, name, hint) in [
                    (Cut::Off, t("off"), t("Don't cut: tear off by hand")),
                    (Cut::Batch, t("batch"), t("Cut once, after the last label")),
                    (Cut::Each, t("each"), t("Cut after every label")),
                ] {
                    if style::chip(ui, name, layout.cut == cut, None)
                        .on_hover_text(hint)
                        .clicked()
                    {
                        changed.cut = cut;
                    }
                }
                ui.label(
                    RichText::new(t("Cut"))
                        .font(style::regular(14.0))
                        .color(c.muted),
                );
            }
            if media.is_continuous() || media.has_cutter() {
                ui.add_space(TEXT_SIZE_GAP);
            }
            let room = ui.min_rect().left() - left_edge - TEXT_SIZE_GAP;
            if room >= TEXT_SIZE_WIDTH {
                text_size(ui, media, &mut changed, c);
            } else {
                own_row = true;
            }
        }
        if own_row {
            let mut row_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(bar.translate(egui::vec2(0.0, 30.0)))
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
            );
            text_size(&mut row_ui, media, &mut changed, c);
        }

        if changed != layout {
            self.set_layout(media, changed);
        }
        own_row
    }

    /// The printer used, as a chip with its status dot; with several, a click opens the list:
    /// automatic (the first ready) or one of them.
    fn printer_line(&mut self, ui: &mut Ui) {
        let c = style::palette(ui.ctx());
        if self.printers.is_empty() {
            if style::chip(ui, t("No printer yet: add one"), false, Some(c.echo))
                .on_hover_text(t("Without a printer, the label is saved as a PNG"))
                .clicked()
            {
                self.show_printers = true;
            }
            return;
        }

        let target = self.target().map(|(index, _)| index);
        let shown = target
            .or(self.chosen.filter(|&index| index < self.printers.len()))
            .unwrap_or(0);
        let link = &self.printers[shown];
        let (text, dot) = describe(&link.host, &link.state(), &self.settings, c);
        if self.printers.len() == 1 {
            style::chip(ui, &text, target.is_some(), Some(dot));
            return;
        }

        let chip = style::menu_chip(ui, &text, target.is_some(), Some(dot))
            .on_hover_text(t("Pick the printer"));
        egui::Popup::menu(&chip).show(|ui| {
            ui.set_min_width(chip.rect.width().max(260.0));
            let automatic =
                RichText::new(t("Automatic: the first that is ready")).font(style::medium(14.0));
            if ui
                .selectable_label(self.chosen.is_none(), automatic)
                .clicked()
            {
                self.choose(None);
            }
            ui.separator();
            // Those that answer first; below a line the others, by the name they last had.
            let (online, offline): (Vec<usize>, Vec<usize>) = (0..self.printers.len())
                .partition(|&index| matches!(self.printers[index].state(), State::Online { .. }));
            for &index in &online {
                let link = &self.printers[index];
                let (text, dot) = describe(&link.host, &link.state(), &self.settings, c);
                if printer_row(ui, &text, dot, self.chosen == Some(index)).clicked() {
                    self.choose(Some(index));
                }
            }
            if !offline.is_empty() {
                if !online.is_empty() {
                    ui.separator();
                }
                ui.label(
                    RichText::new(t("Not answering"))
                        .font(style::regular(13.0))
                        .color(c.muted),
                );
                for &index in &offline {
                    let link = &self.printers[index];
                    let (_, dot) = describe(&link.host, &link.state(), &self.settings, c);
                    let name = self.settings.known_as(&link.host);
                    if printer_row(ui, &name, dot, self.chosen == Some(index)).clicked() {
                        self.choose(Some(index));
                    }
                }
            }
        });
    }

    /// The language switch: one pill EN | NL; a click switches.
    fn language_switch(&mut self, ui: &mut Ui) {
        let names: Vec<&str> = Language::ALL
            .iter()
            .map(|language| language.short())
            .collect();
        let current = Language::ALL
            .iter()
            .position(|language| *language == crate::i18n::language())
            .unwrap_or(0);
        if let Some(next) = style::segmented(ui, &names, current) {
            let language = Language::ALL[next];
            crate::i18n::set_language(language);
            self.settings.language = language.code().to_owned();
            self.save();
        }
    }

    /// Light or dark: a moon in light (to dark), a sun in dark (to light); remembered.
    fn theme_switch(&mut self, ui: &mut Ui) {
        let dark = ui.ctx().theme() == egui::Theme::Dark;
        let hint = if dark {
            t("Switch to light")
        } else {
            t("Switch to dark")
        };
        if style::theme_button(ui, dark).on_hover_text(hint).clicked() {
            let (theme, code) = if dark {
                (egui::Theme::Light, "light")
            } else {
                (egui::Theme::Dark, "dark")
            };
            ui.ctx().set_theme(theme);
            self.settings.theme = code.to_owned();
            self.save();
        }
    }

    /// Remembers what each printer that answers is called, to show it by that name while it
    /// doesn't (saved when it changes).
    fn remember_names(&mut self) {
        let mut changed = false;
        for link in &self.printers {
            if let State::Online { model, name, .. } = link.state() {
                let known = printer_name(&link.host, model.as_deref(), name.as_deref());
                let options = self
                    .settings
                    .printer_options
                    .entry(link.host.clone())
                    .or_default();
                if options.known_as != known {
                    options.known_as = known;
                    changed = true;
                }
            }
        }
        if changed {
            self.save();
        }
    }

    /// Remembers the text for the next start.
    fn keep_text(&mut self) {
        if self.settings.last_text != self.text {
            self.settings.last_text.clone_from(&self.text);
            self.save();
        }
    }

    /// Picks the printer at `index` (`None`: automatic), remembered for the next start.
    fn choose(&mut self, index: Option<usize>) {
        self.chosen = index;
        let host = index.map_or_else(String::new, |index| self.printers[index].host.clone());
        if self.settings.chosen_printer != host {
            self.settings.chosen_printer = host;
            self.save();
        }
    }

    fn save(&mut self) {
        if let Err(error) = self.settings.save() {
            self.message = Some(Err(tf(
                "Saving the settings failed: {error}",
                &[("error", &error)],
            )));
        }
    }

    /// Printers to add and remove, on a card in the tray's place; open on its own while
    /// there are none.
    fn printers_card(&mut self, ui: &mut Ui) {
        let c = style::palette(ui.ctx());
        let ctx = ui.ctx().clone();
        let mut changed = false;
        let rect = ui.available_rect_before_wrap();

        let mut card = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        egui::Frame::new()
            .fill(c.plate)
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::same(18))
            .show(&mut card, |ui| {
                ui.set_min_size(rect.size() - egui::Vec2::splat(36.0));
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(t("Printers")).font(style::semibold(19.0)));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(t("Done")).clicked() {
                            self.show_printers = false;
                        }
                    });
                });
                ui.label(
                    RichText::new(t(
                        "Brother QL printers on the network (by address) or on USB, Zebra printers on USB. A label goes to the first that is ready with tape in; click one below the label to pick it.",
                    ))
                    .font(style::regular(14.0))
                    .color(c.muted),
                );
                ui.add_space(10.0);

                // The printers set, in a list of their own.
                let mut remove = None;
                egui::Frame::new()
                    .fill(c.ink)
                    .stroke(egui::Stroke::new(1.0, c.rule))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                if self.printers.is_empty() {
                    ui.label(
                        RichText::new(t("No printers yet: plug one in or add one below"))
                            .font(style::regular(14.0))
                            .color(c.muted),
                    );
                }
                for (index, link) in self.printers.iter().enumerate() {
                    if index > 0 {
                        ui.separator();
                    }
                    let state = link.state();
                    let (text, dot) = describe(&link.host, &state, &self.settings, c);
                    // A Zebra: the label length it measured (it can't tell the width).
                    let zebra = match &state {
                        State::Online {
                            status: PrinterStatus::Zebra(status),
                            ..
                        } => Some(status.label_length),
                        _ => None,
                    };
                    ui.horizontal(|ui| {
                        let (spot, _) =
                            ui.allocate_exact_size(egui::Vec2::splat(10.0), egui::Sense::hover());
                        ui.painter().circle_filled(spot.center(), 4.5, dot);
                        ui.label(RichText::new(&link.host).font(style::medium(16.0)));
                        if text != link.host {
                            ui.label(
                                RichText::new(&text)
                                    .font(style::regular(14.0))
                                    .color(c.muted),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button(t("Remove"))
                                .on_hover_text(t("Remove this printer"))
                                .clicked()
                            {
                                remove = Some(index);
                            }
                            // A Zebra's settings go on a line of their own, below.
                            if zebra.is_some() {
                                return;
                            }
                            let options = self
                                .settings
                                .printer_options
                                .entry(link.host.clone())
                                .or_default();
                            let hint = if link.has_high_resolution()
                                || !matches!(link.state(), State::Online { .. })
                            {
                                t("High resolution: 600 dpi along the tape, sharper and a little slower")
                            } else {
                                t("High resolution: this model doesn't have it, it prints at 300 dpi")
                            };
                            if style::chip(ui, "HQ", options.high_resolution, None)
                                .on_hover_text(hint)
                                .clicked()
                            {
                                options.high_resolution = !options.high_resolution;
                                changed = true;
                            }
                        });
                    });
                    if let Some(measured) = zebra {
                        ui.horizontal(|ui| {
                            ui.add_space(18.0);
                            if zebra_options(ui, &mut self.settings, &link.host, measured) {
                                changed = true;
                            }
                        });
                        ui.add_space(4.0);
                    }
                }
                    });
                if let Some(index) = remove {
                    let host = self.settings.printers.remove(index);
                    self.printers.remove(index);
                    if host == self.settings.chosen_printer {
                        self.settings.chosen_printer.clear();
                    }
                    self.chosen = self
                        .settings
                        .printers
                        .iter()
                        .position(|host| *host == self.settings.chosen_printer);
                    changed = true;
                }

                // Adding: what is plugged in, an address, the search.
                ui.add_space(18.0);
                ui.label(RichText::new(t("Add a printer")).font(style::semibold(19.0)));
                ui.add_space(4.0);
                if self.usb_section(ui, &ctx) {
                    changed = true;
                }

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let field = egui::Frame::new()
                        .fill(c.ink)
                        .stroke(egui::Stroke::new(1.0, c.rule))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(8, 5))
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.new_printer)
                                    .frame(egui::Frame::NONE)
                                    .hint_text(t("Printer address, e.g. 192.168.1.40"))
                                    .font(style::regular(16.0))
                                    .desired_width(240.0),
                            )
                        })
                        .inner;
                    let entered =
                        field.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
                    let host = self.new_printer.trim().to_owned();
                    if (ui.button(t("Add")).clicked() || entered)
                        && !host.is_empty()
                        && !self.settings.printers.contains(&host)
                    {
                        self.printers.push(start_link(&host, &ctx));
                        self.settings.printers.push(host);
                        self.new_printer.clear();
                        changed = true;
                    }
                });

                ui.add_space(8.0);
                if self.search_section(ui, &ctx) {
                    changed = true;
                }

                ui.add_space(18.0);
                ui.label(RichText::new(t("General")).font(style::semibold(19.0)));
                ui.add_space(4.0);
                if ui
                    .checkbox(
                        &mut self.settings.close_after_print,
                        RichText::new(t("Close the window after printing"))
                            .font(style::medium(16.0)),
                    )
                    .changed()
                {
                    changed = true;
                }

                if cfg!(windows) {
                    ui.add_space(18.0);
                    self.resident_section(ui);
                }
                });
            });

        if changed {
            self.save();
        }
    }

    /// Brother and Zebra printers plugged in on USB and not added yet, each with Add (looked
    /// for every few seconds while the card is open); whether one was added.
    fn usb_section(&mut self, ui: &mut Ui, ctx: &egui::Context) -> bool {
        let c = style::palette(ui.ctx());
        let stale = self
            .usb_found
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(3));
        if stale {
            let found = ql_raster::usb::find_all()
                .into_iter()
                .map(|printer| (printer.address, printer.brand))
                .collect();
            self.usb_found = Some((Instant::now(), found));
            ctx.request_repaint_after(Duration::from_secs(3));
        }
        let mut add = None;
        for (address, brand) in self.usb_found.iter().flat_map(|(_, found)| found) {
            if self.settings.printers.contains(address) {
                continue;
            }
            ui.horizontal(|ui| {
                ui.label(RichText::new(address).font(style::medium(16.0)));
                let what = match brand {
                    Brand::Brother => t("Brother QL on USB"),
                    Brand::Zebra => t("Zebra on USB"),
                };
                ui.label(
                    RichText::new(what)
                        .font(style::regular(14.0))
                        .color(c.muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(t("Add")).clicked() {
                        add = Some(address.clone());
                    }
                });
            });
        }
        let Some(address) = add else {
            return false;
        };
        self.printers.push(start_link(&address, ctx));
        self.settings.printers.push(address);
        true
    }

    /// The printer search: a button, then the Brother QL printers found with Add; whether one
    /// was added.
    fn search_section(&mut self, ui: &mut Ui, ctx: &egui::Context) -> bool {
        let c = style::palette(ui.ctx());
        let known: Vec<std::net::Ipv4Addr> = self
            .settings
            .printers
            .iter()
            .filter_map(|host| host.parse().ok())
            .collect();

        if let Some(receiver) = &self.search {
            match receiver.try_recv() {
                Ok(found) => {
                    let networks = ql_raster::net::searched_networks(&known);
                    self.searched = Some((networks, found));
                    self.search = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(Duration::from_millis(100));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.search = None,
            }
        }

        let searching = self.search.is_some();
        ui.horizontal(|ui| {
            let text = if searching {
                t("Searching…")
            } else {
                t("Search for printers")
            };
            if ui
                .add_enabled(!searching, egui::Button::new(text))
                .on_hover_text(t("Looks for Brother QL and Zebra printers on USB and asks every address of this network (and of the printers set) for its model, about 2 seconds"))
                .clicked()
            {
                let (sender, receiver) = std::sync::mpsc::channel();
                let ctx = ctx.clone();
                let known = known.clone();
                std::thread::spawn(move || {
                    let found: Vec<Found> =
                        ql_raster::search::printers(Duration::from_millis(1500), &known)
                            .into_iter()
                            .map(|printer| {
                                // The printer's own name first (`LabelPrinter_2`), when set.
                                let what = match (&printer.name, printer.is_usb()) {
                                    (_, true) => format!("{} · USB", printer.model),
                                    (Some(name), false) => format!("{name} · {}", printer.model),
                                    (None, false) => printer.model.clone(),
                                };
                                (printer.address, what)
                            })
                            .collect();
                    let _ = sender.send(found);
                    ctx.request_repaint();
                });
                self.search = Some(receiver);
            }
        });

        let mut added = false;
        if let Some((networks, found)) = &self.searched {
            if found.is_empty() {
                ui.label(
                    RichText::new(tf(
                        "No Brother QL or Zebra printer on USB, no Brother QL answering on {networks}",
                        &[("networks", &networks.join(", "))],
                    ))
                    .font(style::regular(14.0))
                    .color(c.muted),
                );
            }
            let mut add = None;
            for (host, model) in found {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(host).font(style::medium(16.0)));
                    ui.label(
                        RichText::new(model)
                            .font(style::regular(14.0))
                            .color(c.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.settings.printers.contains(host) {
                            ui.label(
                                RichText::new(t("added"))
                                    .font(style::regular(14.0))
                                    .color(c.accent),
                            );
                        } else if ui.button(t("Add")).clicked() {
                            add = Some(host.clone());
                        }
                    });
                });
            }
            if let Some(host) = add {
                self.printers.push(start_link(&host, ctx));
                self.settings.printers.push(host);
                added = true;
            }
        }
        added
    }

    /// Resident mode: on or off, and whether the background process runs.
    fn resident_section(&mut self, ui: &mut Ui) {
        let c = style::palette(ui.ctx());
        let hotkey = self.settings.hotkey().to_owned();
        let shown = self.settings.hotkey_shown();
        ui.label(RichText::new(t("Hotkey")).font(style::semibold(19.0)));
        ui.label(
            RichText::new(tf(
                "{hotkey} opens Quick label from anywhere. Windows itself takes a few seconds for it; ready in the background, it opens at once.",
                &[("hotkey", &shown)],
            ))
            .font(style::regular(14.0))
            .color(c.muted),
        );
        ui.add_space(6.0);

        let mut on = self.settings.resident;
        let toggle = ui.checkbox(
            &mut on,
            RichText::new(t("Stay ready in the background (starts with Windows)"))
                .font(style::medium(16.0)),
        );
        if toggle.changed() {
            self.resident_error = switch_resident(on, &hotkey).err();
            self.settings.resident = on;
            self.resident_running = None;
            self.save();
        }

        // Asked every few seconds while the card is open.
        let stale = self
            .resident_running
            .is_none_or(|(_, at)| at.elapsed() > Duration::from_secs(2));
        if stale {
            self.resident_running = Some((resident::is_running(), Instant::now()));
            ui.ctx().request_repaint_after(Duration::from_secs(2));
        }
        let running = self.resident_running.is_some_and(|(running, _)| running);
        let (dot, text) = match (self.settings.resident, running) {
            (true, true) => (c.accent, t("Running in the background")),
            (true, false) => (
                c.alarm,
                t("On, but not running: switch it off and on again"),
            ),
            (false, true) => (c.echo, t("Off, but still running")),
            (false, false) => (c.faint, t("Off: the Start menu shortcut has the key")),
        };
        ui.horizontal(|ui| {
            let (spot, _) = ui.allocate_exact_size(egui::Vec2::splat(10.0), egui::Sense::hover());
            ui.painter().circle_filled(spot.center(), 4.5, dot);
            ui.label(
                RichText::new(text)
                    .font(style::regular(14.0))
                    .color(c.muted),
            );
        });
        if let Some(error) = &self.resident_error {
            ui.label(
                RichText::new(error)
                    .font(style::regular(14.0))
                    .color(c.alarm),
            );
        }
    }

    fn take_screenshot(&mut self, ctx: &egui::Context) {
        let Some((path, started)) = &self.screenshot else {
            return;
        };
        if started.elapsed() < Duration::from_millis(1500) {
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }
        let path = path.clone();
        self.screenshot = None;
        let closer = ctx.clone();
        ctx.request_screenshot(move |image| {
            let [width, height] = image.size;
            let rgba: Vec<u8> = image
                .pixels
                .iter()
                .flat_map(|pixel| pixel.to_array())
                .collect();
            if let Some(buffer) = image::RgbaImage::from_raw(width as u32, height as u32, rgba)
                && buffer.save(&path).is_ok()
            {
                println!("screenshot: {}", path.display());
            }
            closer.send_viewport_cmd(egui::ViewportCommand::Close);
        });
    }
}

/// The label's length and the way the text runs on `media`, for `layout`. Lengthwise is along
/// the label's long side: along continuous tape, along a die-cut label's longer side.
pub(crate) fn shape(media: &Media, layout: Layout) -> (Length, Run) {
    let across = u32::from(media.print_pins);
    let length = if media.is_continuous() {
        match layout.length {
            0 => Length::Free,
            // The cut label `times` the tape's width long, feed included.
            times => {
                let mm = f32::from(media.width_mm) * f32::from(times);
                let dots = (mm * media.dpi().dots_per_mm()) as u32;
                Length::AtMost(dots.saturating_sub(2 * u32::from(media.feed_dots())))
            }
        }
    } else {
        Length::Fixed(u32::from(media.print_length_dots))
    };
    let long_along_tape = match length {
        Length::Fixed(lines) => lines > across,
        _ => true,
    };
    let run = if long_along_tape != layout.sideways {
        Run::AlongTape
    } else {
        Run::AcrossTape
    };
    (length, run)
}

/// The width [`text_size`] takes, and the space before it.
const TEXT_SIZE_WIDTH: f32 = 104.0;
const TEXT_SIZE_GAP: f32 = 10.0;

/// The text size as a slider between a small and a large A: the margin around the text the
/// other way round, right the smallest margin (the largest text). Unset it stands at the
/// automatic margin; a double-click goes back to that. One block of [`TEXT_SIZE_WIDTH`], in
/// any layout.
fn text_size(ui: &mut Ui, media: &Media, layout: &mut Layout, c: &style::Palette) {
    let per_mm = media.dpi().dots_per_mm();
    let auto_mm = TextLabel::new("").margin_dots(u32::from(media.print_pins)) / per_mm;
    let mm = layout
        .margin
        .map_or(auto_mm, |tenths| f32::from(tenths) / 10.0);
    // Margins up to a quarter of the label's shorter side, in half millimetres.
    let shorter = match media.length_mm {
        0 => f32::from(media.width_mm),
        length => f32::from(media.width_mm.min(length)),
    };
    let most = ((shorter / 4.0 * 2.0).floor() / 2.0).max(1.0);
    let size = most - mm.clamp(0.0, most);

    ui.allocate_ui_with_layout(
        egui::vec2(TEXT_SIZE_WIDTH, 26.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(RichText::new("A").font(style::semibold(12.0)).color(c.muted));
            let hint = tf(
                "Text size: right is larger, the margin around it smaller (now {mm} mm). Double-click: automatic",
                &[("mm", &format!("{mm:.1}"))],
            );
            let (picked, response) = plain_slider(ui, size / most, 0.5 / most, 72.0, true, c);
            response.on_hover_text(hint);
            ui.label(RichText::new("A").font(style::semibold(19.0)).color(c.muted));
            match picked {
                Some(Pick::Automatic) => layout.margin = None,
                Some(Pick::At(fraction)) => {
                    // In half millimetres; within 0 to `most` (a quarter of a label): tenths fit
                    // a u8.
                    let mm = ((most - fraction * most) * 2.0).round() / 2.0;
                    layout.margin = Some((mm * 10.0).round().clamp(0.0, 255.0) as u8);
                }
                None => {}
            }
        },
    );
}

/// Whole mouse wheel notches this frame over the widget `id`, up positive; a touchpad's
/// points add up to notches (40 a notch) from frame to frame. Takes the scrolling, so nothing
/// around scrolls with it.
fn wheel_notches(ui: &mut Ui, id: egui::Id) -> f32 {
    let delta = ui.input_mut(|input| {
        let mut delta = 0.0;
        for event in &input.events {
            if let egui::Event::MouseWheel {
                unit, delta: wheel, ..
            } = event
            {
                delta += match unit {
                    egui::MouseWheelUnit::Point => wheel.y / 40.0,
                    egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => wheel.y,
                };
            }
        }
        input.smooth_scroll_delta = egui::Vec2::ZERO;
        delta
    });
    ui.data_mut(|data| {
        let kept = data.get_temp_mut_or_default::<f32>(id.with("wheel"));
        *kept += delta;
        let whole = kept.trunc();
        *kept -= whole;
        whole
    })
}

/// What the size slider was set to.
enum Pick {
    /// A place on the rail, 0 (left) to 1 (right).
    At(f32),
    /// Back to automatic (a double-click).
    Automatic,
}

/// A slider drawn plainly, `width` wide: a grey rail, green up to the handle, a white handle
/// with a green ring; `at` is where the handle stands, 0 to 1. `set` off: no value of its own
/// (as automatic, as on the printer), drawn grey. The mouse wheel over it moves it `step` a
/// notch, up to the right (and doesn't scroll what it is in). What was picked (a
/// double-click: back to that), and the response (for a hint).
fn plain_slider(
    ui: &mut Ui,
    at: f32,
    step: f32,
    width: f32,
    set: bool,
    c: &style::Palette,
) -> (Option<Pick>, egui::Response) {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, 22.0), egui::Sense::click_and_drag());
    let radius = 8.0;
    let rail = egui::Rect::from_min_max(
        egui::pos2(rect.left() + radius, rect.center().y - 3.0),
        egui::pos2(rect.right() - radius, rect.center().y + 3.0),
    );
    let picked = if response.double_clicked() {
        Some(Pick::Automatic)
    } else if response.dragged() || response.clicked() {
        response
            .interact_pointer_pos()
            .map(|pointer| Pick::At(((pointer.x - rail.left()) / rail.width()).clamp(0.0, 1.0)))
    } else if response.hovered() {
        let notches = wheel_notches(ui, response.id);
        (notches != 0.0).then(|| Pick::At((at + notches * step).clamp(0.0, 1.0)))
    } else {
        None
    };
    let (shown, set) = match &picked {
        Some(Pick::At(fraction)) => (*fraction, true),
        _ => (at.clamp(0.0, 1.0), set),
    };
    let colour = if set { c.accent } else { c.muted };
    let x = rail.left() + shown * rail.width();
    let painter = ui.painter();
    painter.rect_filled(rail, CornerRadius::same(3), c.rule);
    if set {
        painter.rect_filled(
            egui::Rect::from_min_max(rail.min, egui::pos2(x, rail.max.y)),
            CornerRadius::same(3),
            colour,
        );
    }
    let hot = response.hovered() || response.dragged();
    let handle = egui::pos2(x, rail.center().y);
    painter.circle_filled(
        handle + egui::vec2(0.0, 1.0),
        radius,
        Color32::from_black_alpha(40),
    );
    painter.circle(
        handle,
        if hot { radius + 1.0 } else { radius },
        Color32::WHITE,
        egui::Stroke::new(2.0, colour),
    );
    (
        picked,
        response.on_hover_cursor(egui::CursorIcon::PointingHand),
    )
}

/// Switches resident mode on or off (Windows; elsewhere nothing to do).
fn switch_resident(on: bool, hotkey: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        if on {
            resident::enable(hotkey)
        } else {
            resident::disable(hotkey)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (on, hotkey);
        Ok(())
    }
}

/// A dimension line from `ends[0]` to `ends[1]` (horizontal or vertical) with end ticks and
/// `text` in its middle, on the `background` so the line stops around it; vertical text reads
/// upwards.
fn dimension(
    painter: &egui::Painter,
    ends: [egui::Pos2; 2],
    text: &str,
    ink: Color32,
    background: Color32,
) {
    let stroke = egui::Stroke::new(1.0, ink);
    let vertical = (ends[1].x - ends[0].x).abs() < 0.5;
    let tick = if vertical {
        egui::vec2(4.0, 0.0)
    } else {
        egui::vec2(0.0, 4.0)
    };
    painter.line_segment(ends, stroke);
    for end in ends {
        painter.line_segment([end - tick, end + tick], stroke);
    }

    let galley = painter.layout_no_wrap(text.to_owned(), style::regular(12.5), ink);
    let size = galley.size();
    let middle = egui::pos2((ends[0].x + ends[1].x) / 2.0, (ends[0].y + ends[1].y) / 2.0);
    if vertical {
        painter.rect_filled(
            egui::Rect::from_center_size(middle, egui::vec2(size.y, size.x + 8.0)),
            CornerRadius::ZERO,
            background,
        );
        // Turned a quarter anticlockwise about its top left: placed so its middle is `middle`.
        let at = egui::pos2(middle.x - size.y / 2.0, middle.y + size.x / 2.0);
        painter.add(
            egui::epaint::TextShape::new(at, galley, ink).with_angle(-std::f32::consts::FRAC_PI_2),
        );
    } else {
        painter.rect_filled(
            egui::Rect::from_center_size(middle, egui::vec2(size.x + 8.0, size.y)),
            CornerRadius::ZERO,
            background,
        );
        painter.galley(middle - size / 2.0, galley, ink);
    }
}

/// A Zebra's darkest setting (`~SD`).
const MAX_DARKNESS: u8 = 30;

/// Speeds a GK420t prints at, in inches per second.
const ZEBRA_SPEEDS: [u8; 4] = [2, 3, 4, 5];

/// A Zebra's settings, on a line of their own: the labels it has, to pick (it can't tell: the
/// standard sizes, those as long as it measured, `measured` dots, marked), its speed and its
/// darkness (or as set on the printer); whether one changed.
fn zebra_options(ui: &mut Ui, settings: &mut Settings, host: &str, measured: u32) -> bool {
    let c = style::palette(ui.ctx());
    let caption = |ui: &mut Ui, text: &str| {
        ui.label(
            RichText::new(text)
                .font(style::regular(14.0))
                .color(c.muted),
        );
    };
    let current = settings.zebra_media(host, measured);
    let fits = Media::zebra_measured(measured);
    let options = settings.printer_options.entry(host.to_owned()).or_default();
    let before = options.clone();
    let as_set = t("as set on the printer");

    caption(ui, t("Labels"));
    egui::ComboBox::from_id_salt(("zebra_labels", host))
        .selected_text(current.to_string())
        .show_ui(ui, |ui| {
            for media in Media::of(Brand::Zebra) {
                let text = if fits.contains(&media) {
                    tf("{size} (measured length)", &[("size", media)])
                } else {
                    media.to_string()
                };
                if ui.selectable_label(media == current, text).clicked() {
                    options.label_size = media.id.to_owned();
                }
            }
        })
        .response
        .on_hover_text(t(
            "The labels loaded: a Zebra can't tell which, only how long they are",
        ));

    ui.add_space(10.0);
    caption(ui, t("Speed"));
    let mm_per_second = |speed: u8| format!("{} mm/s", (f32::from(speed) * 25.4).round());
    egui::ComboBox::from_id_salt(("zebra_speed", host))
        .selected_text(
            options
                .speed
                .map_or_else(|| as_set.to_owned(), mm_per_second),
        )
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut options.speed, None, as_set);
            for speed in ZEBRA_SPEEDS {
                ui.selectable_value(&mut options.speed, Some(speed), mm_per_second(speed));
            }
        })
        .response
        .on_hover_text(t("Slower prints darker and sharper"));

    ui.add_space(10.0);
    caption(ui, t("Darkness"));
    let at = options.darkness.map_or(0.5, |darkness| {
        f32::from(darkness) / f32::from(MAX_DARKNESS)
    });
    let (picked, response) = plain_slider(
        ui,
        at,
        1.0 / f32::from(MAX_DARKNESS),
        130.0,
        options.darkness.is_some(),
        c,
    );
    response.on_hover_text(t(
        "How dark it burns, 0 to 30: darker for a faint print, lighter when it smudges. Double-click: as set on the printer",
    ));
    match picked {
        Some(Pick::Automatic) => options.darkness = None,
        // 0 to 30.
        Some(Pick::At(fraction)) => {
            options.darkness = Some((fraction * f32::from(MAX_DARKNESS)).round() as u8);
        }
        None => {}
    }
    let value = options
        .darkness
        .map_or_else(|| as_set.to_owned(), |darkness| darkness.to_string());
    ui.label(RichText::new(value).font(style::medium(14.0)).color(c.text));

    *options != before
}

/// A printer's chip text and status dot.
fn describe(
    host: &str,
    state: &State,
    settings: &Settings,
    c: &style::Palette,
) -> (String, Color32) {
    match state {
        State::Online {
            status,
            model,
            name,
        } => (
            {
                let printer = printer_name(host, model.as_deref(), name.as_deref());
                let media = crate::printer::media_description(status, settings, host);
                format!("{printer} · {media}")
            },
            if crate::printer::ready_media(state, settings, host).is_some() {
                c.accent
            } else {
                c.alarm
            },
        ),
        // By the name it had when it last answered, if it ever did.
        State::Offline(_) => (
            tf(
                "{host}: doesn't answer",
                &[("host", &settings.known_as(host))],
            ),
            c.alarm,
        ),
        State::Checking => (
            tf("{host}: checking…", &[("host", &settings.known_as(host))]),
            c.echo,
        ),
    }
}

/// A printer in the printer menu: its status dot and `text`, picked or not.
fn printer_row(ui: &mut Ui, text: &str, dot: Color32, picked: bool) -> egui::Response {
    ui.horizontal(|ui| {
        let (spot, _) = ui.allocate_exact_size(egui::Vec2::splat(10.0), egui::Sense::hover());
        ui.painter().circle_filled(spot.center(), 4.5, dot);
        ui.selectable_label(picked, RichText::new(text).font(style::medium(14.0)))
    })
    .inner
}

/// A printer's name to show: its own name first, then the model without "Brother" (both,
/// when it has a name: `LabelPrinter_2 · QL-710W`, `USB · Zebra GK420t`); else `host`.
fn printer_name(host: &str, model: Option<&str>, name: Option<&str>) -> String {
    let model = model.unwrap_or(host);
    match name {
        Some(name) => format!("{name} · {}", model.trim_start_matches("Brother ")),
        None => model.to_owned(),
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let c = style::palette(&ctx);
        self.results(&ctx);
        self.keys(&ctx);
        self.remember_names();

        egui::Panel::top("quicklabel_header")
            .frame(
                egui::Frame::new()
                    .fill(c.plate)
                    .inner_margin(egui::Margin::symmetric(18, 12)),
            )
            .show_separator_line(true)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    style::logo(ui, 20.0, c.green);
                    ui.add_space(6.0);
                    let (bar, _) =
                        ui.allocate_exact_size(egui::vec2(1.0, 22.0), egui::Sense::hover());
                    ui.painter().rect_filled(bar, CornerRadius::ZERO, c.rule);
                    ui.add_space(6.0);
                    ui.label(RichText::new(t("Quick label")).font(style::semibold(21.0)));
                    ui.label(
                        RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                            .font(style::regular(12.5))
                            .color(c.faint),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        self.language_switch(ui);
                        ui.add_space(6.0);
                        self.theme_switch(ui);
                        ui.add_space(6.0);
                        if style::chip(ui, t("Settings"), self.show_printers, None)
                            .on_hover_text(t("Printers and the hotkey"))
                            .clicked()
                        {
                            self.show_printers = !self.show_printers;
                        }
                    });
                });
            });

        egui::Panel::bottom("quicklabel_footer")
            .frame(egui::Frame::new().fill(c.ink).inner_margin(egui::Margin {
                left: 18,
                right: 18,
                top: 4,
                bottom: 16,
            }))
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let label = match (self.printers.is_empty(), self.copies) {
                        (true, 1) => t("Save as PNG").to_owned(),
                        (true, copies) => tf("Save {copies} as PNG", &[("copies", &copies)]),
                        (false, 1) => t("Print").to_owned(),
                        (false, copies) => tf("Print {copies}", &[("copies", &copies)]),
                    };
                    let ready = !TextLabel::new(&self.text).is_empty()
                        && !self.printing
                        && (self.printers.is_empty() || self.target().is_some());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if style::primary(ui, &label, "Ctrl + Enter", ready).clicked() {
                            self.print();
                        }
                        ui.add_space(4.0);
                        self.copies_stepper(ui);
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            self.printer_line(ui);
                        });
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(c.ink).inner_margin(egui::Margin {
                left: 18,
                right: 18,
                top: 16,
                bottom: 12,
            }))
            .show(ui, |ui| {
                let id = egui::Id::unique(FIELD);
                let focused = ctx.memory(|memory| memory.has_focus(id));
                egui::Frame::new()
                    .fill(c.plate)
                    .stroke(egui::Stroke::new(
                        if focused { 1.5 } else { 1.0 },
                        if focused { c.green } else { c.rule },
                    ))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        let field = egui::TextEdit::multiline(&mut self.text)
                            .id(id)
                            .frame(egui::Frame::NONE)
                            .hint_text(t("Type the label text"))
                            .font(style::regular(24.0))
                            .desired_rows(3)
                            .desired_width(f32::INFINITY);
                        let response = ui.add(field);
                        if !self.focused {
                            // The last text, selected: typing replaces it, Ctrl+Enter prints it.
                            response.request_focus();
                            let mut state =
                                egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
                            state.cursor.set_char_range(Some(CCursorRange::two(
                                CCursor::new(0),
                                CCursor::new(self.text.chars().count()),
                            )));
                            state.store(ui.ctx(), id);
                            self.focused = true;
                        }
                    });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    ui.spacing_mut().item_spacing.x = 1.0;
                    let hint = |text: &str| {
                        RichText::new(text)
                            .font(style::regular(14.0))
                            .color(c.muted)
                    };
                    ui.label(hint("**").color(c.faint));
                    ui.label(
                        RichText::new(t("bold"))
                            .font(style::semibold(14.0))
                            .color(c.muted),
                    );
                    ui.label(hint("**").color(c.faint));
                    ui.add_space(10.0);
                    ui.label(hint("*").color(c.faint));
                    ui.label(hint(t("italic")).italics());
                    ui.label(hint("*").color(c.faint));
                    ui.add_space(12.0);
                    style::shortcut(ui, &["Ctrl", "D"], t("date"));
                    style::shortcut(ui, &["Ctrl", "T"], t("time"));
                    style::shortcut(ui, &["Ctrl", "R"], t("turn"));
                    ui.label(
                        RichText::new("{n}")
                            .font(style::medium(14.0))
                            .color(c.faint),
                    );
                    ui.label(
                        RichText::new(t("number"))
                            .font(style::regular(14.0))
                            .color(c.muted),
                    )
                    .on_hover_text(t(
                        "{n} becomes 1, 2, 3 … over the labels; {n+12} starts at 13",
                    ));
                    ui.add_space(10.0);
                    style::shortcut(ui, &["Esc"], t("close"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        self.typeface_menu(ui);
                    });
                });
                ui.add_space(10.0);

                if self.show_printers {
                    self.printers_card(ui);
                } else {
                    self.preview(ui);
                }
            });

        self.take_screenshot(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.keep_text();
    }
}
