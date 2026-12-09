//! Filesystem operations (copy, move, delete, mkdir) and recursive find.
//!
//! Every long-running operation is a plain blocking `run_*` function that
//! reports through a callback, so tests can drive it synchronously. The
//! `spawn_*` wrappers run the same code on a worker thread and forward the
//! messages over a channel, which keeps the UI responsive.
//!
//! Data-safety rules:
//! - file data is written to a temporary file next to the destination and
//!   renamed into place, so a failed or cancelled copy never leaves a
//!   half-written file and never destroys the file it was meant to replace;
//! - a cross-filesystem move deletes the source only after the whole copy
//!   succeeded (and was synced to disk);
//! - recursive delete never follows symlinks;
//! - copying or moving a directory into itself, or a file onto itself
//!   (including through a hard link), is rejected.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::archive;

/// Size of one read/write chunk for file copies.
const CHUNK: usize = 1 << 20;
/// Minimum interval between two progress messages.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);
/// Files bigger than this are not searched for content.
pub const FIND_CONTENT_MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // MkDir runs synchronously via make_dir
pub enum OpKind {
    Copy,
    Move,
    Delete { to_trash: bool },
    MkDir,
    Extract,
    Pack,
}

/// What to do when a destination file already exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Send `OpMessage::Conflict` and wait for the reply.
    Ask,
    Overwrite,
    Skip,
}

/// Reply to `OpMessage::Conflict`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    Overwrite,
    Skip,
    OverwriteAll,
    SkipAll,
    /// Abort the whole operation.
    Cancel,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub current_file: String,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_items: usize,
    pub total_items: usize,
}

#[derive(Debug)]
pub enum OpMessage {
    Progress(Progress),
    /// The destination exists. The worker blocks until a choice is sent on
    /// `reply`; dropping the sender counts as `Skip`, and setting the cancel
    /// flag aborts the wait.
    Conflict {
        src: PathBuf,
        dst: PathBuf,
        reply: Sender<ConflictChoice>,
    },
    /// An archive member is encrypted. The worker blocks until a password
    /// is sent on `reply`, `wrong` is true when the last one did not work.
    /// Dropping the sender, or setting the cancel flag, cancels the operation.
    Password {
        archive: PathBuf,
        wrong: bool,
        reply: Sender<String>,
    },
    Error {
        path: PathBuf,
        msg: String,
    },
    /// Always the last message. `ok` and `failed` count individual items
    /// (files, symlinks, directories), not top-level sources. Items skipped
    /// on conflict are in neither count.
    Finished {
        ok: usize,
        failed: usize,
        cancelled: bool,
    },
}

/// Result of a synchronous `run_*` call; mirrors `OpMessage::Finished`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpSummary {
    pub ok: usize,
    pub failed: usize,
    pub skipped: usize,
    pub cancelled: bool,
}

/// Handle to an operation running on a worker thread.
pub struct OpHandle {
    pub rx: Receiver<OpMessage>,
    pub cancel: Arc<AtomicBool>,
    #[allow(dead_code)] // informational, for callers that track several ops
    pub kind: OpKind,
}

impl OpHandle {
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Spawning
// ---------------------------------------------------------------------------

fn spawn_op<F>(kind: OpKind, f: F) -> OpHandle
where
    F: FnOnce(&AtomicBool, &dyn Fn(OpMessage)) + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let spawned = thread::Builder::new().name("omc-op".into()).spawn({
        let tx = tx.clone();
        move || {
            let emit = |m: OpMessage| {
                let _ = tx.send(m);
            };
            f(&worker_cancel, &emit);
        }
    });
    if let Err(e) = spawned {
        let _ = tx.send(OpMessage::Error {
            path: PathBuf::new(),
            msg: format!("cannot start worker thread: {e}"),
        });
        let _ = tx.send(OpMessage::Finished {
            ok: 0,
            failed: 1,
            cancelled: false,
        });
    }
    OpHandle { rx, cancel, kind }
}

/// Copy with `ConflictPolicy::Ask`. See [`run_copy`] for target semantics.
#[allow(dead_code)] // contract API; the app uses spawn_copy_with
pub fn spawn_copy(sources: Vec<PathBuf>, target: PathBuf) -> OpHandle {
    spawn_copy_with(sources, target, ConflictPolicy::Ask)
}

pub fn spawn_copy_with(sources: Vec<PathBuf>, target: PathBuf, policy: ConflictPolicy) -> OpHandle {
    spawn_op(OpKind::Copy, move |cancel, emit| {
        run_copy(&sources, &target, policy, cancel, emit);
    })
}

/// Move with `ConflictPolicy::Ask`. See [`run_move`].
#[allow(dead_code)] // contract API; the app uses spawn_move_with
pub fn spawn_move(sources: Vec<PathBuf>, target: PathBuf) -> OpHandle {
    spawn_move_with(sources, target, ConflictPolicy::Ask)
}

pub fn spawn_move_with(sources: Vec<PathBuf>, target: PathBuf, policy: ConflictPolicy) -> OpHandle {
    spawn_op(OpKind::Move, move |cancel, emit| {
        run_move(&sources, &target, policy, cancel, emit);
    })
}

pub fn spawn_delete(sources: Vec<PathBuf>, to_trash: bool) -> OpHandle {
    spawn_op(OpKind::Delete { to_trash }, move |cancel, emit| {
        run_delete(&sources, to_trash, cancel, emit);
    })
}

// ---------------------------------------------------------------------------
// Shared operation context
// ---------------------------------------------------------------------------

enum Resolution {
    Overwrite,
    Skip,
    Cancel,
}

struct Ctx<'a> {
    emit: &'a dyn Fn(OpMessage),
    cancel: &'a AtomicBool,
    policy: ConflictPolicy,
    progress: Progress,
    summary: OpSummary,
    /// fsync copied files before renaming them into place (used by moves,
    /// where the source is deleted afterwards).
    sync_files: bool,
    last_emit: Option<Instant>,
}

impl<'a> Ctx<'a> {
    fn new(emit: &'a dyn Fn(OpMessage), cancel: &'a AtomicBool, policy: ConflictPolicy) -> Self {
        Ctx {
            emit,
            cancel,
            policy,
            progress: Progress::default(),
            summary: OpSummary::default(),
            sync_files: false,
            last_emit: None,
        }
    }

    fn cancelled(&mut self) -> bool {
        if self.cancel.load(Ordering::SeqCst) {
            self.summary.cancelled = true;
        }
        self.summary.cancelled
    }

    fn error(&mut self, path: &Path, msg: impl Into<String>) {
        self.summary.failed += 1;
        (self.emit)(OpMessage::Error {
            path: path.to_path_buf(),
            msg: msg.into(),
        });
    }

    fn set_current(&mut self, path: &Path) {
        self.progress.current_file = path.display().to_string();
        self.report(false);
    }

    fn report(&mut self, force: bool) {
        let now = Instant::now();
        let due = self
            .last_emit
            .is_none_or(|t| now.duration_since(t) >= PROGRESS_INTERVAL);
        if force || due {
            self.last_emit = Some(now);
            (self.emit)(OpMessage::Progress(self.progress.clone()));
        }
    }

    fn item_ok(&mut self) {
        self.summary.ok += 1;
        self.progress.done_items += 1;
    }

    fn item_failed(&mut self, path: &Path, msg: impl Into<String>) {
        self.error(path, msg);
        self.progress.done_items += 1;
    }

    fn item_skipped(&mut self) {
        self.summary.skipped += 1;
        self.progress.done_items += 1;
    }

    /// Mark a whole subtree as processed in the progress counters (used when
    /// it is skipped, fails early, or is moved with a single rename).
    fn advance_subtree(&mut self, path: &Path) {
        let (bytes, items) = scan(std::slice::from_ref(&path.to_path_buf()), self.cancel);
        self.progress.done_bytes += bytes;
        self.progress.done_items += items;
    }

    fn resolve_conflict(&mut self, src: &Path, dst: &Path) -> Resolution {
        match self.policy {
            ConflictPolicy::Overwrite => return Resolution::Overwrite,
            ConflictPolicy::Skip => return Resolution::Skip,
            ConflictPolicy::Ask => {}
        }
        let (tx, rx) = mpsc::channel();
        (self.emit)(OpMessage::Conflict {
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            reply: tx,
        });
        let choice = loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(c) => break c,
                Err(RecvTimeoutError::Timeout) => {
                    if self.cancelled() {
                        return Resolution::Cancel;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break ConflictChoice::Skip,
            }
        };
        match choice {
            ConflictChoice::Overwrite => Resolution::Overwrite,
            ConflictChoice::Skip => Resolution::Skip,
            ConflictChoice::OverwriteAll => {
                self.policy = ConflictPolicy::Overwrite;
                Resolution::Overwrite
            }
            ConflictChoice::SkipAll => {
                self.policy = ConflictPolicy::Skip;
                Resolution::Skip
            }
            ConflictChoice::Cancel => {
                self.cancel.store(true, Ordering::SeqCst);
                self.summary.cancelled = true;
                Resolution::Cancel
            }
        }
    }

    /// Asks the UI for the password of `archive`. Takes the parts of a
    /// `Ctx` it needs, so it can run while the `Ctx` is borrowed. `None`
    /// cancels the operation.
    fn ask_password(
        emit: &dyn Fn(OpMessage),
        cancel: &AtomicBool,
        archive: &Path,
        wrong: bool,
    ) -> Option<String> {
        let (tx, rx) = mpsc::channel();
        emit(OpMessage::Password {
            archive: archive.to_path_buf(),
            wrong,
            reply: tx,
        });
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(pw) => return Some(pw),
                Err(RecvTimeoutError::Timeout) if !cancel.load(Ordering::SeqCst) => {}
                Err(_) => {
                    cancel.store(true, Ordering::SeqCst);
                    return None;
                }
            }
        }
    }

    fn finish(mut self) -> OpSummary {
        self.cancelled();
        self.report(true);
        (self.emit)(OpMessage::Finished {
            ok: self.summary.ok,
            failed: self.summary.failed,
            cancelled: self.summary.cancelled,
        });
        self.summary
    }
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// Total bytes of regular files and number of entries (files, dirs, links)
/// under `paths`, without following symlinks. Unreadable parts are ignored.
/// Stops early (with partial counts) once `cancel` is set, so a big tree or
/// a slow share does not delay the cancel.
fn scan(paths: &[PathBuf], cancel: &AtomicBool) -> (u64, usize) {
    let mut bytes = 0;
    let mut items = 0;
    for p in paths {
        for entry in walkdir::WalkDir::new(p)
            .follow_links(false)
            .into_iter()
            .flatten()
        {
            if items % 256 == 0 && cancel.load(Ordering::Relaxed) {
                return (bytes, items);
            }
            items += 1;
            if entry.file_type().is_file()
                && let Ok(m) = entry.metadata()
            {
                bytes += m.len();
            }
        }
    }
    (bytes, items)
}

/// Absolute path with the parent directory canonicalized but the final
/// component kept as is (so a symlink is not resolved).
fn canonical_lexical(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => canonical_existing_prefix(parent).join(name),
        _ => abs.canonicalize().unwrap_or(abs),
    }
}

/// Canonicalizes the longest existing ancestor of `p` and appends the rest,
/// so a path whose parents do not exist yet still compares correctly.
fn canonical_existing_prefix(p: &Path) -> PathBuf {
    for a in p.ancestors() {
        if let Ok(c) = a.canonicalize() {
            return match p.strip_prefix(a) {
                Ok(rest) if !rest.as_os_str().is_empty() => c.join(rest),
                _ => c,
            };
        }
    }
    p.to_path_buf()
}

/// `path.starts_with(prefix)`, ignoring case where the filesystem usually
/// does (Windows, macOS).
fn path_starts_with(path: &Path, prefix: &Path) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
            .starts_with(prefix.to_string_lossy().to_lowercase())
    } else {
        path.starts_with(prefix)
    }
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        // Case-insensitive filesystems by default.
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

