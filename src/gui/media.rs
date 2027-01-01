//! Native attachments and local reply images. Decode off the UI thread. Only decoded pixels ever reach
//! egui's texture manager, never an untrusted URL or a path from the model.
use super::{icons, theme, view};
use crate::chat::{quote_path, Attachment, Chat, Draft, Notify};
use eframe::egui::{self, ColorImage, Context, Id, Sense, TextureHandle, Ui, Vec2};
use image::{ImageEncoder, ImageReader, Limits};
use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};

const MAX_PIXELS: usize = 24_000_000;
const PREVIEW: u32 = 1440;

fn decode(data: &[u8]) -> Option<ColorImage> {
    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format().ok()?;
    let mut limits = Limits::default();
    limits.max_image_height = Some(16384);
    limits.max_image_width = Some(16384);
    limits.max_alloc = Some((MAX_PIXELS * 4) as u64);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    let (w, h) = image::ImageDecoder::dimensions(&decoder);
    if w == 0 || h == 0 || w as u64 * h as u64 > MAX_PIXELS as u64 {
        return None;
    }
    let mut pixels = image::DynamicImage::from_decoder(decoder).ok()?;
    if w > PREVIEW || h > PREVIEW {
        pixels = pixels.thumbnail(PREVIEW, PREVIEW);
    }
    let rgba = pixels.into_rgba8();
    Some(ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], &rgba))
}

fn paste(image: &ColorImage) -> Result<Attachment, String> {
    let [w, h] = image.resolution();
    if w == 0 || h == 0 || w.saturating_mul(h) > MAX_PIXELS || image.pixels().len() != w * h {
        return Err("This image is too large to paste.".into());
    }
    let pixels: Vec<u8> = image.pixels().iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
    let mut data = vec![];
    image::codecs::png::PngEncoder::new_with_quality(
        &mut data,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Sub,
    )
    .write_image(&pixels, w as u32, h as u32, image::ExtendedColorType::Rgba8)
    .map_err(|_| "Could not read the pasted image.")?;
    Attachment::image("Clipboard.png", data)
}

pub enum Import {
    Selected(PathBuf),
    Clipboard(Arc<ColorImage>),
}

#[derive(Default)]
pub struct Imports(VecDeque<mpsc::Receiver<Result<Attachment, String>>>);

impl Imports {
    pub fn busy(&self) -> bool {
        !self.0.is_empty()
    }

    pub fn start(&mut self, files: Vec<Import>, wake: Notify) {
        if files.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.0.push_back(rx);
        std::thread::spawn(move || {
            for file in files {
                let loaded = match file {
                    Import::Clipboard(data) => paste(&data),
                    Import::Selected(path) => Attachment::read(&path),
                };
                if tx.send(loaded).is_err() {
                    return;
                }
            }
            drop(tx);
            wake();
        });
    }

