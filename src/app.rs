//! The application: two panes, the function-key bar, dialogs, background
//! operations, the viewer and the find window.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{
    self, Color32, Event, Id, InputState, Key, Modifiers, RichText, TextStyle, Theme,
    ThemePreference, ViewportCommand, vec2,
};

use crate::archive;
use crate::config::{self, Config};
use crate::entries;
use crate::icons;
use crate::launch;
use crate::ops::{
    self, ConflictChoice, ConflictPolicy, FindMessage, FindQuery, OpHandle, OpMessage, Progress,
};
use crate::pane::{EnterResult, Pane, PaneOutput};
use crate::quickview::QuickView;
use crate::theme::{self, Palette, PaletteSource, PaneColors, THEMES, WAL_THEME};
use crate::viewer::Viewer;

const WAL_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const STATUS_TIMEOUT: Duration = Duration::from_secs(8);
/// Errors listed in the summary dialog after an operation.
const MAX_ERRORS_SHOWN: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransferKind {
    Copy,
    Move,
    /// Pack the sources into a new archive.
    Pack,
}

enum Dialog {
    Transfer {
        kind: TransferKind,
        sources: Vec<PathBuf>,
        target: String,
        focus: bool,
    },
    MkDir {
        name: String,
        focus: bool,
    },
    /// Shift+F2: type or paste a path for the active pane.
    GoTo {
        path: String,
        focus: bool,
    },
    /// Mark (+) or unmark (-) by pattern.
    Select {
        mark: bool,
        pattern: String,
        files_only: bool,
        focus: bool,
    },
    Delete {
        sources: Vec<PathBuf>,
        to_trash: bool,
    },
    Message {
        title: String,
        lines: Vec<String>,
    },
    Favourites {
        selected: usize,
    },
    Themes {
        selected: usize,
        original: usize,
        scroll_to_selected: bool,
    },
    Help {
        tab: usize,
    },
}

struct PendingConflict {
    src: PathBuf,
    dst: PathBuf,
    reply: Sender<ConflictChoice>,
}

struct PendingPassword {
    archive: PathBuf,
    wrong: bool,
    text: String,
    focus: bool,
    reply: Sender<String>,
}

struct RunningOp {
    handle: OpHandle,
    title: String,
    progress: Progress,
    errors: Vec<String>,
    conflict: Option<PendingConflict>,
    password: Option<PendingPassword>,
    /// After finishing, put the active pane's cursor on this path if it is
    /// in the listed directory.
    select_after: Option<PathBuf>,
    /// Open this file with the system opener once the operation succeeded
    /// (a file extracted from an archive to a temp folder).
    open_after: Option<PathBuf>,
    cancel_requested: bool,
}

struct FindState {
    pattern: String,
    content: String,
    include_hidden: bool,
    root: PathBuf,
    results: Vec<PathBuf>,
    selected: usize,
    rx: Option<Receiver<FindMessage>>,
    cancel: Option<Arc<AtomicBool>>,
    status: String,
    focus: bool,
    scroll_to_selected: bool,
}

impl FindState {
    fn stop(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.store(true, Ordering::SeqCst);
        }
        self.rx = None;
    }

    fn running(&self) -> bool {
        self.rx.is_some()
    }
}

impl Drop for FindState {
    fn drop(&mut self) {
        self.stop();
    }
}

struct StatusMsg {
    text: String,
    error: bool,
    at: Instant,
}

pub struct OmegaApp {
    config: Config,
    /// Where the app saves settings.
    config_path: PathBuf,
    panes: [Pane; 2],
    active: usize,
    nerd: bool,
    active_theme: usize,
    wal_path: Option<PathBuf>,
    palette: Option<Palette>,
    wal_mtime: Option<SystemTime>,
    last_wal_check: Instant,
    colors: PaneColors,
    colors_theme: Option<Theme>,
    dialog: Option<Dialog>,
    viewer: Option<Viewer>,
    op: Option<RunningOp>,
    find: Option<FindState>,
    status: Option<StatusMsg>,
    tab_pressed: bool,
    title: String,
    /// Set when config.toml failed to parse; saving is disabled then.
    config_error: Option<String>,
    /// The window close was deferred until the running operation stops.
    close_after_op: bool,
    /// Shift+F3: the inactive pane previews the active pane's cursor entry.
    quick_view: Option<QuickView>,
    /// Alt+F1: only the active pane is shown. Alt+F2 shows both again.
    single_pane: bool,
    /// Last pattern and "files only" choice of the + / - dialog.
    select_pattern: String,
    select_files_only: bool,
}

