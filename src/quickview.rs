//! Quick view (Shift+F3): the inactive pane previews the entry under the
//! active pane's cursor. Text and binary files show as in the F3 viewer,
//! images are drawn scaled to fit, and folders show what they hold.
//!
//! Everything is read on a worker thread. Moving the cursor starts a new
//! read and drops the result of the old one.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Sense, StrokeKind, TextStyle, vec2};
use egui::text::{LayoutJob, TextFormat};

use crate::archive;
use crate::entries::{self, Entry};
use crate::theme::PaneColors;
use crate::viewer;

/// Bytes read for a text or hex preview.
const PREVIEW_BYTES: usize = 1024 * 1024;
/// Images bigger than this are not decoded for a preview.
const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
/// Longest side of a preview texture. Bigger images are scaled down so
/// the GPU accepts them and the preview does not hold a huge texture.
const MAX_PREVIEW_SIDE: u32 = 4096;
/// How often a folder count in progress is shown.
const DIR_UPDATE_INTERVAL: Duration = Duration::from_millis(150);

const IMAGE_EXTENSIONS: [&str; 8] = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "jfif"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub done: bool,
}

enum Loaded {
    Text(Box<viewer::Loaded>),
    Image {
        image: egui::ColorImage,
        /// Width and height of the original image.
        dims: [u32; 2],
        size: u64,
    },
}

enum Content {
    /// Nothing under the cursor, or "..".
    Empty,
    Loading(Receiver<Result<Loaded, String>>),
    Text(Box<viewer::Loaded>),
    Image {
        texture: egui::TextureHandle,
        dims: [u32; 2],
        size: u64,
    },
    Folder {
        rx: Option<Receiver<DirStats>>,
        stats: DirStats,
        /// Folders inside an archive are not counted.
        in_archive: bool,
    },
    Failed(String),
}

pub struct QuickView {
    target: Option<PathBuf>,
    content: Content,
    /// Stops the folder count of the previous target.
    cancel: Arc<AtomicBool>,
}