#[cfg(unix)]
fn same_inode(a: &Metadata, b: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_inode(_a: &Metadata, _b: &Metadata) -> bool {
    false
}

/// True when `src` and `dst` name the same filesystem object.
fn is_same_entry(src: &Path, smeta: &Metadata, dst: &Path, dmeta: &Metadata) -> bool {
    same_inode(smeta, dmeta) || paths_equal(&canonical_lexical(src), &canonical_lexical(dst))
}

/// True when `src` is a symlink that resolves to `dst` itself. Replacing
/// `dst` with a copy of such a link would leave a link pointing at itself
/// and the target's data would be gone.
fn link_points_to(src: &Path, smeta: &Metadata, dst: &Path, dmeta: &Metadata) -> bool {
    if !smeta.file_type().is_symlink() {
        return false;
    }
    if let Ok(target_meta) = fs::metadata(src)
        && same_inode(&target_meta, dmeta)
    {
        return true;
    }
    match src.canonicalize() {
        Ok(resolved) => paths_equal(&resolved, &canonical_lexical(dst)),
        Err(_) => false,
    }
}

/// True for "docs" -> "Docs" in the same directory when both names resolve
/// to the same entry, which happens on case-insensitive filesystems.
fn is_case_only_rename(src: &Path, dst: &Path) -> bool {
    let (Some(a), Some(b)) = (src.file_name(), dst.file_name()) else {
        return false;
    };
    if a == b
        || a.to_string_lossy().to_lowercase() != b.to_string_lossy().to_lowercase()
        || src.parent() != dst.parent()
    {
        return false;
    }
    match (fs::symlink_metadata(src), fs::symlink_metadata(dst)) {
        (Ok(sm), Ok(dm)) => is_same_entry(src, &sm, dst, &dm),
        _ => false,
    }
}

/// Rejects a destination that is the source itself or lies inside the source
/// directory.
fn check_source_vs_dest(src: &Path, smeta: &Metadata, dst: &Path) -> Result<(), String> {
    if let Ok(dmeta) = fs::symlink_metadata(dst)
        && is_same_entry(src, smeta, dst, &dmeta)
    {
        return Err("source and destination are the same".into());
    }
    if paths_equal(&canonical_lexical(src), &canonical_lexical(dst)) {
        return Err("source and destination are the same".into());
    }
    if smeta.is_dir() {
        let csrc = src.canonicalize().map_err(|e| e.to_string())?;
        let cdst = canonical_lexical(dst);
        if path_starts_with(&cdst, &csrc) {
            return Err(format!(
                "cannot put directory {} inside itself ({})",
                src.display(),
                dst.display()
            ));
        }
        // Merging into an existing directory that contains the source (copy
        // /x/b/b into /x, so into /x/b) would walk into the source itself
        // and overwrite it.
        if let Ok(dmeta) = fs::symlink_metadata(dst)
            && dmeta.is_dir()
            && let Ok(cdst_real) = dst.canonicalize()
            && path_starts_with(&csrc, &cdst_real)
        {
            return Err(format!(
                "cannot merge directory {} into {}, which contains it",
                src.display(),
                dst.display()
            ));
        }
    }
    Ok(())
}

fn ends_with_separator(p: &Path) -> bool {
    let s = p.as_os_str().to_string_lossy();
    s.ends_with('/') || s.ends_with(std::path::MAIN_SEPARATOR)
}

/// Pairs every source with its destination path.
///
/// - target is an existing directory (or a symlink to one): each source goes
///   inside it under its own name;
/// - exactly one source and the target does not end with a separator: the
///   target is the new name (copy-to-name / rename);
/// - otherwise (several sources, or a trailing separator) the target is a
///   directory.
///
/// Nothing is created here: missing parent directories are created by
/// [`ensure_parent`] after the pair passed validation.
///
/// A relative target is resolved against the parent of the first source.
fn plan_targets(sources: &[PathBuf], target: &Path) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let target: PathBuf = if target.is_relative() {
        let base = sources[0]
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        base.join(target)
    } else {
        target.to_path_buf()
    };
    if target.as_os_str().is_empty() {
        return Err("empty destination".into());
    }
    let into_dir = |dir: &Path| -> Result<Vec<(PathBuf, PathBuf)>, String> {
        sources
            .iter()
            .map(|s| {
                let name = s
                    .file_name()
                    .ok_or_else(|| format!("{} has no file name", s.display()))?;
                Ok((s.clone(), dir.join(name)))
            })
            .collect()
    };
    // "docs" -> "Docs" on a case-insensitive filesystem: the target "is" an
    // existing directory (the source itself), but this is a rename.
    if sources.len() == 1 && is_case_only_rename(&sources[0], &target) {
        return Ok(vec![(sources[0].clone(), target)]);
    }
    if target.is_dir() {
        return into_dir(&target);
    }
    let exists = fs::symlink_metadata(&target).is_ok();
    if sources.len() == 1 && !ends_with_separator(&target) {
        return Ok(vec![(sources[0].clone(), target)]);
    }
    if exists {
        return Err(format!("{} is not a directory", target.display()));
    }
    into_dir(&target)
}

/// Creates the missing parent directories of `dst`. Called only after the
/// (source, destination) pair was validated, so a rejected or cancelled
/// operation leaves no stray directories behind.
fn ensure_parent(dst: &Path) -> Result<(), String> {
    match dst.parent() {
        Some(parent) if !parent.as_os_str().is_empty() && !parent.exists() => {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))
        }
        _ => Ok(()),
    }
}

fn temp_path_for(dst: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = format!(".{name}.omc-tmp-{}-{n}", std::process::id());
    match dst.parent() {
        Some(p) => p.join(tmp),
        None => PathBuf::from(tmp),
    }
}

fn is_cross_device(e: &io::Error) -> bool {
    if e.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    // EXDEV on unix, ERROR_NOT_SAME_DEVICE on Windows.
    if cfg!(unix) {
        e.raw_os_error() == Some(18)
    } else if cfg!(windows) {
        e.raw_os_error() == Some(17)
    } else {
        false
    }
}

// ---------------------------------------------------------------------------
// Copy
// ---------------------------------------------------------------------------

/// Copies `sources` to `target` (see [`plan_targets`] for how the target is
/// interpreted). Directories are copied recursively and merged into existing
/// directories; file conflicts follow `policy`. Symlinks are copied as
/// symlinks. Emits progress, errors and a final `Finished` message.
pub fn run_copy(
    sources: &[PathBuf],
    target: &Path,
    policy: ConflictPolicy,
    cancel: &AtomicBool,
    emit: &dyn Fn(OpMessage),
) -> OpSummary {
    let mut ctx = Ctx::new(emit, cancel, policy);
    let (bytes, items) = scan(sources, cancel);
    ctx.progress.total_bytes = bytes;
    ctx.progress.total_items = items;
    ctx.report(true);
    match plan_targets(sources, target) {
        Err(msg) => ctx.error(target, msg),
        Ok(plan) => {
            for (src, dst) in plan {
                if ctx.cancelled() {
                    break;
                }
                copy_top(&mut ctx, &src, &dst);
            }
        }
    }
    ctx.finish()
}

fn copy_top(ctx: &mut Ctx, src: &Path, dst: &Path) -> bool {
    let smeta = match fs::symlink_metadata(src) {
        Ok(m) => m,
        Err(e) => {
            ctx.item_failed(src, e.to_string());
            return false;
        }
    };
    if let Err(msg) = check_source_vs_dest(src, &smeta, dst).and_then(|()| ensure_parent(dst)) {
        ctx.error(src, msg);
        ctx.advance_subtree(src);
        return false;
    }
    copy_item(ctx, src, &smeta, dst)
}

/// Returns true when the item (and its whole subtree) was copied without
/// errors, skips or cancellation.
fn copy_item(ctx: &mut Ctx, src: &Path, smeta: &Metadata, dst: &Path) -> bool {
    if ctx.cancelled() {
        return false;
    }
    ctx.set_current(src);
    let ft = smeta.file_type();
    if ft.is_symlink() {
        copy_symlink(ctx, src, smeta, dst)
    } else if ft.is_dir() {
        copy_dir(ctx, src, smeta, dst)
    } else if ft.is_file() {
        copy_file_item(ctx, src, smeta, dst)
    } else {
        ctx.item_failed(src, "unsupported file type (device, fifo or socket)");
        false
    }
}

/// Checks an existing non-directory destination. Returns Ok(true) to proceed
/// (the destination may be replaced), Ok(false) when the item was skipped or
/// the operation was cancelled, Err for a hard error.
fn handle_existing_dst(
    ctx: &mut Ctx,
    src: &Path,
    smeta: &Metadata,
    dst: &Path,
) -> Result<bool, String> {
    match fs::symlink_metadata(dst) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(format!("{}: {e}", dst.display())),
        Ok(dmeta) => {
            if dmeta.is_dir() {
                return Err(format!(
                    "cannot overwrite directory {} with a file",
                    dst.display()
                ));
            }
            if is_same_entry(src, smeta, dst, &dmeta) {
                return Err("source and destination are the same".into());
            }
            if link_points_to(src, smeta, dst, &dmeta) {
                return Err(format!(
                    "{} is a symlink to {}; replacing the file with the link would destroy it",
                    src.display(),
                    dst.display()
                ));
            }
            match ctx.resolve_conflict(src, dst) {
                Resolution::Overwrite => Ok(true),
                Resolution::Skip => {
                    ctx.item_skipped();
                    Ok(false)
                }
                Resolution::Cancel => Ok(false),
            }
        }
    }
}

fn copy_file_item(ctx: &mut Ctx, src: &Path, smeta: &Metadata, dst: &Path) -> bool {
    let bytes_before = ctx.progress.done_bytes;
    let finish_bytes = |ctx: &mut Ctx| ctx.progress.done_bytes = bytes_before + smeta.len();
    match handle_existing_dst(ctx, src, smeta, dst) {
        Ok(true) => {}
        Ok(false) => {
            finish_bytes(ctx);
            return false;
        }
        Err(msg) => {
            ctx.item_failed(src, msg);
            finish_bytes(ctx);
            return false;
        }
    }
    match copy_file_data(ctx, src, smeta, dst) {
        Ok(true) => {
            finish_bytes(ctx);
            ctx.item_ok();
            true
        }
        Ok(false) => false,
        Err(e) => {
            ctx.item_failed(src, e.to_string());
            finish_bytes(ctx);
            false
        }
    }
}

/// Copies file contents through a temp file in the destination directory,
/// then renames it over `dst`. Returns Ok(false) if cancelled; the temp file
/// is removed on cancel and on error, and `dst` is untouched in both cases.
fn copy_file_data(ctx: &mut Ctx, src: &Path, smeta: &Metadata, dst: &Path) -> io::Result<bool> {
    let mut input = File::open(src)?;
    write_atomically(
        ctx,
        &mut input,
        dst,
        smeta.modified().ok(),
        Some(smeta.permissions()),
    )
}

/// Writes `input` to a temp file next to `dst` and renames it into place,
/// counting the bytes in the progress. Returns Ok(false) if cancelled. On
/// cancel or error the temp file is removed and `dst` is untouched.
fn write_atomically(
    ctx: &mut Ctx,
    input: &mut dyn Read,
    dst: &Path,
    mtime: Option<std::time::SystemTime>,
    perms: Option<fs::Permissions>,
) -> io::Result<bool> {
    let tmp = temp_path_for(dst);
    let mut out = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let result = (|| -> io::Result<bool> {
        let mut buf = vec![0u8; CHUNK];
        loop {
            if ctx.cancelled() {
                return Ok(false);
            }
            let n = match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            out.write_all(&buf[..n])?;
            ctx.progress.done_bytes += n as u64;
            ctx.report(false);
        }
        out.flush()?;
        if let Some(mtime) = mtime {
            let _ = out.set_modified(mtime);
        }
        if ctx.sync_files {
            out.sync_all()?;
        }
        Ok(true)
    })();
    drop(out);
    match result {
        Ok(true) => {
            if let Some(perms) = perms {
                let _ = fs::set_permissions(&tmp, perms);
            }
            if let Err(e) = fs::rename(&tmp, dst) {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
            Ok(true)
        }
        other => {
            let _ = fs::remove_file(&tmp);
            other
        }
    }
}

fn copy_symlink(ctx: &mut Ctx, src: &Path, smeta: &Metadata, dst: &Path) -> bool {
    match handle_existing_dst(ctx, src, smeta, dst) {
        Ok(true) => {}
        Ok(false) => return false,
        Err(msg) => {
            ctx.item_failed(src, msg);
            return false;
        }
    }
    let result = (|| -> io::Result<()> {
        let link_target = fs::read_link(src)?;
        let tmp = temp_path_for(dst);
        make_symlink(src, &link_target, &tmp)?;
        if let Err(e) = fs::rename(&tmp, dst) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            ctx.item_ok();
            true
        }
        Err(e) => {
            ctx.item_failed(src, format!("cannot copy symlink: {e}"));
            false
        }
    }
}

#[cfg(unix)]
fn make_symlink(_src: &Path, link_target: &Path, at: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(link_target, at)
}

#[cfg(windows)]
fn make_symlink(src: &Path, link_target: &Path, at: &Path) -> io::Result<()> {
    if fs::metadata(src).map(|m| m.is_dir()).unwrap_or(false) {
        std::os::windows::fs::symlink_dir(link_target, at)
    } else {
        std::os::windows::fs::symlink_file(link_target, at)
    }
}

#[cfg(not(any(unix, windows)))]
fn make_symlink(_src: &Path, _link_target: &Path, _at: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "symlinks not supported",
    ))
}

fn copy_dir(ctx: &mut Ctx, src: &Path, smeta: &Metadata, dst: &Path) -> bool {
    let created = match fs::symlink_metadata(dst) {
        Ok(dmeta) if dmeta.is_dir() => {
            // Merge into the existing directory.
            ctx.progress.done_items += 1;
            false
        }
        Ok(_) => {
            ctx.error(
                src,
                format!(
                    "cannot overwrite non-directory {} with a directory",
                    dst.display()
                ),
            );
            ctx.advance_subtree(src);
            return false;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Err(e) = fs::create_dir(dst) {
                ctx.error(src, format!("cannot create {}: {e}", dst.display()));
                ctx.advance_subtree(src);
                return false;
            }
            ctx.item_ok();
            true
        }
        Err(e) => {
            ctx.error(src, format!("{}: {e}", dst.display()));
            ctx.advance_subtree(src);
            return false;
        }
    };

    let mut clean = true;
    match read_dir_sorted(src) {
        Err(e) => {
            ctx.error(src, format!("cannot read directory: {e}"));
            clean = false;
        }
        Ok(children) => {
            for child in children {
                if ctx.cancelled() {
                    clean = false;
                    break;
                }
                let Some(name) = child.file_name() else {
                    continue;
                };
                let child_dst = dst.join(name);
                match fs::symlink_metadata(&child) {
                    Ok(cm) => clean &= copy_item(ctx, &child, &cm, &child_dst),
                    Err(e) => {
                        ctx.item_failed(&child, e.to_string());
                        clean = false;
                    }
                }
            }
        }
    }

    // Best effort: timestamps and permissions after the children are written
    // (a read-only source dir would otherwise block writing into the copy).
    // A directory the user already had keeps its own mode and mtime.
    if created {
        if let Ok(mtime) = smeta.modified()
            && let Ok(f) = File::open(dst)
        {
            let _ = f.set_modified(mtime);
        }
        let _ = fs::set_permissions(dst, smeta.permissions());
    }
    clean
}

