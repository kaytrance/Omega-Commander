//! One file panel: directory state, cursor and marks, and its table UI.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{
    self, Align2, Color32, FontId, Galley, Rect, Sense, Stroke, StrokeKind, TextStyle, Ui, pos2,
    text::{LayoutJob, TextWrapping},
    vec2,
};

use crate::archive;
use crate::config::{Columns, expand_tilde, tilde_path};
use crate::entries::{self, Entry, SortMode};
use crate::icons;
use crate::theme::PaneColors;

/// How often the directory mtime is checked for outside changes.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Opacity of hidden entries' text and icon.
pub const HIDDEN_ALPHA: f32 = 0.5;
/// Opacity of hidden entries on the cursor or marked rows.
const HIDDEN_ALPHA_HIGHLIGHTED: f32 = 0.8;
/// Directories kept for Alt+Left.
const HISTORY_LIMIT: usize = 64;

/// Outcome of a background change check.
struct PollResult {
    path: PathBuf,
    show_hidden: bool,
    sort: SortMode,
    sort_desc: bool,
    /// The mtime the pane had when the check started.
    known_mtime: Option<SystemTime>,
    mtime: Option<SystemTime>,
    /// Present only when the mtime changed.
    listing: Option<std::io::Result<Vec<Entry>>>,
}

/// An archive whose index is being read on a worker thread.
struct PendingArchive {
    file: PathBuf,
    inner: String,
    select: Option<String>,
    /// The directory shown when the read started, for the back history.
    from: PathBuf,
    /// Set when the read was started by [`Pane::navigate`].
    record_history: bool,
    rx: Receiver<Result<archive::Index, String>>,
}

/// What a frame of [`Pane::show`] asks the app to do.
#[derive(Default, Debug)]
pub struct PaneOutput {
    /// The pane was clicked and should become active.
    pub clicked: bool,
    /// A row was double-clicked: act as Enter.
    pub activate: bool,
    /// Columns, sort or hidden-file setting changed (persist to config).
    pub settings_changed: bool,
}

/// Result of pressing Enter on the cursor row.
#[derive(Debug, PartialEq, Eq)]
pub enum EnterResult {
    Nothing,
    Navigated,
    /// The cursor is on a file: open it with the system opener.
    OpenFile(PathBuf),
}

pub struct Pane {
    pub path: PathBuf,
    /// The rows shown: [`Pane::all_entries`] minus what the quick filter hides.
    pub entries: Vec<Entry>,
    /// The full sorted listing of `path`.
    all_entries: Vec<Entry>,
    /// Quick filter typed in the pane. `Some("")` while it is open but empty.
    filter: Option<String>,
    pub cursor: usize,
    /// Marked entries (Insert/Space), by path.
    pub marked: HashSet<PathBuf>,
    pub columns: Columns,
    /// The sort in effect for the current folder.
    pub sort: SortMode,
    pub sort_desc: bool,
    /// The sort for folders without a default of their own. Changing the
    /// sort in such a folder changes this too.
    base_sort: SortMode,
    base_sort_desc: bool,
    /// Folders that open sorted by modification time, newest first.
    date_desc_dirs: Vec<PathBuf>,
    pub show_hidden: bool,
    /// Last listing error, shown in the status line.
    pub error: Option<String>,
    history: Vec<PathBuf>,
    scroll_to_cursor: bool,
    /// Scroll offset and viewport height from the last frame.
    scroll_offset: f32,
    view_height: f32,
    row_height: f32,
    dir_mtime: Option<SystemTime>,
    last_poll: Instant,
    /// Background change check in flight (see [`Pane::poll_changes`]).
    poll_rx: Option<Receiver<PollResult>>,
    /// Text of the path bar while it is being edited.
    path_edit: Option<String>,
    path_edit_focus: bool,
    /// Total sizes of folders in this directory computed with Space.
    dir_sizes: HashMap<PathBuf, u64>,
    /// Folders whose size is being computed.
    sizing: HashSet<PathBuf>,
    size_tx: mpsc::Sender<(PathBuf, u64)>,
    size_rx: Receiver<(PathBuf, u64)>,
    /// Stops the size workers of the directory we left.
    size_cancel: Arc<AtomicBool>,
    /// Index of the archive the pane is inside; `path` then points into it.
    archive: Option<Arc<archive::Index>>,
    archive_pending: Option<PendingArchive>,
}

impl Pane {
    pub fn new(
        path: PathBuf,
        columns: Columns,
        sort: SortMode,
        sort_desc: bool,
        show_hidden: bool,
    ) -> Pane {
        let (size_tx, size_rx) = mpsc::channel();
        let mut pane = Pane {
            path: path.clone(),
            entries: Vec::new(),
            all_entries: Vec::new(),
            filter: None,
            cursor: 0,
            marked: HashSet::new(),
            columns,
            sort,
            sort_desc,
            base_sort: sort,
            base_sort_desc: sort_desc,
            date_desc_dirs: Vec::new(),
            show_hidden,
            error: None,
            history: Vec::new(),
            scroll_to_cursor: true,
            scroll_offset: 0.0,
            view_height: 0.0,
            row_height: 20.0,
            dir_mtime: None,
            last_poll: Instant::now(),
            poll_rx: None,
            path_edit: None,
            path_edit_focus: false,
            dir_sizes: HashMap::new(),
            sizing: HashSet::new(),
            size_tx,
            size_rx,
            size_cancel: Arc::new(AtomicBool::new(false)),
            archive: None,
            archive_pending: None,
        };
        if pane.load(&path, None).is_err() {
            // Fall back to the nearest readable ancestor, then home.
            let mut p = path.parent().map(Path::to_path_buf);
            while let Some(dir) = p {
                if pane.load(&dir, None).is_ok() {
                    return pane;
                }
                p = dir.parent().map(Path::to_path_buf);
            }
            if let Some(home) = dirs::home_dir() {
                let _ = pane.load(&home, None);
            }
        }
        pane
    }

    /// Lists `dir` and makes it current. On error the old listing stays and
    /// `error` is set. A path into an archive whose index is not read yet
    /// returns Ok at once and changes the listing when the index arrives
    /// (see [`Pane::poll_archive`]).
    fn load(&mut self, dir: &Path, select: Option<&str>) -> Result<(), String> {
        if dir == self.path {
            return self.load_listing(dir, select);
        }
        let kept = (self.sort, self.sort_desc);
        self.use_folder_sort(dir);
        let loaded = self.load_listing(dir, select);
        if loaded.is_err() {
            (self.sort, self.sort_desc) = kept;
        }
        loaded
    }

    fn load_listing(&mut self, dir: &Path, select: Option<&str>) -> Result<(), String> {
        if !dir.is_dir()
            && let Some((file, inner)) = archive::split(dir)
        {
            return self.load_archive(file, inner, select);
        }
        self.archive_pending = None;
        let listing = entries::list_dir(dir, self.show_hidden).map(|mut list| {
            entries::sort_entries(&mut list, self.sort, self.sort_desc);
            list
        });
        let mtime = dir_mtime(dir);
        let loaded = self.apply_listing(dir, select, listing, mtime);
        if loaded.is_ok() {
            self.archive = None;
        }
        loaded
    }