impl OmegaApp {
    /// `config_error` is the parse error of an existing config.toml. While it
    /// is set, settings changes are not saved, so the user's file survives.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: Config,
        config_error: Option<String>,
    ) -> Self {
        let mut app = Self::with_context(&cc.egui_ctx, config, config::config_path());
        if let Some(e) = config_error {
            app.set_status(
                format!("{e}; using defaults, settings will not be saved"),
                true,
            );
            app.config_error = Some(e);
        }
        app
    }

    fn with_context(ctx: &egui::Context, config: Config, config_path: PathBuf) -> Self {
        let fonts = icons::find_nerd_font_candidates(config.font_path.as_deref());
        let ui_font_spec = config.ui_font.as_deref().filter(|s| !s.trim().is_empty());
        let ui_font = ui_font_spec.map(icons::resolve_ui_font);
        let ui_font_path = ui_font.as_ref().and_then(|r| r.as_ref().ok());
        let (nerd, ui_loaded) = icons::install_app_fonts(
            ctx,
            ui_font_path.map(PathBuf::as_path),
            fonts.iter().map(PathBuf::as_path),
        );
        let font_error = match (&ui_font, ui_loaded) {
            (Some(Err(e)), _) => Some(format!("{e}; using Hack")),
            (Some(Ok(p)), false) => {
                Some(format!("ui_font {} is not usable; using Hack", p.display()))
            }
            _ => None,
        };
        apply_font_size(ctx, config.font_size);
        egui_extras::install_image_loaders(ctx);

        let wal_path = config
            .wal_colors_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(config::expand_tilde);

        let date_desc_dirs = config.sorting_defaults.by_date_desc_dirs();
        let make_pane = |path: &str, cols| {
            let mut pane = Pane::new(
                config::resolve_start_path(path),
                cols,
                config.sort,
                config.sort_descending,
                config.show_hidden,
            );
            pane.set_date_desc_dirs(date_desc_dirs.clone());
            pane
        };
        let panes = [
            make_pane(&config.left_path, config.left_columns),
            make_pane(&config.right_path, config.right_columns),
        ];

        let single_pane = config.pane_layout == config::PaneLayout::Single;
        let mut app = OmegaApp {
            colors: theme::pane_colors(None, &egui::Visuals::dark()),
            active: config.active_pane.index(),
            config,
            panes,
            nerd,
            active_theme: WAL_THEME,
            wal_path,
            palette: None,
            wal_mtime: None,
            last_wal_check: Instant::now(),
            colors_theme: None,
            dialog: None,
            viewer: None,
            op: None,
            find: None,
            status: None,
            tab_pressed: false,
            title: String::new(),
            config_path,
            config_error: None,
            close_after_op: false,
            quick_view: None,
            single_pane,
            select_pattern: "*".to_string(),
            select_files_only: true,
        };
        let configured_theme = THEMES
            .iter()
            .position(|choice| choice.name == app.config.ui_theme);
        let theme_result = match configured_theme {
            Some(index) => app.set_ui_theme(ctx, index),
            None => Err(format!("Unknown ui_theme {:?}.", app.config.ui_theme)),
        };
        if let Some(e) = font_error {
            app.set_status(e, true);
        }
        if let Err(e) = theme_result {
            let _ = app.set_ui_theme(ctx, WAL_THEME);
            app.set_status(
                format!("{e} Check ui_theme and colors in config.toml. Using Wal."),
                true,
            );
        }
        if !app.nerd && app.status.is_none() {
            app.set_status(
                "No Nerd Font found: install one or set font_path for file icons",
                false,
            );
        }
        app
    }

    // -----------------------------------------------------------------------
    // Theme
    // -----------------------------------------------------------------------

    fn set_ui_theme(&mut self, ctx: &egui::Context, index: usize) -> Result<(), String> {
        self.palette = match &THEMES[index].source {
            PaletteSource::Wal => {
                self.wal_mtime = theme::wal_mtime(self.wal_path.as_deref());
                self.last_wal_check = Instant::now();
                theme::load_wal(self.wal_path.as_deref())
            }
            PaletteSource::BuiltIn(palette) => Some(palette.clone()),
            PaletteSource::Custom => Some(self.config.ui_colors.palette()?),
        };
        self.active_theme = index;
        self.apply_theme(ctx);
        Ok(())
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        let system_dark = ctx.system_theme().map(|t| t == Theme::Dark).unwrap_or(true);
        match &self.palette {
            Some(p) => {
                let v = theme::visuals(Some(p), system_dark);
                let dark = v.dark_mode;
                ctx.set_visuals_of(Theme::Dark, v.clone());
                ctx.set_visuals_of(Theme::Light, v);
                ctx.set_theme(if dark { Theme::Dark } else { Theme::Light });
            }
            None => {
                ctx.set_visuals_of(Theme::Dark, theme::visuals(None, true));
                ctx.set_visuals_of(Theme::Light, theme::visuals(None, false));
                ctx.set_theme(ThemePreference::System);
            }
        }
        self.refresh_colors(ctx);
        ctx.request_repaint();
    }

    fn refresh_colors(&mut self, ctx: &egui::Context) {
        let visuals = ctx.global_style().visuals.clone();
        self.colors = theme::pane_colors(self.palette.as_ref(), &visuals);
        self.colors_theme = Some(ctx.theme());
    }

    /// Re-applies the theme when the wal colors change on disk or the
    /// system switches between dark and light.
    fn check_theme(&mut self, ctx: &egui::Context) {
        if self.active_theme == WAL_THEME && self.last_wal_check.elapsed() >= WAL_CHECK_INTERVAL {
            self.last_wal_check = Instant::now();
            let m = theme::wal_mtime(self.wal_path.as_deref());
            if m != self.wal_mtime {
                self.wal_mtime = m;
                self.palette = theme::load_wal(self.wal_path.as_deref());
                self.apply_theme(ctx);
            }
        }
        if self.colors_theme != Some(ctx.theme()) {
            self.refresh_colors(ctx);
        }
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    fn set_status(&mut self, text: impl Into<String>, error: bool) {
        let text = text.into();
        if error {
            eprintln!("omegacommander: {text}");
        }
        self.status = Some(StatusMsg {
            text,
            error,
            at: Instant::now(),
        });
    }

    fn active_pane(&mut self) -> &mut Pane {
        &mut self.panes[self.active]
    }

    /// Whether the main panes should receive keyboard input.
    fn main_mode(&self, ctx: &egui::Context) -> bool {
        self.dialog.is_none()
            && self.op.is_none()
            && self.find.is_none()
            && self.viewer.is_none()
            && !ctx.text_edit_focused()
    }

    /// Copies pane settings into the config and saves it. The start paths
    /// and `show_hidden` (the startup default) are never touched.
    fn persist_pane_settings(&mut self, from: usize) {
        (self.config.sort, self.config.sort_descending) = self.panes[from].base_sort();
        self.config.left_columns = self.panes[0].columns;
        self.config.right_columns = self.panes[1].columns;
        self.save_config();
    }

    /// Saves the config unless the user's file failed to parse.
    fn save_config(&mut self) {
        if self.config_error.is_some() {
            self.set_status("config.toml has errors; settings not saved", true);
            return;
        }
        if let Err(e) = self.config.save_to(&self.config_path) {
            self.set_status(format!("cannot save config: {e}"), true);
        }
    }

    /// Adds the active pane's folder to the favourites, if not there yet.
    fn add_favourite(&mut self) {
        let path = self.panes[self.active].path.display().to_string();
        if self.config.favourites.contains(&path) {
            self.set_status(format!("{path} is already a favourite"), false);
            return;
        }
        self.config.favourites.push(path);
        self.save_config();
    }

    /// Opens favourite `i` in the active pane. Returns whether it worked.
    fn open_favourite(&mut self, i: usize) -> bool {
        let Some(fav) = self.config.favourites.get(i) else {
            return false;
        };
        let dir = config::expand_tilde(fav);
        match self.panes[self.active].navigate(&dir, None) {
            Ok(()) => true,
            Err(e) => {
                self.set_status(e, true);
                false
            }
        }
    }

    fn refresh_panes(&mut self) {
        for p in &mut self.panes {
            p.refresh();
        }
    }

    // -----------------------------------------------------------------------
    // Commands
    // -----------------------------------------------------------------------

    fn cmd_enter(&mut self) {
        match self.active_pane().enter() {
            EnterResult::OpenFile(path) => {
                if let Some(index) = self.panes[self.active].archive_index() {
                    self.open_from_archive(index, &path);
                } else if let Err(e) = launch::open_file(&self.config, &path) {
                    self.set_status(e, true);
                }
            }
            EnterResult::Nothing => {
                if let Some(e) = self.active_pane().error.clone() {
                    self.set_status(e, true);
                }
            }
            EnterResult::Navigated => {}
        }
    }

    /// Extracts a file from the active pane's archive to a temp folder, then
    /// opens it with the system opener.
    fn open_from_archive(&mut self, index: Arc<archive::Index>, path: &Path) {
        let Some(member) = archive::member_of(&index.archive, path) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("omegacommander-{}", std::process::id()));
        let dst = dir.join(display_name(path));
        let handle =
            ops::spawn_extract(index, vec![member], dst.clone(), ConflictPolicy::Overwrite);
        self.start_op(handle, format!("Extracting {}", display_name(path)), None);
        if let Some(op) = self.op.as_mut() {
            op.open_after = Some(dst);
        }
    }

    /// Archives are read-only. When the active pane is inside one, shows
    /// why `what` cannot run and returns true.
    fn refuse_in_archive(&mut self, what: &str) -> bool {
        if self.panes[self.active].archive_index().is_none() {
            return false;
        }
        self.set_status(
            format!("{what}: archives are read-only. F5 extracts files"),
            true,
        );
        true
    }

    fn cursor_file(&mut self) -> Option<PathBuf> {
        let e = self.active_pane().cursor_entry()?;
        if e.is_parent || e.is_dir {
            None
        } else {
            Some(e.path.clone())
        }
    }

    fn cmd_view(&mut self) {
        let in_archive = self.panes[self.active].archive_index().is_some();
        match self.cursor_file() {
            Some(p) if !in_archive && !std::fs::metadata(&p).is_ok_and(|m| m.is_file()) => {
                self.set_status(format!("{}: not a regular file", display_name(&p)), true);
            }
            Some(p) => self.viewer = Some(Viewer::open(&p)),
            None => {
                // F3 on a directory enters it, like Total Commander.
                if self.active_pane().cursor_entry().is_some_and(|e| e.is_dir) {
                    self.cmd_enter();
                }
            }
        }
    }

    fn cmd_edit(&mut self) {
        if self.refuse_in_archive("Edit") {
            return;
        }
        let Some(p) = self.cursor_file() else {
            self.set_status("F4: put the cursor on a file", true);
            return;
        };
        match launch::edit_file(&self.config, &p) {
            Ok(msg) => self.set_status(format!("Edit {}: {msg}", display_name(&p)), false),
            Err(e) => self.set_status(format!("Edit failed: {e}"), true),
        }
    }

    fn cmd_transfer(&mut self, kind: TransferKind, rename_in_place: bool) {
        let in_archive = self.panes[self.active].archive_index().is_some();
        let other_in_archive = self.panes[1 - self.active].archive_index().is_some();
        if in_archive && kind != TransferKind::Copy {
            let what = if kind == TransferKind::Pack {
                "Pack"
            } else {
                "Move"
            };
            self.refuse_in_archive(what);
            return;
        }
        let sources = self.panes[self.active].selection();
        if sources.is_empty() {
            self.set_status("Nothing selected", true);
            return;
        }
        let here = self.panes[self.active].path.clone();
        let other = self.panes[1 - self.active].path.clone();
        if kind == TransferKind::Pack {
            let base = match sources.as_slice() {
                [one] if one.is_dir() => display_name(one),
                [one] => one
                    .file_stem()
                    .map_or_else(|| display_name(one), |s| s.to_string_lossy().into_owned()),
                _ => here
                    .file_name()
                    .map_or("archive".to_string(), |n| n.to_string_lossy().into_owned()),
            };
            let dir = if other_in_archive { &here } else { &other };
            let target = dir.join(format!("{base}.zip")).display().to_string();
            self.dialog = Some(Dialog::Transfer {
                kind,
                sources,
                target,
                focus: true,
            });
            return;
        }
        if other_in_archive && !rename_in_place {
            self.set_status(
                "Cannot copy or move into an archive. Alt+F5 packs files into a new one",
                true,
            );
            return;
        }
        let target = if sources.len() == 1 && (rename_in_place || other == here) {
            // Same directory on both sides: offer a new name instead.
            display_name(&sources[0])
        } else {
            let mut s = other.display().to_string();
            if !s.ends_with(std::path::MAIN_SEPARATOR) {
                s.push(std::path::MAIN_SEPARATOR);
            }
            s
        };
        self.dialog = Some(Dialog::Transfer {
            kind,
            sources,
            target,
            focus: true,
        });
    }

    fn start_transfer(&mut self, kind: TransferKind, sources: Vec<PathBuf>, target: &str) {
        let target = target.trim();
        if target.is_empty() {
            self.set_status("No target given", true);
            return;
        }
        let mut target_path = config::expand_tilde(target);
        // Keep a trailing separator: it tells ops the target is a directory.
        if (target.ends_with('/') || target.ends_with(std::path::MAIN_SEPARATOR))
            && !target_path
                .as_os_str()
                .to_string_lossy()
                .ends_with(['/', std::path::MAIN_SEPARATOR])
        {
            let mut s = target_path.into_os_string();
            s.push(std::path::MAIN_SEPARATOR_STR);
            target_path = PathBuf::from(s);
        }
        if archive::split(&target_path).is_some() {
            self.set_status(
                "Cannot write into an archive. Alt+F5 packs files into a new one",
                true,
            );
            return;
        }
        let policy = if self.config.confirm_overwrite {
            ConflictPolicy::Ask
        } else {
            ConflictPolicy::Overwrite
        };
        let n = sources.len();
        if kind == TransferKind::Pack {
            if target_path.is_relative() {
                target_path = self.panes[self.active].path.join(target_path);
            }
            if !archive::format_of(&target_path).is_some_and(archive::Format::can_pack) {
                self.set_status("Name the archive .zip, .tar, .tar.gz or .tar.bz2", true);
                return;
            }
            let handle = ops::spawn_pack(sources, target_path.clone(), policy);
            self.start_op(handle, format!("Packing {n} item(s)"), Some(target_path));
            return;
        }
        let select_after = predict_destination(&sources, &target_path);
        let (handle, verb) = match (kind, self.panes[self.active].archive_index()) {
            (TransferKind::Copy, Some(index)) => {
                let members = sources
                    .iter()
                    .filter_map(|s| archive::member_of(&index.archive, s))
                    .collect();
                (
                    ops::spawn_extract(index, members, target_path, policy),
                    "Extracting",
                )
            }
            (TransferKind::Copy, None) => (
                ops::spawn_copy_with(sources, target_path, policy),
                "Copying",
            ),
            _ => (ops::spawn_move_with(sources, target_path, policy), "Moving"),
        };
        self.start_op(handle, format!("{verb} {n} item(s)"), select_after);
    }

    fn start_op(&mut self, handle: OpHandle, title: String, select_after: Option<PathBuf>) {
        self.op = Some(RunningOp {
            handle,
            title,
            progress: Progress::default(),
            errors: Vec::new(),
            conflict: None,
            password: None,
            select_after,
            open_after: None,
            cancel_requested: false,
        });
    }

    fn cmd_select(&mut self, mark: bool) {
        self.dialog = Some(Dialog::Select {
            mark,
            pattern: self.select_pattern.clone(),
            files_only: self.select_files_only,
            focus: true,
        });
    }

    fn cmd_mkdir(&mut self) {
        if self.refuse_in_archive("Create folder") {
            return;
        }
        self.dialog = Some(Dialog::MkDir {
            name: String::new(),
            focus: true,
        });
    }

    fn do_mkdir(&mut self, name: &str) {
        let parent = self.panes[self.active].path.clone();
        match ops::make_dir(&parent, name) {
            Ok(created) => {
                let first = created
                    .strip_prefix(&parent)
                    .ok()
                    .and_then(|rel| rel.components().next())
                    .map(|c| c.as_os_str().to_string_lossy().into_owned());
                self.refresh_panes();
                if let Some(first) = first {
                    self.active_pane().select_name(&first);
                }
            }
            Err(e) => self.set_status(format!("Cannot create folder: {e}"), true),
        }
    }

    fn cmd_delete(&mut self, permanent: bool) {
        if self.refuse_in_archive("Delete") {
            return;
        }
        let sources = self.panes[self.active].selection();
        if sources.is_empty() {
            self.set_status("Nothing selected", true);
            return;
        }
        let to_trash = self.config.use_trash && !permanent;
        if self.config.confirm_delete {
            self.dialog = Some(Dialog::Delete { sources, to_trash });
        } else {
            self.start_delete(sources, to_trash);
        }
    }

    fn start_delete(&mut self, sources: Vec<PathBuf>, to_trash: bool) {
        let n = sources.len();
        let verb = if to_trash {
            "Moving to trash"
        } else {
            "Deleting"
        };
        self.start_op(
            ops::spawn_delete(sources, to_trash),
            format!("{verb} {n} item(s)"),
            None,
        );
    }

    fn cmd_find(&mut self) {
        if self.refuse_in_archive("Find") {
            return;
        }
        let root = self.panes[self.active].path.clone();
        self.find = Some(FindState {
            pattern: String::new(),
            content: String::new(),
            include_hidden: self.panes[self.active].show_hidden,
            root,
            results: Vec::new(),
            selected: 0,
            rx: None,
            cancel: None,
            status: String::new(),
            focus: true,
            scroll_to_selected: false,
        });
    }

    /// Closing the window while an operation runs would kill the worker in
    /// the middle of a file and leave temp files or a half-moved tree. Keep
    /// the window open, cancel the operation, and close once it finished.
    fn defer_close_during_op(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        let Some(op) = self.op.as_mut() else { return };
        ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        op.handle.request_cancel();
        op.cancel_requested = true;
        self.close_after_op = true;
        self.set_status(
            "Cancelling the operation, the window closes when it stops",
            false,
        );
    }

    fn quit(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    // -----------------------------------------------------------------------
    // Keyboard
    // -----------------------------------------------------------------------

    fn handle_main_keys(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.tab_pressed) {
            self.active = 1 - self.active;
        }
        // F1..F10 come from the same table the function key bar shows.
        let mut bindings = main_key_bindings();
        for mods in FKEY_LAYERS {
            for (n, key) in FKEYS.iter().enumerate() {
                if let Some((_, action)) = fkey_binding(mods, n + 1) {
                    bindings.push((mods, *key, action));
                }
            }
        }
        // Walk the events in the order they arrived, so "F8 then Down" acts
        // on the file that was under the cursor when F8 was pressed.
        let mut actions: Vec<Action> = Vec::new();
        let pane = &mut self.panes[self.active];
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                if quick_filter_key(pane, e) {
                    return false;
                }
                let action = match e {
                    Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => bindings
                        .iter()
                        .find(|(m, k, _)| k == key && same_mods(*modifiers, *m))
                        .map(|b| b.2),
                    // "*" inverts the marks; it has no Key variant.
                    Event::Text(t) if t == "*" => Some(Action::InvertMarks),
                    _ => None,
                };
                match action {
                    Some(a) => {
                        actions.push(a);
                        false
                    }
                    None => true,
                }
            });
        });
        for a in actions {
            // Once an action opens a dialog, the viewer or an operation, the
            // remaining keys must not act on the panes behind it.
            if !self.main_mode(ctx) {
                break;
            }
            self.run_action(ctx, a);
        }
    }

    /// Ctrl+Left / Ctrl+Right: shows the folder under the active pane's cursor
    /// in the `target` pane, or the active pane's own folder when the cursor
    /// is on ".." or a file. Does nothing when `target` is the active pane.
    fn cmd_open_in(&mut self, target: usize) {
        if target == self.active {
            return;
        }
        let dir = self.panes[self.active].folder_at_cursor();
        if let Err(e) = self.panes[target].navigate(&dir, None) {
            self.set_status(e, true);
        }
    }

    fn run_action(&mut self, ctx: &egui::Context, a: Action) {
        let i = self.active;
        match a {
            Action::SwitchPane => self.active = 1 - self.active,
            Action::Move(d) => self.panes[i].move_cursor(d),
            Action::MarkMove(d) => {
                if d < 0 {
                    self.panes[i].move_cursor(-1);
                    self.panes[i].toggle_mark();
                    self.panes[i].move_cursor(-1);
                } else {
                    self.panes[i].toggle_mark();
                }
            }
            Action::Page(down) => self.panes[i].page(down),
            Action::Home => self.panes[i].home(),
            Action::End => self.panes[i].end(),
            Action::Enter => self.cmd_enter(),
            Action::Up => {
                self.panes[i].go_up();
            }
            Action::Back => {
                if let Err(e) = self.panes[i].back() {
                    self.set_status(e, false);
                }
            }
            Action::OpenIn(target) => self.cmd_open_in(target),
            Action::Mark => self.panes[i].toggle_mark(),
            Action::MarkAndSize => self.panes[i].mark_and_size(),
            Action::Favourites => self.dialog = Some(Dialog::Favourites { selected: 0 }),
            Action::Themes => {
                self.dialog = Some(Dialog::Themes {
                    selected: self.active_theme,
                    original: self.active_theme,
                    scroll_to_selected: true,
                });
            }
            Action::Help => self.dialog = Some(Dialog::Help { tab: 0 }),
            Action::SinglePane => self.single_pane = true,
            Action::DualPane => self.single_pane = false,
            Action::MarkAll => self.panes[i].mark_all(),
            Action::UnmarkAll => self.panes[i].unmark_all(),
            Action::InvertMarks => self.panes[i].invert_marks(),
            Action::SelectPattern(mark) => self.cmd_select(mark),
            Action::QuickView => {
                self.quick_view = match self.quick_view.take() {
                    Some(_) => None,
                    None => Some(QuickView::default()),
                };
            }
            Action::Pack => self.cmd_transfer(TransferKind::Pack, false),
            Action::Refresh => self.panes[i].refresh(),
            Action::ToggleHidden => {
                // One switch for both panes, like the config default. Not
                // saved: `show_hidden` in config.toml stays the startup value.
                let show = !self.panes[i].show_hidden;
                for p in &mut self.panes {
                    p.set_show_hidden(show);
                }
                let what = if show { "shown" } else { "hidden" };
                self.set_status(format!("Hidden files {what}"), false);
            }
            Action::Sort(mode) => {
                self.panes[i].set_sort(mode);
                self.persist_pane_settings(i);
            }
            Action::View => self.cmd_view(),
            Action::Edit => self.cmd_edit(),
            Action::Copy => self.cmd_transfer(TransferKind::Copy, false),
            Action::Move_ => self.cmd_transfer(TransferKind::Move, false),
            Action::Rename => self.cmd_transfer(TransferKind::Move, true),
            Action::MkDir => self.cmd_mkdir(),
            Action::GoTo => {
                self.dialog = Some(Dialog::GoTo {
                    path: String::new(),
                    focus: true,
                });
            }
            Action::Find => self.cmd_find(),
            Action::Delete => self.cmd_delete(false),
            Action::DeletePermanent => self.cmd_delete(true),
            Action::Quit => self.quit(ctx),
        }
    }

    // -----------------------------------------------------------------------
    // Background work
    // -----------------------------------------------------------------------

    fn poll_op(&mut self, ctx: &egui::Context) {
        let Some(op) = self.op.as_mut() else { return };
        let mut finished = None;
        loop {
            match op.handle.rx.try_recv() {
                Ok(OpMessage::Progress(p)) => op.progress = p,
                Ok(OpMessage::Conflict { src, dst, reply }) => {
                    op.conflict = Some(PendingConflict { src, dst, reply });
                }
                Ok(OpMessage::Password {
                    archive,
                    wrong,
                    reply,
                }) => {
                    op.password = Some(PendingPassword {
                        archive,
                        wrong,
                        text: String::new(),
                        focus: true,
                        reply,
                    });
                }
                Ok(OpMessage::Error { path, msg }) => {
                    op.errors.push(format!("{}: {msg}", path.display()));
                }
                Ok(OpMessage::Finished {
                    ok,
                    failed,
                    cancelled,
                }) => {
                    finished = Some((ok, failed, cancelled));
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    finished = Some((0, 0, true));
                    break;
                }
            }
        }
        if let Some((ok, failed, cancelled)) = finished {
            let op = self.op.take().expect("op present");
            if self.close_after_op {
                // The worker has cleaned up its temp files; now close.
                ctx.send_viewport_cmd(ViewportCommand::Close);
                return;
            }
            self.refresh_panes();
            if let Some(path) = &op.open_after {
                if failed == 0
                    && !cancelled
                    && let Err(e) = launch::open_file(&self.config, path)
                {
                    self.set_status(e, true);
                }
                if op.errors.is_empty() {
                    return;
                }
            }
            if let Some(dst) = &op.select_after
                && let (Some(parent), Some(name)) = (dst.parent(), dst.file_name())
            {
                let name = name.to_string_lossy().into_owned();
                for p in &mut self.panes {
                    if p.path == parent {
                        p.select_name(&name);
                    }
                }
            }
            // Drop marks of items that were acted on successfully.
            if failed == 0 && !cancelled && op.open_after.is_none() {
                self.panes[self.active].unmark_all();
            }
            let mut msg = format!("{}: {ok} done", op.title);
            if failed > 0 {
                msg.push_str(&format!(", {failed} failed"));
            }
            if cancelled {
                msg.push_str(", cancelled");
            }
            let is_err = failed > 0 || !op.errors.is_empty();
            self.set_status(msg.clone(), is_err);
            if !op.errors.is_empty() {
                let mut lines: Vec<String> =
                    op.errors.iter().take(MAX_ERRORS_SHOWN).cloned().collect();
                if op.errors.len() > MAX_ERRORS_SHOWN {
                    lines.push(format!("… and {} more", op.errors.len() - MAX_ERRORS_SHOWN));
                }
                self.dialog = Some(Dialog::Message { title: msg, lines });
            }
        } else {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    fn poll_find(&mut self, ctx: &egui::Context) {
        let Some(f) = self.find.as_mut() else { return };
        let Some(rx) = f.rx.as_ref() else { return };
        let mut done = false;
        for _ in 0..10_000 {
            match rx.try_recv() {
                Ok(FindMessage::Found(p)) => f.results.push(p),
                Ok(FindMessage::Error(e)) => {
                    f.status = format!("warning: {e}");
                }
                Ok(FindMessage::Done { scanned, cancelled }) => {
                    f.status = format!(
                        "{} found, {scanned} scanned{}",
                        f.results.len(),
                        if cancelled { " (cancelled)" } else { "" }
                    );
                    done = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }
        if done {
            f.rx = None;
            f.cancel = None;
        } else {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    // -----------------------------------------------------------------------
    // Drawing
    // -----------------------------------------------------------------------

    fn function_bar(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        // The labels follow the modifiers held right now, so holding Alt
        // turns F7 into "Find" and blanks the keys Alt does nothing with.
        let held = ui.input(|i| i.modifiers);
        let layer = FKEY_LAYERS
            .into_iter()
            .find(|m| same_mods(held, *m))
            .unwrap_or(Modifiers::NONE);
        let count = FKEYS.len();
        let mut clicked = None;
        let spacing = ui.spacing().item_spacing.x;
        // Fixed slots that exactly fill the row, so a long label cannot push
        // the last button past the window edge.
        let w = ((ui.available_width() - spacing * (count as f32 - 1.0)) / count as f32).max(0.0);
        let h = ui.text_style_height(&TextStyle::Button) + 8.0;
        let accent = self.colors.cursor_bg;
        let enabled = self.main_mode(ui.ctx()) || ui.ctx().text_edit_focused();
        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), egui::Sense::hover());
        {
            for n in 1..=count {
                let binding = fkey_binding(layer, n);
                let label = binding.map_or("", |(label, _)| label);
                let mut job = egui::text::LayoutJob::default();
                let font = TextStyle::Button.resolve(ui.style());
                // Faded like hidden files, so the bar stays in the background.
                let fade = crate::pane::HIDDEN_ALPHA;
                job.append(
                    &n.to_string(),
                    0.0,
                    egui::TextFormat::simple(
                        font.clone(),
                        ensure_visible(accent, ui.visuals()).gamma_multiply(fade),
                    ),
                );
                job.append(
                    label,
                    6.0,
                    egui::TextFormat::simple(font, ui.visuals().text_color().gamma_multiply(fade)),
                );
                let slot = egui::Rect::from_min_size(
                    egui::pos2(row.left() + (n - 1) as f32 * (w + spacing), row.top()),
                    vec2(w, h),
                );
                // No fill or outline until hovered, so the bar shows the strip behind it.
                let btn = egui::Button::new(job).truncate().frame_when_inactive(false);
                let on = enabled && binding.is_some();
                // A child UI placed in the already allocated row: it takes no
                // space in the parent, so the bar stays one row high.
                let mut cell = ui.new_child(egui::UiBuilder::new().max_rect(slot).layout(
                    egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                ));
                if cell.add_enabled(on, btn).clicked() {
                    clicked = binding.map(|(_, action)| action);
                }
            }
        }
        clicked
    }

    /// Transient messages (errors, "Hidden files shown"). Only drawn while
    /// one is pending; see the caller.
    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let Some(s) = &self.status else { return };
        let color = if s.error {
            ui.visuals().error_fg_color
        } else {
            ui.visuals().text_color()
        };
        ui.label(RichText::new(&s.text).color(color));
        // Repaint once the message expires so the bar goes away.
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }

    fn panes_ui(&mut self, ui: &mut egui::Ui) {
        let colors = self.colors;
        let nerd = self.nerd;
        let active = self.active;
        let mut outs = Vec::new();
        // Quick view takes the place of the inactive pane.
        let preview_side = self.quick_view.is_some().then_some(1 - active);
        if let Some(q) = self.quick_view.as_mut() {
            q.set_target(ui.ctx(), self.panes[active].cursor_entry());
        }
        let quick_view = &mut self.quick_view;
        // Quick view needs the second column, so it shows both panes even
        // in single-pane mode.
        let single = self.single_pane && preview_side.is_none();
        if single {
            let pane = &mut self.panes[active];
            let id = if active == 0 { "left" } else { "right" };
            let out = pane.show(ui, id, true, &colors, nerd);
            if out.settings_changed {
                self.persist_pane_settings(active);
            }
            if out.activate {
                self.cmd_enter();
            }
            return;
        }
        ui.columns(2, |cols| {
            for (i, (col, pane)) in cols.iter_mut().zip(self.panes.iter_mut()).enumerate() {
                if Some(i) == preview_side
                    && let Some(q) = quick_view.as_mut()
                {
                    q.show(col, &colors);
                    outs.push(PaneOutput::default());
                    continue;
                }
                let id = if i == 0 { "left" } else { "right" };
                outs.push(pane.show(col, id, i == active, &colors, nerd));
            }
        });
        let mut activate = None;
        for (i, out) in outs.into_iter().enumerate() {
            if out.clicked {
                self.active = i;
            }
            if out.activate {
                activate = Some(i);
            }
            if out.settings_changed {
                self.persist_pane_settings(i);
            }
        }
        if let Some(i) = activate {
            self.active = i;
            self.cmd_enter();
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let mut keep = true;
        let enter =
            |ctx: &egui::Context| ctx.input_mut(|i| take_key(i, Modifiers::NONE, Key::Enter));
        let modal = egui::Modal::new(Id::unique("omega_dialog"));
        match &mut dialog {
            Dialog::Transfer {
                kind,
                sources,
                target,
                focus,
            } => {
                let mut go = false;
                let resp = modal.show(ctx, |ui| {
                    ui.set_width(520.0);
                    let (verb, to) = match kind {
                        TransferKind::Copy => ("Copy", "to:"),
                        TransferKind::Move => ("Move / rename", "to:"),
                        TransferKind::Pack => (
                            "Pack",
                            "into the archive (.zip, .tar, .tar.gz or .tar.bz2):",
                        ),
                    };
                    ui.heading(verb);
                    ui.label(describe_sources(sources));
                    ui.add_space(4.0);
                    ui.label(to);
                    let te = ui.add(
                        egui::TextEdit::singleline(target)
                            .desired_width(f32::INFINITY)
                            .font(TextStyle::Monospace),
                    );
                    if std::mem::take(focus) {
                        te.request_focus();
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("OK (Enter)").clicked() {
                            go = true;
                        }
                        if ui.button("Cancel (Esc)").clicked() {
                            keep = false;
                        }
                    });
                });
                // Enter on a focused Cancel button clicks it (keep = false);
                // it must not also run the default action.
                let enter_pressed = enter(ctx);
                if go || (keep && enter_pressed) {
                    let (kind, sources, target) = (*kind, std::mem::take(sources), target.clone());
                    self.start_transfer(kind, sources, &target);
                    keep = false;
                } else if resp.should_close() {
                    keep = false;
                }
            }
            Dialog::GoTo { path, focus } => {
                let mut go = false;
                let resp = modal.show(ctx, |ui| {
                    ui.set_width(520.0);
                    ui.heading("Go to folder");
                    ui.label("Path (a file path opens its folder with the cursor on it):");
                    let te = ui.add(
                        egui::TextEdit::singleline(path)
                            .desired_width(f32::INFINITY)
                            .font(TextStyle::Monospace),
                    );
                    if std::mem::take(focus) {
                        te.request_focus();
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("OK (Enter)").clicked() {
                            go = true;
                        }
                        if ui.button("Cancel (Esc)").clicked() {
                            keep = false;
                        }
                    });
                });
                // Enter on a focused Cancel button clicks it (keep = false);
                // it must not also run the default action.
                let enter_pressed = enter(ctx);
                if go || (keep && enter_pressed) {
                    let path = path.clone();
                    if let Err(e) = self.active_pane().go_to_typed_path(&path) {
                        self.set_status(e, true);
                    }
                    keep = false;
                } else if resp.should_close() {
                    keep = false;
                }
            }
            Dialog::MkDir { name, focus } => {
                let mut go = false;
                let resp = modal.show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.heading("Create folder");
                    ui.label("Name (a/b/c creates nested folders):");
                    let te = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
                    if std::mem::take(focus) {
                        te.request_focus();
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("OK (Enter)").clicked() {
                            go = true;
                        }
                        if ui.button("Cancel (Esc)").clicked() {
                            keep = false;
                        }
                    });
                });
                // Enter on a focused Cancel button clicks it (keep = false);
                // it must not also run the default action.
                let enter_pressed = enter(ctx);
                if go || (keep && enter_pressed) {
                    let name = name.clone();
                    self.do_mkdir(&name);
                    keep = false;
                } else if resp.should_close() {
                    keep = false;
                }
            }
            Dialog::Select {
                mark,
                pattern,
                files_only,
                focus,
            } => {
                let mut go = false;
                let resp = modal.show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.heading(if *mark {
                        "Mark by pattern"
                    } else {
                        "Unmark by pattern"
                    });
                    ui.label("Masks separated by ;, for example *.jpg;*.png");
                    let mut out = egui::TextEdit::singleline(pattern)
                        .desired_width(f32::INFINITY)
                        .font(TextStyle::Monospace)
                        .show(ui);
                    if std::mem::take(focus) {
                        // Select the remembered pattern so typing replaces it.
                        out.response.request_focus();
                        let all = egui::text::CCursorRange::two(
                            egui::text::CCursor::new(0),
                            egui::text::CCursor::new(pattern.chars().count()),
                        );
                        out.state.cursor.set_char_range(Some(all));
                        out.state.store(ui.ctx(), out.response.id);
                    }
                    ui.checkbox(files_only, "Files only");
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("OK (Enter)").clicked() {
                            go = true;
                        }
                        if ui.button("Cancel (Esc)").clicked() {
                            keep = false;
                        }
                    });
                });
                // Enter on a focused Cancel button clicks it (keep = false);
                // it must not also run the default action.
                let enter_pressed = enter(ctx);
                if go || (keep && enter_pressed) {
                    let (mark, files_only) = (*mark, *files_only);
                    let n = self.panes[self.active].mark_matching(pattern, files_only, mark);
                    self.select_pattern = pattern.clone();
                    self.select_files_only = files_only;
                    let verb = if mark { "Marked" } else { "Unmarked" };
                    let what = if n == 1 { "entry" } else { "entries" };
                    self.set_status(format!("{verb} {n} {what}"), false);
                    keep = false;
                } else if resp.should_close() {
                    keep = false;
                }
            }
            Dialog::Delete { sources, to_trash } => {
                let mut go = false;
                let resp = modal.show(ctx, |ui| {
                    ui.set_width(440.0);
                    if *to_trash {
                        ui.heading("Move to trash");
                        ui.label(format!("Move {} to the trash?", describe_sources(sources)));
                    } else {
                        ui.heading("Delete permanently");
                        ui.label(format!("Permanently delete {}?", describe_sources(sources)));
                        ui.label(
                            RichText::new("This cannot be undone.")
                                .color(ui.visuals().error_fg_color),
                        );
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let label = if *to_trash {
                            "Move to trash (Enter)"
                        } else {
                            "Delete (Enter)"
                        };
                        if ui.button(label).clicked() {
                            go = true;
                        }
                        if ui.button("Cancel (Esc)").clicked() {
                            keep = false;
                        }
                    });
                });
                // Enter on a focused Cancel button clicks it (keep = false);
                // it must not also run the default action.
                let enter_pressed = enter(ctx);
                if go || (keep && enter_pressed) {
                    let (sources, to_trash) = (std::mem::take(sources), *to_trash);
                    self.start_delete(sources, to_trash);
                    keep = false;
                } else if resp.should_close() {
                    keep = false;
                }
            }
            Dialog::Message { title, lines } => {
                let resp = modal.show(ctx, |ui| {
                    ui.set_width(560.0);
                    ui.heading(title.as_str());
                    egui::ScrollArea::vertical()
                        .max_height(300.0)
                        .show(ui, |ui| {
                            for l in lines.iter() {
                                ui.label(RichText::new(l).color(ui.visuals().error_fg_color));
                            }
                        });
                    ui.add_space(6.0);
                    if ui.button("Close (Enter)").clicked() {
                        keep = false;
                    }
                });
                if enter(ctx) || resp.should_close() {
                    keep = false;
                }
            }
            Dialog::Favourites { selected } => {
                let count = self.config.favourites.len();
                let (up, down, enter_pressed, del) = ctx.input_mut(|i| {
                    (
                        take_key(i, Modifiers::NONE, Key::ArrowUp),
                        take_key(i, Modifiers::NONE, Key::ArrowDown),
                        take_key(i, Modifiers::NONE, Key::Enter),
                        take_key(i, Modifiers::NONE, Key::Delete),
                    )
                });
                if up {
                    *selected = selected.saturating_sub(1);
                }
                if down && *selected + 1 < count {
                    *selected += 1;
                }
                let mut open = None;
                let mut add = false;
                let mut remove = del;
                let mut clicked_button = false;
                let active_path = self.panes[self.active].path.display().to_string();
                let resp = modal.show(ctx, |ui| {
                    ui.set_width(560.0);
                    ui.heading("Favourites");
                    if count == 0 {
                        ui.label("No favourites yet.");
                    }
                    egui::ScrollArea::vertical()
                        .max_height(320.0)
                        .show(ui, |ui| {
                            for (i, fav) in self.config.favourites.iter().enumerate() {
                                // add_sized would center the text; a full-width
                                // min_size keeps the list's left alignment.
                                let r = ui.add(
                                    egui::Button::selectable(*selected == i, fav.as_str())
                                        .truncate()
                                        .min_size(vec2(ui.available_width(), 0.0)),
                                );
                                if (up || down) && *selected == i {
                                    r.scroll_to_me(None);
                                }
                                if r.clicked() {
                                    *selected = i;
                                }
                                if r.double_clicked() {
                                    open = Some(i);
                                }
                            }
                        });
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("Active pane: {active_path}")).weak());
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(count > 0, egui::Button::new("Go (Enter)"))
                            .clicked()
                        {
                            open = Some(*selected);
                            clicked_button = true;
                        }
                        if ui.button("Add current path").clicked() {
                            add = true;
                            clicked_button = true;
                        }
                        if ui
                            .add_enabled(count > 0, egui::Button::new("Remove (Del)"))
                            .clicked()
                        {
                            remove = true;
                            clicked_button = true;
                        }
                        if ui.button("Close (Esc)").clicked() {
                            keep = false;
                            clicked_button = true;
                        }
                    });
                });
                // Enter on a focused button clicks it; don't also open.
                if enter_pressed && !clicked_button && keep && count > 0 {
                    open = Some(*selected);
                }
                if add {
                    self.add_favourite();
                    *selected = self.config.favourites.len().saturating_sub(1);
                } else if remove && *selected < count {
                    self.config.favourites.remove(*selected);
                    self.save_config();
                    *selected = (*selected).min(self.config.favourites.len().saturating_sub(1));
                } else if let Some(i) = open
                    && self.open_favourite(i)
                {
                    keep = false;
                }
                if resp.should_close() {
                    keep = false;
                }
            }
            Dialog::Themes {
                selected,
                original,
                scroll_to_selected,
            } => {
                keep = self.theme_dialog(ctx, modal, selected, *original, scroll_to_selected);
            }
            Dialog::Help { tab } => {
                let (close_key, left, right) = ctx.input_mut(|i| {
                    (
                        take_key(i, Modifiers::NONE, Key::F1)
                            | take_key(i, Modifiers::NONE, Key::Enter),
                        take_key(i, Modifiers::NONE, Key::ArrowLeft),
                        take_key(i, Modifiers::NONE, Key::ArrowRight),
                    )
                });
                if left {
                    *tab = tab.saturating_sub(1);
                }
                if right {
                    *tab = (*tab + 1).min(HELP_TABS.len() - 1);
                }
                let accent = ensure_visible(self.colors.cursor_bg, &ctx.global_style().visuals);
                let config_path = self.config_path.display().to_string();
                // One height for every tab, so the window does not jump.
                let body_h = (ctx.content_rect().height() - 200.0).clamp(160.0, 440.0);
                // One width for every tab too, taken from the window, so
                // switching tabs does not resize the window sideways.
                let win_w = ctx.content_rect().width();
                let width = (win_w * 0.7)
                    .clamp(480.0, 1000.0)
                    .min(win_w - 48.0)
                    .max(240.0);
                let resp = modal.show(ctx, |ui| {
                    ui.set_width(width);
                    // The keys column is as wide as the widest keys on any
                    // tab; descriptions wrap in what is left.
                    let keys_w = HELP_TABS
                        .iter()
                        .flat_map(|(_, sections)| sections.iter())
                        .flat_map(|(_, rows)| rows.iter())
                        .map(|(keys, _)| {
                            egui::WidgetText::from(*keys)
                                .into_galley(
                                    ui,
                                    Some(egui::TextWrapMode::Extend),
                                    f32::INFINITY,
                                    TextStyle::Body,
                                )
                                .size()
                                .x
                        })
                        .fold(0.0_f32, f32::max);
                    let gap = 16.0;
                    let what_w =
                        (width - keys_w - gap - ui.spacing().scroll.bar_width - 8.0).max(80.0);
                    ui.horizontal(|ui| {
                        ui.heading("OmegaCommander help");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new("Left / Right switch tabs").weak());
                        });
                    });
                    ui.horizontal(|ui| {
                        for (i, (title, _)) in HELP_TABS.iter().enumerate() {
                            if ui
                                .add(egui::Button::selectable(*tab == i, *title))
                                .clicked()
                            {
                                *tab = i;
                            }
                        }
                    });
                    ui.separator();
                    let (title, sections) = HELP_TABS[*tab];
                    egui::ScrollArea::vertical()
                        .id_salt(("help_tab", title))
                        .min_scrolled_height(body_h)
                        .max_height(body_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if *tab == 0 {
                                ui.label(HELP_INTRO);
                            }
                            for (section, rows) in sections {
                                ui.add_space(6.0);
                                ui.label(RichText::new(*section).strong());
                                egui::Grid::new(("help", *section))
                                    .num_columns(2)
                                    .spacing(vec2(gap, 2.0))
                                    .min_col_width(keys_w)
                                    .max_col_width(what_w)
                                    .striped(true)
                                    .show(ui, |ui| {
                                        for (keys, what) in *rows {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(*keys).color(accent),
                                                )
                                                .extend(),
                                            );
                                            ui.add(egui::Label::new(*what).wrap());
                                            ui.end_row();
                                        }
                                    });
                            }
                            if title == "Config" {
                                ui.add_space(6.0);
                                ui.label(RichText::new("Config file").strong());
                                ui.label(&config_path);
                                ui.label(HELP_CONFIG);
                            }
                        });
                    ui.add_space(6.0);
                    if ui.button("Close (Esc)").clicked() {
                        keep = false;
                    }
                });
                if close_key || resp.should_close() {
                    keep = false;
                }
            }
        }
        // A dialog may have started another dialog (e.g. an error message).
        if keep && self.dialog.is_none() {
            self.dialog = Some(dialog);
        }
    }

    fn theme_dialog(
        &mut self,
        ctx: &egui::Context,
        modal: egui::Modal,
        selected: &mut usize,
        original: usize,
        scroll_to_selected: &mut bool,
    ) -> bool {
        let previous = *selected;
        ctx.input_mut(|input| {
            input.events.retain(|event| {
                let Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                else {
                    return true;
                };
                if modifiers.any() {
                    return true;
                }
                *selected = match key {
                    Key::ArrowUp => selected.saturating_sub(1),
                    Key::ArrowDown => (*selected + 1).min(THEMES.len() - 1),
                    _ => return true,
                };
                false
            });
        });
        let preview = if *selected == self.active_theme {
            Ok(())
        } else {
            self.set_ui_theme(ctx, *selected)
        };
        let scroll = std::mem::take(scroll_to_selected) || *selected != previous;

        let mut clicked = None;
        let mut apply = false;
        let mut cancel = false;
        let max_height = (ctx.content_rect().height() - 155.0).clamp(72.0, 320.0);
        let modal = modal.backdrop_color(Color32::from_black_alpha(30));
        let response = modal.show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("UI theme");
            egui::ScrollArea::vertical()
                .max_height(max_height)
                .show(ui, |ui| {
                    for (i, theme) in THEMES.iter().enumerate() {
                        let row = ui.add(
                            egui::Button::selectable(*selected == i, theme.label)
                                .min_size(vec2(ui.available_width(), 0.0)),
                        );
                        if *selected == i && scroll {
                            row.scroll_to_me(None);
                        }
                        if row.clicked() {
                            clicked = Some(i);
                        }
                    }
                });
            if let Err(e) = &preview {
                ui.colored_label(ui.visuals().error_fg_color, e);
                ui.label("Set color0 through color15 in config.toml and restart OmegaCommander.");
            }
            ui.horizontal(|ui| {
                apply = ui
                    .add_enabled(preview.is_ok(), egui::Button::new("Apply (Enter)"))
                    .clicked();
                cancel = ui.button("Cancel (Esc)").clicked();
            });
        });
        let enter = ctx.input_mut(|i| take_key(i, Modifiers::NONE, Key::Enter));
        if cancel || response.should_close() {
            if self.active_theme != original {
                let _ = self.set_ui_theme(ctx, original);
            }
            return false;
        }
        if (apply || enter) && preview.is_ok() {
            let name = THEMES[*selected].name;
            if self.config.ui_theme != name {
                self.config.ui_theme = name.to_string();
                self.save_config();
            }
            return false;
        }
        if let Some(i) = clicked {
            *selected = i;
            ctx.request_repaint();
        }
        true
    }

    fn op_window(&mut self, ctx: &egui::Context) {
        let Some(op) = self.op.as_mut() else { return };
        let modal = egui::Modal::new(Id::unique("omega_op"));
        let mut cancel = false;
        let mut choice = None;
        modal.show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading(&op.title);
            let p = &op.progress;
            let frac = if p.total_bytes > 0 {
                p.done_bytes as f32 / p.total_bytes as f32
            } else if p.total_items > 0 {
                p.done_items as f32 / p.total_items as f32
            } else {
                0.0
            };
            ui.add(egui::Label::new(RichText::new(&p.current_file).monospace()).truncate());
            ui.add(egui::ProgressBar::new(frac.clamp(0.0, 1.0)).show_percentage());
            ui.label(format!(
                "{} / {} items, {} / {}",
                p.done_items,
                p.total_items,
                entries::format_size(p.done_bytes),
                entries::format_size(p.total_bytes)
            ));
            if !op.errors.is_empty() {
                ui.label(
                    RichText::new(format!("{} error(s)", op.errors.len()))
                        .color(ui.visuals().error_fg_color),
                );
            }
            ui.add_space(6.0);
            if op.cancel_requested {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Cancelling…");
                });
            } else if ui.button("Cancel (Esc)").clicked() {
                cancel = true;
            }
        });
        if let Some(pw) = &mut op.password {
            let mut submit = false;
            let mut give_up = false;
            egui::Modal::new(Id::unique("omega_password")).show(ctx, |ui| {
                ui.set_width(520.0);
                ui.heading("Password");
                ui.label("The archive is encrypted:");
                ui.label(RichText::new(pw.archive.display().to_string()).monospace());
                if pw.wrong {
                    ui.label(
                        RichText::new("Wrong password, or the data is damaged. Try again.")
                            .color(ui.visuals().error_fg_color),
                    );
                }
                let te = ui.add(
                    egui::TextEdit::singleline(&mut pw.text)
                        .password(true)
                        .desired_width(f32::INFINITY),
                );
                if std::mem::take(&mut pw.focus) {
                    te.request_focus();
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    submit |= ui.button("OK (Enter)").clicked();
                    give_up |= ui.button("Cancel (Esc)").clicked();
                });
            });
            if !give_up && ctx.input_mut(|i| take_key(i, Modifiers::NONE, Key::Enter)) {
                submit = true;
            }
            if ctx.input_mut(|i| take_key(i, Modifiers::NONE, Key::Escape)) {
                give_up = true;
            }
            if give_up {
                // Dropping the sender cancels the operation.
                op.password = None;
                op.handle.request_cancel();
                op.cancel_requested = true;
            } else if submit && let Some(pw) = op.password.take() {
                let _ = pw.reply.send(pw.text);
            }
        } else if let Some(c) = &op.conflict {
            egui::Modal::new(Id::unique("omega_conflict")).show(ctx, |ui| {
                ui.set_width(520.0);
                ui.heading("File exists");
                ui.label("Overwrite");
                ui.label(RichText::new(c.dst.display().to_string()).monospace());
                ui.label(describe_file(&c.dst));
                ui.label("with");
                ui.label(RichText::new(c.src.display().to_string()).monospace());
                ui.label(describe_file(&c.src));
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    for (label, ch) in [
                        ("Overwrite (O)", ConflictChoice::Overwrite),
                        ("Skip (S)", ConflictChoice::Skip),
                        ("Overwrite all (A)", ConflictChoice::OverwriteAll),
                        ("Skip all (L)", ConflictChoice::SkipAll),
                        ("Cancel (Esc)", ConflictChoice::Cancel),
                    ] {
                        if ui.button(label).clicked() {
                            choice = Some(ch);
                        }
                    }
                });
            });
            // Keyboard choices. A backdrop click does nothing here, so a
            // stray click cannot cancel the operation.
            if choice.is_none() {
                choice = ctx.input_mut(|i| {
                    [
                        (Key::O, ConflictChoice::Overwrite),
                        (Key::S, ConflictChoice::Skip),
                        (Key::A, ConflictChoice::OverwriteAll),
                        (Key::L, ConflictChoice::SkipAll),
                        (Key::Escape, ConflictChoice::Cancel),
                    ]
                    .into_iter()
                    .find(|(k, _)| take_key(i, Modifiers::NONE, *k))
                    .map(|(_, ch)| ch)
                });
            }
        } else if ctx.input_mut(|i| take_key(i, Modifiers::NONE, Key::Escape)) {
            cancel = true;
        }
        if let Some(ch) = choice
            && let Some(c) = op.conflict.take()
        {
            let _ = c.reply.send(ch);
            if ch == ConflictChoice::Cancel {
                op.cancel_requested = true;
            }
        }
        if cancel {
            op.handle.request_cancel();
            op.cancel_requested = true;
            if let Some(c) = op.conflict.take() {
                let _ = c.reply.send(ConflictChoice::Cancel);
            }
            op.password = None;
        }
    }

    fn find_window(&mut self, ctx: &egui::Context) {
        let Some(f) = self.find.as_mut() else { return };
        let mut close = false;
        let mut start = false;
        let mut goto: Option<PathBuf> = None;
        let mut field_focused = false;
        // Enter on a focused button clicks it; then it is not a default action.
        let mut button_clicked = false;
        let row_h = ctx.global_style().text_styles[&TextStyle::Body].size + 6.0;
        let resp = egui::Modal::new(Id::unique("omega_find")).show(ctx, |ui| {
            ui.set_width(ctx.content_rect().width().min(900.0) * 0.8);
            ui.heading("Find files");
            ui.label(
                RichText::new(format!("in {}", f.root.display()))
                    .weak()
                    .monospace(),
            );
            egui::Grid::new("find_grid").num_columns(2).show(ui, |ui| {
                ui.label("File name:");
                let te = ui.add(
                    egui::TextEdit::singleline(&mut f.pattern)
                        .hint_text("*.rs, or part of a name")
                        .desired_width(f32::INFINITY),
                );
                if std::mem::take(&mut f.focus) {
                    te.request_focus();
                }
                field_focused |= te.has_focus() || te.lost_focus();
                ui.end_row();
                ui.label("Containing text:");
                let te2 = ui.add(
                    egui::TextEdit::singleline(&mut f.content)
                        .hint_text("optional")
                        .desired_width(f32::INFINITY),
                );
                field_focused |= te2.has_focus() || te2.lost_focus();
                ui.end_row();
            });
            ui.horizontal(|ui| {
                button_clicked |= ui
                    .checkbox(&mut f.include_hidden, "Include hidden files")
                    .clicked();
                if f.running() {
                    if ui.button("Stop").clicked() {
                        button_clicked = true;
                        f.stop();
                        f.status = format!("{} found (stopped)", f.results.len());
                    }
                    ui.spinner();
                } else if ui.button("Search (Enter)").clicked() {
                    button_clicked = true;
                    start = true;
                }
                if ui.button("Close (Esc)").clicked() {
                    button_clicked = true;
                    close = true;
                }
            });
            ui.label(if f.running() {
                format!("{} found, searching…", f.results.len())
            } else {
                f.status.clone()
            });
            ui.separator();
            let n = f.results.len();
            let mut area = egui::ScrollArea::vertical()
                .max_height(360.0)
                .min_scrolled_height(360.0)
                .auto_shrink([false, false]);
            if std::mem::take(&mut f.scroll_to_selected) {
                // Keep the selected row in view.
                // show_rows spaces rows by row_h plus the item spacing.
                let top = f.selected as f32 * (row_h + ui.spacing().item_spacing.y);
                area = area.vertical_scroll_offset((top - 150.0).max(0.0));
            }
            area.show_rows(ui, row_h, n, |ui, range| {
                for i in range {
                    let p = &f.results[i];
                    let shown = p.strip_prefix(&f.root).unwrap_or(p).display().to_string();
                    let r = ui.add(
                        egui::Button::selectable(i == f.selected, shown)
                            .truncate()
                            .frame_when_inactive(false)
                            .min_size(vec2(ui.available_width(), row_h)),
                    );
                    if r.clicked() {
                        f.selected = i;
                    }
                    if r.double_clicked() {
                        goto = Some(p.clone());
                    }
                }
            });
        });
        // Keys: Enter in a field starts the search; otherwise Enter opens
        // the selected result. Up/Down move the selection.
        let (enter, up, down) = ctx.input_mut(|i| {
            (
                take_key(i, Modifiers::NONE, Key::Enter),
                take_key(i, Modifiers::NONE, Key::ArrowUp),
                take_key(i, Modifiers::NONE, Key::ArrowDown),
            )
        });
        if !f.results.is_empty() {
            if down {
                f.selected = (f.selected + 1).min(f.results.len() - 1);
                f.scroll_to_selected = true;
            }
            if up {
                f.selected = f.selected.saturating_sub(1);
                f.scroll_to_selected = true;
            }
        }
        if enter && !button_clicked {
            if field_focused || f.results.is_empty() {
                start = !f.running();
            } else if let Some(p) = f.results.get(f.selected) {
                goto = Some(p.clone());
            }
        }
        if start {
            f.stop();
            f.results.clear();
            f.selected = 0;
            let content = f.content.trim();
            let (rx, cancel) = ops::spawn_find(FindQuery {
                root: f.root.clone(),
                pattern: f.pattern.trim().to_string(),
                content: (!content.is_empty()).then(|| content.to_string()),
                include_hidden: f.include_hidden,
                max_depth: None,
            });
            f.rx = Some(rx);
            f.cancel = Some(cancel);
            f.status.clear();
        }
        if resp.should_close() {
            close = true;
        }
        if let Some(p) = goto {
            self.goto_path(&p);
            close = true;
        }
        if close {
            self.find = None;
        }
    }

    /// Shows `p` in the active pane: its directory, cursor on it.
    fn goto_path(&mut self, p: &Path) {
        let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
            return;
        };
        let name = name.to_string_lossy().into_owned();
        let i = self.active;
        if name.starts_with('.') && !self.panes[i].show_hidden {
            self.panes[i].set_show_hidden(true);
        }
        match self.panes[i].navigate(parent, Some(&name)) {
            Ok(()) => {}
            Err(e) => self.set_status(e, true),
        }
    }

    fn update_title(&mut self, ctx: &egui::Context) {
        let t = format!(
            "OmegaCommander - {}",
            config::tilde_path(&self.panes[self.active].path)
        );
        if t != self.title {
            ctx.send_viewport_cmd(ViewportCommand::Title(t.clone()));
            self.title = t;
        }
    }
}

