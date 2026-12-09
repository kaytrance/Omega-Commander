//! Read-only access to archives, so a pane can browse one like a folder.
//! Zip, tar, tar.gz and tar.bz2 are read with streaming decoders; 7z, RAR
//! and ARJ go through `unarc-rs`, which decodes one whole member into
//! memory at a time.
//!
//! A path inside an archive is the archive's own path with the member path
//! appended: `/home/me/photos.zip/2024/a.jpg`. [`split`] turns such a path
//! back into the archive file and the member path (`2024/a.jpg`). Member
//! paths always use `/` and never start or end with one; the archive root is
//! the empty string.
//!
//! Extracting and packing live in `ops`, next to copy and move, so they share
//! the progress, conflict and temp-file handling.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::entries::Entry;

/// Builds a [`Member`] from a zip entry (both `ZipFile` and the central
/// directory's `ZipFileEntry` have these methods, but share no trait).
macro_rules! zip_member {
    ($f:expr) => {{
        let f = &$f;
        f.name()
            .ok()
            .and_then(|name| normalize(&name, true))
            .map(|path| {
                let kind = if f.is_dir() {
                    MemberKind::Dir
                } else if f.is_symlink() {
                    MemberKind::Symlink
                } else {
                    MemberKind::File
                };
                Member {
                    path,
                    kind,
                    size: f.size(),
                    modified: f.last_modified().and_then(zip_time),
                    mode: f.unix_mode().map(|m| m & 0o7777),
                    link: None,
                }
            })
    }};
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Zip,
    Tar,
    TarGz,
    TarBz2,
    SevenZ,
    Rar,
    Arj,
}

impl Format {
    /// Whether Alt+F5 can write this format.
    pub fn can_pack(self) -> bool {
        matches!(
            self,
            Format::Zip | Format::Tar | Format::TarGz | Format::TarBz2
        )
    }

    /// The `unarc-rs` reader for formats this module does not read itself.
    fn unarc(self) -> Option<unarc_rs::unified::ArchiveFormat> {
        use unarc_rs::unified::ArchiveFormat as U;
        match self {
            Format::SevenZ => Some(U::SevenZ),
            Format::Rar => Some(U::Rar),
            Format::Arj => Some(U::Arj),
            _ => None,
        }
    }
}

/// Members of 7z, RAR and ARJ archives bigger than this are not read for
/// F3 or quick view, because `unarc-rs` holds a whole member in memory.
const MAX_UNARC_PREVIEW: u64 = 256 * 1024 * 1024;

/// The archive format a file name stands for, by extension.
pub fn format_of(path: &Path) -> Option<Format> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Some(Format::TarGz)
    } else if name.ends_with(".tar.bz2") || name.ends_with(".tbz2") || name.ends_with(".tbz") {
        Some(Format::TarBz2)
    } else if name.ends_with(".7z") {
        Some(Format::SevenZ)
    } else if name.ends_with(".rar") {
        Some(Format::Rar)
    } else if name.ends_with(".arj") {
        Some(Format::Arj)
    } else if name.ends_with(".tar") {
        Some(Format::Tar)
    } else if name.ends_with(".zip") {
        Some(Format::Zip)
    } else {
        None
    }
}

/// Splits a path that goes into an archive into the archive file and the
/// member path. The archive file itself gives an empty member path. `None`
/// when no ancestor of `path` (or `path` itself) is an archive file.
pub fn split(path: &Path) -> Option<(PathBuf, String)> {
    for anc in path.ancestors() {
        if format_of(anc).is_some() && anc.is_file() {
            let inner = member_of(anc, path)?;
            return Some((anc.to_path_buf(), inner));
        }
    }
    None
}