    pub fn poll(&mut self, draft: &mut Draft) -> Option<String> {
        let mut error = None;
        while let Some(job) = self.0.front() {
            match job.try_recv() {
                Ok(item) => {
                    if let Err(e) = item.and_then(|item| draft.attach(item)) {
                        error = Some(e);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.0.pop_front();
                }
            }
        }
        error
    }
}

/// Shift-drop inserts literal paths at the current selection. Normal drops attach to the current draft.
pub fn input(ctx: &Context, draft: &mut Draft, imports: &mut Imports, wake: Notify) {
    let focused = ctx.memory(|m| m.has_focus(view::composer_id()));
    let has_work = ctx.input(|i| {
        !i.raw.dropped_files.is_empty() || (focused && i.events.iter().any(|e| matches!(e, egui::Event::PasteImage(_))))
    });
    if !has_work {
        return;
    }
    let mut files = vec![];
    let mut paths = vec![];
    ctx.input_mut(|i| {
        for file in std::mem::take(&mut i.raw.dropped_files) {
            if i.modifiers.shift {
                paths.push(quote_path(file.path()));
            } else {
                files.push(Import::Selected(file.path().to_owned()));
            }
        }
        if focused {
            i.events.retain(|event| {
                if let egui::Event::PasteImage(image) = event {
                    files.push(Import::Clipboard(image.clone()));
                    false
                } else {
                    true
                }
            });
        }
    });
    if !paths.is_empty() {
        let id = view::composer_id();
        let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
        let selection = state.cursor.char_range().map(|r| r.as_sorted_char_range());
        let end = draft.text.chars().count();
        let range = selection.map(|r| r.start.0..r.end.0).unwrap_or(end..end);
        let offset = |index| draft.text.char_indices().nth(index).map_or(draft.text.len(), |(i, _)| i);
        let bytes = offset(range.start)..offset(range.end);
        let mut inserted = paths.join(" ");
        if bytes.start > 0 && !draft.text[..bytes.start].ends_with(char::is_whitespace) {
            inserted.insert(0, ' ');
        }
        if !draft.text[bytes.end..].starts_with(' ') {
            inserted.push(' ');
        }
        let cursor = egui::text::CCursor::new(range.start.min(end) + inserted.chars().count());
        draft.text.replace_range(bytes, &inserted);
        state.cursor.set_char_range(Some(egui::text::CCursorRange::one(cursor)));
        egui::TextEdit::store_state(ctx, id, state);
        ctx.memory_mut(|m| m.request_focus(id));
    }
    imports.start(files, wake);
}

enum Source {
    Formula { body: String, display: bool, color: egui::Color32 },
    Memory(Arc<[u8]>),
    File { cwd: PathBuf, dir: PathBuf, path: String },
}

impl Source {
    fn load(&self) -> Option<ColorImage> {
        match self {
            Self::Formula { body, display, color } => super::math::render(body, *display, *color),
            Self::Memory(bytes) => decode(bytes),
            Self::File { cwd, dir, path } => decode(&crate::web::local_image(cwd, dir, path)?),
        }
    }
}

struct Job {
    key: Id,
    src: Source,
}
struct Entry {
    seen: u64,
    image: Option<TextureHandle>,
}
struct Cache {
    sender: mpsc::SyncSender<Job>,
    done: mpsc::Receiver<(Id, Option<ColorImage>)>,
    stored: HashMap<Id, Entry>,
    loading: std::collections::HashSet<Id>,
    total_bytes: usize,
    clock: u64,
}

impl Cache {
    fn new(ctx: Context) -> Self {
        let (sender, requests) = mpsc::sync_channel::<Job>(128);
        let (images, done) = mpsc::sync_channel(256);
        let shared_rx = Arc::new(Mutex::new(requests));
        let workers = std::thread::available_parallelism().map(|n| n.get().clamp(2, 4)).unwrap_or(2);
        for idx in 0..workers {
            let rx = Arc::clone(&shared_rx);
            let tx = images.clone();
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("freehand-media-{idx}"))
                .stack_size(8 * 1024 * 1024)
                .spawn(move || {
                    while let Some(job) = rx.lock().ok().and_then(|g| g.recv().ok()) {
                        let loaded = std::panic::catch_unwind(|| job.src.load()).unwrap_or(None);
                        if tx.send((job.key, loaded)).is_err() {
                            break;
                        }
                        ctx.request_repaint();
                    }
                });
        }
        Self { sender, done, stored: Default::default(), loading: Default::default(), total_bytes: 0, clock: 0 }
    }

    fn remove_entry(&mut self, key: &Id) {
        if let Some(old) = self.stored.remove(key) {
            if let Some(tex) = &old.image {
                self.total_bytes = self.total_bytes.saturating_sub(tex.byte_size());
            }
        }
    }

    fn get(&mut self, ctx: &Context, key: Id, src: impl FnOnce() -> Source) -> Option<Option<TextureHandle>> {
        self.clock += 1;
        while let Ok((id, data)) = self.done.try_recv() {
            self.loading.remove(&id);
            let image = data.map(|pixels| ctx.load_texture("local picture", pixels, egui::TextureOptions::LINEAR));
            if let Some(tex) = &image {
                self.total_bytes += tex.byte_size();
            }
            if let Some(old) = self.stored.insert(id, Entry { seen: self.clock, image }) {
                if let Some(tex) = &old.image {
                    self.total_bytes = self.total_bytes.saturating_sub(tex.byte_size());
                }
            }
            while self.stored.len() > 1024 || self.total_bytes > 64 * 1024 * 1024 {
                let oldest = *self.stored.iter().min_by_key(|(_, e)| e.seen).unwrap().0;
                self.remove_entry(&oldest);
            }
        }
        if let Some(entry) = self.stored.get_mut(&key) {
            entry.seen = self.clock;
            return Some(entry.image.clone());
        }
        if !self.loading.contains(&key) {
            match self.sender.try_send(Job { key, src: src() }) {
                Ok(()) => {
                    self.loading.insert(key);
                }
                Err(mpsc::TrySendError::Full(_)) => {}
                Err(mpsc::TrySendError::Disconnected(_)) => return Some(None),
            }
        }
        None
    }
}