/// Feeds one event to the active pane's quick filter; returns whether the
/// filter took it. A letter or digit opens the filter. While it is open,
/// typed text (Space excepted, it still marks) and Backspace edit it, so
/// "*", "+" and "-" go into the pattern instead of changing the marks. Esc
/// closes it.
fn quick_filter_key(pane: &mut Pane, e: &Event) -> bool {
    let Some(filter) = pane.filter() else {
        if let Event::Text(t) = e
            && t.chars().next().is_some_and(char::is_alphanumeric)
        {
            pane.set_filter(Some(t.clone()));
            return true;
        }
        return false;
    };
    let mut filter = filter.to_string();
    match e {
        Event::Text(t) if t != " " => {
            filter.extend(t.chars().filter(|c| !c.is_control()));
            pane.set_filter(Some(filter));
            true
        }
        Event::Key {
            key,
            modifiers,
            pressed,
            ..
        } if !modifiers.ctrl && !modifiers.alt && !modifiers.command => match key {
            Key::Backspace if !modifiers.shift => {
                if *pressed {
                    filter.pop();
                    pane.set_filter(Some(filter));
                }
                true
            }
            Key::Escape if !modifiers.shift => {
                if *pressed {
                    pane.set_filter(None);
                }
                true
            }
            // Their Text event adds the character.
            Key::Plus | Key::Minus | Key::Equals => true,
            _ => false,
        },
        _ => false,
    }
}