/// The member path of `path` inside `archive`, if it is inside it.
pub fn member_of(archive: &Path, path: &Path) -> Option<String> {
    let rest = path.strip_prefix(archive).ok()?;
    let parts: Vec<String> = rest
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

/// The path a pane shows for `inner` inside `archive`.
pub fn virtual_path(archive: &Path, inner: &str) -> PathBuf {
    if inner.is_empty() {
        archive.to_path_buf()
    } else {
        archive.join(inner)
    }
}

/// The member path of the folder that holds `inner`; empty at the root.
fn parent_of(inner: &str) -> &str {
    inner.rsplit_once('/').map_or("", |(p, _)| p)
}

fn name_of(inner: &str) -> &str {
    inner.rsplit_once('/').map_or(inner, |(_, n)| n)
}

/// Normalizes a stored member name. Rejects names that climb out of the
/// archive (`..`) or contain NUL, so nothing can be extracted outside the
/// target folder. A leading `/` or `./` is dropped. Zip names may use `\`.
fn normalize(name: &str, backslash: bool) -> Option<String> {
    if name.contains('\0') {
        return None;
    }
    let mut parts = Vec::new();
    let split: Vec<&str> = if backslash {
        name.split(['/', '\\']).collect()
    } else {
        name.split('/').collect()
    };
    for part in split {
        match part {
            "" | "." => {}
            ".." => return None,
            p => parts.push(p),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberKind {
    File,
    Dir,
    Symlink,
    /// Hard links, devices and the like: listed, never extracted.
    Other,
}

#[derive(Clone, Debug)]
pub struct Member {
    pub path: String,
    pub kind: MemberKind,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// Unix permission bits, when the archive stores them.
    pub mode: Option<u32>,
    /// Target of a symlink. Filled by [`for_each_member`] only.
    pub link: Option<String>,
}

/// Size and mtime of the archive file, to notice when it changed.
type Stamp = (u64, Option<SystemTime>);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()))
}

/// Everything listed in one archive. Reading it means a pass over the whole
/// file for tar.gz, so callers do it on a worker thread and keep the result.
#[derive(Debug)]
pub struct Index {
    pub archive: PathBuf,
    stamp: Option<Stamp>,
    members: Vec<Member>,
    /// Every folder path, including folders only implied by member paths.
    dirs: HashSet<String>,
}

impl Index {
    pub fn read(archive: &Path) -> Result<Index, String> {
        let format = format_of(archive).ok_or("not a zip, tar or tar.gz file")?;
        let stamp = stamp(archive);
        let mut members = Vec::new();
        match format {
            Format::Zip => {
                let file = BufReader::new(File::open(archive).map_err(|e| e.to_string())?);
                let zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
                for i in 0..zip.len() {
                    let entry = zip.by_index_data(i).map_err(|e| e.to_string())?;
                    if let Some(m) = zip_member!(entry) {
                        members.push(m);
                    }
                }
            }
            Format::Tar | Format::TarGz | Format::TarBz2 => {
                let mut tar = open_tar(archive, format).map_err(|e| e.to_string())?;
                for entry in tar.entries().map_err(|e| e.to_string())? {
                    let entry = entry.map_err(|e| e.to_string())?;
                    if let Some(m) = tar_member(&entry) {
                        members.push(m);
                    }
                }
            }
            Format::SevenZ | Format::Rar | Format::Arj => {
                let mut a = open_unarc(archive, format).map_err(|e| e.to_string())?;
                for entry in a.entries_iter() {
                    let entry = entry.map_err(|e| e.to_string())?;
                    if let Some(m) = unarc_member(&entry) {
                        members.push(m);
                    }
                }
            }
        }
        Ok(Index::from_members(archive, stamp, members))
    }

    fn from_members(archive: &Path, stamp: Option<Stamp>, members: Vec<Member>) -> Index {
        // The first copy of a path wins, here and when extracting.
        let mut seen = HashSet::new();
        let members: Vec<Member> = members
            .into_iter()
            .filter(|m| seen.insert(m.path.clone()))
            .collect();
        let mut dirs = HashSet::new();
        for m in &members {
            if m.kind == MemberKind::Dir {
                dirs.insert(m.path.clone());
            }
            let mut p = parent_of(&m.path);
            while !p.is_empty() && dirs.insert(p.to_string()) {
                p = parent_of(p);
            }
        }
        Index {
            archive: archive.to_path_buf(),
            stamp,
            members,
            dirs,
        }
    }

    /// Whether the archive file is unchanged since the index was read.
    pub fn is_current(&self) -> bool {
        self.stamp.is_some() && stamp(&self.archive) == self.stamp
    }

    pub fn is_dir(&self, inner: &str) -> bool {
        inner.is_empty() || self.dirs.contains(inner)
    }

    /// The listing of folder `inner`, `..` first, unsorted. `None` when the
    /// archive has no such folder.
    pub fn list(&self, inner: &str, show_hidden: bool) -> Option<Vec<Entry>> {
        if !self.is_dir(inner) {
            return None;
        }
        let parent = if inner.is_empty() {
            self.archive.parent().map(Path::to_path_buf)
        } else {
            Some(virtual_path(&self.archive, parent_of(inner)))
        };
        let mut out: Vec<Entry> = parent.iter().map(|p| Entry::parent(p)).collect();
        let mut listed = HashSet::new();
        for m in self.members.iter().filter(|m| parent_of(&m.path) == inner) {
            listed.insert(m.path.as_str());
            out.push(self.entry(&m.path, Some(m)));
        }
        for d in self.dirs.iter().filter(|d| parent_of(d) == inner) {
            if !listed.contains(d.as_str()) {
                out.push(self.entry(d, None));
            }
        }
        if !show_hidden {
            out.retain(|e| e.is_parent || !e.hidden);
        }
        Some(out)
    }

    /// A pane entry for `path`; `member` is `None` for implied folders.
    fn entry(&self, path: &str, member: Option<&Member>) -> Entry {
        let name = name_of(path).to_string();
        let is_dir = member.is_none_or(|m| m.kind == MemberKind::Dir);
        let mode = member.and_then(|m| m.mode).unwrap_or(0);
        Entry {
            hidden: name.starts_with('.'),
            name,
            path: virtual_path(&self.archive, path),
            is_dir,
            is_symlink: member.is_some_and(|m| m.kind == MemberKind::Symlink),
            is_parent: false,
            size: if is_dir { None } else { member.map(|m| m.size) },
            modified: member.and_then(|m| m.modified),
            readonly: true,
            executable: !is_dir && mode & 0o111 != 0,
        }
    }

    /// The members `inner` stands for: itself and, for a folder, everything
    /// under it.
    pub fn members_under<'a>(&'a self, inner: &'a str) -> impl Iterator<Item = &'a Member> + 'a {
        self.members
            .iter()
            .filter(move |m| is_under(&m.path, inner))
    }

    /// Total size of the files at or under `inner`.
    pub fn size_under(&self, inner: &str) -> u64 {
        self.members_under(inner)
            .filter(|m| m.kind == MemberKind::File)
            .map(|m| m.size)
            .sum()
    }
}