    /// Shows folder `inner` of archive `file`, from the kept index when the
    /// file did not change, else after reading the index in the background.
    fn load_archive(
        &mut self,
        file: PathBuf,
        inner: String,
        select: Option<&str>,
    ) -> Result<(), String> {
        if let Some(index) = self
            .archive
            .clone()
            .filter(|i| i.archive == file && i.is_current())
        {
            self.archive_pending = None;
            return self.show_archive_dir(index, &inner, select);
        }
        let (tx, rx) = mpsc::channel();
        let f = file.clone();
        std::thread::Builder::new()
            .name("omc-archive".into())
            .spawn(move || {
                let _ = tx.send(archive::Index::read(&f));
            })
            .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        self.archive_pending = Some(PendingArchive {
            file,
            inner,
            select: select.map(str::to_string),
            from: self.path.clone(),
            record_history: false,
            rx,
        });
        self.error = None;
        Ok(())
    }

    fn show_archive_dir(
        &mut self,
        index: Arc<archive::Index>,
        inner: &str,
        select: Option<&str>,
    ) -> Result<(), String> {
        let dir = archive::virtual_path(&index.archive, inner);
        let listing = index
            .list(inner, self.show_hidden)
            .map(|mut list| {
                entries::sort_entries(&mut list, self.sort, self.sort_desc);
                list
            })
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no such folder in the archive",
                )
            });
        let shown = self.apply_listing(&dir, select, listing, None);
        if shown.is_ok() {
            self.archive = Some(index);
        }
        shown
    }

    /// Picks up an archive index read in the background. Returns whether a
    /// read is still running.
    pub fn poll_archive(&mut self) -> bool {
        let Some(p) = &self.archive_pending else {
            return false;
        };
        let result = match p.rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => Err("archive reader stopped".to_string()),
        };
        let p = self.archive_pending.take().expect("pending archive");
        match result {
            Ok(index) => {
                let old = self.path.clone();
                let shown = self.show_archive_dir(Arc::new(index), &p.inner, p.select.as_deref());
                if shown.is_ok() && p.record_history && old != self.path {
                    self.push_history(p.from);
                }
            }
            Err(e) => self.error = Some(format!("{}: {e}", p.file.display())),
        }
        false
    }

    /// Whether an archive index is being read.
    #[cfg(test)]
    pub fn archive_busy(&self) -> bool {
        self.archive_pending.is_some()
    }

    /// The index of the archive the pane is inside, if any.
    pub fn archive_index(&self) -> Option<Arc<archive::Index>> {
        self.archive.clone()
    }

    fn push_history(&mut self, dir: PathBuf) {
        self.history.push(dir);
        if self.history.len() > HISTORY_LIMIT {
            self.history.remove(0);
        }
    }

    /// Makes an already read (and sorted) listing of `dir` current.
    fn apply_listing(
        &mut self,
        dir: &Path,
        select: Option<&str>,
        listing: std::io::Result<Vec<Entry>>,
        mtime: Option<SystemTime>,
    ) -> Result<(), String> {
        match listing {
            Ok(list) => {
                let same_dir = dir == self.path;
                self.path = dir.to_path_buf();
                self.all_entries = list;
                self.error = None;
                self.dir_mtime = mtime;
                if !same_dir {
                    self.filter = None;
                    self.marked.clear();
                    self.cursor = 0;
                    self.dir_sizes.clear();
                    self.sizing.clear();
                    self.size_cancel.store(true, Ordering::Relaxed);
                    self.size_cancel = Arc::new(AtomicBool::new(false));
                }
                self.entries = self.visible_entries();
                if let Some(name) = select {
                    self.select_name(name);
                }
                self.clamp_cursor();
                self.scroll_to_cursor = true;
                Ok(())
            }
            Err(e) => {
                let msg = format!("{}: {e}", dir.display());
                self.error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// Goes to `dir`, remembering the current directory for [`Pane::back`].
    pub fn navigate(&mut self, dir: &Path, select: Option<&str>) -> Result<(), String> {
        let old = self.path.clone();
        self.load(dir, select)?;
        if let Some(p) = &mut self.archive_pending {
            // The history entry is added once the archive opens.
            p.record_history = true;
        } else if old != self.path {
            self.push_history(old);
        }
        Ok(())
    }

    /// Goes back to the previous directory (Alt+Left).
    pub fn back(&mut self) -> Result<(), String> {
        while let Some(prev) = self.history.pop() {
            let came_from = self.path.clone();
            if self.load(&prev, None).is_ok() {
                // Put the cursor on the directory we came from, if listed.
                if let Some(name) = came_from.file_name() {
                    self.select_name(&name.to_string_lossy());
                }
                return Ok(());
            }
        }
        Err("no previous directory".to_string())
    }

    /// Re-reads the directory, keeping the cursor on the same name and the
    /// marks that still exist. A deleted directory falls back to the nearest
    /// existing ancestor.
    pub fn refresh(&mut self) {
        self.refresh_with(None);
    }

    /// [`Pane::refresh`], optionally with a listing of the current directory
    /// that was already read on a worker thread.
    fn refresh_with(&mut self, pre: Option<(std::io::Result<Vec<Entry>>, Option<SystemTime>)>) {
        let current = self.cursor_entry().map(|e| e.name.clone());
        let old_cursor = self.cursor;
        let path = self.path.clone();
        let loaded = match pre {
            Some((listing, mtime)) => self.apply_listing(&path, None, listing, mtime),
            None => self.load(&path, None),
        };
        if loaded.is_err() {
            let mut p = path.parent().map(Path::to_path_buf);
            while let Some(dir) = p {
                if dir.is_dir() && self.load(&dir, None).is_ok() {
                    return;
                }
                p = dir.parent().map(Path::to_path_buf);
            }
            return;
        }
        let existing: HashSet<&PathBuf> = self.all_entries.iter().map(|e| &e.path).collect();
        self.marked.retain(|p| existing.contains(p));
        let found = current.map(|n| self.select_name(&n)).unwrap_or(false);
        if !found {
            self.cursor = old_cursor;
            self.clamp_cursor();
        }
    }

    /// Refreshes when the directory mtime changed; returns whether it
    /// refreshed. The stat and, on a change, the listing run on a worker
    /// thread, so a slow or hung mount cannot freeze the UI. At most one
    /// check is in flight, and a new one starts at most once per
    /// [`POLL_INTERVAL`]. A result is dropped when the pane moved to another
    /// directory or changed its listing options meanwhile.
    pub fn poll_changes(&mut self) -> bool {
        if let Some(rx) = &self.poll_rx {
            match rx.try_recv() {
                Ok(r) => {
                    self.poll_rx = None;
                    let current = r.path == self.path
                        && r.show_hidden == self.show_hidden
                        && r.sort == self.sort
                        && r.sort_desc == self.sort_desc
                        && r.known_mtime == self.dir_mtime;
                    if let (true, Some(listing)) = (current, r.listing) {
                        self.refresh_with(Some((listing, r.mtime)));
                        return true;
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.poll_rx = None,
            }
            return false;
        }
        // Archives are read once; Ctrl+R re-reads one that changed.
        if self.last_poll.elapsed() < POLL_INTERVAL
            || self.archive.is_some()
            || self.archive_pending.is_some()
        {
            return false;
        }
        self.last_poll = Instant::now();
        let (tx, rx) = mpsc::channel();
        let (path, known_mtime) = (self.path.clone(), self.dir_mtime);
        let (show_hidden, sort, sort_desc) = (self.show_hidden, self.sort, self.sort_desc);
        let spawned = std::thread::Builder::new()
            .name("omc-poll".into())
            .spawn(move || {
                let mtime = dir_mtime(&path);
                let listing = (mtime != known_mtime).then(|| {
                    entries::list_dir(&path, show_hidden).map(|mut list| {
                        entries::sort_entries(&mut list, sort, sort_desc);
                        list
                    })
                });
                let _ = tx.send(PollResult {
                    path,
                    show_hidden,
                    sort,
                    sort_desc,
                    known_mtime,
                    mtime,
                    listing,
                });
            });
        if spawned.is_ok() {
            self.poll_rx = Some(rx);
        }
        false
    }

    /// Whether a background change check is waiting to be picked up.
    pub fn poll_pending(&self) -> bool {
        self.poll_rx.is_some()
    }

    /// Moves the cursor onto the entry called `name`; returns whether found.
    pub fn select_name(&mut self, name: &str) -> bool {
        if let Some(i) = self
            .entries
            .iter()
            .position(|e| !e.is_parent && e.name == name)
        {
            self.cursor = i;
            self.scroll_to_cursor = true;
            true
        } else {
            false
        }
    }

    pub fn cursor_entry(&self) -> Option<&Entry> {
        self.entries.get(self.cursor)
    }

    fn clamp_cursor(&mut self) {
        if self.entries.is_empty() {
            self.cursor = 0;
        } else if self.cursor >= self.entries.len() {
            self.cursor = self.entries.len() - 1;
        }
    }

    pub fn set_cursor(&mut self, i: usize) {
        self.cursor = i;
        self.clamp_cursor();
        self.scroll_to_cursor = true;
    }

    pub fn move_cursor(&mut self, delta: isize) {
        let n = self.entries.len();
        if n == 0 {
            return;
        }
        let i = (self.cursor as isize + delta).clamp(0, n as isize - 1);
        self.set_cursor(i as usize);
    }

    /// Rows that fit in the viewport, for PageUp/PageDown.
    pub fn page_rows(&self) -> isize {
        if self.row_height > 0.0 && self.view_height > 0.0 {
            ((self.view_height / self.row_height).floor() as isize - 1).max(1)
        } else {
            20
        }
    }

    pub fn page(&mut self, down: bool) {
        let p = self.page_rows();
        self.move_cursor(if down { p } else { -p });
    }

    pub fn home(&mut self) {
        self.set_cursor(0);
    }

    pub fn end(&mut self) {
        self.set_cursor(self.entries.len().saturating_sub(1));
    }

    /// Enter: open a directory or "..", or report a file to open.
    pub fn enter(&mut self) -> EnterResult {
        let Some(e) = self.cursor_entry().cloned() else {
            return EnterResult::Nothing;
        };
        if e.is_parent {
            return if self.go_up() {
                EnterResult::Navigated
            } else {
                EnterResult::Nothing
            };
        }
        if self.opens_as_folder(&e) {
            return match self.navigate(&e.path, None) {
                Ok(()) => EnterResult::Navigated,
                Err(_) => EnterResult::Nothing,
            };
        }
        EnterResult::OpenFile(e.path)
    }

    /// The folder (or archive) under the cursor, or the pane's own folder when
    /// the cursor is on "..", a file, or nothing.
    pub fn folder_at_cursor(&self) -> PathBuf {
        match self.cursor_entry() {
            Some(e) if !e.is_parent && self.opens_as_folder(e) => e.path.clone(),
            _ => self.path.clone(),
        }
    }

    /// Whether Enter on `e` lists it: a folder, or an archive outside one.
    fn opens_as_folder(&self, e: &Entry) -> bool {
        e.is_dir
            || (self.archive.is_none() && archive::format_of(&e.path).is_some() && e.path.is_file())
    }

    /// Goes to the parent directory with the cursor on the directory we left.
    pub fn go_up(&mut self) -> bool {
        let Some(parent) = self.path.parent().map(Path::to_path_buf) else {
            return false;
        };
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        self.navigate(&parent, name.as_deref()).is_ok()
    }

    /// Toggles the mark on the cursor entry and moves down (Insert/Space).
    pub fn toggle_mark(&mut self) {
        if let Some(e) = self.cursor_entry()
            && !e.is_parent
        {
            let p = e.path.clone();
            if !self.marked.remove(&p) {
                self.marked.insert(p);
            }
        }
        self.move_cursor(1);
    }

    /// Space: like Insert, and also starts computing the total size of the
    /// folder under the cursor (shown in the Size column when done).
    pub fn mark_and_size(&mut self) {
        if let Some(e) = self.cursor_entry()
            && e.is_dir
            && !e.is_parent
            && !e.is_symlink
        {
            let path = e.path.clone();
            match &self.archive {
                Some(index) => {
                    let inner = archive::member_of(&index.archive, &path).unwrap_or_default();
                    let size = index.size_under(&inner);
                    self.dir_sizes.insert(path, size);
                }
                None => self.start_dir_size(path),
            }
        }
        self.toggle_mark();
    }

    fn start_dir_size(&mut self, path: PathBuf) {
        if !self.sizing.insert(path.clone()) {
            return;
        }
        let tx = self.size_tx.clone();
        let cancel = self.size_cancel.clone();
        let spawned = std::thread::Builder::new()
            .name("omc-dirsize".into())
            .spawn(move || {
                if let Some(size) = dir_size(&path, &cancel) {
                    let _ = tx.send((path, size));
                }
            });
        if spawned.is_err() {
            self.sizing.clear();
        }
    }

    /// Picks up finished folder sizes. Returns whether any is still running.
    pub fn poll_sizes(&mut self) -> bool {
        while let Ok((path, size)) = self.size_rx.try_recv() {
            if self.sizing.remove(&path) {
                self.dir_sizes.insert(path, size);
            }
        }
        !self.sizing.is_empty()
    }

    /// Size column text for a folder: its computed total, "..." while it is
    /// being computed, or `<DIR>`.
    fn dir_size_text(&self, path: &Path) -> String {
        if let Some(size) = self.dir_sizes.get(path) {
            entries::format_size(*size)
        } else if self.sizing.contains(path) {
            "...".to_string()
        } else {
            "<DIR>".to_string()
        }
    }

    pub fn mark_all(&mut self) {
        self.marked = self
            .entries
            .iter()
            .filter(|e| !e.is_parent)
            .map(|e| e.path.clone())
            .collect();
    }

    /// Marks (or with `mark` false, unmarks) the visible entries matching
    /// any of the `;`-separated masks, such as `*.jpg;*.png`. With
    /// `files_only`, folders are left alone. Returns how many matched.
    pub fn mark_matching(&mut self, masks: &str, files_only: bool, mark: bool) -> usize {
        let masks: Vec<&str> = masks
            .split(';')
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .collect();
        let mut n = 0;
        for e in &self.entries {
            if e.is_parent || files_only && e.is_dir {
                continue;
            }
            if masks.iter().any(|m| entries::mask_matches(m, &e.name)) {
                n += 1;
                if mark {
                    self.marked.insert(e.path.clone());
                } else {
                    self.marked.remove(&e.path);
                }
            }
        }
        n
    }

    pub fn unmark_all(&mut self) {
        self.marked.clear();
    }

    pub fn invert_marks(&mut self) {
        let all: HashSet<PathBuf> = self
            .entries
            .iter()
            .filter(|e| !e.is_parent)
            .map(|e| e.path.clone())
            .collect();
        self.marked = all.difference(&self.marked).cloned().collect();
    }

    /// What an operation acts on: the marked entries in listing order, or the
    /// cursor entry when nothing is marked. Never "..".
    /// Marks hidden by the quick filter do not count.
    pub fn selection(&self) -> Vec<PathBuf> {
        let marked: Vec<PathBuf> = self
            .entries
            .iter()
            .filter(|e| !e.is_parent && self.marked.contains(&e.path))
            .map(|e| e.path.clone())
            .collect();
        if !marked.is_empty() {
            return marked;
        }
        match self.cursor_entry() {
            Some(e) if !e.is_parent => vec![e.path.clone()],
            _ => Vec::new(),
        }
    }

    /// Changes the sort. The same mode again flips the direction. A new mode
    /// starts ascending, except modification time, which starts newest first.
    pub fn set_sort(&mut self, mode: SortMode) {
        if self.sort == mode {
            self.sort_desc = !self.sort_desc;
        } else {
            self.sort = mode;
            self.sort_desc = mode == SortMode::Modified;
        }
        self.sort_changed();
    }

    /// Sets the folders that open sorted newest first, and applies the
    /// right sort to the current folder.
    pub fn set_date_desc_dirs(&mut self, dirs: Vec<PathBuf>) {
        self.date_desc_dirs = dirs;
        let path = self.path.clone();
        self.use_folder_sort(&path);
        self.resort();
    }

    /// The sort to save in the config: the one used outside folders with a
    /// default of their own.
    pub fn base_sort(&self) -> (SortMode, bool) {
        (self.base_sort, self.base_sort_desc)
    }

    fn has_folder_sort(&self, dir: &Path) -> bool {
        self.date_desc_dirs.iter().any(|d| d == dir)
    }

    /// Picks the sort for `dir`: its folder default, or the base sort.
    fn use_folder_sort(&mut self, dir: &Path) {
        (self.sort, self.sort_desc) = if self.has_folder_sort(dir) {
            (SortMode::Modified, true)
        } else {
            (self.base_sort, self.base_sort_desc)
        };
    }

    /// Re-sorts after the user changed the sort. Outside folders with a
    /// default of their own the change also becomes the base sort.
    fn sort_changed(&mut self) {
        if !self.has_folder_sort(&self.path) {
            (self.base_sort, self.base_sort_desc) = (self.sort, self.sort_desc);
        }
        self.resort();
    }

    fn resort(&mut self) {
        let current = self.cursor_entry().map(|e| e.path.clone());
        entries::sort_entries(&mut self.all_entries, self.sort, self.sort_desc);
        entries::sort_entries(&mut self.entries, self.sort, self.sort_desc);
        if let Some(p) = current
            && let Some(i) = self.entries.iter().position(|e| e.path == p)
        {
            self.cursor = i;
        }
        self.scroll_to_cursor = true;
    }

    pub fn set_show_hidden(&mut self, show: bool) {
        if self.show_hidden != show {
            self.show_hidden = show;
            self.refresh();
        }
    }

    /// (files, dirs, total file bytes) of the listing, ".." excluded.
    pub fn counts(&self) -> (usize, usize, u64) {
        let mut files = 0;
        let mut dirs = 0;
        let mut bytes = 0;
        for e in self.entries.iter().filter(|e| !e.is_parent) {
            if e.is_dir {
                dirs += 1;
            } else {
                files += 1;
                bytes += e.size.unwrap_or(0);
            }
        }
        (files, dirs, bytes)
    }

    /// (marked count, marked file bytes) of the visible rows.
    pub fn marked_stats(&self) -> (usize, u64) {
        let marked = self
            .entries
            .iter()
            .filter(|e| self.marked.contains(&e.path));
        marked.fold((0, 0), |(n, bytes), e| {
            let size = if e.is_dir {
                self.dir_sizes.get(&e.path).copied().unwrap_or(0)
            } else {
                e.size.unwrap_or(0)
            };
            (n + 1, bytes + size)
        })
    }

    /// The quick filter, `Some("")` while it is open but empty.
    pub fn filter(&self) -> Option<&str> {
        self.filter.as_deref()
    }

    /// Sets or (with `None`) closes the quick filter. The cursor stays on its
    /// entry if that is still shown, else it goes to the first match.
    pub fn set_filter(&mut self, filter: Option<String>) {
        if self.filter == filter {
            return;
        }
        let current = self
            .cursor_entry()
            .filter(|e| !e.is_parent)
            .map(|e| e.path.clone());
        self.filter = filter;
        self.entries = self.visible_entries();
        let pos = current.and_then(|p| self.entries.iter().position(|e| e.path == p));
        self.cursor = pos
            .or_else(|| self.entries.iter().position(|e| !e.is_parent))
            .unwrap_or(0);
        self.scroll_to_cursor = true;
    }

    /// [`Pane::all_entries`] that pass the quick filter. ".." always does.
    fn visible_entries(&self) -> Vec<Entry> {
        match self.filter.as_deref() {
            None | Some("") => self.all_entries.clone(),
            Some(f) => self
                .all_entries
                .iter()
                .filter(|e| e.is_parent || entries::filter_matches(f, &e.name))
                .cloned()
                .collect(),
        }
    }

    pub fn status_text(&self) -> String {
        let (files, dirs, bytes) = self.counts();
        let (n, mbytes) = self.marked_stats();
        let mut s = format!(
            "{files} files, {dirs} dirs ({})",
            entries::format_size(bytes)
        );
        if n > 0 {
            s.push_str(&format!(
                ", {n} selected ({})",
                entries::format_size(mbytes)
            ));
        }
        if self.archive_pending.is_some() {
            s = format!("Reading archive… | {s}");
        } else if self.archive.is_some() {
            s = format!("Archive, read-only (F5 extracts) | {s}");
        }
        match self.filter.as_deref() {
            Some("") => format!("Filter: (type a name or pattern, Esc closes) | {s}"),
            Some(f) => format!("Filter: {f} | {s}"),
            None => s,
        }
    }

    // -----------------------------------------------------------------------
    // UI
    // -----------------------------------------------------------------------

    /// Draws the pane into `ui`, which should be exactly the pane's area.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        id: &str,
        active: bool,
        colors: &PaneColors,
        nerd: bool,
    ) -> PaneOutput {
        let mut out = PaneOutput::default();
        let full = ui.max_rect();
        // Background click anywhere in the pane activates it.
        let bg = ui.interact(full, ui.scope_id().with((id, "bg")), Sense::click());
        if bg.clicked() || bg.secondary_clicked() {
            out.clicked = true;
        }

        self.header(ui, id, colors, &mut out);

        let footer_h = footer_height(ui);
        // The item spacing between the rows and the footer counts too, or
        // the footer pokes out past the pane's bottom edge.
        let rows_h = (ui.available_height() - footer_h - ui.spacing().item_spacing.y).max(0.0);
        self.rows(ui, id, active, colors, nerd, rows_h, &mut out);
        self.footer(ui, id, colors, &mut out);
        out
    }

    /// Navigates to a typed path. A file path opens its directory with the
    /// cursor on the file. Surrounding quotes, as left by "copy as path",
    /// are dropped.
    pub fn go_to_typed_path(&mut self, typed: &str) -> Result<(), String> {
        let mut typed = typed.trim();
        for q in ['"', '\''] {
            if let Some(inner) = typed.strip_prefix(q).and_then(|t| t.strip_suffix(q)) {
                typed = inner.trim();
            }
        }
        if typed.is_empty() {
            return Ok(());
        }
        let mut p = expand_tilde(typed);
        if p.is_relative() {
            p = self.path.join(p);
        }
        if p.is_file()
            && let (Some(parent), Some(name)) = (p.parent(), p.file_name())
        {
            let name = name.to_string_lossy().into_owned();
            return self.navigate(parent, Some(&name));
        }
        self.navigate(&p, None)
    }

    /// Column widths: (name, size, modified, type).
    fn column_widths(&self, ui: &Ui, total: f32) -> [f32; 4] {
        let font = TextStyle::Body.resolve(ui.style());
        let measure = |s: &str| {
            ui.painter()
                .layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE)
                .size()
                .x
        };
        let size = if self.columns.size {
            measure("1023.9 MiB") + 16.0
        } else {
            0.0
        };
        let modified = if self.columns.modified {
            measure("8888-88-88 88:88") + 16.0
        } else {
            0.0
        };
        let ftype = if self.columns.file_type {
            measure("<LINK>") + 16.0
        } else {
            0.0
        };
        let name = (total - size - modified - ftype).max(60.0);
        [name, size, modified, ftype]
    }

    fn header(&mut self, ui: &mut Ui, id: &str, colors: &PaneColors, out: &mut PaneOutput) {
        let h = ui.text_style_height(&TextStyle::Body) + 6.0;
        let w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
        ui.painter().rect_filled(rect, 0.0, colors.header_bg);
        let widths = self.column_widths(ui, w);
        let font = TextStyle::Body.resolve(ui.style());
        let arrow = if self.sort_desc { " ▼" } else { " ▲" };
        let cols: [(&str, SortMode, bool, Align2); 4] = [
            ("Name", SortMode::Type, true, Align2::LEFT_CENTER),
            (
                "Size",
                SortMode::Size,
                self.columns.size,
                Align2::RIGHT_CENTER,
            ),
            (
                "Modified",
                SortMode::Modified,
                self.columns.modified,
                Align2::LEFT_CENTER,
            ),
            (
                "Type",
                SortMode::Extension,
                self.columns.file_type,
                Align2::LEFT_CENTER,
            ),
        ];
        let mut x = rect.left();
        let mut clicked_sort = None;
        let mut any_resp: Option<egui::Response> = None;
        for (i, (label, mode, shown, align)) in cols.into_iter().enumerate() {
            if !shown {
                continue;
            }
            let cell = Rect::from_min_size(pos2(x, rect.top()), vec2(widths[i], h));
            x += widths[i];
            let resp = ui.interact(cell, ui.scope_id().with((id, "hdr", i)), Sense::click());
            let sorted_here = match mode {
                SortMode::Type => matches!(self.sort, SortMode::Type | SortMode::Name),
                m => self.sort == m,
            };
            let text = if sorted_here {
                format!("{label}{arrow}")
            } else {
                label.to_string()
            };
            let color = if resp.hovered() {
                colors.cursor_bg
            } else {
                colors.header
            };
            let pos = match align {
                Align2::RIGHT_CENTER => pos2(cell.right() - 8.0, cell.center().y),
                _ => pos2(cell.left() + 8.0, cell.center().y),
            };
            ui.painter()
                .with_clip_rect(cell)
                .text(pos, align, text, font.clone(), color);
            if i > 0 {
                ui.painter().vline(
                    cell.left(),
                    cell.y_range().shrink(3.0),
                    Stroke::new(1.0, colors.hidden.gamma_multiply(0.5)),
                );
            }
            if resp.clicked() {
                out.clicked = true;
                clicked_sort = Some(if mode == SortMode::Type && self.sort == SortMode::Name {
                    SortMode::Name
                } else {
                    mode
                });
            }
            any_resp = Some(match any_resp {
                Some(r) => r.union(resp),
                None => resp,
            });
        }
        if let Some(mode) = clicked_sort {
            self.set_sort(mode);
            out.settings_changed = true;
        }
        if let Some(resp) = any_resp {
            resp.context_menu(|ui| {
                ui.label(egui::RichText::new("Columns").strong());
                let mut c = self.columns;
                ui.add_enabled(false, egui::Checkbox::new(&mut true, "Name"));
                ui.checkbox(&mut c.size, "Size");
                ui.checkbox(&mut c.modified, "Modified");
                ui.checkbox(&mut c.file_type, "Type");
                if c != self.columns {
                    self.columns = c;
                    out.settings_changed = true;
                }
                ui.separator();
                ui.label(egui::RichText::new("Sort by").strong());
                for mode in SortMode::ALL {
                    if ui.radio(self.sort == mode, mode.label()).clicked() {
                        self.sort = mode;
                        self.sort_changed();
                        out.settings_changed = true;
                    }
                }
                let mut desc = self.sort_desc;
                if ui.checkbox(&mut desc, "Descending").changed() {
                    self.sort_desc = desc;
                    self.sort_changed();
                    out.settings_changed = true;
                }
                ui.separator();
                let mut hidden = self.show_hidden;
                if ui.checkbox(&mut hidden, "Show hidden files").changed() {
                    self.set_show_hidden(hidden);
                    out.settings_changed = true;
                }
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rows(
        &mut self,
        ui: &mut Ui,
        id: &str,
        active: bool,
        colors: &PaneColors,
        nerd: bool,
        height: f32,
        out: &mut PaneOutput,
    ) {
        let row_h = (ui.text_style_height(&TextStyle::Body) + 4.0).round();
        self.row_height = row_h;
        let total = self.entries.len();
        let width = ui.available_width();
        let widths = self.column_widths(ui, width);
        let font = TextStyle::Body.resolve(ui.style());
        let icon_w = font.size * 1.6;
        // Nerd Font glyphs are drawn slightly larger than the text.
        let icon_font = FontId::new(font.size * 1.15, icons::icon_family());

        let mut area = egui::ScrollArea::vertical()
            .id_salt((id, "rows"))
            .auto_shrink([false, false])
            .max_height(height)
            .min_scrolled_height(height);
        if self.scroll_to_cursor && self.view_height > 0.0 {
            let top = self.cursor as f32 * row_h;
            let bottom = top + row_h;
            let mut off = self.scroll_offset;
            if top < off {
                off = top;
            } else if bottom > off + self.view_height {
                off = bottom - self.view_height;
            }
            if off != self.scroll_offset {
                area = area.vertical_scroll_offset(off.max(0.0));
            }
        }
        if self.view_height > 0.0 {
            self.scroll_to_cursor = false;
        }

        let mut click: Option<(usize, bool, egui::Modifiers)> = None;
        let output = ui
            .scope(|ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                area.show_rows(ui, row_h, total, |ui, range| {
                    for i in range {
                        let e = &self.entries[i];
                        let (rect, resp) =
                            ui.allocate_exact_size(vec2(width, row_h), Sense::click());
                        if !ui.is_rect_visible(rect) {
                            continue;
                        }
                        let is_cursor = i == self.cursor;
                        let is_marked = self.marked.contains(&e.path);
                        let painter = ui.painter();
                        let mut fg = entry_color(e, colors);
                        if is_cursor && active {
                            painter.rect_filled(rect, 0.0, colors.cursor_bg);
                            fg = colors.cursor_fg;
                        } else if is_marked {
                            painter.rect_filled(rect, 0.0, colors.selected_bg);
                            fg = colors.selected_fg;
                        }
                        if is_cursor && !active {
                            painter.rect_stroke(
                                rect.shrink(0.5),
                                0.0,
                                Stroke::new(1.0, colors.cursor_bg),
                                StrokeKind::Inside,
                            );
                        }
                        if is_marked && is_cursor && active {
                            // Keep marks visible under the cursor.
                            painter.rect_stroke(
                                rect.shrink(1.0),
                                0.0,
                                Stroke::new(2.0, colors.marked),
                                StrokeKind::Inside,
                            );
                        }
                        let (glyph, icon_color) = icons::icon_for(e, nerd);
                        let mut icon_color = if is_cursor && active || is_marked {
                            fg
                        } else {
                            icon_color.unwrap_or(fg)
                        };
                        if e.hidden {
                            // Wash out hidden entries. Fade less on the cursor
                            // and marked rows so they stay readable.
                            let alpha = if is_cursor && active || is_marked {
                                HIDDEN_ALPHA_HIGHLIGHTED
                            } else {
                                HIDDEN_ALPHA
                            };
                            fg = fg.gamma_multiply(alpha);
                            icon_color = icon_color.gamma_multiply(alpha);
                        }
                        let mut x = rect.left();
                        // Name cell.
                        let name_rect =
                            Rect::from_min_size(pos2(x, rect.top()), vec2(widths[0], row_h));
                        let p = painter.with_clip_rect(name_rect.intersect(painter.clip_rect()));
                        p.text(
                            pos2(x + 6.0 + icon_w / 2.0, rect.center().y),
                            Align2::CENTER_CENTER,
                            glyph,
                            icon_font.clone(),
                            icon_color,
                        );
                        let name_x = x + 6.0 + icon_w + 2.0;
                        let galley = elided(
                            ui,
                            &e.name,
                            font.clone(),
                            fg,
                            name_rect.right() - name_x - 6.0,
                        );
                        p.galley(
                            pos2(name_x, rect.center().y - galley.size().y / 2.0),
                            galley,
                            fg,
                        );
                        x += widths[0];
                        if self.columns.size {
                            let text = if e.is_parent {
                                String::new()
                            } else if e.is_dir {
                                self.dir_size_text(&e.path)
                            } else {
                                e.size.map(entries::format_size).unwrap_or_default()
                            };
                            painter.text(
                                pos2(x + widths[1] - 8.0, rect.center().y),
                                Align2::RIGHT_CENTER,
                                text,
                                font.clone(),
                                fg,
                            );
                            x += widths[1];
                        }
                        if self.columns.modified {
                            let text = e.modified.map(entries::format_time).unwrap_or_default();
                            painter.text(
                                pos2(x + 8.0, rect.center().y),
                                Align2::LEFT_CENTER,
                                text,
                                font.clone(),
                                fg,
                            );
                            x += widths[2];
                        }
                        if self.columns.file_type {
                            let text = if e.is_parent {
                                String::new()
                            } else {
                                e.type_label()
                            };
                            let cell =
                                Rect::from_min_size(pos2(x, rect.top()), vec2(widths[3], row_h));
                            painter
                                .with_clip_rect(cell.intersect(painter.clip_rect()))
                                .text(
                                    pos2(x + 8.0, rect.center().y),
                                    Align2::LEFT_CENTER,
                                    text,
                                    font.clone(),
                                    fg,
                                );
                        }
                        if resp.double_clicked() {
                            click = Some((i, true, egui::Modifiers::NONE));
                        } else if resp.clicked() || resp.secondary_clicked() {
                            click = Some((i, false, ui.input(|inp| inp.modifiers)));
                        }
                    }
                })
            })
            .inner;
        self.scroll_offset = output.state.clamped_offset().y;
        self.view_height = output.inner_rect.height();

        if let Some((i, double, mods)) = click {
            out.clicked = true;
            if mods.command {
                // Ctrl+click toggles the mark without moving.
                if let Some(e) = self.entries.get(i)
                    && !e.is_parent
                {
                    let p = e.path.clone();
                    if !self.marked.remove(&p) {
                        self.marked.insert(p);
                    }
                }
            }
            self.cursor = i;
            if double {
                out.activate = true;
            }
        }
    }

    /// Bottom line: the current path on the left (click to type a path),
    /// the status text or last error on the right.
    fn footer(&mut self, ui: &mut Ui, id: &str, colors: &PaneColors, out: &mut PaneOutput) {
        let h = footer_height(ui);
        let w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        painter.rect_filled(rect, 0.0, colors.header_bg);

        let (text, color) = match &self.error {
            Some(e) => (e.clone(), ui.visuals().error_fg_color),
            None => (self.status_text(), colors.header),
        };
        let font = TextStyle::Small.resolve(ui.style());
        let status = elided(ui, &text, font, color, rect.width() * 0.6 - 12.0);
        let status_w = status.size().x;
        painter.galley(
            pos2(
                rect.right() - 6.0 - status_w,
                rect.center().y - status.size().y / 2.0,
            ),
            status,
            color,
        );

        let path_rect = Rect::from_min_max(
            rect.min,
            pos2(
                (rect.right() - status_w - 18.0).max(rect.left()),
                rect.bottom(),
            ),
        );
        if let Some(text) = self.path_edit.as_mut() {
            let edit_id = ui.scope_id().with((id, "path_edit"));
            let resp = ui.put(
                path_rect,
                egui::TextEdit::singleline(text)
                    .id(edit_id)
                    .font(TextStyle::Monospace),
            );
            if self.path_edit_focus {
                resp.request_focus();
                self.path_edit_focus = false;
            }
            if resp.lost_focus() {
                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                let typed = self.path_edit.take().unwrap_or_default();
                if enter {
                    let _ = self.go_to_typed_path(&typed);
                }
            }
            return;
        }
        let fg = colors.header;
        let font = TextStyle::Body.resolve(ui.style());
        let path = elided(
            ui,
            &tilde_path(&self.path),
            font,
            fg,
            path_rect.width() - 12.0,
        );
        painter.galley(
            pos2(
                path_rect.left() + 6.0,
                path_rect.center().y - path.size().y / 2.0,
            ),
            path,
            fg,
        );
        let resp = ui
            .interact(path_rect, ui.scope_id().with((id, "path")), Sense::click())
            .on_hover_text("Click to type a path");
        if resp.clicked() {
            out.clicked = true;
            self.path_edit = Some(tilde_path(&self.path));
            self.path_edit_focus = true;
        }
    }
}

/// Text color for an entry by kind.
/// Height of a pane's footer: body text plus padding.
fn footer_height(ui: &Ui) -> f32 {
    ui.text_style_height(&TextStyle::Body) + 8.0
}

fn entry_color(e: &Entry, c: &PaneColors) -> Color32 {
    if e.is_parent || e.is_dir {
        c.dir
    } else if e.is_symlink {
        c.link
    } else if e.executable {
        c.exec
    } else {
        c.file
    }
}

/// Lays out `text` on one line, cut with "…" to fit `max_width`.
fn elided(ui: &Ui, text: &str, font: FontId, color: Color32, max_width: f32) -> Arc<Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap = TextWrapping {
        max_width: max_width.max(1.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    ui.painter().layout_job(job)
}

/// Total size of the files under `dir`, without following symlinks.
/// Unreadable entries are skipped. `None` when cancelled.
fn dir_size(dir: &Path, cancel: &AtomicBool) -> Option<u64> {
    let mut total = 0u64;
    for entry in walkdir::WalkDir::new(dir).follow_links(false) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_file()
            && let Ok(m) = entry.metadata()
        {
            total = total.saturating_add(m.len());
        }
    }
    Some(total)
}

fn dir_mtime(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn setup() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir(t.path().join("dir_b")).unwrap();
        fs::create_dir(t.path().join("dir_a")).unwrap();
        fs::write(t.path().join("file1.txt"), b"hello").unwrap();
        fs::write(t.path().join("file10.txt"), b"x").unwrap();
        fs::write(t.path().join("file2.rs"), b"12345678").unwrap();
        fs::write(t.path().join(".hidden"), b"").unwrap();
        t
    }

    fn pane(p: &Path) -> Pane {
        Pane::new(
            p.to_path_buf(),
            Columns::default(),
            SortMode::Type,
            false,
            false,
        )
    }

    fn names(p: &Pane) -> Vec<&str> {
        p.entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn lists_sorted_with_parent_first() {
        let t = setup();
        let p = pane(t.path());
        assert_eq!(
            names(&p),
            [
                "..",
                "dir_a",
                "dir_b",
                "file1.txt",
                "file2.rs",
                "file10.txt"
            ]
        );
        assert_eq!(p.cursor, 0);
        assert_eq!(p.counts(), (3, 2, 14));
    }

    #[test]
    fn enter_dir_and_go_up_keeps_cursor() {
        let t = setup();
        let mut p = pane(t.path());
        p.set_cursor(2); // dir_b
        assert_eq!(p.enter(), EnterResult::Navigated);
        assert_eq!(p.path, t.path().join("dir_b"));
        assert_eq!(names(&p), [".."]);
        // Enter on ".." goes up with the cursor on dir_b.
        assert_eq!(p.enter(), EnterResult::Navigated);
        assert_eq!(p.path, t.path());
        assert_eq!(p.cursor_entry().unwrap().name, "dir_b");
        // Back returns to dir_b.
        p.back().unwrap();
        assert_eq!(p.path, t.path().join("dir_b"));
    }

    #[test]
    fn enter_on_file_reports_it() {
        let t = setup();
        let mut p = pane(t.path());
        assert!(p.select_name("file2.rs"));
        assert_eq!(p.enter(), EnterResult::OpenFile(t.path().join("file2.rs")));
    }

    #[test]
    fn marks_and_selection() {
        let t = setup();
        let mut p = pane(t.path());
        // Nothing marked, cursor on "..": empty selection.
        assert!(p.selection().is_empty());
        p.toggle_mark(); // ".." cannot be marked; moves down
        assert!(p.marked.is_empty());
        assert_eq!(p.cursor, 1);
        p.toggle_mark(); // dir_a
        p.move_cursor(1);
        p.toggle_mark(); // file1.txt
        assert_eq!(
            p.selection(),
            vec![t.path().join("dir_a"), t.path().join("file1.txt")]
        );
        assert_eq!(p.marked_stats(), (2, 5));
        p.invert_marks();
        assert_eq!(p.marked.len(), 3);
        p.mark_all();
        assert_eq!(p.marked.len(), 5);
        p.unmark_all();
        // Falls back to the cursor entry.
        p.set_cursor(4);
        assert_eq!(p.selection(), vec![t.path().join("file2.rs")]);
    }

    #[test]
    fn cursor_movement_clamps() {
        let t = setup();
        let mut p = pane(t.path());
        p.move_cursor(-5);
        assert_eq!(p.cursor, 0);
        p.move_cursor(100);
        assert_eq!(p.cursor, 5);
        p.home();
        assert_eq!(p.cursor, 0);
        p.end();
        assert_eq!(p.cursor, 5);
        p.page(false);
        assert_eq!(p.cursor, 0);
    }

    #[test]
    fn sort_toggle_keeps_cursor_entry() {
        let t = setup();
        let mut p = pane(t.path());
        p.select_name("file1.txt");
        p.set_sort(SortMode::Size);
        assert_eq!(p.sort, SortMode::Size);
        assert!(!p.sort_desc);
        assert_eq!(p.cursor_entry().unwrap().name, "file1.txt");
        p.set_sort(SortMode::Size);
        assert!(p.sort_desc);
        assert_eq!(names(&p)[0], "..");
        assert_eq!(p.cursor_entry().unwrap().name, "file1.txt");
    }

    #[test]
    fn sort_by_modified_starts_newest_first() {
        let t = setup();
        let mut p = pane(t.path());
        p.set_sort(SortMode::Modified);
        assert_eq!(p.sort, SortMode::Modified);
        assert!(p.sort_desc);
        p.set_sort(SortMode::Modified);
        assert!(!p.sort_desc);
    }

    #[test]
    fn date_desc_folders_open_newest_first() {
        let t = setup();
        let mut p = pane(t.path());
        p.set_date_desc_dirs(vec![t.path().join("dir_a")]);
        assert_eq!(p.sort, SortMode::Type);

        p.navigate(&t.path().join("dir_a"), None).unwrap();
        assert_eq!((p.sort, p.sort_desc), (SortMode::Modified, true));
        // A change inside the folder lasts for the visit only.
        p.set_sort(SortMode::Size);
        assert_eq!(p.base_sort(), (SortMode::Type, false));

        p.navigate(&t.path().join("dir_b"), None).unwrap();
        assert_eq!((p.sort, p.sort_desc), (SortMode::Type, false));
        p.set_sort(SortMode::Extension);
        assert_eq!(p.base_sort(), (SortMode::Extension, false));

        p.back().unwrap();
        assert_eq!(p.path, t.path().join("dir_a"));
        assert_eq!((p.sort, p.sort_desc), (SortMode::Modified, true));
        assert!(p.navigate(&t.path().join("missing"), None).is_err());
        assert_eq!((p.sort, p.sort_desc), (SortMode::Modified, true));

        p.set_date_desc_dirs(vec![t.path().to_path_buf()]);
        assert_eq!(p.sort, SortMode::Extension);
    }

    #[test]
    fn hidden_toggle_and_refresh() {
        let t = setup();
        let mut p = pane(t.path());
        assert!(!names(&p).contains(&".hidden"));
        p.set_show_hidden(true);
        assert!(names(&p).contains(&".hidden"));
        p.select_name("file2.rs");
        fs::write(t.path().join("aaa.txt"), b"").unwrap();
        p.refresh();
        assert!(names(&p).contains(&"aaa.txt"));
        assert_eq!(p.cursor_entry().unwrap().name, "file2.rs");
    }

    #[test]
    fn refresh_after_dir_removed_goes_to_ancestor() {
        let t = setup();
        let mut p = pane(&t.path().join("dir_a"));
        fs::remove_dir(t.path().join("dir_a")).unwrap();
        p.refresh();
        assert_eq!(p.path, t.path());
    }

    #[test]
    fn marks_dropped_for_deleted_entries() {
        let t = setup();
        let mut p = pane(t.path());
        p.select_name("file1.txt");
        p.toggle_mark();
        fs::remove_file(t.path().join("file1.txt")).unwrap();
        p.refresh();
        assert!(p.marked.is_empty());
    }

    #[test]
    fn missing_start_path_falls_back_to_ancestor() {
        let t = setup();
        let p = pane(&t.path().join("nope/deeper"));
        assert_eq!(p.path, t.path());
    }

    #[test]
    fn typed_path_to_file_selects_it() {
        let t = setup();
        let mut p = pane(&t.path().join("dir_a"));
        p.go_to_typed_path(&t.path().join("file2.rs").to_string_lossy())
            .unwrap();
        assert_eq!(p.path, t.path());
        assert_eq!(p.cursor_entry().unwrap().name, "file2.rs");
        p.go_to_typed_path("dir_b").unwrap();
        assert_eq!(p.path, t.path().join("dir_b"));
        p.go_to_typed_path(&format!("'{}'", t.path().join("dir_a").display()))
            .unwrap();
        assert_eq!(p.path, t.path().join("dir_a"));
        assert!(p.go_to_typed_path("no_such_dir").is_err());
        assert_eq!(p.path, t.path().join("dir_a"));
    }

    #[test]
    fn navigate_error_keeps_listing() {
        let t = setup();
        let mut p = pane(t.path());
        assert!(p.navigate(&t.path().join("missing"), None).is_err());
        assert_eq!(p.path, t.path());
        assert!(p.error.is_some());
    }

    #[test]
    fn poll_detects_change() {
        let t = setup();
        let mut p = pane(t.path());
        p.last_poll = Instant::now() - POLL_INTERVAL * 2;
        // Force a different stored mtime so the poll refreshes.
        p.dir_mtime = None;
        fs::write(t.path().join("new.txt"), b"").unwrap();
        // The first call starts the background check.
        assert!(!p.poll_changes());
        let mut refreshed = false;
        for _ in 0..500 {
            if p.poll_changes() {
                refreshed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(refreshed);
        assert!(names(&p).contains(&"new.txt"));
        // Rate limited right after.
        assert!(!p.poll_changes());
        assert!(p.poll_rx.is_none());
    }

    #[test]
    fn poll_result_dropped_after_navigation() {
        let t = setup();
        let mut p = pane(t.path());
        p.last_poll = Instant::now() - POLL_INTERVAL * 2;
        p.dir_mtime = None;
        assert!(!p.poll_changes());
        // Move elsewhere before the worker's answer is read.
        let sub = t.path().join("sub_for_poll");
        fs::create_dir(&sub).unwrap();
        p.navigate(&sub, None).unwrap();
        for _ in 0..500 {
            if p.poll_rx.is_none() {
                break;
            }
            assert!(!p.poll_changes(), "stale result must not refresh");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(p.path, sub);
    }

    fn wait_archive(p: &mut Pane) {
        for _ in 0..500 {
            if !p.poll_archive() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("archive did not open");
    }

    #[test]
    fn enter_archive_browse_and_leave() {
        let t = setup();
        let z = t.path().join("pack.zip");
        crate::archive::tests::make_zip(&z, &[("inner/x.txt", b"x"), ("top.txt", b"12")]);
        let mut p = pane(t.path());
        assert!(p.select_name("pack.zip"));
        assert_eq!(p.enter(), EnterResult::Navigated);
        assert!(p.archive_busy());
        wait_archive(&mut p);
        assert_eq!(p.path, z);
        assert!(p.archive_index().is_some());
        assert_eq!(names(&p), ["..", "inner", "top.txt"]);
        assert!(p.status_text().contains("read-only"));
        // Folders inside open from the kept index, without a background read.
        p.select_name("inner");
        assert_eq!(p.enter(), EnterResult::Navigated);
        assert!(!p.archive_busy());
        assert_eq!(p.path, z.join("inner"));
        // Files inside are reported for the app to open.
        p.select_name("x.txt");
        assert_eq!(
            p.enter(),
            EnterResult::OpenFile(z.join("inner").join("x.txt"))
        );
        // Space on a folder sizes it from the index.
        assert!(p.go_up());
        assert_eq!(p.cursor_entry().unwrap().name, "inner");
        p.mark_and_size();
        assert_eq!(p.marked_stats(), (1, 1));
        // Refresh stays inside the archive.
        p.refresh();
        assert_eq!(p.path, z);
        // Up from the root leaves the archive with the cursor on it.
        assert!(p.go_up());
        assert_eq!(p.path, t.path());
        assert!(p.archive_index().is_none());
        assert_eq!(p.cursor_entry().unwrap().name, "pack.zip");
        // Back returns into the archive, reading it again.
        p.back().unwrap();
        wait_archive(&mut p);
        assert_eq!(p.path, z);
    }

    #[test]
    fn broken_archive_reports_error_and_stays() {
        let t = setup();
        fs::write(t.path().join("bad.zip"), b"not a zip").unwrap();
        let mut p = pane(t.path());
        p.select_name("bad.zip");
        p.enter();
        wait_archive(&mut p);
        assert_eq!(p.path, t.path());
        assert!(p.error.as_deref().unwrap_or_default().contains("bad.zip"));
    }

    #[test]
    fn mark_by_mask() {
        let t = setup();
        let mut p = pane(t.path());
        assert_eq!(p.mark_matching("*.txt", true, true), 2);
        assert_eq!(
            p.selection(),
            vec![t.path().join("file1.txt"), t.path().join("file10.txt")]
        );
        assert_eq!(p.mark_matching("*.rs; dir_*", true, true), 1);
        assert_eq!(p.marked.len(), 3);
        assert_eq!(p.mark_matching("dir_*", false, true), 2);
        assert_eq!(p.marked.len(), 5);
        assert_eq!(p.mark_matching("*.*", true, false), 3);
        assert_eq!(p.marked.len(), 2);
    }
}