fn read_dir_sorted(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    v.sort();
    Ok(v)
}

// ---------------------------------------------------------------------------
// Move
// ---------------------------------------------------------------------------

/// Moves `sources` to `target` (same target rules as [`run_copy`]; with one
/// source and a non-directory target this is a rename). Uses `rename()` and
/// falls back to copy + delete across filesystems; the source is deleted
/// only when its copy completed without any error. Moving a directory onto
/// an existing directory merges the contents.
pub fn run_move(
    sources: &[PathBuf],
    target: &Path,
    policy: ConflictPolicy,
    cancel: &AtomicBool,
    emit: &dyn Fn(OpMessage),
) -> OpSummary {
    let mut ctx = Ctx::new(emit, cancel, policy);
    let (bytes, items) = scan(sources, cancel);
    ctx.progress.total_bytes = bytes;
    ctx.progress.total_items = items;
    ctx.report(true);
    match plan_targets(sources, target) {
        Err(msg) => ctx.error(target, msg),
        Ok(plan) => {
            for (src, dst) in plan {
                if ctx.cancelled() {
                    break;
                }
                move_top(&mut ctx, &src, &dst);
            }
        }
    }
    ctx.finish()
}

fn move_top(ctx: &mut Ctx, src: &Path, dst: &Path) -> bool {
    let smeta = match fs::symlink_metadata(src) {
        Ok(m) => m,
        Err(e) => {
            ctx.item_failed(src, e.to_string());
            return false;
        }
    };
    // Case-only rename on a case-insensitive filesystem ("foo" -> "Foo"):
    // the destination "exists" because it is the source itself.
    if is_case_only_rename(src, dst) {
        return match fs::rename(src, dst) {
            Ok(()) => {
                ctx.advance_subtree(dst);
                ctx.summary.ok += 1;
                true
            }
            Err(e) => {
                ctx.item_failed(src, e.to_string());
                false
            }
        };
    }
    if let Err(msg) = check_source_vs_dest(src, &smeta, dst).and_then(|()| ensure_parent(dst)) {
        ctx.error(src, msg);
        ctx.advance_subtree(src);
        return false;
    }
    move_item(ctx, src, &smeta, dst)
}

fn move_item(ctx: &mut Ctx, src: &Path, smeta: &Metadata, dst: &Path) -> bool {
    if ctx.cancelled() {
        return false;
    }
    ctx.set_current(src);
    match fs::symlink_metadata(dst) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Count the subtree before the rename makes `src` disappear.
            let (bytes, items) = if smeta.is_dir() {
                scan(std::slice::from_ref(&src.to_path_buf()), ctx.cancel)
            } else {
                (if smeta.is_file() { smeta.len() } else { 0 }, 1)
            };
            match fs::rename(src, dst) {
                Ok(()) => {
                    ctx.progress.done_bytes += bytes;
                    ctx.progress.done_items += items;
                    ctx.summary.ok += items;
                    true
                }
                Err(e) if is_cross_device(&e) => move_by_copy(ctx, src, smeta, dst),
                Err(e) => {
                    ctx.error(src, format!("cannot move to {}: {e}", dst.display()));
                    ctx.progress.done_bytes += bytes;
                    ctx.progress.done_items += items;
                    false
                }
            }
        }
        Err(e) => {
            ctx.item_failed(src, format!("{}: {e}", dst.display()));
            false
        }
        Ok(dmeta) => {
            if smeta.is_dir() && dmeta.is_dir() {
                return move_merge_dir(ctx, src, dst);
            }
            if smeta.is_dir() || dmeta.is_dir() {
                ctx.error(
                    src,
                    format!(
                        "cannot replace {} with {}: one is a directory and the other is not",
                        dst.display(),
                        src.display()
                    ),
                );
                ctx.advance_subtree(src);
                return false;
            }
            let bytes = if smeta.is_file() { smeta.len() } else { 0 };
            match handle_existing_dst(ctx, src, smeta, dst) {
                Ok(true) => {}
                Ok(false) => {
                    ctx.progress.done_bytes += bytes;
                    return false;
                }
                Err(msg) => {
                    ctx.item_failed(src, msg);
                    ctx.progress.done_bytes += bytes;
                    return false;
                }
            }
            match fs::rename(src, dst) {
                Ok(()) => {
                    ctx.progress.done_bytes += bytes;
                    ctx.item_ok();
                    true
                }
                Err(e) if is_cross_device(&e) => move_by_copy(ctx, src, smeta, dst),
                Err(e) => {
                    ctx.item_failed(src, format!("cannot move to {}: {e}", dst.display()));
                    ctx.progress.done_bytes += bytes;
                    false
                }
            }
        }
    }
}

fn move_merge_dir(ctx: &mut Ctx, src: &Path, dst: &Path) -> bool {
    ctx.progress.done_items += 1;
    let children = match read_dir_sorted(src) {
        Ok(c) => c,
        Err(e) => {
            ctx.error(src, format!("cannot read directory: {e}"));
            return false;
        }
    };
    let mut clean = true;
    for child in children {
        if ctx.cancelled() {
            return false;
        }
        let Some(name) = child.file_name() else {
            continue;
        };
        let child_dst = dst.join(name);
        match fs::symlink_metadata(&child) {
            Ok(cm) => clean &= move_item(ctx, &child, &cm, &child_dst),
            Err(e) => {
                ctx.item_failed(&child, e.to_string());
                clean = false;
            }
        }
    }
    if clean {
        match fs::remove_dir(src) {
            Ok(()) => ctx.summary.ok += 1,
            Err(e) => {
                ctx.error(
                    src,
                    format!("moved contents but cannot remove directory: {e}"),
                );
                clean = false;
            }
        }
    }
    clean
}

/// Cross-filesystem move: copy (synced to disk), then delete the source only
/// if the copy finished cleanly. Any destination conflict has already been
/// resolved by the caller, so existing files are overwritten here.
fn move_by_copy(ctx: &mut Ctx, src: &Path, smeta: &Metadata, dst: &Path) -> bool {
    let saved_sync = ctx.sync_files;
    let saved_policy = ctx.policy;
    ctx.sync_files = true;
    ctx.policy = ConflictPolicy::Overwrite;
    // For a single file the conflict was already settled, so go straight to
    // the data copy instead of asking again.
    let copied = if smeta.is_dir() {
        copy_item(ctx, src, smeta, dst)
    } else if smeta.file_type().is_symlink() {
        copy_symlink(ctx, src, smeta, dst)
    } else {
        let bytes_before = ctx.progress.done_bytes;
        match copy_file_data(ctx, src, smeta, dst) {
            Ok(true) => {
                ctx.progress.done_bytes = bytes_before + smeta.len();
                ctx.item_ok();
                true
            }
            Ok(false) => false,
            Err(e) => {
                ctx.item_failed(src, format!("cannot copy to {}: {e}", dst.display()));
                ctx.progress.done_bytes = bytes_before + smeta.len();
                false
            }
        }
    };
    ctx.sync_files = saved_sync;
    ctx.policy = saved_policy;
    if !copied {
        // Source is kept; errors were already reported.
        return false;
    }
    if let Err(e) = remove_tree_quiet(src) {
        ctx.error(
            src,
            format!("copied to {} but cannot remove source: {e}", dst.display()),
        );
        return false;
    }
    true
}

/// Removes a file, symlink or directory tree without following symlinks.
fn remove_tree_quiet(p: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(p)?;
    if meta.is_dir() {
        // std's remove_dir_all does not follow symlinks.
        fs::remove_dir_all(p)
    } else {
        remove_non_dir(p, &meta)
    }
}

fn remove_non_dir(p: &Path, meta: &Metadata) -> io::Result<()> {
    match fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) => {
            if cfg!(windows) {
                // Directory symlinks/junctions need remove_dir; read-only
                // files need the attribute cleared first.
                if meta.file_type().is_symlink() && fs::remove_dir(p).is_ok() {
                    return Ok(());
                }
                if meta.permissions().readonly() {
                    let mut perms = meta.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    if fs::set_permissions(p, perms).is_ok() {
                        return fs::remove_file(p);
                    }
                }
            }
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// Delete
// ---------------------------------------------------------------------------

/// Deletes `sources`, either to the system trash or permanently. Permanent
/// deletion recurses without following symlinks (a symlink is removed, its
/// target is left alone). Cancel is checked between items.
pub fn run_delete(
    sources: &[PathBuf],
    to_trash: bool,
    cancel: &AtomicBool,
    emit: &dyn Fn(OpMessage),
) -> OpSummary {
    let mut ctx = Ctx::new(emit, cancel, ConflictPolicy::Skip);
    if to_trash {
        ctx.progress.total_items = sources.len();
        ctx.report(true);
        for src in sources {
            if ctx.cancelled() {
                break;
            }
            ctx.set_current(src);
            match trash::delete(src) {
                Ok(()) => ctx.item_ok(),
                Err(e) => ctx.item_failed(src, format!("cannot move to trash: {e}")),
            }
        }
    } else {
        let (bytes, items) = scan(sources, cancel);
        ctx.progress.total_bytes = bytes;
        ctx.progress.total_items = items;
        ctx.report(true);
        for src in sources {
            if ctx.cancelled() {
                break;
            }
            delete_tree(&mut ctx, src);
        }
    }
    ctx.finish()
}

fn delete_tree(ctx: &mut Ctx, p: &Path) -> bool {
    if ctx.cancelled() {
        return false;
    }
    ctx.set_current(p);
    let meta = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) => {
            ctx.item_failed(p, e.to_string());
            return false;
        }
    };
    if meta.is_dir() {
        let mut clean = true;
        match read_dir_sorted(p) {
            Err(e) => {
                ctx.error(p, format!("cannot read directory: {e}"));
                return false;
            }
            Ok(children) => {
                for child in children {
                    if ctx.cancelled() {
                        return false;
                    }
                    clean &= delete_tree(ctx, &child);
                }
            }
        }
        if !clean {
            ctx.progress.done_items += 1;
            return false;
        }
        match fs::remove_dir(p) {
            Ok(()) => {
                ctx.item_ok();
                true
            }
            Err(e) => {
                ctx.item_failed(p, e.to_string());
                false
            }
        }
    } else {
        let len = if meta.is_file() { meta.len() } else { 0 };
        let res = remove_non_dir(p, &meta);
        ctx.progress.done_bytes += len;
        match res {
            Ok(()) => {
                ctx.item_ok();
                true
            }
            Err(e) => {
                ctx.item_failed(p, e.to_string());
                false
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Make directory
// ---------------------------------------------------------------------------

/// Creates `name` under `parent`. `name` may be nested ("a/b/c"); missing
/// intermediate directories are created. Rejects empty names, absolute
/// paths, "..", characters invalid on the platform, and existing targets.
pub fn make_dir(parent: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("directory name is empty".into());
    }
    if name.contains('\0') {
        return Err("directory name contains a NUL character".into());
    }
    if cfg!(windows)
        && name
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err("directory name contains a character not allowed on Windows".into());
    }
    let rel = Path::new(name);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(c) => clean.push(c),
            Component::CurDir => {}
            Component::ParentDir => return Err("\"..\" is not allowed in a directory name".into()),
            Component::RootDir | Component::Prefix(_) => {
                return Err("directory name must be relative".into());
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("directory name is empty".into());
    }
    let full = parent.join(&clean);
    if fs::symlink_metadata(&full).is_ok() {
        return Err(format!("{} already exists", full.display()));
    }
    fs::create_dir_all(&full).map_err(|e| format!("cannot create {}: {e}", full.display()))?;
    Ok(full)
}

// ---------------------------------------------------------------------------
// Archives: extract and pack
// ---------------------------------------------------------------------------

/// Extracts `members` (member paths, see `archive`) of the archive behind
/// `index`. See [`run_extract`].
pub fn spawn_extract(
    index: Arc<archive::Index>,
    members: Vec<String>,
    target: PathBuf,
    policy: ConflictPolicy,
) -> OpHandle {
    spawn_op(OpKind::Extract, move |cancel, emit| {
        run_extract(&index, &members, &target, policy, cancel, emit);
    })
}

/// Packs `sources` into a new archive `dest`. See [`run_pack`].
pub fn spawn_pack(sources: Vec<PathBuf>, dest: PathBuf, policy: ConflictPolicy) -> OpHandle {
    spawn_op(OpKind::Pack, move |cancel, emit| {
        run_pack(&sources, &dest, policy, cancel, emit);
    })
}

/// Pairs every member with its destination, by the rules of
/// [`plan_targets`]. A relative target is resolved against the folder that
/// holds the archive.
fn plan_extract(archive: &Path, members: &[String], target: &Path) -> Vec<(String, PathBuf)> {
    let target = match archive.parent() {
        Some(dir) if target.is_relative() => dir.join(target),
        _ => target.to_path_buf(),
    };
    let into_dir = members.len() != 1 || target.is_dir() || ends_with_separator(&target);
    members
        .iter()
        .map(|m| {
            let name = m.rsplit('/').next().unwrap_or(m);
            let dst = if into_dir {
                target.join(name)
            } else {
                target.clone()
            };
            (m.clone(), dst)
        })
        .collect()
}

/// Extracts `members` of the archive into `target`. A folder member brings
/// everything under it. Files go through a temp file like copies do, and
/// existing files follow `policy`. Symlinks are created after everything
/// else, so no file is ever written through a link from the archive, and
/// nothing is written through any other symlink below the target either.
/// Names that would climb out of the target never get here: the archive
/// module drops them.
pub fn run_extract(
    index: &archive::Index,
    members: &[String],
    target: &Path,
    policy: ConflictPolicy,
    cancel: &AtomicBool,
    emit: &dyn Fn(OpMessage),
) -> OpSummary {
    let mut ctx = Ctx::new(emit, cancel, policy);
    let plan = plan_extract(&index.archive, members, target);
    for (m, _) in &plan {
        for x in index.members_under(m) {
            if x.kind == archive::MemberKind::File {
                ctx.progress.total_bytes += x.size;
            }
            ctx.progress.total_items += 1;
        }
    }
    ctx.report(true);
    // (destination, the plan's destination it lies under)
    let dest_for = |path: &str| -> Option<(PathBuf, PathBuf)> {
        let (m, dst) = plan.iter().find(|(m, _)| archive::is_under(path, m))?;
        let rest = path[m.len()..].trim_start_matches('/');
        let full = if rest.is_empty() {
            dst.clone()
        } else {
            dst.join(rest)
        };
        Some((full, dst.clone()))
    };
    let mut links = Vec::new();
    let mut ask = |wrong| Ctx::ask_password(emit, cancel, &index.archive, wrong);
    let result = archive::for_each_member(
        &index.archive,
        &|p| dest_for(p).is_some(),
        &mut ask,
        &mut |m, data| {
            if ctx.cancelled() {
                return Ok(false);
            }
            let Some((dst, root)) = dest_for(&m.path) else {
                return Ok(true);
            };
            let src = archive::virtual_path(&index.archive, &m.path);
            ctx.set_current(&src);
            if let Err(msg) = no_symlink_between(&root, &dst) {
                ctx.item_failed(&src, msg);
                ctx.progress.done_bytes += m.size;
                return Ok(true);
            }
            match m.kind {
                archive::MemberKind::File => extract_file(&mut ctx, &src, m, data, &dst),
                archive::MemberKind::Dir => extract_dir(&mut ctx, &src, &dst),
                archive::MemberKind::Symlink => {
                    links.push((src, m.link.clone().unwrap_or_default(), dst, root));
                }
                archive::MemberKind::Other => {
                    ctx.item_failed(&src, "hard links and special files are not extracted");
                }
            }
            Ok(!ctx.cancelled())
        },
    );
    if let Err(e) = result
        && !ctx.cancelled()
    {
        ctx.error(&index.archive, e.to_string());
    }
    for (src, link, dst, root) in links {
        if ctx.cancelled() {
            break;
        }
        ctx.set_current(&src);
        match no_symlink_between(&root, &dst) {
            Ok(()) => extract_symlink(&mut ctx, &src, &link, &dst),
            Err(msg) => ctx.item_failed(&src, msg),
        }
    }
    ctx.finish()
}

/// Refuses a destination whose folders below `root` include a symlink, so
/// an extraction cannot be redirected somewhere else.
fn no_symlink_between(root: &Path, dst: &Path) -> Result<(), String> {
    let Ok(rest) = dst.strip_prefix(root) else {
        return Ok(());
    };
    let mut p = root.to_path_buf();
    let mut parts: Vec<_> = rest.components().collect();
    parts.pop(); // dst itself may be replaced; only its folders matter
    for c in std::iter::once(None).chain(parts.into_iter().map(Some)) {
        if let Some(c) = c {
            p.push(c);
        } else if root == dst {
            break;
        }
        if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!(
                "{} is a symlink; not extracting through it",
                p.display()
            ));
        }
    }
    Ok(())
}