/// Whether member `path` is `inner` or lies inside folder `inner`.
pub fn is_under(path: &str, inner: &str) -> bool {
    inner.is_empty()
        || path == inner
        || path.len() > inner.len()
            && path.starts_with(inner)
            && path.as_bytes()[inner.len()] == b'/'
}

fn tar_member<R: Read>(e: &tar::Entry<R>) -> Option<Member> {
    let path = normalize(&e.path().ok()?.to_string_lossy(), false)?;
    let h = e.header();
    let kind = match h.entry_type() {
        t if t.is_file() || t == tar::EntryType::Continuous || t == tar::EntryType::GNUSparse => {
            MemberKind::File
        }
        t if t.is_dir() => MemberKind::Dir,
        t if t.is_symlink() => MemberKind::Symlink,
        t if t.is_hard_link() => MemberKind::Other,
        // PAX and GNU long-name headers are folded into the next entry by
        // the tar crate; anything else here (devices, FIFOs) is not listed.
        _ => return None,
    };
    let link = e
        .link_name()
        .ok()
        .flatten()
        .map(|l| l.to_string_lossy().into_owned());
    Some(Member {
        path,
        kind,
        size: if kind == MemberKind::File {
            e.size()
        } else {
            0
        },
        modified: h.mtime().ok().map(|s| UNIX_EPOCH + Duration::from_secs(s)),
        mode: h.mode().ok().map(|m| m & 0o7777),
        link,
    })
}

type Unarc = unarc_rs::unified::UnifiedArchive<BufReader<File>>;

fn open_unarc(archive: &Path, format: Format) -> io::Result<Unarc> {
    let kind = format
        .unarc()
        .ok_or_else(|| io::Error::other("not a 7z, rar or arj file"))?;
    let file = BufReader::new(File::open(archive)?);
    unarc_rs::unified::UnifiedArchive::open_with_format(file, kind).map_err(io::Error::other)
}