fn selected() -> Id {
    Id::unique("freehand-image-modal")
}
type Selection = (String, TextureHandle);

pub fn showing(ctx: &Context) -> bool {
    ctx.data(|d| d.get_temp::<Selection>(selected()).is_some())
}

pub fn modal(ctx: &Context) -> bool {
    let Some((alt, texture)) = ctx.data(|d| d.get_temp::<Selection>(selected())) else { return false };
    let size = ctx.content_rect().size() * 0.85;
    let r = egui::Modal::new(selected()).show(ctx, |ui| {
        let close = ui
            .horizontal(|ui| {
                let p = theme::pal(ui);
                let close = view::icon_button(ui, "close", 14.0, 24.0, p.muted, "Close").clicked();
                ui.add(egui::Label::new(alt).truncate());
                close
            })
            .inner;
        close || ui.add(egui::Image::new(&texture).max_size(size).sense(Sense::click())).clicked()
    });
    if r.should_close() || r.inner {
        ctx.data_mut(|d| d.remove::<Selection>(selected()));
    }
    true
}

fn cache(ui: &Ui) -> Arc<Mutex<Cache>> {
    let id = Id::unique("local-pictures");
    if let Some(existing) = ui.ctx().data(|d| d.get_temp::<Arc<Mutex<Cache>>>(id)) {
        return existing;
    }
    let ctx = ui.ctx().clone();
    ui.ctx().data_mut(|d| d.get_temp_mut_or_insert_with(id, || Arc::new(Mutex::new(Cache::new(ctx)))).clone())
}

pub fn formula(ui: &mut Ui, source: &str, width: f32, color: egui::Color32) {
    let (body, display) = super::math::parts(source);
    let key = Id::unique(("formula", body, display, color));
    let nat_key = key.with("nat");
    let prev_nat = ui.ctx().data(|d| d.get_temp::<Vec2>(nat_key));
    let size = prev_nat.map(|nat| nat * (width.max(1.) / nat.x).min(1.)).unwrap_or(egui::vec2(width.min(40.), 24.));
    let place = egui::Rect::from_min_size(ui.next_widget_position(), size);
    if !ui.is_rect_visible(place.expand(180.)) {
        ui.allocate_exact_size(size, Sense::hover());
        return;
    }
    let stored = cache(ui).lock().unwrap().get(ui.ctx(), key, || Source::Formula { body: body.into(), display, color });
    if let Some(Some(tex)) = &stored {
        let nat = tex.resolution_vec2() / 2.;
        let scale = (width.max(1.) / nat.x).min(1.);
        if prev_nat != Some(nat) {
            ui.ctx().data_mut(|d| d.insert_temp(nat_key, nat));
        }
        let r = ui.add(egui::Image::new(tex).fit_to_exact_size(nat * scale).sense(Sense::click()));
        if r.on_hover_text(format!("{source}\nClick to copy TeX")).clicked() {
            ui.ctx().copy_text(source.into());
        }
    } else {
        ui.add(egui::Label::new(egui::RichText::new(source).monospace().color(color)).wrap().selectable(true));
    }
}

fn show(ui: &mut Ui, key: Id, src: impl FnOnce() -> Source, label: &str, max: Vec2) {
    // Offscreen entries keep their layout, without endlessly reloading evicted large textures while scrolling.
    let remembered = key.with("size");
    let prev_size = ui.ctx().data(|d| d.get_temp::<Vec2>(remembered));
    let size = prev_size.unwrap_or(max);
    let place = egui::Rect::from_min_size(ui.next_widget_position(), size);
    if !ui.is_rect_visible(place.expand(180.)) {
        ui.allocate_exact_size(size, Sense::hover());
        return;
    }
    let cache = cache(ui);
    let stored = cache.lock().unwrap().get(ui.ctx(), key, src);
    match stored {
        Some(Some(tex)) => {
            let size = tex.resolution_vec2();
            let scale = (max.x / size.x).min(max.y / size.y).min(1.0);
            let scaled = size * scale;
            if prev_size != Some(scaled) {
                ui.ctx().data_mut(|d| d.insert_temp(remembered, scaled));
            }
            let response = ui
                .add(egui::Image::new(&tex).fit_to_exact_size(scaled).sense(Sense::click()).corner_radius(6))
                .on_hover_text(label);
            if response.clicked() {
                ui.ctx().data_mut(|d| d.insert_temp(selected(), (label.to_owned(), tex)));
            }
        }
        Some(None) => {
            let p = theme::pal(ui);
            let r = icons::icon(ui, "file", 17.0, p.muted).on_hover_text("Image unavailable. Click to try again.");
            if max.x > 100.0 {
                ui.label(egui::RichText::new(label).color(p.muted));
            }
            if r.interact(Sense::click()).clicked() {
                cache.lock().unwrap().remove_entry(&key);
                ui.ctx().request_repaint();
            }
        }
        None => {
            ui.add(egui::Spinner::new().size(17.0));
        }
    }
}