/// Checks the destination of an extracted file or link and creates its
/// parent folders. Ok(false) when skipped or cancelled.
fn prepare_extract_dst(ctx: &mut Ctx, src: &Path, dst: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(dst) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", dst.display())),
        Ok(d) if d.is_dir() => {
            return Err(format!(
                "cannot overwrite folder {} with a file",
                dst.display()
            ));
        }
        Ok(_) => match ctx.resolve_conflict(src, dst) {
            Resolution::Overwrite => {}
            Resolution::Skip => {
                ctx.item_skipped();
                return Ok(false);
            }
            Resolution::Cancel => return Ok(false),
        },
    }
    ensure_parent(dst)?;
    Ok(true)
}

fn extract_file(ctx: &mut Ctx, src: &Path, m: &archive::Member, data: &mut dyn Read, dst: &Path) {
    let before = ctx.progress.done_bytes;
    let finish_bytes = |ctx: &mut Ctx| ctx.progress.done_bytes = before + m.size;
    match prepare_extract_dst(ctx, src, dst) {
        Ok(true) => {}
        Ok(false) => return finish_bytes(ctx),
        Err(msg) => {
            ctx.item_failed(src, msg);
            return finish_bytes(ctx);
        }
    }
    match write_atomically(ctx, data, dst, m.modified, member_permissions(m.mode)) {
        Ok(true) => {
            finish_bytes(ctx);
            ctx.item_ok();
        }
        Ok(false) => {}
        Err(e) => {
            ctx.item_failed(src, e.to_string());
            finish_bytes(ctx);
        }
    }
}

#[cfg(unix)]
fn member_permissions(mode: Option<u32>) -> Option<fs::Permissions> {
    use std::os::unix::fs::PermissionsExt;
    // No setuid/setgid/sticky bits from an archive, and the owner can
    // always read what was extracted.
    mode.map(|m| fs::Permissions::from_mode((m & 0o777) | 0o400))
}

#[cfg(not(unix))]
fn member_permissions(_mode: Option<u32>) -> Option<fs::Permissions> {
    None
}

fn extract_dir(ctx: &mut Ctx, src: &Path, dst: &Path) {
    match fs::symlink_metadata(dst) {
        Ok(d) if d.is_dir() => ctx.item_ok(),
        Ok(_) => ctx.item_failed(src, format!("{} exists and is not a folder", dst.display())),
        Err(_) => match fs::create_dir_all(dst) {
            Ok(()) => ctx.item_ok(),
            Err(e) => ctx.item_failed(src, format!("cannot create {}: {e}", dst.display())),
        },
    }
}

#[cfg(unix)]
fn extract_symlink(ctx: &mut Ctx, src: &Path, link: &str, dst: &Path) {
    if link.is_empty() {
        return ctx.item_failed(src, "symlink without a target");
    }
    match prepare_extract_dst(ctx, src, dst) {
        Ok(true) => {}
        Ok(false) => return,
        Err(msg) => return ctx.item_failed(src, msg),
    }
    if fs::symlink_metadata(dst).is_ok()
        && let Err(e) = fs::remove_file(dst)
    {
        return ctx.item_failed(src, format!("cannot replace {}: {e}", dst.display()));
    }
    match std::os::unix::fs::symlink(link, dst) {
        Ok(()) => ctx.item_ok(),
        Err(e) => ctx.item_failed(src, e.to_string()),
    }
}

#[cfg(not(unix))]
fn extract_symlink(ctx: &mut Ctx, src: &Path, _link: &str, _dst: &Path) {
    ctx.item_failed(src, "symlinks are not extracted on this system");
}

/// Packs `sources` (files and whole folders, each under its own name) into
/// a new archive at `dest`; the extension picks zip, tar or tar.gz. The
/// archive is written to a temp file and renamed into place at the end, so
/// a failed or cancelled pack leaves no partial archive and an existing
/// `dest` (replaced only after a conflict answer) survives until then.
/// Symlinks are stored as links.
pub fn run_pack(
    sources: &[PathBuf],
    dest: &Path,
    policy: ConflictPolicy,
    cancel: &AtomicBool,
    emit: &dyn Fn(OpMessage),
) -> OpSummary {
    let mut ctx = Ctx::new(emit, cancel, policy);
    let (bytes, items) = scan(sources, cancel);
    ctx.progress.total_bytes = bytes;
    ctx.progress.total_items = items;
    ctx.report(true);
    let Some(format) = archive::format_of(dest).filter(|f| f.can_pack()) else {
        ctx.error(dest, "name the archive .zip, .tar, .tar.gz or .tar.bz2");
        return ctx.finish();
    };
    if sources.is_empty() {
        return ctx.finish();
    }
    if sources.iter().any(|s| paths_equal(s, dest)) {
        ctx.error(dest, "cannot pack an archive into itself");
        return ctx.finish();
    }
    match fs::symlink_metadata(dest) {
        Ok(m) if m.is_dir() => {
            ctx.error(dest, "a folder with this name exists");
            return ctx.finish();
        }
        Ok(_) => match ctx.resolve_conflict(&sources[0], dest) {
            Resolution::Overwrite => {}
            Resolution::Skip => {
                ctx.item_skipped();
                return ctx.finish();
            }
            Resolution::Cancel => return ctx.finish(),
        },
        Err(_) => {}
    }
    if let Err(msg) = ensure_parent(dest) {
        ctx.error(dest, msg);
        return ctx.finish();
    }
    let tmp = temp_path_for(dest);
    let file = match OpenOptions::new().write(true).create_new(true).open(&tmp) {
        Ok(f) => f,
        Err(e) => {
            ctx.error(dest, e.to_string());
            return ctx.finish();
        }
    };
    let skip = [tmp.clone(), dest.to_path_buf()];
    let result = match format {
        archive::Format::Zip => pack_zip(&mut ctx, sources, file, &skip),
        archive::Format::Tar => {
            let mut b = tar::Builder::new(io::BufWriter::new(file));
            match pack_tar(&mut ctx, sources, &mut b, &skip) {
                Ok(true) => b.into_inner().and_then(|mut w| w.flush()).map(|()| true),
                other => other,
            }
        }
        archive::Format::TarGz => {
            let gz = flate2::write::GzEncoder::new(
                io::BufWriter::new(file),
                flate2::Compression::default(),
            );
            let mut b = tar::Builder::new(gz);
            match pack_tar(&mut ctx, sources, &mut b, &skip) {
                Ok(true) => b
                    .into_inner()
                    .and_then(|gz| gz.finish())
                    .and_then(|mut w| w.flush())
                    .map(|()| true),
                other => other,
            }
        }
        archive::Format::TarBz2 => {
            let bz = bzip2::write::BzEncoder::new(
                io::BufWriter::new(file),
                bzip2::Compression::default(),
            );
            let mut b = tar::Builder::new(bz);
            match pack_tar(&mut ctx, sources, &mut b, &skip) {
                Ok(true) => b
                    .into_inner()
                    .and_then(|bz| bz.finish())
                    .and_then(|mut w| w.flush())
                    .map(|()| true),
                other => other,
            }
        }
        archive::Format::SevenZ | archive::Format::Rar | archive::Format::Arj => {
            unreachable!("filtered by can_pack")
        }
    };
    match result {
        Ok(true) => {
            if let Err(e) = fs::rename(&tmp, dest) {
                let _ = fs::remove_file(&tmp);
                ctx.error(dest, e.to_string());
            }
        }
        Ok(false) => {
            let _ = fs::remove_file(&tmp);
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            if !ctx.cancelled() {
                ctx.error(dest, e.to_string());
            }
        }
    }
    ctx.finish()
}

type PackVisit<'v> = dyn FnMut(&mut Ctx, &Path, &str, &Metadata) -> io::Result<()> + 'v;

/// Walks every source without following symlinks and calls `visit` with the
/// path, its name inside the archive (`/`-separated, starting with the
/// source's own name) and its metadata. An unreadable entry counts as a
/// failed item; an error from `visit` (writing the archive) stops the walk.
/// Returns Ok(false) when cancelled.
fn walk_sources(
    ctx: &mut Ctx,
    sources: &[PathBuf],
    skip: &[PathBuf],
    visit: &mut PackVisit,
) -> io::Result<bool> {
    for src in sources {
        let base = src.parent().unwrap_or(Path::new(""));
        for entry in walkdir::WalkDir::new(src)
            .follow_links(false)
            .sort_by_file_name()
        {
            if ctx.cancelled() {
                return Ok(false);
            }
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    let p = e
                        .path()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| src.clone());
                    ctx.item_failed(&p, e.to_string());
                    continue;
                }
            };
            let path = entry.path();
            if skip.iter().any(|s| paths_equal(s, path)) {
                continue;
            }
            let meta = match fs::symlink_metadata(path) {
                Ok(m) => m,
                Err(e) => {
                    ctx.item_failed(path, e.to_string());
                    continue;
                }
            };
            let rel = path.strip_prefix(base).unwrap_or(path);
            let name: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            ctx.set_current(path);
            visit(ctx, path, &name.join("/"), &meta)?;
        }
    }
    Ok(!ctx.cancelled())
}