fn unarc_member(e: &unarc_rs::unified::ArchiveEntry) -> Option<Member> {
    use unarc_rs::unified::ArchiveEntryKind as K;
    let path = normalize(e.name(), true)?;
    let kind = match e.kind() {
        _ if e.is_directory() => MemberKind::Dir,
        K::File => MemberKind::File,
        K::Directory => MemberKind::Dir,
        K::SymbolicLink => MemberKind::Symlink,
        _ => MemberKind::Other,
    };
    let modified = e.modified_time().and_then(|t| {
        dos_time(
            t.year(),
            t.month(),
            t.day(),
            t.hour(),
            t.minute(),
            t.second(),
        )
    });
    Some(Member {
        path,
        kind,
        size: if kind == MemberKind::File {
            e.original_size()
        } else {
            0
        },
        modified,
        mode: None,
        link: e.link_target().map(str::to_string),
    })
}

fn open_tar(archive: &Path, format: Format) -> io::Result<tar::Archive<Box<dyn Read>>> {
    let file = BufReader::new(File::open(archive)?);
    let reader: Box<dyn Read> = match format {
        Format::TarGz => Box::new(flate2::read::MultiGzDecoder::new(file)),
        Format::TarBz2 => Box::new(bzip2::read::MultiBzDecoder::new(file)),
        _ => Box::new(file),
    };
    Ok(tar::Archive::new(reader))
}

/// Asks for the password of an encrypted archive. The argument is true
/// when the last password did not work. `None` means the user gave up.
pub type AskPassword<'a> = dyn FnMut(bool) -> Option<String> + 'a;

/// The error for an encrypted member when no password was given.
fn no_password() -> io::Error {
    io::Error::other("encrypted; a password is needed")
}

/// Whether `e` from `unarc-rs` says the password is missing or wrong.
fn is_password_error(e: &unarc_rs::error::ArchiveError) -> bool {
    use unarc_rs::error::ArchiveError as E;
    matches!(
        e,
        E::PasswordRequired { .. } | E::EncryptionRequired { .. } | E::InvalidPassword { .. }
    )
}