impl Default for QuickView {
    fn default() -> Self {
        QuickView {
            target: None,
            content: Content::Empty,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Drop for QuickView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl QuickView {
    /// Points the preview at `entry` (the active pane's cursor entry).
    /// Starts reading when it changed.
    pub fn set_target(&mut self, ctx: &egui::Context, entry: Option<&Entry>) {
        let path = entry.filter(|e| !e.is_parent).map(|e| e.path.clone());
        if path == self.target {
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.target = path;
        let max_side = ctx
            .input(|i| i.max_texture_side)
            .min(MAX_PREVIEW_SIDE as usize) as u32;
        self.content = match entry.filter(|e| !e.is_parent) {
            None => Content::Empty,
            Some(e) if e.is_dir => self.start_folder(&e.path),
            Some(e) => start_file(&e.path, e.size, max_side),
        };
    }

    fn start_folder(&self, path: &Path) -> Content {
        if !path.is_dir() {
            return Content::Folder {
                rx: None,
                stats: DirStats::default(),
                in_archive: true,
            };
        }
        let (tx, rx) = mpsc::channel();
        let (path, cancel) = (path.to_path_buf(), self.cancel.clone());
        let spawned = std::thread::Builder::new()
            .name("omc-quickview-dir".into())
            .spawn(move || count_dir(&path, &cancel, &mut |s| tx.send(s).is_ok()));
        Content::Folder {
            rx: spawned.is_ok().then_some(rx),
            stats: DirStats::default(),
            in_archive: false,
        }
    }

    /// Picks up finished reads. Returns whether one is still running.
    fn poll(&mut self, ctx: &egui::Context) -> bool {
        match &mut self.content {
            Content::Loading(rx) => match rx.try_recv() {
                Ok(Ok(Loaded::Text(l))) => self.content = Content::Text(l),
                Ok(Ok(Loaded::Image { image, dims, size })) => {
                    let texture = ctx.load_texture("quickview", image, Default::default());
                    self.content = Content::Image {
                        texture,
                        dims,
                        size,
                    };
                }
                Ok(Err(e)) => self.content = Content::Failed(e),
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => {
                    self.content = Content::Failed("preview reader stopped".into());
                }
            },
            Content::Folder {
                rx: Some(rx),
                stats,
                ..
            } => {
                while let Ok(s) = rx.try_recv() {
                    *stats = s;
                }
                if stats.done {
                    if let Content::Folder { rx, .. } = &mut self.content {
                        *rx = None;
                    }
                } else {
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    /// Draws the preview into `ui`, which should be exactly the pane's area.
    pub fn show(&mut self, ui: &mut egui::Ui, colors: &PaneColors) {
        if self.poll(ui.ctx()) {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        let full = ui.max_rect();
        // Swallow clicks so the preview does not take the focus.
        ui.interact(full, ui.scope_id().with("quickview_bg"), Sense::click());

        let title = match &self.target {
            Some(p) => format!("Quick view: {}", display_name(p)),
            None => "Quick view".to_string(),
        };
        let h = ui.text_style_height(&TextStyle::Body) + 8.0;
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
        ui.painter().rect_filled(bar, 2.0, colors.header_bg);
        ui.painter().with_clip_rect(bar).text(
            egui::pos2(bar.left() + 6.0, bar.center().y),
            egui::Align2::LEFT_CENTER,
            title,
            TextStyle::Body.resolve(ui.style()),
            colors.header,
        );

        let status_h = ui.text_style_height(&TextStyle::Small) + 6.0;
        let body_h = (ui.available_height() - status_h - ui.spacing().item_spacing.y).max(0.0);
        let body = egui::Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), body_h));
        let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(body.shrink(4.0)));
        body_ui.set_clip_rect(body);
        let status = self.body(&mut body_ui);
        ui.allocate_exact_size(vec2(body.width(), body_h), Sense::hover());

        let (line, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), status_h), Sense::hover());
        let inner = line.shrink2(vec2(2.0, 0.0));
        ui.painter().rect_filled(inner, 0.0, colors.header_bg);
        ui.painter().with_clip_rect(inner).text(
            egui::pos2(inner.left() + 4.0, inner.center().y),
            egui::Align2::LEFT_CENTER,
            status,
            TextStyle::Small.resolve(ui.style()),
            colors.header,
        );
        ui.painter().rect_stroke(
            full,
            2.0,
            ui.visuals().widgets.noninteractive.bg_stroke,
            StrokeKind::Inside,
        );
    }

    /// Draws the content; returns the status line text.
    fn body(&mut self, ui: &mut egui::Ui) -> String {
        let weak = ui.visuals().weak_text_color();
        let salt = self.target.clone().unwrap_or_default();
        match &self.content {
            Content::Empty => {
                ui.label(
                    RichText::new("Move the cursor to a file or folder. Shift+F3 closes.")
                        .color(weak),
                );
                String::new()
            }
            Content::Loading(_) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading…");
                });
                String::new()
            }
            Content::Failed(e) => {
                ui.colored_label(ui.visuals().error_fg_color, e);
                String::new()
            }
            Content::Folder {
                stats, in_archive, ..
            } => {
                let name = self.target.as_deref().map(display_name).unwrap_or_default();
                ui.label(RichText::new(format!("Folder {name}")).strong());
                ui.add_space(6.0);
                if *in_archive {
                    ui.label(
                        RichText::new("A folder inside an archive. Space computes its size.")
                            .color(weak),
                    );
                    return String::new();
                }
                ui.label(format!("{} files, {} folders", stats.files, stats.dirs));
                ui.label(format!("{} in total", entries::format_size(stats.bytes)));
                if !stats.done {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("counting…").color(weak));
                    });
                }
                String::new()
            }
            Content::Image {
                texture,
                dims,
                size,
            } => {
                let image = egui::Image::new(texture)
                    .max_size(ui.available_size())
                    .maintain_aspect_ratio(true)
                    .fit_to_exact_size(ui.available_size());
                ui.centered_and_justified(|ui| ui.add(image));
                format!("{}×{}, {}", dims[0], dims[1], entries::format_size(*size))
            }
            Content::Text(l) => {
                let font = TextStyle::Monospace.resolve(ui.style());
                let row_h = ui.text_style_height(&TextStyle::Monospace);
                let fg = ui.visuals().text_color();
                let area = egui::ScrollArea::both()
                    .id_salt(("quickview", salt))
                    .auto_shrink([false, false]);
                if l.binary {
                    let accent = ui.visuals().hyperlink_color;
                    let data = l.data.as_slice();
                    area.show_rows(ui, row_h, viewer::hex_row_count(data.len()), |ui, range| {
                        for r in range {
                            let (off, hex, ascii) =
                                viewer::hex_line_parts(data, r * viewer::HEX_BYTES_PER_ROW);
                            let mut job = LayoutJob::default();
                            job.append(&off, 0.0, fmt(&font, weak));
                            job.append(&hex, 12.0, fmt(&font, fg));
                            job.append(&ascii, 12.0, fmt(&font, accent));
                            ui.add(egui::Label::new(job).extend());
                        }
                    });
                } else {
                    let starts = l.line_starts.as_slice();
                    area.show_rows(ui, row_h, starts.len(), |ui, range| {
                        for r in range {
                            let s = viewer::row_text(&l.text, starts, r);
                            let s = &s[..s.floor_char_boundary(4096)];
                            ui.add(
                                egui::Label::new(RichText::new(s).font(font.clone()).color(fg))
                                    .extend(),
                            );
                        }
                    });
                }
                let what = if l.binary {
                    "binary".to_string()
                } else {
                    format!("{} lines", l.line_starts.len())
                };
                if l.truncated {
                    format!(
                        "{what} in the first {} of {}, F3 shows more",
                        entries::format_size(l.data.len() as u64),
                        entries::format_size(l.file_size)
                    )
                } else {
                    format!("{what}, {}", entries::format_size(l.file_size))
                }
            }
        }
    }
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .is_some_and(|e| IMAGE_EXTENSIONS.contains(&e.as_str()))
}