/// Reads `input` into `out` in chunks, counting progress. Cancelling
/// returns an error, which aborts the pack.
fn copy_counted(ctx: &mut Ctx, input: &mut dyn Read, out: &mut dyn Write) -> io::Result<()> {
    let mut buf = vec![0u8; CHUNK];
    loop {
        if ctx.cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        let n = match input.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        out.write_all(&buf[..n])?;
        ctx.progress.done_bytes += n as u64;
        ctx.report(false);
    }
}

fn pack_zip(ctx: &mut Ctx, sources: &[PathBuf], file: File, skip: &[PathBuf]) -> io::Result<bool> {
    use zip::write::SimpleFileOptions;
    let mut zip = zip::ZipWriter::new(io::BufWriter::new(file));
    let done = walk_sources(ctx, sources, skip, &mut |ctx, path, name, meta| {
        let mut opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        if let Some(t) = meta.modified().ok().and_then(archive::to_zip_time) {
            opts = opts.last_modified_time(t);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            opts = opts.unix_permissions(meta.permissions().mode() & 0o7777);
        }
        let ft = meta.file_type();
        if ft.is_dir() {
            zip.add_directory(format!("{name}/"), opts)
                .map_err(io::Error::other)?;
        } else if ft.is_symlink() {
            let target = match fs::read_link(path) {
                Ok(t) => t,
                Err(e) => {
                    ctx.item_failed(path, e.to_string());
                    return Ok(());
                }
            };
            zip.add_symlink(name, target.to_string_lossy(), opts)
                .map_err(io::Error::other)?;
        } else if ft.is_file() {
            let mut input = match File::open(path) {
                Ok(f) => f,
                Err(e) => {
                    ctx.item_failed(path, e.to_string());
                    ctx.progress.done_bytes += meta.len();
                    return Ok(());
                }
            };
            let opts = opts.large_file(meta.len() >= u64::from(u32::MAX));
            zip.start_file(name, opts).map_err(io::Error::other)?;
            copy_counted(ctx, &mut input, &mut zip)?;
        } else {
            ctx.item_failed(path, "unsupported file type (device, fifo or socket)");
            return Ok(());
        }
        ctx.item_ok();
        Ok(())
    })?;
    if !done {
        return Ok(false);
    }
    zip.finish().map_err(io::Error::other)?.flush()?;
    Ok(true)
}

/// Counts the bytes read from a file being packed and stops on cancel.
struct CountingReader<'c, 'a> {
    inner: File,
    ctx: &'c mut Ctx<'a>,
}

impl Read for CountingReader<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ctx.cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        let n = self.inner.read(buf)?;
        self.ctx.progress.done_bytes += n as u64;
        self.ctx.report(false);
        Ok(n)
    }
}