#[derive(Clone, Copy, Debug)]
enum Action {
    SwitchPane,
    Move(isize),
    MarkMove(isize),
    Page(bool),
    Home,
    End,
    Enter,
    Up,
    Back,
    /// Show a folder in pane 0 (left) or 1 (right); see [`OmegaApp::cmd_open_in`].
    OpenIn(usize),
    Mark,
    MarkAndSize,
    Favourites,
    Help,
    /// Alt+F1: show only the active pane.
    SinglePane,
    /// Alt+F2: show both panes.
    DualPane,
    MarkAll,
    UnmarkAll,
    InvertMarks,
    /// Open the mark (true) or unmark (false) by pattern dialog.
    SelectPattern(bool),
    QuickView,
    Pack,
    Refresh,
    ToggleHidden,
    Sort(entries::SortMode),
    View,
    Edit,
    Copy,
    Move_,
    Rename,
    MkDir,
    GoTo,
    Find,
    Delete,
    DeletePermanent,
    Themes,
    Quit,
}

impl eframe::App for OmegaApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // Take Tab before egui uses it for focus navigation.
        if self.main_mode(ctx) {
            raw_input.events.retain(|e| match e {
                Event::Key {
                    key: Key::Tab,
                    pressed,
                    modifiers,
                    ..
                } if !modifiers.any() => {
                    if *pressed {
                        self.tab_pressed = true;
                    }
                    false
                }
                _ => true,
            });
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.defer_close_during_op(&ctx);
        self.check_theme(&ctx);
        self.poll_op(&ctx);
        self.poll_find(&ctx);
        if self.op.is_none() {
            for p in &mut self.panes {
                if p.poll_archive() {
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
                p.poll_changes();
                if p.poll_sizes() {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
            // Pick up a background listing soon after it arrives.
            if self.panes.iter().any(Pane::poll_pending) {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }
        // Wake up for directory and theme polling even when idle.
        ctx.request_repaint_after(Duration::from_secs(1));
        self.update_title(&ctx);

        if self.main_mode(&ctx) {
            // Buttons never keep focus, so arrow keys stay with the panes.
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
            self.handle_main_keys(&ctx);
        } else {
            self.tab_pressed = false;
        }

        if let Some(viewer) = self.viewer.as_mut() {
            if !viewer.show(ui) {
                self.viewer = None;
            }
        } else {
            let mut action = None;
            if let Some(s) = &self.status
                && s.at.elapsed() > STATUS_TIMEOUT
            {
                self.status = None;
            }
            // The bar only appears while there is a message to show.
            if self.status.is_some() {
                egui::Panel::bottom("status").show(ui, |ui| {
                    self.status_bar(ui);
                });
            }
            egui::CentralPanel::default().show(ui, |ui| {
                // The F-key row sits right under the panes' footers, on the
                // same background, so the two read as one two-row strip.
                let bar_h = ui.text_style_height(&TextStyle::Button) + 12.0;
                let full = ui.available_rect_before_wrap();
                let split = (full.bottom() - bar_h).max(full.top());
                let panes = egui::Rect::from_min_max(full.min, egui::pos2(full.right(), split));
                let bar = egui::Rect::from_min_max(egui::pos2(full.left(), split), full.max);
                ui.scope_builder(egui::UiBuilder::new().max_rect(panes), |ui| {
                    self.panes_ui(ui);
                });
                ui.painter().rect_filled(bar, 0.0, self.colors.header_bg);
                let inner = bar.shrink2(vec2(0.0, 2.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                    action = self.function_bar(ui);
                });
            });
            if let Some(a) = action {
                self.run_action(&ctx, a);
            }
        }

        self.dialogs(&ctx);
        self.find_window(&ctx);
        self.op_window(&ctx);
    }
}

// ---------------------------------------------------------------------------
// Help (F1)
// ---------------------------------------------------------------------------

const HELP_INTRO: &str = "A dual-pane file manager in the spirit of Norton, Total and Midnight \
Commander. Each pane shows a folder; Tab switches between them. Copy and move go from the active \
pane to the other one. Operations act on the marked entries, or on the entry under the cursor \
when nothing is marked, and never on \"..\". The bar at the bottom shows F1-F10; hold Alt, Shift \
or Ctrl to see what the keys do with that modifier.";

const HELP_CONFIG: &str = "Start folders, the focused pane, columns, sort, hidden files, \
favourites, the theme, fonts, the editor and trash behaviour live here. The app writes a default \
file on first start. If the file has an error, the app starts with defaults and leaves it alone.";

type HelpSection = (&'static str, &'static [(&'static str, &'static str)]);

/// Tabs of the help screen: (tab title, [(section title, [(keys, what they do)])]).
/// Keys in a row are separated by ", " or " / ", so tests can find them.
const HELP_TABS: &[(&str, &[HelpSection])] = &[
    (
        "Basics",
        &[
            (
                "Navigation",
                &[
                    (
                        "Tab",
                        "Switch pane; with one pane shown, show the other one",
                    ),
                    ("Alt+F1", "Show only the active pane"),
                    ("Alt+F2", "Show both panes"),
                    ("Up / Down", "Move the cursor"),
                    ("PgUp / PgDn", "Move a page"),
                    ("Home / End", "Go to the first / last entry"),
                    (
                        "Enter",
                        "Open a folder or archive, or open a file with its default application",
                    ),
                    ("Backspace, Ctrl+PgUp", "Go to the parent folder"),
                    ("Alt+Left", "Go back to the previous folder"),
                    (
                        "Ctrl+Left / Ctrl+Right",
                        "Show the folder under the cursor, or this pane's folder, in the left / right pane",
                    ),
                    ("Ctrl+R", "Reload the pane"),
                    ("F10", "Quit"),
                ],
            ),
            (
                "Mouse",
                &[
                    (
                        "Click",
                        "Move the cursor; a click in the other pane makes it active",
                    ),
                    ("Double-click", "Same as Enter"),
                    ("Ctrl+click", "Mark or unmark"),
                    ("Click the path bar", "Type a path to go to"),
                    (
                        "Click a column header",
                        "Sort by it; click again to reverse",
                    ),
                    (
                        "Right-click a header",
                        "Columns, sort order and hidden files",
                    ),
                    (
                        "Function key bar",
                        "Click a key; hold Alt, Shift or Ctrl to see its other layers",
                    ),
                ],
            ),
        ],
    ),
    (
        "Marking",
        &[
            (
                "Marking",
                &[
                    ("Insert", "Mark or unmark the entry and move down"),
                    (
                        "Space",
                        "Same as Insert; on a folder, also computes its total size",
                    ),
                    ("Shift+Up / Shift+Down", "Mark while moving"),
                    ("Ctrl+A", "Mark all"),
                    ("Ctrl+D", "Unmark all"),
                    (
                        "+ / -",
                        "Mark / unmark by pattern, such as *.jpg;*.png (*.* is everything)",
                    ),
                    ("*", "Invert marks"),
                ],
            ),
            (
                "Quick filter",
                &[
                    (
                        "A letter or digit",
                        "Start a filter: \"va\" shows names starting with va",
                    ),
                    (
                        "* and ?",
                        "Wildcards: \"*va*\", \"va*.jp*\", \"*.png\" (whole name)",
                    ),
                    (
                        "Backspace",
                        "Delete a filter character (the filter stays open when empty)",
                    ),
                    ("Esc", "Close the filter; changing folder closes it too"),
                ],
            ),
        ],
    ),
    (
        "Files",
        &[
            (
                "Function keys",
                &[
                    ("F1", "This help"),
                    (
                        "F2",
                        "Favourites: jump to a saved folder, add the current one, remove entries",
                    ),
                    (
                        "Shift+F2",
                        "Go to a typed or pasted path in the active pane",
                    ),
                    ("F3", "View the file (text or hex); on a folder, open it"),
                    ("F4", "Edit the file in the external editor"),
                    ("F5", "Copy to the other pane; in an archive, extract"),
                    (
                        "Alt+F5",
                        "Pack the selection into a new .zip, .tar, .tar.gz or .tar.bz2",
                    ),
                    (
                        "F6",
                        "Move to the other pane, or rename by editing the target",
                    ),
                    ("Shift+F6", "Rename in place"),
                    ("F7", "Create a folder (a/b/c creates nested folders)"),
                    ("Alt+F7", "Find files by name and, optionally, by content"),
                    ("F8, Delete", "Move to trash, after confirming"),
                    (
                        "Shift+F8, Shift+Delete",
                        "Delete permanently, after confirming",
                    ),
                    ("F10", "Quit"),
                ],
            ),
            (
                "Archives",
                &[
                    (
                        "Formats",
                        ".zip, .7z, .rar, .arj, .tar, .tar.gz, .tgz, .tar.bz2, .tbz2",
                    ),
                    ("Enter on an archive", "Browse it like a folder (read-only)"),
                    ("F5", "Extract the selection to the other pane"),
                    ("F3, Shift+F3", "View a file inside without extracting it"),
                    (
                        "Enter on a file inside",
                        "Extract it to a temp folder and open it",
                    ),
                    ("Backspace at the top", "Leave the archive"),
                ],
            ),
        ],
    ),
    (
        "View",
        &[
            (
                "View and sorting",
                &[
                    (
                        "Shift+F3",
                        "Quick view: the other pane previews the file or folder under the cursor",
                    ),
                    (
                        "Ctrl+F1, Ctrl+H",
                        "Show or hide hidden files in both panes (shown faded)",
                    ),
                    ("Ctrl+F3", "Sort by type (folders first, then names)"),
                    ("Ctrl+F4", "Sort by extension"),
                    ("Ctrl+F5", "Sort by modification time"),
                    ("Ctrl+F6", "Sort by size"),
                    (
                        "Ctrl+F10",
                        "Preview UI themes with Up / Down, Enter to save, Esc to cancel",
                    ),
                ],
            ),
            (
                "Viewer (F3)",
                &[
                    ("Esc, F3, q", "Close"),
                    ("F4, h", "Switch between text and hex"),
                    ("w", "Toggle line wrap"),
                    ("Arrows, PgUp / PgDn, Space, Home / End", "Scroll"),
                ],
            ),
        ],
    ),
    (
        "Dialogs",
        &[
            (
                "All dialogs",
                &[
                    ("Enter / Esc", "Confirm / cancel"),
                    ("Esc during copy, move or delete", "Cancel the operation"),
                    (
                        "O, S, A, L",
                        "When a file exists: overwrite, skip, overwrite all, skip all",
                    ),
                ],
            ),
            (
                "Favourites (F2)",
                &[
                    ("Up / Down, Enter", "Pick a folder and go to it"),
                    ("Del", "Remove the selected favourite"),
                ],
            ),
            (
                "Mark by pattern (+ / -)",
                &[
                    (
                        "*.jpg;*.png",
                        "Masks separated by ;, matched against whole names",
                    ),
                    ("Files only", "Leave folders alone (on by default)"),
                ],
            ),
            (
                "Find (Alt+F7)",
                &[
                    ("Enter in a text field", "Start the search"),
                    (
                        "Up / Down, Enter",
                        "Pick a result and open its folder with the cursor on it",
                    ),
                    (
                        "*.rs, a?c, [ab]*",
                        "Glob patterns; other text matches part of the name",
                    ),
                ],
            ),
        ],
    ),
    ("Config", &[]),
];

// ---------------------------------------------------------------------------
// Function keys
// ---------------------------------------------------------------------------

/// The panes' keys other than F1 to F10 (see [`fkey_binding`]).
fn main_key_bindings() -> Vec<(Modifiers, Key, Action)> {
    let none = Modifiers::NONE;
    let shift = Modifiers::SHIFT;
    let alt = Modifiers::ALT;
    let cmd = Modifiers::COMMAND;
    vec![
        (none, Key::Tab, Action::SwitchPane),
        (none, Key::ArrowUp, Action::Move(-1)),
        (none, Key::ArrowDown, Action::Move(1)),
        (shift, Key::ArrowUp, Action::MarkMove(-1)),
        (shift, Key::ArrowDown, Action::MarkMove(1)),
        (none, Key::PageUp, Action::Page(false)),
        (none, Key::PageDown, Action::Page(true)),
        (none, Key::Home, Action::Home),
        (none, Key::End, Action::End),
        (none, Key::Enter, Action::Enter),
        (none, Key::Backspace, Action::Up),
        (cmd, Key::PageUp, Action::Up),
        (alt, Key::ArrowLeft, Action::Back),
        (cmd, Key::ArrowLeft, Action::OpenIn(0)),
        (cmd, Key::ArrowRight, Action::OpenIn(1)),
        (none, Key::Insert, Action::Mark),
        (none, Key::Space, Action::MarkAndSize),
        (cmd, Key::A, Action::MarkAll),
        (cmd, Key::D, Action::UnmarkAll),
        (none, Key::Plus, Action::SelectPattern(true)),
        (shift, Key::Plus, Action::SelectPattern(true)),
        (none, Key::Minus, Action::SelectPattern(false)),
        (cmd, Key::R, Action::Refresh),
        (cmd, Key::H, Action::ToggleHidden),
        (none, Key::Delete, Action::Delete),
        (shift, Key::Delete, Action::DeletePermanent),
    ]
}

const FKEYS: [Key; 10] = [
    Key::F1,
    Key::F2,
    Key::F3,
    Key::F4,
    Key::F5,
    Key::F6,
    Key::F7,
    Key::F8,
    Key::F9,
    Key::F10,
];

/// Modifier combinations that have their own function key labels.
const FKEY_LAYERS: [Modifiers; 4] = [
    Modifiers::NONE,
    Modifiers::ALT,
    Modifiers::SHIFT,
    Modifiers::COMMAND,
];

/// What F`n` does with `mods` held, and the label the function key bar shows
/// for it. `None` means the key does nothing and its button stays blank.
fn fkey_binding(mods: Modifiers, n: usize) -> Option<(&'static str, Action)> {
    use entries::SortMode;
    let layer = FKEY_LAYERS.into_iter().position(|m| same_mods(mods, m))?;
    let binding = match (layer, n) {
        // No modifier.
        (0, 1) => ("Help", Action::Help),
        (0, 2) => ("Favourites", Action::Favourites),
        (0, 3) => ("View", Action::View),
        (0, 4) => ("Edit", Action::Edit),
        (0, 5) => ("Copy", Action::Copy),
        (0, 6) => ("Move", Action::Move_),
        (0, 7) => ("MkDir", Action::MkDir),
        (0, 8) => ("Delete", Action::Delete),
        (0, 10) => ("Quit", Action::Quit),
        // Alt.
        (1, 1) => ("Single", Action::SinglePane),
        (1, 2) => ("Dual", Action::DualPane),
        (1, 5) => ("Pack", Action::Pack),
        (1, 7) => ("Find", Action::Find),
        // Shift.
        (2, 2) => ("Go to", Action::GoTo),
        (2, 3) => ("Quick view", Action::QuickView),
        (2, 6) => ("Rename", Action::Rename),
        (2, 8) => ("Del perm", Action::DeletePermanent),
        // Ctrl (Cmd on macOS).
        (3, 1) => ("Hidden", Action::ToggleHidden),
        (3, 3) => ("By type", Action::Sort(SortMode::Type)),
        (3, 4) => ("By ext", Action::Sort(SortMode::Extension)),
        (3, 5) => ("By time", Action::Sort(SortMode::Modified)),
        (3, 6) => ("By size", Action::Sort(SortMode::Size)),
        (3, 10) => ("Themes", Action::Themes),
        _ => return None,
    };
    Some(binding)
}

// ---------------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------------

fn apply_font_size(ctx: &egui::Context, size: f32) {
    use egui::FontFamily;
    ctx.all_styles_mut(|style| {
        style.text_styles.insert(
            TextStyle::Body,
            egui::FontId::new(size, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Button,
            egui::FontId::new(size, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            egui::FontId::new(size, FontFamily::Monospace),
        );
        style.text_styles.insert(
            TextStyle::Small,
            egui::FontId::new(size * 0.8, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Heading,
            egui::FontId::new(size * 1.35, FontFamily::Proportional),
        );
    });
}

/// Consumes a key press with exactly these modifiers. Unlike
/// `InputState::consume_key`, extra Shift/Alt do not match, so F8 and
/// Shift+F8 stay apart.
fn take_key(i: &mut InputState, mods: Modifiers, key: Key) -> bool {
    let mut hit = false;
    i.events.retain(|e| match e {
        Event::Key {
            key: k,
            pressed: true,
            modifiers,
            ..
        } if *k == key && same_mods(*modifiers, mods) => {
            hit = true;
            false
        }
        _ => true,
    });
    hit
}

fn same_mods(a: Modifiers, b: Modifiers) -> bool {
    // egui reports Ctrl on Linux/Windows as `ctrl | command`, Cmd on macOS as
    // `mac_cmd | command`, while `Modifiers::COMMAND` sets only `command`.
    // Treat all three as one "primary" modifier so both spellings match.
    let primary = |m: Modifiers| m.ctrl || m.command || m.mac_cmd;
    a.alt == b.alt && a.shift == b.shift && primary(a) == primary(b)
}

fn display_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

fn describe_sources(sources: &[PathBuf]) -> String {
    match sources {
        [one] => format!("\"{}\"", display_name(one)),
        many => format!("{} items", many.len()),
    }
}

fn describe_file(p: &Path) -> String {
    match std::fs::symlink_metadata(p) {
        Ok(m) => {
            let size = if m.is_dir() {
                "<DIR>".to_string()
            } else {
                entries::format_size(m.len())
            };
            let time = m.modified().map(entries::format_time).unwrap_or_default();
            format!("{size}, {time}")
        }
        Err(_) => String::new(),
    }
}

/// Text color that stays readable on the button fill.
fn ensure_visible(c: Color32, v: &egui::Visuals) -> Color32 {
    theme::ensure_contrast(c, v.widgets.inactive.weak_bg_fill, 3.0)
}

/// Where a single-source transfer ends up, so the cursor can follow it.
/// Mirrors how `ops` reads the target.
fn predict_destination(sources: &[PathBuf], target: &Path) -> Option<PathBuf> {
    let [src] = sources else { return None };
    let target = if target.is_relative() {
        src.parent()?.join(target)
    } else {
        target.to_path_buf()
    };
    let trailing = target
        .as_os_str()
        .to_string_lossy()
        .ends_with(['/', std::path::MAIN_SEPARATOR]);
    if target.is_dir() || trailing {
        Some(target.join(src.file_name()?))
    } else {
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: Key, m: Modifiers) -> Event {
        Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: m,
        }
    }

    #[test]
    fn fkey_labels_follow_modifier_layer() {
        let label = |m, n| fkey_binding(m, n).map(|(l, _)| l);
        assert_eq!(label(Modifiers::NONE, 7), Some("MkDir"));
        assert_eq!(label(Modifiers::NONE, 5), Some("Copy"));
        assert_eq!(label(Modifiers::NONE, 1), Some("Help"));
        assert_eq!(label(Modifiers::NONE, 9), None);
        assert_eq!(label(Modifiers::ALT, 7), Some("Find"));
        assert_eq!(label(Modifiers::ALT, 5), Some("Pack"));
        assert_eq!(label(Modifiers::ALT, 6), None);
        assert_eq!(label(Modifiers::SHIFT, 6), Some("Rename"));
        // A combination without its own layer binds nothing.
        assert_eq!(label(Modifiers::ALT | Modifiers::SHIFT, 7), None);
        assert!(matches!(
            fkey_binding(Modifiers::ALT, 7),
            Some((_, Action::Find))
        ));
        // What egui actually reports for a held Ctrl on Linux/Windows, and
        // for Cmd on macOS.
        let linux_ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let mac_cmd = Modifiers {
            mac_cmd: true,
            command: true,
            ..Default::default()
        };
        assert_eq!(label(linux_ctrl, 3), Some("By type"));
        assert_eq!(label(linux_ctrl, 10), Some("Themes"));
        assert_eq!(label(mac_cmd, 6), Some("By size"));
        assert_eq!(label(Modifiers::NONE, 2), Some("Favourites"));
    }

    #[test]
    fn ctrl_as_egui_reports_it_matches_command_bindings() {
        let linux_ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        assert!(same_mods(linux_ctrl, Modifiers::COMMAND));
        assert!(same_mods(Modifiers::CTRL, Modifiers::COMMAND));
        assert!(!same_mods(linux_ctrl, Modifiers::NONE));
        assert!(!same_mods(
            linux_ctrl | Modifiers::SHIFT,
            Modifiers::COMMAND
        ));
    }

    #[test]
    fn take_key_matches_exact_modifiers() {
        let mut i = InputState::default();
        i.events = vec![key(Key::F8, Modifiers::SHIFT), key(Key::F7, Modifiers::ALT)];
        assert!(!take_key(&mut i, Modifiers::NONE, Key::F8));
        assert!(take_key(&mut i, Modifiers::SHIFT, Key::F8));
        assert!(!take_key(&mut i, Modifiers::NONE, Key::F7));
        assert!(take_key(&mut i, Modifiers::ALT, Key::F7));
        assert!(i.events.is_empty());
        i.events = vec![key(Key::R, Modifiers::COMMAND)];
        assert!(take_key(&mut i, Modifiers::COMMAND, Key::R));
    }

    #[test]
    fn predicts_destination() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("a.txt");
        std::fs::write(&src, b"x").unwrap();
        let dest_dir = t.path().join("d");
        std::fs::create_dir(&dest_dir).unwrap();
        // Into an existing dir.
        assert_eq!(
            predict_destination(std::slice::from_ref(&src), &dest_dir),
            Some(dest_dir.join("a.txt"))
        );
        // Rename by relative name.
        assert_eq!(
            predict_destination(std::slice::from_ref(&src), Path::new("b.txt")),
            Some(t.path().join("b.txt"))
        );
        // Trailing separator: a directory to create.
        let new_dir = format!(
            "{}{}",
            t.path().join("new").display(),
            std::path::MAIN_SEPARATOR
        );
        assert_eq!(
            predict_destination(std::slice::from_ref(&src), Path::new(&new_dir)),
            Some(t.path().join("new").join("a.txt"))
        );
        // Several sources: unknown.
        assert_eq!(predict_destination(&[src.clone(), src], &dest_dir), None);
    }

    #[test]
    fn describes_sources() {
        assert_eq!(describe_sources(&[PathBuf::from("/x/a.txt")]), "\"a.txt\"");
        assert_eq!(
            describe_sources(&[PathBuf::from("/a"), PathBuf::from("/b")]),
            "2 items"
        );
    }

    // ----- headless UI tests ------------------------------------------------

    use eframe::App as _;
    use std::fs;

    struct Harness {
        ctx: egui::Context,
        app: OmegaApp,
        _dirs: (tempfile::TempDir, tempfile::TempDir),
    }

    impl Harness {
        fn new() -> Harness {
            let left = tempfile::tempdir().unwrap();
            let right = tempfile::tempdir().unwrap();
            fs::create_dir(left.path().join("sub")).unwrap();
            fs::write(left.path().join("a.txt"), b"hello").unwrap();
            fs::write(left.path().join("b.txt"), b"world").unwrap();
            let config = Config {
                left_path: left.path().display().to_string(),
                right_path: right.path().display().to_string(),
                use_trash: false,
                active_pane: crate::config::PaneSide::Left,
                // Keep the test away from the user's wal colors.
                wal_colors_path: Some(left.path().join("no-wal").display().to_string()),
                ..Config::default()
            };
            let ctx = egui::Context::default();
            let cfg_path = left.path().join("cfg").join("config.toml");
            let app = OmegaApp::with_context(&ctx, config, cfg_path);
            let mut h = Harness {
                ctx,
                app,
                _dirs: (left, right),
            };
            h.frame(vec![]);
            h
        }

        fn left(&self) -> PathBuf {
            self._dirs.0.path().to_path_buf()
        }

        fn right(&self) -> PathBuf {
            self._dirs.1.path().to_path_buf()
        }

        fn frame(&mut self, events: Vec<Event>) {
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(1200.0, 750.0),
                )),
                events,
                ..Default::default()
            };
            self.app.raw_input_hook(&self.ctx, &mut raw);
            let mut f = eframe::Frame::_new_kittest();
            let app = &mut self.app;
            let mut out = self.ctx.run_ui(raw, |ui| app.ui(ui, &mut f));
            out.textures_delta.clear();
        }

        fn press(&mut self, k: Key) {
            self.press_mod(k, Modifiers::NONE);
        }

        fn press_mod(&mut self, k: Key, m: Modifiers) {
            self.frame(vec![key(k, m)]);
            self.frame(vec![]);
        }

        fn type_text(&mut self, t: &str) {
            self.frame(vec![Event::Text(t.to_string())]);
        }

        fn cursor_name(&self) -> String {
            let p = &self.app.panes[self.app.active];
            p.cursor_entry().map(|e| e.name.clone()).unwrap_or_default()
        }

        fn wait_op(&mut self) {
            for _ in 0..500 {
                if self.app.op.is_none() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
                self.frame(vec![]);
            }
            panic!("operation did not finish");
        }
    }

    #[test]
    fn ui_f1_opens_and_closes_help() {
        let mut h = Harness::new();
        h.press(Key::F1);
        assert!(matches!(h.app.dialog, Some(Dialog::Help { .. })));
        h.press(Key::F1);
        assert!(h.app.dialog.is_none());
        h.press(Key::F1);
        h.press(Key::Escape);
        assert!(h.app.dialog.is_none());
    }

    #[test]
    fn ui_theme_selector_previews_cancels_and_saves() {
        let mut h = Harness::new();
        let original = h.ctx.global_style().visuals.panel_fill;
        let dracula = Color32::from_rgb(0x28, 0x2a, 0x36);
        let cursor = h.cursor_name();
        h.press_mod(Key::F10, Modifiers::CTRL);
        h.press(Key::ArrowDown);
        assert_eq!(h.ctx.global_style().visuals.panel_fill, dracula);
        assert_eq!(h.cursor_name(), cursor);
        assert!(!h.app.config_path.exists());

        for _ in 0..5 {
            h.press(Key::ArrowDown);
        }
        assert_eq!(h.ctx.theme(), Theme::Light);
        h.press(Key::Escape);
        assert!(h.app.dialog.is_none());
        assert_eq!(h.ctx.global_style().visuals.panel_fill, original);
        assert!(!h.app.config_path.exists());

        h.press_mod(Key::F10, Modifiers::CTRL);
        h.press(Key::ArrowDown);
        h.press(Key::Enter);
        assert!(h.app.dialog.is_none());
        assert_eq!(
            Config::load_from(&h.app.config_path).unwrap().ui_theme,
            "dracula"
        );
        assert_eq!(h.ctx.global_style().visuals.panel_fill, dracula);

        // A new wal palette must not replace the saved preset, but should be
        // picked up when Wal is highlighted again.
        fs::write(h.app.wal_path.as_ref().unwrap(), "#123456\n".repeat(16)).unwrap();
        h.app.last_wal_check = Instant::now() - WAL_CHECK_INTERVAL;
        h.frame(vec![]);
        assert_eq!(h.ctx.global_style().visuals.panel_fill, dracula);
        h.press_mod(Key::F10, Modifiers::CTRL);
        h.press(Key::ArrowUp);
        assert_eq!(
            h.ctx.global_style().visuals.panel_fill,
            Color32::from_rgb(0x12, 0x34, 0x56)
        );
    }

    #[test]
    fn ui_theme_selector_requires_custom_colors() {
        let mut h = Harness::new();
        h.press_mod(Key::F10, Modifiers::CTRL);
        for _ in 1..THEMES.len() - 1 {
            h.press(Key::ArrowDown);
        }
        let preview = h.ctx.global_style().visuals.panel_fill;
        h.press(Key::ArrowDown);
        h.press(Key::Enter);
        let Some(Dialog::Themes { selected, .. }) = h.app.dialog else {
            panic!("Custom without colors should keep the selector open");
        };
        assert_eq!(selected, THEMES.len() - 1);
        assert_eq!(THEMES[selected].name, "custom");
        assert_eq!(h.ctx.global_style().visuals.panel_fill, preview);
        assert!(!h.app.config_path.exists());
    }

    /// Every key named in a help row, split on ", " and " / ".
    fn help_keys() -> Vec<&'static str> {
        HELP_TABS
            .iter()
            .flat_map(|(_, sections)| sections.iter())
            .flat_map(|(_, rows)| rows.iter())
            .flat_map(|(keys, _)| keys.split(", ").flat_map(|k| k.split(" / ")))
            .collect()
    }

    fn mods_prefix(m: Modifiers) -> &'static str {
        if m.alt {
            "Alt+"
        } else if m.shift {
            "Shift+"
        } else if m.command || m.ctrl {
            "Ctrl+"
        } else {
            ""
        }
    }

    #[test]
    fn help_lists_every_function_key_binding() {
        let listed = help_keys();
        for mods in FKEY_LAYERS {
            for n in 1..=10 {
                if fkey_binding(mods, n).is_some() {
                    let key = format!("{}F{n}", mods_prefix(mods));
                    assert!(listed.contains(&key.as_str()), "{key} missing from help");
                }
            }
        }
    }

    #[test]
    fn help_lists_every_pane_key() {
        let listed = help_keys();
        for (mods, key, _) in main_key_bindings() {
            let name = match key {
                Key::ArrowUp => "Up",
                Key::ArrowDown => "Down",
                Key::ArrowLeft => "Left",
                Key::ArrowRight => "Right",
                Key::PageUp => "PgUp",
                Key::PageDown => "PgDn",
                Key::Plus => "+",
                Key::Minus => "-",
                k => k.name(),
            };
            // Shift+= is how most layouts type "+".
            let prefix = if key == Key::Plus {
                ""
            } else {
                mods_prefix(mods)
            };
            let full = format!("{prefix}{name}");
            assert!(listed.contains(&full.as_str()), "{full} missing from help");
        }
    }

    #[test]
    fn help_window_keeps_its_width_across_tabs() {
        let mut h = Harness::new();
        h.press(Key::F1);
        let width = |h: &Harness| {
            h.ctx
                .memory(|m| m.area_rect(Id::unique("omega_dialog")))
                .expect("help window is open")
                .width()
        };
        let first = width(&h);
        for _ in 1..HELP_TABS.len() {
            h.press(Key::ArrowRight);
            let w = width(&h);
            assert!((w - first).abs() < 0.5, "tab width {w}, first tab {first}");
        }
    }

    #[test]
    fn ui_ctrl_arrows_open_folder_in_other_pane() {
        let mut h = Harness::new();
        let ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        // Left pane, cursor on "..": the right pane shows the left's folder.
        h.press_mod(Key::ArrowRight, ctrl);
        assert_eq!(h.app.panes[1].path, h.left());
        assert_eq!(h.app.active, 0);
        // Cursor on "sub": the right pane shows its contents.
        h.app.panes[0].select_name("sub");
        h.press_mod(Key::ArrowRight, ctrl);
        assert_eq!(h.app.panes[1].path, h.left().join("sub"));
        // Cursor on a file: the pane's own folder.
        h.app.panes[0].select_name("a.txt");
        h.press_mod(Key::ArrowRight, ctrl);
        assert_eq!(h.app.panes[1].path, h.left());
        // Ctrl+Left targets the active pane itself, so nothing happens.
        h.app.panes[0].select_name("sub");
        h.press_mod(Key::ArrowLeft, ctrl);
        assert_eq!(h.app.panes[0].path, h.left());
        // From the right pane, Ctrl+Left fills the left pane.
        h.app.panes[1].navigate(&h.right(), None).unwrap();
        h.press(Key::Tab);
        h.press_mod(Key::ArrowLeft, ctrl);
        assert_eq!(h.app.panes[0].path, h.right());
        assert_eq!(h.app.active, 1);
    }

    #[test]
    fn ui_help_tabs_switch_with_arrows() {
        let mut h = Harness::new();
        h.press(Key::F1);
        h.press(Key::ArrowRight);
        h.press(Key::ArrowRight);
        assert!(matches!(h.app.dialog, Some(Dialog::Help { tab: 2 })));
        for _ in 0..10 {
            h.press(Key::ArrowRight);
        }
        assert!(matches!(h.app.dialog, Some(Dialog::Help { tab }) if tab == HELP_TABS.len() - 1));
        h.press(Key::ArrowLeft);
        assert!(matches!(h.app.dialog, Some(Dialog::Help { tab }) if tab == HELP_TABS.len() - 2));
        // The panes behind did not move.
        assert_eq!(h.cursor_name(), "..");
    }

    #[test]
    fn function_bar_is_one_row_high() {
        let mut h = Harness::new();
        let mut height = 0.0;
        let mut row = 0.0;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                vec2(700.0, 400.0),
            )),
            ..Default::default()
        };
        let app = &mut h.app;
        let mut out = h.ctx.run_ui(raw, |ui| {
            let top = ui.min_rect().top();
            row = ui.text_style_height(&TextStyle::Button) + 8.0;
            app.function_bar(ui);
            height = ui.min_rect().bottom() - top;
        });
        out.textures_delta.clear();
        assert!(
            height <= row + 1.0,
            "bar is {height} px high, one row is {row}"
        );
    }

    #[test]
    fn ui_typing_filters_the_listing() {
        let mut h = Harness::new();
        for n in ["avad.txt", "Varu.txt", "zzva.pic", "va.jpeg"] {
            fs::write(h.left().join(n), b"x").unwrap();
        }
        h.frame(vec![key(Key::R, Modifiers::COMMAND)]);
        let shown = |h: &Harness| {
            let mut v: Vec<String> = h.app.panes[0]
                .entries
                .iter()
                .map(|e| e.name.clone())
                .collect();
            v.sort();
            v
        };
        h.type_text("v");
        h.type_text("a");
        assert_eq!(shown(&h), ["..", "Varu.txt", "va.jpeg"]);
        assert_eq!(h.cursor_name(), "va.jpeg");

        // Backspace twice leaves the filter open and empty, so "*" goes
        // into it instead of inverting the marks.
        h.press(Key::Backspace);
        h.press(Key::Backspace);
        assert_eq!(h.app.panes[0].filter(), Some(""));
        assert_eq!(h.app.panes[0].path, h.left());
        h.type_text("*va*");
        assert_eq!(
            shown(&h),
            ["..", "Varu.txt", "avad.txt", "va.jpeg", "zzva.pic"]
        );
        assert!(h.app.panes[0].marked.is_empty());

        // Marks on rows the filter hides are left out of operations.
        h.press_mod(Key::A, Modifiers::COMMAND);
        h.press(Key::Backspace);
        h.press(Key::Backspace);
        h.press(Key::Backspace);
        h.type_text(".jp*");
        assert_eq!(shown(&h), ["..", "va.jpeg"]);
        assert_eq!(h.app.panes[0].selection(), [h.left().join("va.jpeg")]);

        h.press(Key::Escape);
        assert_eq!(h.app.panes[0].filter(), None);
        assert!(shown(&h).contains(&"b.txt".to_string()));

        // Entering a folder closes the filter.
        h.type_text("su");
        assert_eq!(h.cursor_name(), "sub");
        h.press(Key::Enter);
        assert_eq!(h.app.panes[0].path, h.left().join("sub"));
        assert_eq!(h.app.panes[0].filter(), None);
    }

    #[test]
    fn right_pane_is_active_by_default() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            left_path: dir.path().display().to_string(),
            right_path: dir.path().display().to_string(),
            wal_colors_path: Some(dir.path().join("no-wal").display().to_string()),
            ..Config::default()
        };
        let app = OmegaApp::with_context(&ctx, config, dir.path().join("config.toml"));
        assert_eq!(app.active, 1);
    }

    #[test]
    fn ui_ctrl_r_refreshes_with_linux_modifiers() {
        let mut h = Harness::new();
        fs::write(h.left().join("new.txt"), b"x").unwrap();
        let linux_ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        h.press_mod(Key::R, linux_ctrl);
        assert!(h.app.panes[0].entries.iter().any(|e| e.name == "new.txt"));
    }

    #[test]
    fn ui_ctrl_f1_toggles_hidden_in_both_panes_without_saving() {
        let mut h = Harness::new();
        fs::write(h.left().join(".dot"), b"x").unwrap();
        fs::write(h.right().join(".dot2"), b"x").unwrap();
        let has = |h: &Harness, pane: usize, name: &str| {
            h.app.panes[pane].entries.iter().any(|e| e.name == name)
        };
        let linux_ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        h.press_mod(Key::F1, linux_ctrl);
        assert!(has(&h, 0, ".dot") && has(&h, 1, ".dot2"));
        assert!(
            h.app.panes[0]
                .entries
                .iter()
                .find(|e| e.name == ".dot")
                .unwrap()
                .hidden
        );
        // The startup default in the config is left alone.
        assert!(!h.app.config.show_hidden);
        h.press_mod(Key::F1, linux_ctrl);
        assert!(!has(&h, 0, ".dot") && !has(&h, 1, ".dot2"));
    }

    #[test]
    fn ui_space_computes_folder_size() {
        let mut h = Harness::new();
        let sub = h.left().join("sub");
        fs::create_dir(sub.join("deep")).unwrap();
        fs::write(sub.join("one.bin"), vec![0u8; 1000]).unwrap();
        fs::write(sub.join("deep").join("two.bin"), vec![0u8; 2000]).unwrap();
        // Rows: "..", "cfg"?, "sub", files. Put the cursor on "sub".
        assert!(h.app.panes[0].select_name("sub"));
        h.press(Key::Space);
        for _ in 0..300 {
            if !h.app.panes[0].poll_sizes() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (_, bytes) = h.app.panes[0].marked_stats();
        assert_eq!(bytes, 3000);
        assert!(h.app.panes[0].marked.contains(&sub));
    }

    #[test]
    fn ui_favourites_add_and_open() {
        let mut h = Harness::new();
        let left = h.left();
        h.press(Key::F2);
        assert!(matches!(h.app.dialog, Some(Dialog::Favourites { .. })));
        h.app.add_favourite();
        assert_eq!(h.app.config.favourites, vec![left.display().to_string()]);
        // Adding the same folder twice keeps one entry.
        h.app.add_favourite();
        assert_eq!(h.app.config.favourites.len(), 1);
        // Saved to the config file.
        let saved = Config::load_from(&h.app.config_path).unwrap();
        assert_eq!(saved.favourites, h.app.config.favourites);
        // Open it from the right pane.
        h.press(Key::Escape);
        h.press(Key::Tab);
        assert_eq!(h.app.active, 1);
        h.press(Key::F2);
        h.press(Key::Enter);
        assert!(h.app.dialog.is_none());
        assert_eq!(h.app.panes[1].path, left);
    }

    #[test]
    fn ui_tab_switches_pane_and_arrows_move() {
        let mut h = Harness::new();
        assert_eq!(h.app.active, 0);
        h.press(Key::Tab);
        assert_eq!(h.app.active, 1);
        h.press(Key::Tab);
        assert_eq!(h.app.active, 0);
        h.press(Key::ArrowDown);
        assert_eq!(h.cursor_name(), "sub");
        h.press(Key::End);
        assert_eq!(h.cursor_name(), "b.txt");
        h.press(Key::Home);
        assert_eq!(h.cursor_name(), "..");
    }

    #[test]
    fn ui_enter_and_backspace_navigate() {
        let mut h = Harness::new();
        h.press(Key::ArrowDown);
        h.press(Key::Enter);
        assert_eq!(h.app.panes[0].path, h.left().join("sub"));
        h.press(Key::Backspace);
        assert_eq!(h.app.panes[0].path, h.left());
        assert_eq!(h.cursor_name(), "sub");
    }

    #[test]
    fn ui_mark_with_insert() {
        let mut h = Harness::new();
        h.press(Key::ArrowDown);
        h.press(Key::ArrowDown);
        h.press(Key::Insert);
        assert_eq!(h.app.panes[0].selection(), vec![h.left().join("a.txt")]);
        assert_eq!(h.cursor_name(), "b.txt");
    }

    #[test]
    fn ui_mkdir_dialog_creates_and_selects() {
        let mut h = Harness::new();
        h.press(Key::F7);
        assert!(matches!(h.app.dialog, Some(Dialog::MkDir { .. })));
        // Keys for the panes do not fire while the dialog is open.
        h.press(Key::ArrowDown);
        assert_eq!(h.cursor_name(), "..");
        h.type_text("newdir");
        h.press(Key::Enter);
        assert!(h.app.dialog.is_none());
        assert!(h.left().join("newdir").is_dir());
        assert_eq!(h.cursor_name(), "newdir");
    }

    #[test]
    fn ui_goto_dialog_changes_active_pane_folder() {
        let mut h = Harness::new();
        let target = h.left().join("goto_target");
        std::fs::create_dir(&target).unwrap();
        h.press_mod(Key::F2, Modifiers::SHIFT);
        assert!(matches!(h.app.dialog, Some(Dialog::GoTo { .. })));
        h.type_text(&target.to_string_lossy());
        h.press(Key::Enter);
        assert!(h.app.dialog.is_none());
        assert_eq!(h.app.panes[h.app.active].path, target);
    }

    #[test]
    fn ui_alt_f1_and_alt_f2_switch_pane_layout() {
        let mut h = Harness::new();
        assert!(!h.app.single_pane);
        h.press_mod(Key::F1, Modifiers::ALT);
        assert!(h.app.single_pane);
        let active = h.app.active;
        // Tab still switches panes, which brings the other one into view.
        h.press(Key::Tab);
        assert_eq!(h.app.active, 1 - active);
        h.press_mod(Key::F2, Modifiers::ALT);
        assert!(!h.app.single_pane);
    }

    #[test]
    fn ui_escape_closes_dialog() {
        let mut h = Harness::new();
        h.press(Key::F7);
        assert!(h.app.dialog.is_some());
        h.press(Key::Escape);
        assert!(h.app.dialog.is_none());
    }

    #[test]
    fn ui_copy_to_other_pane() {
        let mut h = Harness::new();
        h.app.panes[0].select_name("a.txt");
        h.press(Key::F5);
        match &h.app.dialog {
            Some(Dialog::Transfer { target, .. }) => {
                assert!(target.starts_with(&h.right().display().to_string()));
            }
            _ => panic!("no copy dialog"),
        }
        h.press(Key::Enter);
        h.wait_op();
        assert_eq!(fs::read(h.right().join("a.txt")).unwrap(), b"hello");
        assert!(h.app.panes[1].entries.iter().any(|e| e.name == "a.txt"));
    }

    #[test]
    fn ui_rename_with_shift_f6() {
        let mut h = Harness::new();
        h.app.panes[0].select_name("a.txt");
        h.press_mod(Key::F6, Modifiers::SHIFT);
        if let Some(Dialog::Transfer { target, .. }) = &mut h.app.dialog {
            assert_eq!(target, "a.txt");
            *target = "renamed.txt".to_string();
        } else {
            panic!("no rename dialog");
        }
        h.press(Key::Enter);
        h.wait_op();
        assert!(!h.left().join("a.txt").exists());
        assert!(h.left().join("renamed.txt").exists());
        assert_eq!(h.cursor_name(), "renamed.txt");
    }

    #[test]
    fn ui_delete_permanently_after_confirm() {
        let mut h = Harness::new();
        h.app.panes[0].select_name("b.txt");
        h.press(Key::F8);
        assert!(matches!(
            h.app.dialog,
            Some(Dialog::Delete {
                to_trash: false,
                ..
            })
        ));
        h.press(Key::Enter);
        h.wait_op();
        assert!(!h.left().join("b.txt").exists());
    }

    #[test]
    fn ui_keys_in_one_frame_run_in_press_order() {
        let mut h = Harness::new();
        h.app.panes[0].select_name("a.txt");
        // F8 then Down arrive in the same frame: delete must target a.txt.
        h.frame(vec![
            key(Key::F8, Modifiers::NONE),
            key(Key::ArrowDown, Modifiers::NONE),
        ]);
        match &h.app.dialog {
            Some(Dialog::Delete { sources, .. }) => {
                assert_eq!(sources, &vec![h.left().join("a.txt")]);
            }
            _ => panic!("delete dialog expected"),
        }
        assert_eq!(h.cursor_name(), "a.txt");
    }

    #[test]
    fn ui_enter_on_focused_cancel_does_not_delete() {
        let mut h = Harness::new();
        h.app.panes[0].select_name("b.txt");
        h.press(Key::F8);
        assert!(h.app.dialog.is_some());
        // Tab to the delete button, Tab again to Cancel, then Enter.
        h.press(Key::Tab);
        h.press(Key::Tab);
        h.press(Key::Enter);
        h.wait_op();
        assert!(h.app.dialog.is_none());
        assert!(h.left().join("b.txt").exists());
    }

    #[test]
    fn ui_enter_on_focused_cancel_does_not_mkdir() {
        let mut h = Harness::new();
        h.press(Key::F7);
        h.type_text("zzz");
        h.press(Key::Tab);
        h.press(Key::Tab);
        h.press(Key::Enter);
        assert!(h.app.dialog.is_none());
        assert!(!h.left().join("zzz").exists());
    }

    #[test]
    fn ui_find_streams_results_and_goes_to_file() {
        let mut h = Harness::new();
        fs::write(h.left().join("sub").join("deep.rs"), b"fn main() {}").unwrap();
        h.press_mod(Key::F7, Modifiers::ALT);
        assert!(h.app.find.is_some());
        h.type_text("*.rs");
        h.press(Key::Enter);
        for _ in 0..200 {
            if h.app.find.as_ref().is_some_and(|f| !f.running()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            h.frame(vec![]);
        }
        let f = h.app.find.as_ref().unwrap();
        assert_eq!(f.results, vec![h.left().join("sub").join("deep.rs")]);
        // Enter again (field no longer focused) jumps to the result.
        h.press(Key::Enter);
        assert!(h.app.find.is_none());
        assert_eq!(h.app.panes[0].path, h.left().join("sub"));
        assert_eq!(h.cursor_name(), "deep.rs");
    }

    #[test]
    fn ui_viewer_opens_and_closes() {
        let mut h = Harness::new();
        h.app.panes[0].select_name("a.txt");
        h.press(Key::F3);
        assert!(h.app.viewer.is_some());
        h.press(Key::Escape);
        assert!(h.app.viewer.is_none());
    }

    #[test]
    fn ui_column_toggle_is_saved_without_touching_paths() {
        let mut h = Harness::new();
        h.app.panes[0].columns.file_type = true;
        h.app.persist_pane_settings(0);
        let saved = Config::load_from(&h.app.config_path).unwrap();
        assert!(saved.left_columns.file_type);
        assert_eq!(saved.left_path, h.left().display().to_string());
    }

    #[test]
    fn broken_config_is_not_overwritten_by_settings_change() {
        let mut h = Harness::new();
        let broken = "this is = = not toml";
        fs::create_dir_all(h.app.config_path.parent().unwrap()).unwrap();
        fs::write(&h.app.config_path, broken).unwrap();
        h.app.config_error = Some("invalid config".into());
        h.app.panes[0].columns.file_type = true;
        h.app.persist_pane_settings(0);
        assert_eq!(fs::read_to_string(&h.app.config_path).unwrap(), broken);
        assert!(h.app.status.as_ref().is_some_and(|s| s.error));
    }

    #[test]
    fn ui_conflict_prompt_overwrite_and_skip() {
        let mut h = Harness::new();
        fs::write(h.right().join("a.txt"), b"old").unwrap();
        fs::write(h.right().join("b.txt"), b"old").unwrap();
        h.app.panes[1].refresh();
        h.app.panes[0].mark_all();
        h.app.panes[0].marked.remove(&h.left().join("sub"));
        h.press(Key::F5);
        h.press(Key::Enter);
        // Wait for the first conflict, overwrite it, then skip the next.
        for choice_key in [Key::O, Key::S] {
            for _ in 0..300 {
                if h.app.op.as_ref().is_some_and(|o| o.conflict.is_some()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
                h.frame(vec![]);
            }
            assert!(h.app.op.as_ref().unwrap().conflict.is_some());
            h.press(choice_key);
        }
        h.wait_op();
        assert_eq!(fs::read(h.right().join("a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(h.right().join("b.txt")).unwrap(), b"old");
    }

    fn wait_archive(h: &mut Harness) {
        for _ in 0..300 {
            if !h.app.panes[h.app.active].poll_archive() {
                h.frame(vec![]);
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("archive did not open");
    }

    #[test]
    fn ui_plus_and_minus_mark_by_pattern() {
        let mut h = Harness::new();
        fs::write(h.left().join("c.rs"), b"x").unwrap();
        h.frame(vec![key(Key::R, Modifiers::COMMAND)]);
        h.press(Key::Plus);
        assert!(matches!(
            h.app.dialog,
            Some(Dialog::Select { mark: true, .. })
        ));
        // The remembered "*" is selected, so typing replaces it.
        h.type_text("*.txt");
        h.press(Key::Enter);
        assert!(h.app.dialog.is_none());
        assert_eq!(
            h.app.panes[0].selection(),
            [h.left().join("a.txt"), h.left().join("b.txt")]
        );
        h.press(Key::Minus);
        h.type_text("a*");
        h.press(Key::Enter);
        assert_eq!(h.app.panes[0].selection(), [h.left().join("b.txt")]);
        assert_eq!(h.app.select_pattern, "a*");
        // Ctrl+A still marks everything.
        h.press_mod(Key::A, Modifiers::COMMAND);
        assert_eq!(h.app.panes[0].marked.len(), 4);
    }

    #[test]
    fn ui_browse_zip_and_extract_with_f5() {
        let mut h = Harness::new();
        let z = h.left().join("pack.zip");
        crate::archive::tests::make_zip(&z, &[("docs/readme.txt", b"inside"), ("x.bin", b"1")]);
        h.frame(vec![key(Key::R, Modifiers::COMMAND)]);
        h.app.panes[0].select_name("pack.zip");
        h.press(Key::Enter);
        wait_archive(&mut h);
        assert_eq!(h.app.panes[0].path, z);
        // Changing the archive is refused.
        h.app.panes[0].select_name("docs");
        for (k, m) in [
            (Key::F8, Modifiers::NONE),
            (Key::F6, Modifiers::NONE),
            (Key::F7, Modifiers::NONE),
            (Key::F5, Modifiers::ALT),
        ] {
            h.press_mod(k, m);
            assert!(h.app.dialog.is_none(), "{k:?} opened a dialog");
            assert!(h.app.status.as_ref().is_some_and(|s| s.error));
        }
        h.press(Key::F5);
        assert!(matches!(
            h.app.dialog,
            Some(Dialog::Transfer {
                kind: TransferKind::Copy,
                ..
            })
        ));
        h.press(Key::Enter);
        h.wait_op();
        assert_eq!(
            fs::read(h.right().join("docs").join("readme.txt")).unwrap(),
            b"inside"
        );
        assert!(h.app.panes[1].entries.iter().any(|e| e.name == "docs"));
        // F3 views a file inside without extracting it.
        h.press(Key::Enter);
        h.app.panes[0].select_name("readme.txt");
        h.press(Key::F3);
        assert!(h.app.viewer.is_some());
        h.press(Key::Escape);
        // Copying into a pane that shows an archive is refused.
        h.press(Key::Tab);
        h.app.panes[1].select_name("docs");
        h.press(Key::F5);
        assert!(h.app.dialog.is_none());
    }

    #[test]
    fn ui_alt_f5_packs_into_the_other_pane() {
        let mut h = Harness::new();
        h.app.panes[0].select_name("a.txt");
        h.press_mod(Key::F5, Modifiers::ALT);
        let target = match &h.app.dialog {
            Some(Dialog::Transfer {
                kind: TransferKind::Pack,
                target,
                ..
            }) => target.clone(),
            _ => panic!("no pack dialog"),
        };
        assert_eq!(target, h.right().join("a.zip").display().to_string());
        h.press(Key::Enter);
        h.wait_op();
        let index = crate::archive::Index::read(&h.right().join("a.zip")).unwrap();
        let names: Vec<String> = index
            .list("", false)
            .unwrap()
            .iter()
            .map(|e| e.name.clone())
            .collect();
        assert!(names.contains(&"a.txt".to_string()));
        assert!(h.app.panes[1].entries.iter().any(|e| e.name == "a.zip"));
    }

    #[test]
    fn ui_shift_f3_toggles_quick_view_of_the_cursor() {
        let mut h = Harness::new();
        h.app.panes[0].select_name("a.txt");
        h.press_mod(Key::F3, Modifiers::SHIFT);
        assert!(h.app.quick_view.is_some());
        assert!(h.app.viewer.is_none());
        h.press(Key::ArrowDown);
        assert_eq!(h.cursor_name(), "b.txt");
        h.press_mod(Key::F3, Modifiers::SHIFT);
        assert!(h.app.quick_view.is_none());
    }
}