fn start_file(path: &Path, size: Option<u64>, max_side: u32) -> Content {
    if is_image(path) && size.is_some_and(|s| s > MAX_IMAGE_BYTES) {
        return Content::Failed(format!(
            "The image is {}; quick view decodes images up to {}.",
            entries::format_size(size.unwrap_or(0)),
            entries::format_size(MAX_IMAGE_BYTES)
        ));
    }
    let (tx, rx) = mpsc::channel();
    let p = path.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("omc-quickview".into())
        .spawn(move || {
            let _ = tx.send(load(&p, max_side));
        });
    match spawned {
        Ok(_) => Content::Loading(rx),
        Err(e) => Content::Failed(format!("cannot start the preview: {e}")),
    }
}

/// Reads a file (or archive member) for the preview. Blocking.
fn load(path: &Path, max_side: u32) -> Result<Loaded, String> {
    if is_image(path) {
        let (data, size) =
            archive::read_head(path, MAX_IMAGE_BYTES as usize + 1).map_err(|e| e.to_string())?;
        if data.len() as u64 > MAX_IMAGE_BYTES {
            return Err("The image is too big for quick view.".into());
        }
        let (image, dims) = decode_image(&data, max_side)?;
        return Ok(Loaded::Image { image, dims, size });
    }
    viewer::load(path, PREVIEW_BYTES).map(|l| Loaded::Text(Box::new(l)))
}