pub fn picture(ui: &mut Ui, chat: &Chat, raw: &str, alt: &str, thumb: bool) {
    let Some(dir) = chat.dir.as_ref() else { return };
    let work = chat
        .cfg
        .get("workdir")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| chat.cwd.clone());
    let key = Id::unique(("inline picture", dir, &work, raw));
    let max = if thumb { Vec2::splat(125.0) } else { egui::vec2(ui.available_width().max(1.0), 460.0) };
    let label = if alt.is_empty() { raw } else { alt };
    show(ui, key, || Source::File { cwd: work, dir: dir.clone(), path: raw.into() }, label, max);
}

pub fn strip(ui: &mut Ui, draft: &mut Draft, loading: bool) {
    if draft.files.is_empty() && !loading {
        return;
    }
    let p = theme::pal(ui);
    let mut remove = None;
    egui::ScrollArea::horizontal().id_salt("attachments").show(ui, |ui| {
        ui.horizontal(|ui| {
            for (i, item) in draft.files.iter().enumerate() {
                egui::Frame::new().fill(p.side).corner_radius(9).inner_margin(6).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let label = item.name();
                        match item {
                            Attachment::Image { data, hash, .. } => {
                                show(
                                    ui,
                                    Id::unique(("draft", hash)),
                                    || Source::Memory(data.clone()),
                                    label,
                                    Vec2::splat(44.),
                                );
                            }
                            Attachment::Local(_) => {
                                icons::icon(ui, "file", 18., p.muted);
                            }
                            Attachment::Text { .. } => {
                                icons::icon(ui, "wrap", 18., p.muted);
                            }
                        }
                        let detail = match item {
                            Attachment::Local(_) => "Local path".into(),
                            Attachment::Text { data, .. } => crate::inputs::size_text(data.len()),
                            Attachment::Image { data, .. } => crate::inputs::size_text(data.len()),
                        };
                        ui.vertical(|ui| {
                            ui.set_width(104.);
                            ui.add(
                                egui::Label::new(egui::RichText::new(label).font(theme::font_medium(12.))).truncate(),
                            )
                            .on_hover_text(label);
                            ui.label(egui::RichText::new(detail).font(theme::font(11.)).color(p.faint));
                        });
                        if view::icon_button(ui, "close", 12., 20., p.muted, "Remove attachment").clicked() {
                            remove = Some(i);
                        }
                    });
                });
            }
            if loading {
                ui.spinner();
                ui.label("Reading files…");
            }
        });
    });
    if let Some(i) = remove {
        draft.files.remove(i);
    }
    ui.add_space(6.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[derive(Debug)]
    struct Dropped(PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            panic!("read the file with the native limit")
        }
    }

    #[test]
    fn markdown_formulas_wrap_and_share_the_async_texture_cache_per_color() {
        use super::super::md;
        let ctx = Context::default();
        theme::install_fonts(&ctx);
        let b = md::parse(r"See [$5](https://example.org) then $x$ and $x$ or \[\frac{x}{y}\] and $\badCommand$.");
        let md::Block::Paragraph(spans) = &b[0] else { panic!() };
        let start = std::time::Instant::now();
        for (color, expected) in [(egui::Color32::WHITE, 3), (egui::Color32::BLACK, 6)] {
            loop {
                let mut loaded = false;
                let mut out = ctx.run_ui(Default::default(), |ui| {
                    ui.set_width(205.);
                    md::text(ui, spans, md::Look { size: md::SIZE, color, weight: 400 });
                    let c = cache(ui);
                    let state = c.lock().unwrap();
                    loaded = state.stored.len() == expected && state.loading.is_empty();
                    if loaded {
                        let images = state.stored.values().filter(|entry| entry.image.is_some()).count();
                        assert_eq!(images, expected / 3 * 2);
                    }
                });
                out.textures_delta.clear();
                if loaded {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(6));
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn a_clipboard_image_round_trips_and_is_accepted_only_with_the_editor_focused() {
        let pixels = ColorImage::filled([4, 3], egui::Color32::from_rgb(175, 80, 67));
        let image = paste(&pixels).unwrap();
        let Attachment::Image { data, .. } = &image else { panic!() };
        assert_eq!(decode(data).unwrap(), pixels);
        assert!(decode(b"not an image").is_none());
        let mut draft = Draft::default();
        let mut queue = Imports::default();
        let ctx = Context::default();
        let event = egui::Event::PasteImage(Arc::new(pixels));
        let (wake, wait) = mpsc::channel();
        let notify: Notify = Arc::new(move || {
            let _ = wake.send(());
        });
        for focus in [false, true] {
            let raw = egui::RawInput { events: vec![event.clone()], ..Default::default() };
            let mut out = ctx.run_ui(raw, |ui| {
                if focus {
                    ui.ctx().memory_mut(|m| m.request_focus(view::composer_id()));
                }
                input(&ctx, &mut draft, &mut queue, notify.clone());
            });
            out.textures_delta.clear();
            assert_eq!(queue.busy(), focus);
        }
        wait.recv_timeout(Duration::from_secs(4)).unwrap();
        assert!(queue.poll(&mut draft).is_none());
        assert!(!queue.busy());
        assert_eq!(draft.files, [image]);
    }

    #[test]
    fn dropped_files_stay_with_their_draft_and_shift_drop_inserts_quoted_paths_without_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file name.txt");
        std::fs::write(&path, "some text").unwrap();
        let ctx = Context::default();
        let (wake, wait) = mpsc::channel();
        let notify: Notify = Arc::new(move || {
            let _ = wake.send(());
        });
        let mut imports = Imports::default();
        let mut first = Draft::default();
        let mut other = Draft::plain("你好");
        for shift in [false, true] {
            let file = if shift { PathBuf::from("/not here.md") } else { path.clone() };
            let raw = egui::RawInput {
                events: vec![egui::Event::ModifiersChanged(egui::Modifiers { shift, ..Default::default() })],
                dropped_files: vec![Arc::new(Dropped(file))],
                ..Default::default()
            };
            let draft = if shift { &mut other } else { &mut first };
            let mut out = ctx.run_ui(raw, |_| input(&ctx, draft, &mut imports, notify.clone()));
            out.textures_delta.clear();
        }
        wait.recv_timeout(Duration::from_secs(4)).unwrap();
        assert!(imports.poll(&mut first).is_none());
        assert!(!imports.busy());
        assert_eq!(first.files.len(), 1);
        assert_eq!(first.files[0].name(), "file name.txt");
        assert!(other.files.is_empty());
        assert_eq!(other.text, "你好 \"/not here.md\" ");
    }

    #[test]
    fn only_local_images_are_decoded_and_markdown_preserves_the_alt_text() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let png = ColorImage::filled([12, 4], egui::Color32::WHITE);
        let Attachment::Image { data, .. } = paste(&png).unwrap() else { panic!() };
        std::fs::write(path.join("a b.png"), &data).unwrap();
        std::fs::write(path.join("bad.png"), "<html>").unwrap();
        let src = |raw: &str| Source::File { cwd: path.into(), dir: path.into(), path: raw.into() };
        assert_eq!(src("a%20b.png").load().unwrap(), png);
        for other in ["https://example.invalid/image.png", "//remote/a.png", "file://remote/a.png", "data:,", "bad.png"]
        {
            assert!(src(other).load().is_none());
        }
        use crate::gui::md::{parse, Block};
        let parts = parse("Here ![**Plot** A](a%20b.png) end");
        assert!(matches!(parts.as_slice(),[Block::Paragraph(_),Block::Image{path,alt},Block::Paragraph(_)]
            if path=="a%20b.png" && alt=="Plot A"));
        assert!(matches!(parse("`![x](a.png)`").as_slice(), [Block::Paragraph(_)]));
    }
}