fn pack_tar<W: Write>(
    ctx: &mut Ctx,
    sources: &[PathBuf],
    builder: &mut tar::Builder<W>,
    skip: &[PathBuf],
) -> io::Result<bool> {
    builder.follow_symlinks(false);
    walk_sources(ctx, sources, skip, &mut |ctx, path, name, meta| {
        let ft = meta.file_type();
        let mut h = tar::Header::new_gnu();
        h.set_metadata(meta);
        if ft.is_dir() {
            h.set_size(0);
            builder.append_data(&mut h, name, io::empty())?;
        } else if ft.is_symlink() {
            let target = match fs::read_link(path) {
                Ok(t) => t,
                Err(e) => {
                    ctx.item_failed(path, e.to_string());
                    return Ok(());
                }
            };
            h.set_size(0);
            builder.append_link(&mut h, name, &target)?;
        } else if ft.is_file() {
            let inner = match File::open(path) {
                Ok(f) => f,
                Err(e) => {
                    ctx.item_failed(path, e.to_string());
                    ctx.progress.done_bytes += meta.len();
                    return Ok(());
                }
            };
            // The header has the size from the stat; a file that grew since
            // must not write more than that, or the archive breaks.
            let reader = CountingReader {
                inner,
                ctx: &mut *ctx,
            };
            builder.append_data(&mut h, name, reader.take(meta.len()))?;
        } else {
            ctx.item_failed(path, "unsupported file type (device, fifo or socket)");
            return Ok(());
        }
        ctx.item_ok();
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// Find
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FindQuery {
    pub root: PathBuf,
    /// Glob ("*.rs") when it contains `* ? [ {`, else a substring. Matched
    /// case-insensitively against the file name. Empty matches everything.
    pub pattern: String,
    /// Text to look for inside files (case-insensitive). Binary files and
    /// files over [`FIND_CONTENT_MAX_BYTES`] are skipped; directories never
    /// match when this is set.
    pub content: Option<String>,
    pub include_hidden: bool,
    /// Maximum depth below `root` (1 = direct children only).
    pub max_depth: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindMessage {
    Found(PathBuf),
    Done { scanned: usize, cancelled: bool },
    Error(String),
}

pub fn spawn_find(q: FindQuery) -> (Receiver<FindMessage>, Arc<AtomicBool>) {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let spawned = thread::Builder::new().name("omc-find".into()).spawn({
        let tx = tx.clone();
        move || {
            run_find(&q, &worker_cancel, &mut |m| {
                let _ = tx.send(m);
            });
        }
    });
    if let Err(e) = spawned {
        let _ = tx.send(FindMessage::Error(format!(
            "cannot start worker thread: {e}"
        )));
        let _ = tx.send(FindMessage::Done {
            scanned: 0,
            cancelled: false,
        });
    }
    (rx, cancel)
}

enum NameMatcher {
    All,
    Glob(globset::GlobMatcher),
    Substring(String),
}

impl NameMatcher {
    fn new(pattern: &str) -> Result<Self, String> {
        let p = pattern.trim();
        if p.is_empty() || p == "*" {
            return Ok(NameMatcher::All);
        }
        if p.contains(['*', '?', '[', '{']) {
            let glob = globset::GlobBuilder::new(p)
                .case_insensitive(true)
                .literal_separator(true)
                .build()
                .map_err(|e| format!("invalid pattern: {e}"))?;
            Ok(NameMatcher::Glob(glob.compile_matcher()))
        } else {
            Ok(NameMatcher::Substring(p.to_lowercase()))
        }
    }

    fn matches(&self, name: &str) -> bool {
        match self {
            NameMatcher::All => true,
            NameMatcher::Glob(g) => g.is_match(name),
            NameMatcher::Substring(s) => name.to_lowercase().contains(s),
        }
    }
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') && name != "." && name != ".."
}

/// True when the file contains `needle_lower` (already lowercased).
fn file_contains(path: &Path, len: u64, needle_lower: &str) -> bool {
    if len > FIND_CONTENT_MAX_BYTES {
        return false;
    }
    let Ok(data) = fs::read(path) else {
        return false;
    };
    let head = &data[..data.len().min(8192)];
    if head.contains(&0) {
        return false;
    }
    String::from_utf8_lossy(&data)
        .to_lowercase()
        .contains(needle_lower)
}

/// Synchronous find. Always ends with `FindMessage::Done`.
pub fn run_find(q: &FindQuery, cancel: &AtomicBool, emit: &mut dyn FnMut(FindMessage)) {
    let matcher = match NameMatcher::new(&q.pattern) {
        Ok(m) => m,
        Err(e) => {
            emit(FindMessage::Error(e));
            emit(FindMessage::Done {
                scanned: 0,
                cancelled: false,
            });
            return;
        }
    };
    let needle = q
        .content
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let mut walker = walkdir::WalkDir::new(&q.root)
        .follow_links(false)
        .min_depth(1);
    if let Some(d) = q.max_depth {
        walker = walker.max_depth(d);
    }
    let include_hidden = q.include_hidden;
    let iter = walker.into_iter().filter_entry(move |e| {
        include_hidden || e.depth() == 0 || !is_hidden_name(&e.file_name().to_string_lossy())
    });
    let mut scanned = 0;
    let mut cancelled = false;
    for entry in iter {
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                emit(FindMessage::Error(e.to_string()));
                continue;
            }
        };
        scanned += 1;
        let name = entry.file_name().to_string_lossy();
        if !matcher.matches(&name) {
            continue;
        }
        if let Some(needle) = &needle {
            if !entry.file_type().is_file() {
                continue;
            }
            let len = entry.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
            if !file_contains(entry.path(), len, needle) {
                continue;
            }
        }
        emit(FindMessage::Found(entry.into_path()));
    }
    emit(FindMessage::Done { scanned, cancelled });
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::SystemTime;

    fn write(p: &Path, content: &str) {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap()
    }

    /// Runs a closure with a collecting emitter; returns (summary, messages).
    fn collect<F>(f: F) -> (OpSummary, Vec<OpMessage>)
    where
        F: FnOnce(&AtomicBool, &dyn Fn(OpMessage)) -> OpSummary,
    {
        let msgs = RefCell::new(Vec::new());
        let cancel = AtomicBool::new(false);
        let emit = |m: OpMessage| msgs.borrow_mut().push(m);
        let s = f(&cancel, &emit);
        (s, msgs.into_inner())
    }

    fn copy(
        sources: &[PathBuf],
        target: &Path,
        policy: ConflictPolicy,
    ) -> (OpSummary, Vec<OpMessage>) {
        collect(|c, e| run_copy(sources, target, policy, c, e))
    }

    fn mv(
        sources: &[PathBuf],
        target: &Path,
        policy: ConflictPolicy,
    ) -> (OpSummary, Vec<OpMessage>) {
        collect(|c, e| run_move(sources, target, policy, c, e))
    }

    fn errors(msgs: &[OpMessage]) -> Vec<String> {
        msgs.iter()
            .filter_map(|m| match m {
                OpMessage::Error { msg, .. } => Some(msg.clone()),
                _ => None,
            })
            .collect()
    }

    fn assert_finished_last(msgs: &[OpMessage]) {
        assert!(matches!(msgs.last(), Some(OpMessage::Finished { .. })));
    }

    fn no_temp_files(dir: &Path) -> bool {
        walkdir::WalkDir::new(dir)
            .into_iter()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains(".omc-tmp-"))
    }

    #[test]
    fn copy_file_into_dir_preserves_content_and_mtime() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("a.txt");
        write(&src, "hello");
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let dst_dir = t.path().join("out");
        fs::create_dir(&dst_dir).unwrap();

        let (s, msgs) = copy(std::slice::from_ref(&src), &dst_dir, ConflictPolicy::Ask);
        assert_eq!(
            s,
            OpSummary {
                ok: 1,
                failed: 0,
                skipped: 0,
                cancelled: false
            }
        );
        assert_finished_last(&msgs);
        let dst = dst_dir.join("a.txt");
        assert_eq!(read(&dst), "hello");
        assert_eq!(read(&src), "hello");
        assert_eq!(fs::metadata(&dst).unwrap().modified().unwrap(), old);
        assert!(no_temp_files(t.path()));
    }

    #[test]
    fn copy_single_source_to_new_name() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("a.txt");
        write(&src, "x");
        let target = t.path().join("sub/deeper/b.txt");
        let (s, _) = copy(std::slice::from_ref(&src), &target, ConflictPolicy::Ask);
        assert_eq!(s.ok, 1);
        assert_eq!(read(&target), "x");
    }

    #[test]
    fn copy_relative_target_resolves_against_source_dir() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("a.txt");
        write(&src, "x");
        let (s, _) = copy(
            std::slice::from_ref(&src),
            Path::new("b.txt"),
            ConflictPolicy::Ask,
        );
        assert_eq!(s.ok, 1);
        assert_eq!(read(&t.path().join("b.txt")), "x");
    }

    #[test]
    fn copy_dir_recursive() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("tree");
        write(&src.join("a.txt"), "a");
        write(&src.join("sub/b.txt"), "b");
        write(&src.join("sub/deep/c.txt"), "c");
        fs::create_dir_all(src.join("empty")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();
        let out = t.path().join("out");
        fs::create_dir(&out).unwrap();

        let (s, msgs) = copy(std::slice::from_ref(&src), &out, ConflictPolicy::Ask);
        assert!(errors(&msgs).is_empty(), "{:?}", errors(&msgs));
        assert_eq!(s.failed, 0);
        let d = out.join("tree");
        assert_eq!(read(&d.join("a.txt")), "a");
        assert_eq!(read(&d.join("sub/b.txt")), "b");
        assert_eq!(read(&d.join("sub/deep/c.txt")), "c");
        assert!(d.join("empty").is_dir());
        #[cfg(unix)]
        {
            let lm = fs::symlink_metadata(d.join("link")).unwrap();
            assert!(lm.file_type().is_symlink());
            assert_eq!(
                fs::read_link(d.join("link")).unwrap(),
                PathBuf::from("a.txt")
            );
        }
        // Progress ends complete.
        let last_progress = msgs
            .iter()
            .rev()
            .find_map(|m| match m {
                OpMessage::Progress(p) => Some(p.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(last_progress.done_bytes, last_progress.total_bytes);
        assert_eq!(last_progress.done_items, last_progress.total_items);
    }

    #[test]
    fn copy_dir_into_itself_rejected() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("tree");
        write(&src.join("a.txt"), "a");
        let inner = src.join("inner");
        fs::create_dir(&inner).unwrap();

        let (s, msgs) = copy(
            std::slice::from_ref(&src),
            &inner,
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1);
        assert!(errors(&msgs)[0].contains("inside itself"));
        assert!(!inner.join("tree").exists());

        // Also as a rename target below the source.
        let (s, _) = copy(
            std::slice::from_ref(&src),
            &src.join("x/y"),
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1);
        assert!(!src.join("x/y").exists());
    }

    #[test]
    fn copy_onto_itself_rejected() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("a.txt");
        write(&src, "keep");
        let (s, msgs) = copy(
            std::slice::from_ref(&src),
            t.path(),
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1);
        assert!(errors(&msgs)[0].contains("same"));
        assert_eq!(read(&src), "keep");

        let dir = t.path().join("d");
        fs::create_dir(&dir).unwrap();
        let (s, _) = copy(
            std::slice::from_ref(&dir),
            t.path(),
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn copy_onto_hardlink_rejected() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("a.txt");
        write(&src, "keep");
        let other = t.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::hard_link(&src, other.join("a.txt")).unwrap();
        let (s, _) = copy(
            std::slice::from_ref(&src),
            &other,
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1);
        assert_eq!(read(&src), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn copy_symlink_onto_its_target_does_not_destroy_target() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("dst/a.txt");
        write(&real, "data");
        let srcdir = t.path().join("src");
        fs::create_dir(&srcdir).unwrap();
        // src/a.txt -> dst/a.txt; copying it into dst would replace the real
        // file with a link pointing at itself. It is refused whatever the
        // conflict policy says.
        std::os::unix::fs::symlink(&real, srcdir.join("a.txt")).unwrap();
        for policy in [
            ConflictPolicy::Skip,
            ConflictPolicy::Overwrite,
            ConflictPolicy::Ask,
        ] {
            let (s, _) = copy(&[srcdir.join("a.txt")], &t.path().join("dst"), policy);
            assert_eq!(s.failed, 1, "{policy:?}");
            assert!(
                !fs::symlink_metadata(&real)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(read(&real), "data");
        }
    }

    #[cfg(unix)]
    #[test]
    fn move_symlink_onto_its_target_does_not_destroy_target() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("a.txt");
        write(&real, "data");
        let link = t.path().join("link");
        // Relative link, as Shift+F6 rename of "link" to "a.txt" would see.
        std::os::unix::fs::symlink("a.txt", &link).unwrap();
        let (s, _) = mv(
            std::slice::from_ref(&link),
            Path::new("a.txt"),
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1);
        assert_eq!(read(&real), "data");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    /// b/f="outer", b/b/f="mid", b/b/b/f="inner"; then copy or move b/b
    /// into the top dir, which already holds b.
    fn nested_same_name_tree(root: &Path) -> PathBuf {
        write(&root.join("b/f"), "outer");
        write(&root.join("b/b/f"), "mid");
        write(&root.join("b/b/b/f"), "inner");
        root.join("b/b")
    }

    #[test]
    fn copy_dir_into_ancestor_with_same_name_rejected() {
        let t = tempfile::tempdir().unwrap();
        let src = nested_same_name_tree(t.path());
        let (s, msgs) = copy(
            std::slice::from_ref(&src),
            t.path(),
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1, "{:?}", errors(&msgs));
        assert_eq!(read(&t.path().join("b/f")), "outer");
        assert_eq!(read(&t.path().join("b/b/f")), "mid");
        assert_eq!(read(&t.path().join("b/b/b/f")), "inner");
    }

    #[test]
    fn move_dir_into_ancestor_with_same_name_rejected() {
        let t = tempfile::tempdir().unwrap();
        let src = nested_same_name_tree(t.path());
        let (s, msgs) = mv(
            std::slice::from_ref(&src),
            t.path(),
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1, "{:?}", errors(&msgs));
        assert_eq!(read(&t.path().join("b/f")), "outer");
        assert_eq!(read(&t.path().join("b/b/f")), "mid");
        assert_eq!(read(&t.path().join("b/b/b/f")), "inner");
    }

    #[test]
    fn copy_dir_into_unrelated_existing_dir_still_merges() {
        // Only a destination that contains the source is refused.
        let t = tempfile::tempdir().unwrap();
        write(&t.path().join("x/c/new.txt"), "new");
        write(&t.path().join("c/old.txt"), "old");
        let (s, _) = copy(&[t.path().join("x/c")], t.path(), ConflictPolicy::Overwrite);
        assert_eq!(s.failed, 0);
        assert_eq!(read(&t.path().join("c/new.txt")), "new");
        assert_eq!(read(&t.path().join("c/old.txt")), "old");
    }

    #[cfg(unix)]
    #[test]
    fn copy_dir_merge_keeps_existing_dir_mode() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src/private");
        write(&src.join("new.txt"), "n");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
        let existing = t.path().join("dst/private");
        write(&existing.join("secret"), "s");
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o700)).unwrap();

        let (s, _) = copy(
            std::slice::from_ref(&src),
            &t.path().join("dst"),
            ConflictPolicy::Skip,
        );
        assert_eq!(s.failed, 0);
        assert_eq!(read(&existing.join("new.txt")), "n");
        let m = fs::metadata(&existing).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o700);

        // A directory the copy creates still gets the source's mode.
        let (s, _) = copy(
            std::slice::from_ref(&src),
            &t.path().join("fresh"),
            ConflictPolicy::Skip,
        );
        assert_eq!(s.failed, 0);
        let m = fs::metadata(t.path().join("fresh")).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o755);
    }

    #[test]
    fn rejected_move_creates_no_directories() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("d");
        write(&d.join("a.txt"), "a");
        let (s, _) = mv(
            std::slice::from_ref(&d),
            &d.join("new/deeper/x"),
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1);
        assert!(!d.join("new").exists());
    }

    #[test]
    fn cancelled_copy_creates_no_target_dirs() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("f.txt");
        write(&f, "f");
        let target = t.path().join("missing/sub/name.txt");
        let cancel = AtomicBool::new(true);
        run_copy(
            std::slice::from_ref(&f),
            &target,
            ConflictPolicy::Overwrite,
            &cancel,
            &|_| {},
        );
        assert!(!t.path().join("missing").exists());
    }

    #[cfg(unix)]
    #[test]
    fn case_only_rename_detection() {
        // A hard link named with different case stands in for a
        // case-insensitive filesystem, where both names are one entry.
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("docs");
        write(&a, "x");
        let b = t.path().join("Docs");
        fs::hard_link(&a, &b).unwrap();
        assert!(is_case_only_rename(&a, &b));
        assert_eq!(
            plan_targets(std::slice::from_ref(&a), Path::new("Docs")).unwrap(),
            vec![(a.clone(), b.clone())]
        );
        let c = t.path().join("other");
        write(&c, "y");
        assert!(!is_case_only_rename(&a, &c));
        assert!(!is_case_only_rename(&a, &a));
        // Different entries that differ only in case (case-sensitive fs).
        fs::remove_file(&b).unwrap();
        write(&b, "z");
        assert!(!is_case_only_rename(&a, &b));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn case_only_rename_of_directory() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("docs");
        write(&d.join("a.txt"), "a");
        if !t.path().join("DOCS").exists() {
            return; // case-sensitive volume
        }
        let (s, msgs) = mv(
            std::slice::from_ref(&d),
            Path::new("Docs"),
            ConflictPolicy::Ask,
        );
        assert_eq!(s.failed, 0, "{:?}", errors(&msgs));
        let names: Vec<String> = fs::read_dir(t.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["Docs".to_string()]);
    }

    #[test]
    fn canonical_lexical_handles_missing_parents() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().canonicalize().unwrap();
        assert_eq!(
            canonical_lexical(&t.path().join("a/b/c")),
            real.join("a/b/c")
        );
    }

    #[test]
    fn copy_conflict_skip_and_overwrite() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src/a.txt");
        write(&src, "new");
        let out = t.path().join("out");
        write(&out.join("a.txt"), "old");

        let (s, _) = copy(std::slice::from_ref(&src), &out, ConflictPolicy::Skip);
        assert_eq!(
            s,
            OpSummary {
                ok: 0,
                failed: 0,
                skipped: 1,
                cancelled: false
            }
        );
        assert_eq!(read(&out.join("a.txt")), "old");

        let (s, _) = copy(std::slice::from_ref(&src), &out, ConflictPolicy::Overwrite);
        assert_eq!(s.ok, 1);
        assert_eq!(read(&out.join("a.txt")), "new");
        assert!(no_temp_files(t.path()));
    }

    #[test]
    fn copy_dir_merges_into_existing_dir() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("tree");
        write(&src.join("a.txt"), "a-new");
        write(&src.join("b.txt"), "b");
        let out = t.path().join("out");
        write(&out.join("tree/a.txt"), "a-old");
        write(&out.join("tree/keep.txt"), "keep");

        let (s, _) = copy(std::slice::from_ref(&src), &out, ConflictPolicy::Skip);
        assert_eq!(s.skipped, 1);
        assert_eq!(read(&out.join("tree/a.txt")), "a-old");
        assert_eq!(read(&out.join("tree/b.txt")), "b");
        assert_eq!(read(&out.join("tree/keep.txt")), "keep");
    }

    #[test]
    fn copy_conflict_ask_replies() {
        let t = tempfile::tempdir().unwrap();
        let srcdir = t.path().join("src");
        write(&srcdir.join("a.txt"), "new-a");
        write(&srcdir.join("b.txt"), "new-b");
        write(&srcdir.join("c.txt"), "new-c");
        let out = t.path().join("out");
        write(&out.join("a.txt"), "old-a");
        write(&out.join("b.txt"), "old-b");
        write(&out.join("c.txt"), "old-c");
        let sources: Vec<PathBuf> = ["a.txt", "b.txt", "c.txt"]
            .iter()
            .map(|n| srcdir.join(n))
            .collect();

        // First conflict: Skip; second: OverwriteAll (third must not ask).
        let asked = RefCell::new(0);
        let cancel = AtomicBool::new(false);
        let emit = |m: OpMessage| {
            if let OpMessage::Conflict { reply, .. } = m {
                let n = {
                    let mut a = asked.borrow_mut();
                    *a += 1;
                    *a
                };
                let choice = if n == 1 {
                    ConflictChoice::Skip
                } else {
                    ConflictChoice::OverwriteAll
                };
                reply.send(choice).unwrap();
            }
        };
        let s = run_copy(&sources, &out, ConflictPolicy::Ask, &cancel, &emit);
        assert_eq!(*asked.borrow(), 2);
        assert_eq!(s.skipped, 1);
        assert_eq!(s.ok, 2);
        assert_eq!(read(&out.join("a.txt")), "old-a");
        assert_eq!(read(&out.join("b.txt")), "new-b");
        assert_eq!(read(&out.join("c.txt")), "new-c");
    }

    #[test]
    fn copy_conflict_ask_cancel_and_dropped_reply() {
        let t = tempfile::tempdir().unwrap();
        let srcdir = t.path().join("src");
        write(&srcdir.join("a.txt"), "new-a");
        write(&srcdir.join("b.txt"), "new-b");
        let out = t.path().join("out");
        write(&out.join("a.txt"), "old-a");
        let sources = vec![srcdir.join("a.txt"), srcdir.join("b.txt")];

        let cancel = AtomicBool::new(false);
        let emit = |m: OpMessage| {
            if let OpMessage::Conflict { reply, .. } = m {
                reply.send(ConflictChoice::Cancel).unwrap();
            }
        };
        let s = run_copy(&sources, &out, ConflictPolicy::Ask, &cancel, &emit);
        assert!(s.cancelled);
        assert_eq!(read(&out.join("a.txt")), "old-a");
        assert!(!out.join("b.txt").exists());

        // Dropping the reply sender counts as Skip.
        let cancel = AtomicBool::new(false);
        let emit = |m: OpMessage| drop(m);
        let s = run_copy(&sources, &out, ConflictPolicy::Ask, &cancel, &emit);
        assert_eq!(s.skipped, 1);
        assert_eq!(s.ok, 1);
        assert_eq!(read(&out.join("a.txt")), "old-a");
        assert_eq!(read(&out.join("b.txt")), "new-b");
    }

    #[test]
    fn copy_multiple_into_new_dir_with_trailing_separator() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a.txt");
        let b = t.path().join("b.txt");
        write(&a, "a");
        write(&b, "b");
        let target = PathBuf::from(format!("{}/newdir/", t.path().display()));
        let (s, _) = copy(&[a, b], &target, ConflictPolicy::Ask);
        assert_eq!(s.ok, 2);
        assert_eq!(read(&t.path().join("newdir/a.txt")), "a");
        assert_eq!(read(&t.path().join("newdir/b.txt")), "b");
    }

    #[test]
    fn copy_multiple_onto_file_fails() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a.txt");
        let b = t.path().join("b.txt");
        let f = t.path().join("f");
        write(&a, "a");
        write(&b, "b");
        write(&f, "f");
        let (s, _) = copy(&[a, b], &f, ConflictPolicy::Overwrite);
        assert_eq!(s.failed, 1);
        assert_eq!(read(&f), "f");
    }

    #[test]
    fn copy_file_over_dir_is_error() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src/x");
        write(&src, "file");
        let out = t.path().join("out");
        fs::create_dir_all(out.join("x")).unwrap();
        write(&out.join("x/inner"), "inner");
        // out/x is a dir, so the file goes to out/x/x (into-dir semantics).
        let (s, _) = copy(
            std::slice::from_ref(&src),
            &out.join("x"),
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.ok, 1);
        assert_eq!(read(&out.join("x/x")), "file");
        // Copying "x" into "out" collides with the directory out/x.
        let (s, _) = copy(std::slice::from_ref(&src), &out, ConflictPolicy::Overwrite);
        assert_eq!(s.failed, 1);
        assert_eq!(read(&out.join("x/inner")), "inner");
    }

    #[test]
    fn copy_large_file_reports_chunked_progress() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("big.bin");
        let data: Vec<u8> = (0..(3 * CHUNK + 123)).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &data).unwrap();
        let out = t.path().join("out");
        fs::create_dir(&out).unwrap();
        let (s, msgs) = copy(&[src], &out, ConflictPolicy::Ask);
        assert_eq!(s.ok, 1);
        assert_eq!(fs::read(out.join("big.bin")).unwrap(), data);
        let progress: Vec<&Progress> = msgs
            .iter()
            .filter_map(|m| match m {
                OpMessage::Progress(p) => Some(p),
                _ => None,
            })
            .collect();
        assert!(
            progress
                .windows(2)
                .all(|w| w[0].done_bytes <= w[1].done_bytes)
        );
        let last = progress.last().unwrap();
        assert_eq!(last.done_bytes, data.len() as u64);
        assert_eq!(last.total_bytes, data.len() as u64);
    }

    #[test]
    fn copy_cancelled_before_start_copies_nothing() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("a.txt");
        write(&src, "a");
        let out = t.path().join("out");
        fs::create_dir(&out).unwrap();
        let cancel = AtomicBool::new(true);
        let msgs = RefCell::new(Vec::new());
        let emit = |m: OpMessage| msgs.borrow_mut().push(m);
        let s = run_copy(&[src], &out, ConflictPolicy::Ask, &cancel, &emit);
        assert!(s.cancelled);
        assert!(!out.join("a.txt").exists());
        assert!(matches!(
            msgs.borrow().last(),
            Some(OpMessage::Finished {
                cancelled: true,
                ..
            })
        ));
    }

    #[test]
    fn copy_cancel_mid_file_leaves_no_partial_file() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("big.bin");
        fs::write(&src, vec![7u8; 4 * CHUNK]).unwrap();
        let out = t.path().join("out");
        write(&out.join("big.bin"), "old");
        let cancel = AtomicBool::new(false);
        // Cancel as soon as some bytes were copied.
        let emit = |m: OpMessage| {
            if let OpMessage::Progress(p) = m
                && p.done_bytes > 0
            {
                cancel.store(true, Ordering::SeqCst);
            }
        };
        // last_emit starts as None, so the first chunk always reports and
        // trips the cancel flag before the second chunk.
        let mut ctx = Ctx::new(&emit, &cancel, ConflictPolicy::Overwrite);
        let smeta = fs::metadata(&src).unwrap();
        let copied = copy_file_data(&mut ctx, &src, &smeta, &out.join("big.bin")).unwrap();
        assert!(!copied);
        assert_eq!(read(&out.join("big.bin")), "old");
        assert!(no_temp_files(t.path()));
    }

    #[test]
    fn move_rename_single_file() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("a.txt");
        write(&src, "a");
        let dst = t.path().join("b.txt");
        let (s, msgs) = mv(std::slice::from_ref(&src), &dst, ConflictPolicy::Ask);
        assert_eq!(s.ok, 1);
        assert_finished_last(&msgs);
        assert!(!src.exists());
        assert_eq!(read(&dst), "a");
    }

    #[test]
    fn move_dir_into_dir() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("tree");
        write(&src.join("sub/a.txt"), "a");
        let out = t.path().join("out");
        fs::create_dir(&out).unwrap();
        let (s, _) = mv(std::slice::from_ref(&src), &out, ConflictPolicy::Ask);
        assert_eq!(s.failed, 0);
        assert!(!src.exists());
        assert_eq!(read(&out.join("tree/sub/a.txt")), "a");
    }

    #[test]
    fn move_into_itself_rejected() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("tree");
        write(&src.join("a.txt"), "a");
        fs::create_dir(src.join("inner")).unwrap();
        let (s, _) = mv(
            std::slice::from_ref(&src),
            &src.join("inner"),
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1);
        assert_eq!(read(&src.join("a.txt")), "a");

        let f = t.path().join("f.txt");
        write(&f, "f");
        let (s, _) = mv(
            std::slice::from_ref(&f),
            t.path(),
            ConflictPolicy::Overwrite,
        );
        assert_eq!(s.failed, 1);
        assert_eq!(read(&f), "f");
    }

    #[test]
    fn move_merge_with_conflicts_keeps_skipped_source() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("tree");
        write(&src.join("a.txt"), "a-new");
        write(&src.join("b.txt"), "b");
        let out = t.path().join("out");
        write(&out.join("tree/a.txt"), "a-old");

        let (s, _) = mv(std::slice::from_ref(&src), &out, ConflictPolicy::Skip);
        assert_eq!(s.skipped, 1);
        assert_eq!(read(&out.join("tree/a.txt")), "a-old");
        assert_eq!(read(&out.join("tree/b.txt")), "b");
        // Skipped file stays at the source, so the source dir stays too.
        assert_eq!(read(&src.join("a.txt")), "a-new");
        assert!(!src.join("b.txt").exists());

        let (s, _) = mv(std::slice::from_ref(&src), &out, ConflictPolicy::Overwrite);
        assert_eq!(s.failed, 0);
        assert_eq!(read(&out.join("tree/a.txt")), "a-new");
        assert!(!src.exists());
    }

    #[test]
    fn move_by_copy_fallback_deletes_source_only_on_success() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("tree");
        write(&src.join("a.txt"), "a");
        write(&src.join("sub/b.txt"), "b");
        let dst = t.path().join("moved");
        let cancel = AtomicBool::new(false);
        let emit = |_m: OpMessage| {};
        let mut ctx = Ctx::new(&emit, &cancel, ConflictPolicy::Ask);
        let smeta = fs::symlink_metadata(&src).unwrap();
        assert!(move_by_copy(&mut ctx, &src, &smeta, &dst));
        assert!(!src.exists());
        assert_eq!(read(&dst.join("sub/b.txt")), "b");

        // Single file over an existing destination (conflict already resolved).
        let f = t.path().join("f.txt");
        write(&f, "new");
        write(&t.path().join("g.txt"), "old");
        let fmeta = fs::symlink_metadata(&f).unwrap();
        assert!(move_by_copy(&mut ctx, &f, &fmeta, &t.path().join("g.txt")));
        assert!(!f.exists());
        assert_eq!(read(&t.path().join("g.txt")), "new");
    }

    #[cfg(unix)]
    #[test]
    fn move_by_copy_keeps_source_when_copy_fails() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("tree");
        write(&src.join("ok.txt"), "ok");
        let secret = src.join("secret.txt");
        write(&secret, "s");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(&secret).is_ok() {
            // Running as root: permissions are not enforced; nothing to test.
            return;
        }
        let dst = t.path().join("moved");
        let cancel = AtomicBool::new(false);
        let emit = |_m: OpMessage| {};
        let mut ctx = Ctx::new(&emit, &cancel, ConflictPolicy::Ask);
        let smeta = fs::symlink_metadata(&src).unwrap();
        assert!(!move_by_copy(&mut ctx, &src, &smeta, &dst));
        assert!(src.join("ok.txt").exists());
        assert!(secret.exists());
        assert!(ctx.summary.failed >= 1);
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn delete_permanent_recursive() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("tree");
        write(&d.join("a.txt"), "a");
        write(&d.join("sub/b.txt"), "b");
        let f = t.path().join("f.txt");
        write(&f, "f");
        let (s, msgs) = collect(|c, e| run_delete(&[d.clone(), f.clone()], false, c, e));
        assert_eq!(s.failed, 0);
        assert_eq!(s.ok, 5); // tree, a.txt, sub, b.txt, f.txt
        assert_finished_last(&msgs);
        assert!(!d.exists());
        assert!(!f.exists());
    }

    #[cfg(unix)]
    #[test]
    fn delete_does_not_follow_symlinks() {
        let t = tempfile::tempdir().unwrap();
        let outside = t.path().join("outside");
        write(&outside.join("precious.txt"), "keep");
        let d = t.path().join("tree");
        fs::create_dir(&d).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("link_to_dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("precious.txt"), d.join("link_to_file")).unwrap();
        let top_link = t.path().join("top_link");
        std::os::unix::fs::symlink(&outside, &top_link).unwrap();

        let (s, _) = collect(|c, e| run_delete(&[d.clone(), top_link.clone()], false, c, e));
        assert_eq!(s.failed, 0);
        assert!(!d.exists());
        assert!(fs::symlink_metadata(&top_link).is_err());
        assert_eq!(read(&outside.join("precious.txt")), "keep");
    }

    #[test]
    fn delete_missing_reports_error() {
        let t = tempfile::tempdir().unwrap();
        let (s, msgs) = collect(|c, e| run_delete(&[t.path().join("nope")], false, c, e));
        assert_eq!(s.failed, 1);
        assert_eq!(errors(&msgs).len(), 1);
    }

    #[test]
    fn spawned_ops_finish() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("a.txt");
        write(&src, "a");
        let h = spawn_copy(vec![src.clone()], t.path().join("b.txt"));
        assert_eq!(h.kind, OpKind::Copy);
        let finished = h.rx.iter().find_map(|m| match m {
            OpMessage::Finished {
                ok,
                failed,
                cancelled,
            } => Some((ok, failed, cancelled)),
            _ => None,
        });
        assert_eq!(finished, Some((1, 0, false)));

        let h = spawn_move(vec![t.path().join("b.txt")], t.path().join("c.txt"));
        assert!(
            h.rx.iter()
                .any(|m| matches!(m, OpMessage::Finished { ok: 1, .. }))
        );
        assert_eq!(read(&t.path().join("c.txt")), "a");

        let h = spawn_delete(vec![t.path().join("c.txt")], false);
        assert!(
            h.rx.iter()
                .any(|m| matches!(m, OpMessage::Finished { ok: 1, .. }))
        );
        assert!(!t.path().join("c.txt").exists());
    }

    #[test]
    fn spawned_conflict_round_trip() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src/a.txt");
        write(&src, "new");
        let out = t.path().join("out");
        write(&out.join("a.txt"), "old");
        let h = spawn_copy(vec![src], out.clone());
        for m in h.rx.iter() {
            match m {
                OpMessage::Conflict { reply, dst, .. } => {
                    assert_eq!(dst, out.join("a.txt"));
                    reply.send(ConflictChoice::Overwrite).unwrap();
                }
                OpMessage::Finished { ok, .. } => {
                    assert_eq!(ok, 1);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(read(&out.join("a.txt")), "new");
    }

    #[test]
    fn spawned_conflict_cancel_flag_unblocks_wait() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src/a.txt");
        write(&src, "new");
        let out = t.path().join("out");
        write(&out.join("a.txt"), "old");
        let h = spawn_copy(vec![src], out.clone());
        let mut kept_reply = None;
        for m in h.rx.iter() {
            match m {
                OpMessage::Conflict { reply, .. } => {
                    kept_reply = Some(reply); // hold it open, do not answer
                    h.request_cancel();
                }
                OpMessage::Finished { cancelled, .. } => {
                    assert!(cancelled);
                    break;
                }
                _ => {}
            }
        }
        drop(kept_reply);
        assert_eq!(read(&out.join("a.txt")), "old");
    }

    #[test]
    fn make_dir_nested_and_validation() {
        let t = tempfile::tempdir().unwrap();
        let p = make_dir(t.path(), "a/b/c").unwrap();
        assert_eq!(p, t.path().join("a/b/c"));
        assert!(p.is_dir());
        let p = make_dir(t.path(), "  single  ").unwrap();
        assert_eq!(p, t.path().join("single"));

        assert!(make_dir(t.path(), "").is_err());
        assert!(make_dir(t.path(), "   ").is_err());
        assert!(make_dir(t.path(), "./").is_err());
        assert!(make_dir(t.path(), "../escape").is_err());
        assert!(make_dir(t.path(), "a/../../x").is_err());
        assert!(make_dir(t.path(), "/abs").is_err());
        assert!(make_dir(t.path(), "a/b/c").is_err()); // exists
        assert!(make_dir(t.path(), "bad\0name").is_err());
        assert!(!t.path().parent().unwrap().join("escape").exists());
    }

    fn find(q: FindQuery) -> (Vec<PathBuf>, Vec<FindMessage>) {
        let cancel = AtomicBool::new(false);
        let mut msgs = Vec::new();
        run_find(&q, &cancel, &mut |m| msgs.push(m));
        let mut found: Vec<PathBuf> = msgs
            .iter()
            .filter_map(|m| match m {
                FindMessage::Found(p) => Some(p.clone()),
                _ => None,
            })
            .collect();
        found.sort();
        (found, msgs)
    }

    fn find_tree() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        write(
            &t.path().join("main.rs"),
            "fn main() { println!(\"Hello\"); }",
        );
        write(&t.path().join("src/lib.RS"), "pub fn x() {}");
        write(&t.path().join("src/deep/notes.txt"), "remember the MILK");
        write(&t.path().join(".hidden/secret.rs"), "fn hidden() {}");
        write(&t.path().join(".dotfile.rs"), "");
        fs::write(t.path().join("bin.dat"), b"milk\0\x01\x02").unwrap();
        t
    }

    fn q(root: &Path, pattern: &str) -> FindQuery {
        FindQuery {
            root: root.to_path_buf(),
            pattern: pattern.into(),
            content: None,
            include_hidden: false,
            max_depth: None,
        }
    }

    #[test]
    fn find_glob_case_insensitive_skips_hidden() {
        let t = find_tree();
        let (found, msgs) = find(q(t.path(), "*.rs"));
        assert_eq!(
            found,
            vec![t.path().join("main.rs"), t.path().join("src/lib.RS")]
        );
        assert!(matches!(
            msgs.last(),
            Some(FindMessage::Done {
                cancelled: false,
                ..
            })
        ));
    }

    #[test]
    fn find_include_hidden() {
        let t = find_tree();
        let mut query = q(t.path(), "*.rs");
        query.include_hidden = true;
        let (found, _) = find(query);
        assert_eq!(found.len(), 4);
        assert!(found.contains(&t.path().join(".hidden/secret.rs")));
    }

    #[test]
    fn find_substring() {
        let t = find_tree();
        let (found, _) = find(q(t.path(), "NOTE"));
        assert_eq!(found, vec![t.path().join("src/deep/notes.txt")]);
        // Directories match by name too.
        let (found, _) = find(q(t.path(), "dee"));
        assert_eq!(found, vec![t.path().join("src/deep")]);
    }

    #[test]
    fn find_max_depth() {
        let t = find_tree();
        let mut query = q(t.path(), "");
        query.max_depth = Some(1);
        let (found, _) = find(query);
        assert!(found.contains(&t.path().join("main.rs")));
        assert!(found.contains(&t.path().join("src")));
        assert!(!found.contains(&t.path().join("src/lib.RS")));
    }

    #[test]
    fn find_content_skips_binary_and_dirs() {
        let t = find_tree();
        let mut query = q(t.path(), "");
        query.content = Some("milk".into());
        let (found, _) = find(query);
        assert_eq!(found, vec![t.path().join("src/deep/notes.txt")]);

        let mut query = q(t.path(), "*.rs");
        query.content = Some("hello".into());
        let (found, _) = find(query);
        assert_eq!(found, vec![t.path().join("main.rs")]);
    }

    #[test]
    fn find_invalid_glob_reports_error() {
        let t = find_tree();
        let (found, msgs) = find(q(t.path(), "[abc"));
        assert!(found.is_empty());
        assert!(matches!(msgs[0], FindMessage::Error(_)));
        assert!(matches!(msgs.last(), Some(FindMessage::Done { .. })));
    }

    #[test]
    fn find_cancelled() {
        let t = find_tree();
        let cancel = AtomicBool::new(true);
        let mut msgs = Vec::new();
        run_find(&q(t.path(), ""), &cancel, &mut |m| msgs.push(m));
        assert_eq!(
            msgs,
            vec![FindMessage::Done {
                scanned: 0,
                cancelled: true
            }]
        );
    }

    #[test]
    fn spawn_find_works() {
        let t = find_tree();
        let (rx, _cancel) = spawn_find(q(t.path(), "main"));
        let msgs: Vec<FindMessage> = rx.iter().collect();
        assert!(msgs.contains(&FindMessage::Found(t.path().join("main.rs"))));
        assert!(matches!(msgs.last(), Some(FindMessage::Done { .. })));
    }

    // ----- archives ---------------------------------------------------------

    fn extract(
        archive_path: &Path,
        members: &[&str],
        target: &Path,
        policy: ConflictPolicy,
    ) -> (OpSummary, Vec<OpMessage>) {
        let index = archive::Index::read(archive_path).unwrap();
        let members: Vec<String> = members.iter().map(|m| m.to_string()).collect();
        collect(|c, e| run_extract(&index, &members, target, policy, c, e))
    }

    #[test]
    fn extract_file_and_folder_from_zip() {
        let t = tempfile::tempdir().unwrap();
        let z = t.path().join("a.zip");
        archive::tests::make_zip(
            &z,
            &[
                ("top.txt", b"top"),
                ("dir/one.txt", b"1"),
                ("dir/sub/two.txt", b"22"),
                ("other.txt", b"x"),
            ],
        );
        let out = t.path().join("out");
        fs::create_dir(&out).unwrap();
        let (s, _) = extract(&z, &["top.txt", "dir"], &out, ConflictPolicy::Ask);
        assert_eq!((s.failed, s.cancelled), (0, false));
        assert_eq!(read(&out.join("top.txt")), "top");
        assert_eq!(read(&out.join("dir/one.txt")), "1");
        assert_eq!(read(&out.join("dir/sub/two.txt")), "22");
        assert!(!out.join("other.txt").exists());
        // One member to a new name.
        let (s, _) = extract(
            &z,
            &["dir/sub/two.txt"],
            &out.join("renamed.txt"),
            ConflictPolicy::Ask,
        );
        assert_eq!(s.failed, 0);
        assert_eq!(read(&out.join("renamed.txt")), "22");
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(&out)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("omc-tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn extract_follows_conflict_policy() {
        let t = tempfile::tempdir().unwrap();
        let tg = t.path().join("a.tar.gz");
        archive::tests::make_tar_gz(&tg, &[("f.txt", b"new")]);
        let out = t.path().join("out");
        write(&out.join("f.txt"), "old");
        let (s, _) = extract(&tg, &["f.txt"], &out, ConflictPolicy::Skip);
        assert_eq!(s.skipped, 1);
        assert_eq!(read(&out.join("f.txt")), "old");
        let (s, _) = extract(&tg, &["f.txt"], &out, ConflictPolicy::Overwrite);
        assert_eq!(s.ok, 1);
        assert_eq!(read(&out.join("f.txt")), "new");
    }

    #[cfg(unix)]
    #[test]
    fn extract_does_not_write_through_symlinks() {
        let t = tempfile::tempdir().unwrap();
        let z = t.path().join("a.zip");
        archive::tests::make_zip(&z, &[("d/f.txt", b"payload")]);
        let out = t.path().join("out");
        let elsewhere = t.path().join("elsewhere");
        fs::create_dir_all(&out).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, out.join("d")).unwrap();
        let (s, _) = extract(&z, &["d"], &out, ConflictPolicy::Overwrite);
        assert!(s.failed > 0);
        assert!(!elsewhere.join("f.txt").exists());
    }

    #[test]
    fn pack_and_extract_round_trip_in_every_format() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        write(&src.join("a.txt"), "alpha");
        write(&src.join("nested/b.txt"), "beta");
        fs::create_dir_all(src.join("empty")).unwrap();
        write(&t.path().join("loose.txt"), "loose");
        for name in ["out.zip", "out.tar", "out.tar.gz", "out.tar.bz2"] {
            let dest = t.path().join(name);
            let sources = [src.clone(), t.path().join("loose.txt")];
            let (s, _) = collect(|c, e| run_pack(&sources, &dest, ConflictPolicy::Ask, c, e));
            assert_eq!((s.failed, s.cancelled), (0, false), "{name}");
            assert_eq!(s.ok, 6, "{name}"); // src, a, empty, nested, b, loose
            let index = archive::Index::read(&dest).unwrap();
            let mut listed: Vec<String> = index
                .list("src", false)
                .unwrap()
                .iter()
                .map(|e| e.name.clone())
                .collect();
            listed.sort();
            assert_eq!(listed, ["..", "a.txt", "empty", "nested"], "{name}");
            let out = t.path().join(format!("x-{name}"));
            let (s, _) = extract(&dest, &["src", "loose.txt"], &out, ConflictPolicy::Ask);
            assert_eq!(s.failed, 0, "{name}");
            assert_eq!(read(&out.join("src/nested/b.txt")), "beta");
            assert_eq!(read(&out.join("loose.txt")), "loose");
            assert!(out.join("src/empty").is_dir());
        }
    }

    #[test]
    fn pack_refuses_unknown_extension_and_keeps_existing_on_skip() {
        let t = tempfile::tempdir().unwrap();
        write(&t.path().join("a.txt"), "a");
        let sources = [t.path().join("a.txt")];
        for bad in ["x.rar", "x.7z", "x.txt"] {
            let (s, _) =
                collect(|c, e| run_pack(&sources, &t.path().join(bad), ConflictPolicy::Ask, c, e));
            assert_eq!(s.failed, 1, "{bad}");
            assert!(!t.path().join(bad).exists());
        }
        let dest = t.path().join("x.zip");
        write(&dest, "not really a zip");
        let (s, _) = collect(|c, e| run_pack(&sources, &dest, ConflictPolicy::Skip, c, e));
        assert_eq!(s.skipped, 1);
        assert_eq!(read(&dest), "not really a zip");
    }

    #[test]
    fn extract_from_7z_rar_and_arj() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let t = tempfile::tempdir().unwrap();
        let (s, _) = extract(
            &fixtures.join("nested.7z"),
            &["docs", "top.txt"],
            t.path(),
            ConflictPolicy::Ask,
        );
        assert_eq!((s.ok, s.failed), (3, 0));
        assert_eq!(read(&t.path().join("docs/note.txt")), "seven zip\n");
        let (s, _) = extract(
            &fixtures.join("solid.rar"),
            &["tiny.txt"],
            t.path(),
            ConflictPolicy::Ask,
        );
        assert_eq!((s.ok, s.failed), (1, 0));
        assert_eq!(fs::metadata(t.path().join("tiny.txt")).unwrap().len(), 9);
        let (s, _) = extract(
            &fixtures.join("method1.arj"),
            &["LICENSE"],
            t.path(),
            ConflictPolicy::Ask,
        );
        assert_eq!((s.ok, s.failed), (1, 0));
        assert_eq!(fs::metadata(t.path().join("LICENSE")).unwrap().len(), 11357);
    }
    /// Extracts `member` of `archive_path`, answering each password prompt
    /// with the next of `answers`; running out of answers cancels. Returns
    /// the summary and the `wrong` flag of every prompt.
    fn extract_with_passwords(
        archive_path: &Path,
        member: &str,
        target: &Path,
        answers: &[&str],
    ) -> (OpSummary, Vec<bool>) {
        let index = archive::Index::read(archive_path).unwrap();
        let members = vec![member.to_string()];
        let prompts = RefCell::new(Vec::new());
        let cancel = AtomicBool::new(false);
        let emit = |m: OpMessage| {
            if let OpMessage::Password { wrong, reply, .. } = m {
                let mut p = prompts.borrow_mut();
                if let Some(a) = answers.get(p.len()) {
                    reply.send(a.to_string()).unwrap();
                }
                p.push(wrong);
            }
        };
        let s = run_extract(
            &index,
            &members,
            target,
            ConflictPolicy::Ask,
            &cancel,
            &emit,
        );
        (s, prompts.into_inner())
    }

    #[test]
    fn extract_encrypted_zip_asks_for_password() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let t = tempfile::tempdir().unwrap();
        let z = fixtures.join("zipcrypto.zip");
        let (s, prompts) = extract_with_passwords(&z, "secret.txt", t.path(), &["nope", "pass123"]);
        assert_eq!((s.ok, s.failed, s.cancelled), (1, 0, false));
        assert_eq!(prompts, [false, true]);
        assert_eq!(read(&t.path().join("secret.txt")), "secret text\n");
    }

    #[test]
    fn extract_aes_zip_asks_for_password() {
        use std::io::Write;
        let t = tempfile::tempdir().unwrap();
        let z = t.path().join("aes.zip");
        let mut w = zip::ZipWriter::new(File::create(&z).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .with_aes_encryption(zip::AesMode::Aes256, "pw");
        w.start_file("a.txt", opts).unwrap();
        w.write_all(b"aes data").unwrap();
        w.finish().unwrap();
        let out = t.path().join("out");
        fs::create_dir(&out).unwrap();
        let (s, prompts) = extract_with_passwords(&z, "a.txt", &out, &["pw"]);
        assert_eq!((s.ok, s.failed), (1, 0));
        assert_eq!(prompts, [false]);
        assert_eq!(read(&out.join("a.txt")), "aes data");
    }

    #[test]
    fn extract_encrypted_7z_asks_for_password() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let t = tempfile::tempdir().unwrap();
        let a = fixtures.join("encrypted.7z");
        let (s, prompts) = extract_with_passwords(&a, "secret.txt", t.path(), &["nope", "pass123"]);
        assert_eq!((s.ok, s.failed, s.cancelled), (1, 0, false));
        assert_eq!(prompts, [false, true]);
        assert_eq!(read(&t.path().join("secret.txt")), "secret text\n");
    }

    #[test]
    fn extract_cancels_when_password_prompt_is_dismissed() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let t = tempfile::tempdir().unwrap();
        let z = fixtures.join("zipcrypto.zip");
        let (s, prompts) = extract_with_passwords(&z, "secret.txt", t.path(), &[]);
        assert!(s.cancelled);
        assert_eq!((s.ok, s.failed), (0, 0));
        assert_eq!(prompts, [false]);
        assert!(!t.path().join("secret.txt").exists());
    }
}