/// Decodes an image and scales it down so neither side exceeds
/// `max_side`. Returns the pixels and the original width and height.
fn decode_image(data: &[u8], max_side: u32) -> Result<(egui::ColorImage, [u32; 2]), String> {
    let img = image::load_from_memory(data).map_err(|e| format!("cannot decode the image: {e}"))?;
    let dims = [img.width(), img.height()];
    let img = if dims[0] > max_side || dims[1] > max_side {
        img.resize(max_side, max_side, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = img.into_rgba8();
    let px = [rgba.width() as usize, rgba.height() as usize];
    Ok((
        egui::ColorImage::from_rgba_unmultiplied(px, rgba.as_raw()),
        dims,
    ))
}

/// Counts the files, folders and bytes under `dir` without following
/// symlinks. `send` gets running totals now and then and the final ones
/// with `done` set; it returns false to stop.
pub fn count_dir(dir: &Path, cancel: &AtomicBool, send: &mut dyn FnMut(DirStats) -> bool) {
    let mut s = DirStats::default();
    let mut last = Instant::now();
    for entry in walkdir::WalkDir::new(dir).follow_links(false).min_depth(1) {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let Ok(entry) = entry else { continue };
        let ft = entry.file_type();
        if ft.is_dir() {
            s.dirs += 1;
        } else {
            s.files += 1;
            if ft.is_file() {
                s.bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        if last.elapsed() >= DIR_UPDATE_INTERVAL {
            last = Instant::now();
            if !send(s) {
                return;
            }
        }
    }
    s.done = true;
    send(s);
}

fn display_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

fn fmt(font: &egui::FontId, color: egui::Color32) -> TextFormat {
    TextFormat {
        font_id: font.clone(),
        color,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn counts_a_folder() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("a/b")).unwrap();
        fs::write(t.path().join("a/one"), b"123").unwrap();
        fs::write(t.path().join("a/b/two"), b"45").unwrap();
        let mut last = DirStats::default();
        count_dir(t.path(), &AtomicBool::new(false), &mut |s| {
            last = s;
            true
        });
        assert_eq!(
            last,
            DirStats {
                files: 2,
                dirs: 2,
                bytes: 5,
                done: true
            }
        );
    }

    #[test]
    fn loads_text_images_and_archive_members() {
        let t = tempfile::tempdir().unwrap();
        let txt = t.path().join("a.txt");
        fs::write(&txt, b"one\ntwo\n").unwrap();
        match load(&txt, 64).unwrap() {
            Loaded::Text(l) => assert_eq!(l.line_starts.len(), 2),
            Loaded::Image { .. } => panic!("text expected"),
        }
        let png = t.path().join("p.PNG");
        image::RgbaImage::new(3, 2)
            .save_with_format(&png, image::ImageFormat::Png)
            .unwrap();
        let size = fs::metadata(&png).unwrap().len();
        match load(&png, 64).unwrap() {
            Loaded::Image {
                image,
                dims,
                size: s,
            } => {
                assert_eq!((image.resolution(), dims, s), ([3, 2], [3, 2], size));
            }
            Loaded::Text(_) => panic!("image expected"),
        }
        let fake = t.path().join("fake.png");
        fs::write(&fake, b"\x89PNG fake").unwrap();
        assert!(load(&fake, 64).is_err());
        let z = t.path().join("z.zip");
        crate::archive::tests::make_zip(&z, &[("in/n.txt", b"zipped")]);
        match load(&z.join("in").join("n.txt"), 64).unwrap() {
            Loaded::Text(l) => assert_eq!(l.text, "zipped"),
            Loaded::Image { .. } => panic!("text expected"),
        }
    }

    #[test]
    fn large_images_are_scaled_to_the_texture_limit() {
        let t = tempfile::tempdir().unwrap();
        let png = t.path().join("wide.png");
        image::RgbaImage::new(400, 100)
            .save_with_format(&png, image::ImageFormat::Png)
            .unwrap();
        match load(&png, 100).unwrap() {
            Loaded::Image { image, dims, .. } => {
                assert_eq!(dims, [400, 100]);
                assert_eq!(image.resolution(), [100, 25]);
            }
            Loaded::Text(_) => panic!("image expected"),
        }
    }

    #[test]
    fn target_changes_restart_the_preview() {
        let ctx = egui::Context::default();
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("a.txt"), b"x").unwrap();
        let file = Entry::from_path(&t.path().join("a.txt"));
        let dir = Entry::from_path(t.path());
        let mut q = QuickView::default();
        q.set_target(&ctx, Some(&file));
        assert!(matches!(q.content, Content::Loading(_)));
        for _ in 0..200 {
            if !q.poll(&ctx) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(q.content, Content::Text(_)));
        // The same target keeps the loaded content.
        q.set_target(&ctx, Some(&file));
        assert!(matches!(q.content, Content::Text(_)));
        q.set_target(&ctx, Some(&dir));
        assert!(matches!(
            q.content,
            Content::Folder {
                in_archive: false,
                ..
            }
        ));
        q.set_target(&ctx, Some(&Entry::parent(t.path())));
        assert!(matches!(q.content, Content::Empty));
    }
}