/// Streams the members of `archive` in stored order. `want` sees each
/// member path first; `f` runs only for wanted members and gets the
/// member's data (empty for folders and symlinks, whose target is in
/// [`Member::link`]). `f` returns `Ok(false)` to stop early. A path stored
/// twice is reported once, the first time, as in [`Index`].
///
/// The first encrypted member calls `ask` for a password, and a wrong
/// password calls it again. The password that works is kept for the rest
/// of the archive. When `ask` gives up, the call fails.
pub fn for_each_member(
    archive: &Path,
    want: &dyn Fn(&str) -> bool,
    ask: &mut AskPassword,
    f: &mut dyn FnMut(&Member, &mut dyn Read) -> io::Result<bool>,
) -> io::Result<()> {
    let format = format_of(archive).ok_or_else(|| io::Error::other("not an archive"))?;
    let mut seen = HashSet::new();
    let mut password: Option<String> = None;
    match format {
        Format::Zip => {
            let file = BufReader::new(File::open(archive)?);
            let mut zip = zip::ZipArchive::new(file).map_err(io::Error::other)?;
            for i in 0..zip.len() {
                let (path, encrypted) = match zip.by_index_data(i) {
                    Ok(e) => (zip_member!(e).map(|m| m.path), e.encrypted()),
                    Err(e) => return Err(io::Error::other(e)),
                };
                let Some(path) = path.filter(|p| want(p) && !seen.contains(p)) else {
                    continue;
                };
                seen.insert(path);
                if encrypted {
                    // Try the password on its own first: the file handle
                    // borrows `zip`, so it cannot be kept from a loop.
                    let mut wrong = false;
                    loop {
                        if password.is_none() || wrong {
                            password = Some(ask(wrong).ok_or_else(no_password)?);
                        }
                        let pw = password.as_deref().unwrap_or_default().as_bytes();
                        match zip.by_index_decrypt(i, pw) {
                            Ok(_) => break,
                            Err(zip::result::ZipError::InvalidPassword) => wrong = true,
                            Err(e) => return Err(io::Error::other(e)),
                        }
                    }
                }
                let mut file = match password.as_deref().filter(|_| encrypted) {
                    Some(pw) => zip.by_index_decrypt(i, pw.as_bytes()),
                    None => zip.by_index(i),
                }
                .map_err(io::Error::other)?;
                let Some(mut m) = zip_member!(file) else {
                    continue;
                };
                if m.kind == MemberKind::Symlink {
                    let mut target = String::new();
                    file.read_to_string(&mut target)?;
                    m.link = Some(target);
                }
                if !f(&m, &mut file)? {
                    break;
                }
            }
        }
        Format::SevenZ | Format::Rar | Format::Arj => {
            // Entries already handled. A failed read may leave the stream
            // in the middle of an entry, so a new password means opening
            // the archive again and skipping this many entries.
            let mut done = 0;
            'open: loop {
                let mut a = open_unarc(archive, format)?;
                if let Some(pw) = &password {
                    a.set_password(pw.clone());
                }
                let mut n = 0;
                while let Some(entry) = a.next_entry().map_err(io::Error::other)? {
                    n += 1;
                    if n <= done {
                        a.skip(&entry).map_err(io::Error::other)?;
                        continue;
                    }
                    let wanted =
                        unarc_member(&entry).filter(|m| want(&m.path) && !seen.contains(&m.path));
                    let Some(m) = wanted else {
                        a.skip(&entry).map_err(io::Error::other)?;
                        done = n;
                        continue;
                    };
                    let data = if m.kind != MemberKind::File {
                        a.skip(&entry).map_err(io::Error::other)?;
                        Vec::new()
                    } else if entry.is_encrypted() && password.is_none() {
                        password = Some(ask(false).ok_or_else(no_password)?);
                        continue 'open;
                    } else {
                        match a.read(&entry) {
                            Ok(data) => data,
                            // 7z reports a wrong password as a plain
                            // decoding error, so any failure of an
                            // encrypted entry counts as one.
                            Err(e) if entry.is_encrypted() || is_password_error(&e) => {
                                password = Some(ask(password.is_some()).ok_or_else(no_password)?);
                                continue 'open;
                            }
                            Err(e) => return Err(io::Error::other(e)),
                        }
                    };
                    done = n;
                    seen.insert(m.path.clone());
                    if !f(&m, &mut data.as_slice())? {
                        break 'open;
                    }
                }
                break;
            }
        }
        Format::Tar | Format::TarGz | Format::TarBz2 => {
            let mut tar = open_tar(archive, format)?;
            for entry in tar.entries()? {
                let mut entry = entry?;
                let Some(m) = tar_member(&entry) else {
                    continue;
                };
                if !want(&m.path) || !seen.insert(m.path.clone()) {
                    continue;
                }
                if !f(&m, &mut entry)? {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Like `viewer::read_head`, but also reads a member when `path` points
/// into an archive.
pub fn read_head(path: &Path, limit: usize) -> io::Result<(Vec<u8>, u64)> {
    if std::fs::symlink_metadata(path).is_err()
        && let Some((archive, inner)) = split(path)
        && !inner.is_empty()
    {
        return read_member_head(&archive, &inner, limit);
    }
    crate::viewer::read_head(path, limit)
}

fn read_member_head(archive: &Path, inner: &str, limit: usize) -> io::Result<(Vec<u8>, u64)> {
    if let Some(format) = format_of(archive).filter(|f| f.unarc().is_some()) {
        // Check the size before unarc-rs decodes the member into memory.
        let mut a = open_unarc(archive, format)?;
        while let Some(entry) = a.next_entry().map_err(io::Error::other)? {
            if unarc_member(&entry).is_some_and(|m| m.path == inner && m.kind == MemberKind::File)
                && entry.original_size() > MAX_UNARC_PREVIEW
            {
                return Err(io::Error::other(
                    "too big to read inside this archive; F5 extracts it",
                ));
            }
            a.skip(&entry).map_err(io::Error::other)?;
        }
    }
    let mut out: Option<io::Result<(Vec<u8>, u64)>> = None;
    for_each_member(archive, &|p| p == inner, &mut |_| None, &mut |m, data| {
        out = Some(match m.kind {
            MemberKind::File => {
                let mut buf = Vec::with_capacity(m.size.min(limit as u64) as usize);
                data.take(limit as u64).read_to_end(&mut buf).map(|_| {
                    let size = m.size.max(buf.len() as u64);
                    (buf, size)
                })
            }
            MemberKind::Dir => Err(io::Error::other("is a directory")),
            _ => Err(io::Error::other("not a regular file")),
        });
        Ok(false)
    })?;
    out.unwrap_or_else(|| {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "not found in the archive",
        ))
    })
}

/// Zip stores local time without a zone; it is read as UTC, the same way
/// the panes show times.
fn zip_time(t: zip::DateTime) -> Option<SystemTime> {
    dos_time(
        t.year(),
        t.month(),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
    )
}

/// A DOS-style date and time (zip, 7z, RAR, ARJ), read as UTC.
fn dos_time(y: u16, mo: u8, d: u8, h: u8, mi: u8, s: u8) -> Option<SystemTime> {
    if !(1..=12).contains(&mo) || d == 0 {
        return None;
    }
    let days = days_from_civil(i64::from(y), u32::from(mo), u32::from(d));
    let secs = days * 86_400 + i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(s);
    u64::try_from(secs)
        .ok()
        .map(|s| UNIX_EPOCH + Duration::from_secs(s))
}

/// The zip timestamp for `t` (UTC), when zip can store it (1980 to 2107).
pub fn to_zip_time(t: SystemTime) -> Option<zip::DateTime> {
    let (y, mo, d, h, mi, s) = crate::entries::utc_parts(t);
    zip::DateTime::from_date_and_time(
        u16::try_from(y).ok()?,
        mo as u8,
        d as u8,
        h as u8,
        mi as u8,
        s as u8,
    )
    .ok()
}

/// Days since 1970-01-01 for a proleptic Gregorian date. Howard Hinnant's
/// `days_from_civil`, the inverse of `entries::civil_from_days`.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;

    /// Writes a zip with `files` (name, content); names ending in `/` are
    /// folders.
    pub fn make_zip(path: &Path, files: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in files {
            if name.ends_with('/') {
                zip.add_directory(*name, opts).unwrap();
            } else {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(data).unwrap();
            }
        }
        zip.finish().unwrap();
    }

    pub fn make_tar_gz(path: &Path, files: &[(&str, &[u8])]) {
        let gz =
            flate2::write::GzEncoder::new(File::create(path).unwrap(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_mtime(1_700_000_000);
            h.set_cksum();
            tar.append_data(&mut h, name, *data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
    }

    fn names(v: &[Entry]) -> Vec<String> {
        let mut n: Vec<String> = v.iter().map(|e| e.name.clone()).collect();
        n.sort();
        n
    }

    #[test]
    fn formats_by_extension() {
        assert_eq!(format_of(Path::new("a.ZIP")), Some(Format::Zip));
        assert_eq!(format_of(Path::new("a.tar.gz")), Some(Format::TarGz));
        assert_eq!(format_of(Path::new("a.tgz")), Some(Format::TarGz));
        assert_eq!(format_of(Path::new("a.tar")), Some(Format::Tar));
        assert_eq!(format_of(Path::new("a.gz")), None);
        assert_eq!(format_of(Path::new("zip")), None);
    }

    #[test]
    fn normalize_rejects_escapes() {
        assert_eq!(normalize("a/b/", false).as_deref(), Some("a/b"));
        assert_eq!(normalize("./a//b", false).as_deref(), Some("a/b"));
        assert_eq!(
            normalize("/etc/passwd", false).as_deref(),
            Some("etc/passwd")
        );
        assert_eq!(normalize("a\\b", true).as_deref(), Some("a/b"));
        assert_eq!(normalize("a\\b", false).as_deref(), Some("a\\b"));
        assert_eq!(normalize("../x", false), None);
        assert_eq!(normalize("a/../../x", true), None);
        assert_eq!(normalize("./", false), None);
    }

    #[test]
    fn member_paths_under_folders() {
        assert!(is_under("a/b", "a"));
        assert!(is_under("a", "a"));
        assert!(!is_under("ab", "a"));
        assert!(is_under("x", ""));
    }

    #[test]
    fn zip_index_lists_folders_including_implied_ones() {
        let t = tempfile::tempdir().unwrap();
        let z = t.path().join("t.zip");
        make_zip(
            &z,
            &[
                ("top.txt", b"1"),
                ("docs/", b""),
                ("deep/er/x.bin", b"123"),
                (".dot", b""),
            ],
        );
        let idx = Index::read(&z).unwrap();
        assert!(idx.is_current());
        let root = idx.list("", false).unwrap();
        assert_eq!(names(&root), ["..", "deep", "docs", "top.txt"]);
        assert_eq!(root[0].path, t.path());
        assert!(names(&idx.list("", true).unwrap()).contains(&".dot".to_string()));
        let deep = idx.list("deep", false).unwrap();
        assert_eq!(names(&deep), ["..", "er"]);
        assert!(deep[1].is_dir);
        assert_eq!(deep[1].path, z.join("deep").join("er"));
        assert_eq!(deep[0].path, z);
        let er = idx.list("deep/er", false).unwrap();
        assert_eq!(er[1].size, Some(3));
        assert!(idx.list("nope", false).is_none());
        assert_eq!(idx.size_under("deep"), 3);
        assert_eq!(idx.size_under(""), 4);
    }

    #[test]
    fn split_finds_the_archive_in_a_path() {
        let t = tempfile::tempdir().unwrap();
        let z = t.path().join("t.zip");
        make_zip(&z, &[("a/b.txt", b"hi")]);
        assert_eq!(split(&z), Some((z.clone(), String::new())));
        assert_eq!(
            split(&z.join("a").join("b.txt")),
            Some((z.clone(), "a/b.txt".into()))
        );
        assert_eq!(split(t.path()), None);
        // A folder named like an archive is not one.
        let d = t.path().join("dir.zip");
        std::fs::create_dir(&d).unwrap();
        assert_eq!(split(&d.join("x")), None);
    }

    #[test]
    fn reads_member_heads_from_zip_and_tar_gz() {
        let t = tempfile::tempdir().unwrap();
        let z = t.path().join("t.zip");
        make_zip(&z, &[("a/b.txt", b"hello zip")]);
        let (data, size) = read_head(&z.join("a").join("b.txt"), 5).unwrap();
        assert_eq!((data.as_slice(), size), (&b"hello"[..], 9));
        assert!(read_head(&z.join("a"), 5).is_err());
        assert!(read_head(&z.join("missing"), 5).is_err());

        let tg = t.path().join("t.tar.gz");
        make_tar_gz(&tg, &[("x/y.txt", b"from tar")]);
        let idx = Index::read(&tg).unwrap();
        assert_eq!(names(&idx.list("x", false).unwrap()), ["..", "y.txt"]);
        let (data, _) = read_head(&tg.join("x/y.txt"), 100).unwrap();
        assert_eq!(data, b"from tar");
        // A real file is read as usual.
        let real = t.path().join("r.txt");
        std::fs::write(&real, b"real").unwrap();
        assert_eq!(read_head(&real, 100).unwrap().0, b"real");
    }

    #[test]
    fn zip_times_round_trip() {
        let t = UNIX_EPOCH + Duration::from_secs(1_700_000_000); // 2023-11-14 22:13:20
        let z = to_zip_time(t).unwrap();
        assert_eq!(
            (z.year(), z.month(), z.day(), z.hour(), z.minute()),
            (2023, 11, 14, 22, 13)
        );
        assert_eq!(zip_time(z), Some(t));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert!(to_zip_time(UNIX_EPOCH).is_none());
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    #[test]
    fn formats_read_through_unarc() {
        assert_eq!(format_of(Path::new("a.7z")), Some(Format::SevenZ));
        assert_eq!(format_of(Path::new("a.RAR")), Some(Format::Rar));
        assert_eq!(format_of(Path::new("a.arj")), Some(Format::Arj));
        assert_eq!(format_of(Path::new("a.tbz2")), Some(Format::TarBz2));
        assert!(!Format::Rar.can_pack());
        assert!(Format::TarBz2.can_pack());

        let z7 = fixture("nested.7z");
        let idx = Index::read(&z7).unwrap();
        assert_eq!(
            names(&idx.list("", false).unwrap()),
            ["..", "docs", "top.txt"]
        );
        assert_eq!(names(&idx.list("docs", false).unwrap()), ["..", "note.txt"]);
        assert_eq!(
            read_head(&z7.join("docs/note.txt"), 100).unwrap().0,
            b"seven zip\n"
        );

        let rar = fixture("solid.rar");
        let idx = Index::read(&rar).unwrap();
        assert_eq!(
            names(&idx.list("", false).unwrap()),
            ["..", "hello.txt", "tiny.txt"]
        );
        let (tiny, size) = read_head(&rar.join("tiny.txt"), 100).unwrap();
        assert_eq!((tiny.len() as u64, size), (9, 9));

        let arj = fixture("method1.arj");
        let idx = Index::read(&arj).unwrap();
        assert_eq!(names(&idx.list("", false).unwrap()), ["..", "LICENSE"]);
        let (head, size) = read_head(&arj.join("LICENSE"), 20).unwrap();
        assert_eq!((head.len(), size), (20, 11357));
    }
}
