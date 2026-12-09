//! Directory listing, sorting and display formatting for pane entries.

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// How a pane orders its entries. `..` always stays first and folders always
/// come before files, whatever the mode.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SortMode {
    #[default]
    Type,
    Name,
    Extension,
    Size,
    Modified,
}

impl SortMode {
    pub const ALL: [SortMode; 5] = [
        SortMode::Type,
        SortMode::Name,
        SortMode::Extension,
        SortMode::Size,
        SortMode::Modified,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Type => "Type",
            SortMode::Name => "Name",
            SortMode::Extension => "Extension",
            SortMode::Size => "Size",
            SortMode::Modified => "Modified",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub is_parent: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
    #[allow(dead_code)] // public API; not shown in the UI yet
    pub readonly: bool,
    /// Regular file with an exec bit (unix) or an executable extension (Windows).
    pub executable: bool,
}

impl Entry {
    /// Lowercase extension without the dot. Empty for directories, the parent
    /// entry, names without an extension and dotfiles such as `.bashrc`.
    pub fn extension(&self) -> String {
        if self.is_dir || self.is_parent {
            return String::new();
        }
        extension_of(&self.name)
    }

    /// `<DIR>` for folders and `..`, `<LINK>` for broken or non-directory
    /// symlinks, otherwise the uppercased extension, or `File` without one.
    pub fn type_label(&self) -> String {
        if self.is_dir || self.is_parent {
            return "<DIR>".to_string();
        }
        if self.is_symlink {
            return "<LINK>".to_string();
        }
        let ext = self.extension();
        if ext.is_empty() {
            "File".to_string()
        } else {
            ext.to_uppercase()
        }
    }

    /// The `..` entry pointing at `parent`.
    pub fn parent(parent: &Path) -> Entry {
        Entry {
            name: "..".to_string(),
            path: parent.to_path_buf(),
            is_dir: true,
            is_symlink: false,
            is_parent: true,
            size: None,
            modified: None,
            hidden: false,
            readonly: false,
            executable: false,
        }
    }

    /// Builds an entry for one path. Metadata errors leave size/modified empty
    /// instead of failing.
    #[allow(dead_code)] // public helper; list_dir uses from_dir_entry
    pub fn from_path(path: &Path) -> Entry {
        Self::from_link_meta(path, fs::symlink_metadata(path).ok())
    }

    /// Builds an entry from a `read_dir` item. `DirEntry::metadata` does not
    /// follow symlinks and is free on Windows (it comes with the listing),
    /// so only symlinks need an extra `stat`.
    fn from_dir_entry(item: &fs::DirEntry) -> Entry {
        let path = item.path();
        let link_meta = item
            .metadata()
            .ok()
            .or_else(|| fs::symlink_metadata(&path).ok());
        Self::from_link_meta(&path, link_meta)
    }

    fn from_link_meta(path: &Path, link_meta: Option<fs::Metadata>) -> Entry {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let is_symlink = link_meta
            .as_ref()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        // Follow the link for dir/size/mtime; a broken link falls back to the
        // link's own metadata.
        let meta = if is_symlink {
            fs::metadata(path).ok().or(link_meta)
        } else {
            link_meta
        };
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = match &meta {
            Some(m) if !is_dir => Some(m.len()),
            _ => None,
        };
        let modified = meta.as_ref().and_then(|m| m.modified().ok());
        let readonly = meta
            .as_ref()
            .map(|m| m.permissions().readonly())
            .unwrap_or(false);
        let hidden = name.starts_with('.') || windows_hidden(meta.as_ref());
        let executable = !is_dir && is_executable(&name, meta.as_ref());
        Entry {
            name,
            path: path.to_path_buf(),
            is_dir,
            is_symlink,
            is_parent: false,
            size,
            modified,
            hidden,
            readonly,
            executable,
        }
    }
}

#[cfg(unix)]
fn is_executable(_name: &str, meta: Option<&fs::Metadata>) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(name: &str, _meta: Option<&fs::Metadata>) -> bool {
    matches!(
        extension_of(name).as_str(),
        "exe" | "bat" | "cmd" | "com" | "ps1" | "msi"
    )
}

#[cfg(windows)]
fn windows_hidden(meta: Option<&fs::Metadata>) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    meta.map(|m| m.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0)
        .unwrap_or(false)
}

#[cfg(not(windows))]
fn windows_hidden(_meta: Option<&fs::Metadata>) -> bool {
    false
}

fn extension_of(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => name[i + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// Lists `dir`, unsorted. When `dir` has a parent, a `..` entry comes first.
/// Only failing to open `dir` itself is an error; unreadable children are
/// still listed with whatever metadata is available.
pub fn list_dir(dir: &Path, show_hidden: bool) -> io::Result<Vec<Entry>> {
    let rd = fs::read_dir(dir)?;
    let mut out = Vec::new();
    if let Some(parent) = dir.parent() {
        out.push(Entry::parent(parent));
    }
    for item in rd {
        let Ok(item) = item else { continue };
        let entry = Entry::from_dir_entry(&item);
        if entry.hidden && !show_hidden {
            continue;
        }
        out.push(entry);
    }
    Ok(out)
}

/// Case-insensitive natural comparison: digit runs compare by numeric value,
/// so `file2` sorts before `file10`. Ties fall back to a case-sensitive byte
/// comparison to keep the order total and stable.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => break,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let da = take_digits(&mut ai);
                    let db = take_digits(&mut bi);
                    let ta = da.trim_start_matches('0');
                    let tb = db.trim_start_matches('0');
                    let ord = ta
                        .len()
                        .cmp(&tb.len())
                        .then_with(|| ta.cmp(tb))
                        .then_with(|| da.len().cmp(&db.len()));
                    if ord != Ordering::Equal {
                        return ord;
                    }
                } else {
                    let la = ca.to_lowercase();
                    let lb = cb.to_lowercase();
                    let ord = la.cmp(lb);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                    ai.next();
                    bi.next();
                }
            }
        }
    }
    a.cmp(b)
}

fn take_digits(it: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut s = String::new();
    while let Some(&c) = it.peek() {
        if c.is_ascii_digit() {
            s.push(c);
            it.next();
        } else {
            break;
        }
    }
    s
}

/// Sorts in place. `..` stays first, folders come before files, and
/// `descending` only reverses the order inside each of those groups.
pub fn sort_entries(v: &mut [Entry], mode: SortMode, descending: bool) {
    v.sort_by(|a, b| {
        // Group order: parent, dirs, files. Never reversed.
        let group = |e: &Entry| -> u8 {
            if e.is_parent {
                0
            } else if e.is_dir {
                1
            } else {
                2
            }
        };
        let g = group(a).cmp(&group(b));
        if g != Ordering::Equal {
            return g;
        }
        let ord = compare_in_group(a, b, mode);
        if descending { ord.reverse() } else { ord }
    });
}

fn compare_in_group(a: &Entry, b: &Entry, mode: SortMode) -> Ordering {
    let by_name = || natural_cmp(&a.name, &b.name);
    match mode {
        SortMode::Type | SortMode::Name => by_name(),
        SortMode::Extension => natural_cmp(&a.extension(), &b.extension()).then_with(by_name),
        SortMode::Size => a
            .size
            .unwrap_or(0)
            .cmp(&b.size.unwrap_or(0))
            .then_with(by_name),
        SortMode::Modified => a.modified.cmp(&b.modified).then_with(by_name),
    }
}

/// Human-readable size with binary units: `512 B`, `1.5 KiB`, `3.2 GiB`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["k", "M", "G", "T", "P", "E"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    // Avoid printing "1024.0 k" when rounding pushes us over the boundary.
    if value >= 1023.95 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Formats as `YYYY-MM-DD HH:MM` in **UTC**.
///
/// The crate has no time-zone dependency (no chrono/time/jiff as a direct
/// dependency, and no libc for `localtime_r`), so local offsets are not
/// resolved here. Callers that know the offset can use
/// [`format_time_with_offset`].
pub fn format_time(t: SystemTime) -> String {
    format_time_with_offset(t, 0)
}

/// Formats as `YYYY-MM-DD HH:MM` after shifting by `offset_secs` from UTC
/// (positive east of Greenwich). Times before the epoch are supported.
pub fn format_time_with_offset(t: SystemTime, offset_secs: i64) -> String {
    let secs: i64 = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => {
            let d = e.duration();
            // Round toward negative infinity for sub-second pre-epoch times.
            -(d.as_secs() as i64) - i64::from(d.subsec_nanos() > 0)
        }
    };
    let secs = secs + offset_secs;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60
    )
}

/// (year, month, day, hour, minute, second) of `t` in UTC.
pub fn utc_parts(t: SystemTime) -> (i64, u32, u32, u32, u32, u32) {
    let secs = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    };
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400) as u32;
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Converts days since 1970-01-01 to a (year, month, day) proleptic Gregorian
/// date. Howard Hinnant's `civil_from_days` algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Quick-filter match, case insensitive. Without `*` or `?` the filter is a
/// prefix: "va" matches "Varu.txt". With either, it must match the whole
/// name: `*` is any run of characters, `?` is one character, so "*.png"
/// matches "a.png" but not "a.png.bak".
pub fn filter_matches(filter: &str, name: &str) -> bool {
    let pat: Vec<char> = filter.chars().flat_map(char::to_lowercase).collect();
    let name: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    if !pat.iter().any(|c| matches!(c, '*' | '?')) {
        return name.starts_with(&pat);
    }
    wildcard_match(&pat, &name)
}

/// Selection mask match (the + and - keys), case insensitive. A mask must
/// match the whole name: `*.jpg`, `img_??.png`, or a plain name. `*.*`
/// means everything, as in Total Commander, names without a dot included.
pub fn mask_matches(mask: &str, name: &str) -> bool {
    let mask = if mask == "*.*" { "*" } else { mask };
    let pat: Vec<char> = mask.chars().flat_map(char::to_lowercase).collect();
    let name: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    wildcard_match(&pat, &name)
}

/// Greedy `*`/`?` matching with backtracking to the last `*`.
fn wildcard_match(pat: &[char], name: &[char]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((sp, sn)) = star {
            p = sp + 1;
            n = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    pat[p..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn file(name: &str, size: u64, mtime: u64) -> Entry {
        Entry {
            name: name.to_string(),
            path: PathBuf::from(name),
            is_dir: false,
            is_symlink: false,
            is_parent: false,
            size: Some(size),
            modified: Some(UNIX_EPOCH + Duration::from_secs(mtime)),
            hidden: name.starts_with('.'),
            readonly: false,
            executable: false,
        }
    }

    fn dir(name: &str) -> Entry {
        Entry {
            is_dir: true,
            size: None,
            ..file(name, 0, 0)
        }
    }

    fn names(v: &[Entry]) -> Vec<&str> {
        v.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn extension_and_type_label() {
        assert_eq!(file("a.RS", 0, 0).extension(), "rs");
        assert_eq!(file("archive.tar.gz", 0, 0).extension(), "gz");
        assert_eq!(file("Makefile", 0, 0).extension(), "");
        assert_eq!(file(".bashrc", 0, 0).extension(), "");
        assert_eq!(file("trailing.", 0, 0).extension(), "");
        assert_eq!(dir("src.d").extension(), "");
        assert_eq!(file("a.rs", 0, 0).type_label(), "RS");
        assert_eq!(file("README", 0, 0).type_label(), "File");
        assert_eq!(dir("src").type_label(), "<DIR>");
        assert_eq!(Entry::parent(Path::new("/")).type_label(), "<DIR>");
        let link = Entry {
            is_symlink: true,
            ..file("l.txt", 0, 0)
        };
        assert_eq!(link.type_label(), "<LINK>");
    }

    #[test]
    fn natural_ordering() {
        assert_eq!(natural_cmp("file2", "file10"), Ordering::Less);
        assert_eq!(natural_cmp("File2", "file10"), Ordering::Less);
        assert_eq!(natural_cmp("abc", "ABD"), Ordering::Less);
        assert_eq!(natural_cmp("a", "a1"), Ordering::Less);
        assert_eq!(natural_cmp("x007", "x7"), Ordering::Greater);
        assert_eq!(natural_cmp("Same", "same"), Ordering::Less);
        assert_eq!(natural_cmp("same", "same"), Ordering::Equal);
        assert_eq!(
            natural_cmp("99999999999999999999999", "100000000000000000000000"),
            Ordering::Less
        );
    }

    #[test]
    fn sort_type_mode_dirs_first_natural() {
        let mut v = vec![
            file("b10.txt", 1, 0),
            dir("Zeta"),
            file("B2.txt", 1, 0),
            Entry::parent(Path::new("/")),
            dir("alpha"),
            file("a.txt", 1, 0),
        ];
        sort_entries(&mut v, SortMode::Type, false);
        assert_eq!(
            names(&v),
            ["..", "alpha", "Zeta", "a.txt", "B2.txt", "b10.txt"]
        );
    }

    #[test]
    fn sort_descending_keeps_groups() {
        let mut v = vec![
            file("a", 1, 0),
            dir("d1"),
            Entry::parent(Path::new("/")),
            file("b", 1, 0),
            dir("d2"),
        ];
        sort_entries(&mut v, SortMode::Name, true);
        assert_eq!(names(&v), ["..", "d2", "d1", "b", "a"]);
    }

    #[test]
    fn sort_extension_size_modified() {
        let base = vec![
            file("z.a", 30, 3),
            file("y.c", 10, 1),
            file("x.b", 20, 2),
            file("w.a", 20, 5),
            dir("dir"),
        ];
        let mut v = base.clone();
        sort_entries(&mut v, SortMode::Extension, false);
        assert_eq!(names(&v), ["dir", "w.a", "z.a", "x.b", "y.c"]);

        let mut v = base.clone();
        sort_entries(&mut v, SortMode::Size, false);
        assert_eq!(names(&v), ["dir", "y.c", "w.a", "x.b", "z.a"]);
        sort_entries(&mut v, SortMode::Size, true);
        assert_eq!(names(&v), ["dir", "z.a", "x.b", "w.a", "y.c"]);

        let mut v = base;
        sort_entries(&mut v, SortMode::Modified, false);
        assert_eq!(names(&v), ["dir", "y.c", "x.b", "z.a", "w.a"]);
    }

    #[test]
    fn list_dir_basic_and_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("file.txt"), b"hello").unwrap();
        fs::write(root.join(".hidden"), b"x").unwrap();
        fs::create_dir(root.join("sub")).unwrap();

        let v = list_dir(root, false).unwrap();
        assert!(v[0].is_parent);
        assert_eq!(v[0].name, "..");
        assert_eq!(v[0].path, root.parent().unwrap());
        let mut got: Vec<_> = v[1..].iter().map(|e| e.name.clone()).collect();
        got.sort();
        assert_eq!(got, ["file.txt", "sub"]);

        let f = v.iter().find(|e| e.name == "file.txt").unwrap();
        assert_eq!(f.size, Some(5));
        assert!(!f.is_dir && !f.is_symlink && f.modified.is_some());
        let d = v.iter().find(|e| e.name == "sub").unwrap();
        assert!(d.is_dir);
        assert_eq!(d.size, None);

        let v = list_dir(root, true).unwrap();
        let h = v.iter().find(|e| e.name == ".hidden").unwrap();
        assert!(h.hidden);
        assert_eq!(v.len(), 4);
    }

    #[test]
    fn list_dir_root_has_no_parent() {
        let root = if cfg!(windows) {
            Path::new("C:\\")
        } else {
            Path::new("/")
        };
        if let Ok(v) = list_dir(root, true) {
            assert!(v.iter().all(|e| !e.is_parent));
        }
    }

    #[test]
    fn list_dir_missing_is_error() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(list_dir(&tmp.path().join("nope"), false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn list_dir_symlinks() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("real")).unwrap();
        fs::write(root.join("f"), b"abc").unwrap();
        symlink(root.join("real"), root.join("dlink")).unwrap();
        symlink(root.join("f"), root.join("flink")).unwrap();
        symlink(root.join("missing"), root.join("broken")).unwrap();

        let v = list_dir(root, false).unwrap();
        let get = |n: &str| v.iter().find(|e| e.name == n).unwrap();
        assert!(get("dlink").is_dir && get("dlink").is_symlink);
        assert_eq!(get("dlink").type_label(), "<DIR>");
        assert!(!get("flink").is_dir && get("flink").is_symlink);
        assert_eq!(get("flink").size, Some(3));
        assert!(get("broken").is_symlink && !get("broken").is_dir);
        assert_eq!(get("broken").type_label(), "<LINK>");
    }

    #[cfg(unix)]
    #[test]
    fn list_dir_readonly_flag() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("ro");
        fs::write(&p, b"x").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
        let v = list_dir(tmp.path(), false).unwrap();
        assert!(v.iter().find(|e| e.name == "ro").unwrap().readonly);
    }

    #[cfg(unix)]
    #[test]
    fn list_dir_executable_flag() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("run.sh");
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(tmp.path().join("plain"), b"x").unwrap();
        fs::create_dir(tmp.path().join("d")).unwrap();
        let v = list_dir(tmp.path(), false).unwrap();
        let get = |n: &str| v.iter().find(|e| e.name == n).unwrap().executable;
        assert!(get("run.sh"));
        assert!(!get("plain"));
        // Directories have exec bits but are never "executable".
        assert!(!get("d"));
    }

    #[test]
    fn size_formatting() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.0 k");
        assert_eq!(format_size(1536), "1.5 k");
        assert_eq!(format_size(1024 * 1024 - 1), "1.0 M");
        assert_eq!(format_size(5 * 1024 * 1024 * 1024), "5.0 G");
        assert_eq!(format_size(u64::MAX), "16.0 E");
    }

    #[test]
    fn time_formatting() {
        assert_eq!(format_time(UNIX_EPOCH), "1970-01-01 00:00");
        // 2000-02-29 12:34:56 UTC (leap day)
        let t = UNIX_EPOCH + Duration::from_secs(951_827_696);
        assert_eq!(format_time(t), "2000-02-29 12:34");
        // 2024-12-31 23:59:59 UTC
        let t = UNIX_EPOCH + Duration::from_secs(1_735_689_599);
        assert_eq!(format_time(t), "2024-12-31 23:59");
        // Offset +2h rolls over to the next year.
        assert_eq!(format_time_with_offset(t, 7200), "2025-01-01 01:59");
        // One second before the epoch.
        let t = UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(format_time(t), "1969-12-31 23:59");
        let t = UNIX_EPOCH - Duration::from_millis(1);
        assert_eq!(format_time(t), "1969-12-31 23:59");
    }

    #[test]
    fn sort_mode_serde() {
        #[derive(Serialize, Deserialize)]
        struct W {
            m: SortMode,
        }
        let s = toml::to_string(&W {
            m: SortMode::Extension,
        })
        .unwrap();
        assert!(s.contains("\"extension\""));
        let w: W = toml::from_str("m = \"modified\"").unwrap();
        assert_eq!(w.m, SortMode::Modified);
        assert_eq!(SortMode::default(), SortMode::Type);
    }

    #[test]
    fn selection_masks_match_whole_names() {
        assert!(mask_matches("*.jpg", "A.JPG"));
        assert!(!mask_matches("*.jpg", "a.jpg.bak"));
        assert!(mask_matches("*.*", "Makefile"));
        assert!(mask_matches("*", "x"));
        assert!(mask_matches("readme.md", "README.md"));
        assert!(!mask_matches("read", "readme.md"));
        assert!(mask_matches("img_??.png", "img_01.png"));
    }

    #[test]
    fn utc_parts_of_a_known_time() {
        let t = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(utc_parts(t), (2023, 11, 14, 22, 13, 20));
    }

    #[test]
    fn quick_filter_matching() {
        assert!(filter_matches("va", "Varu.txt"));
        assert!(filter_matches("", "anything"));
        assert!(!filter_matches("va", "avad.txt"));
        for name in ["avad.txt", "varu.txt", "zzva.pic", "VA"] {
            assert!(filter_matches("*va*", name), "{name}");
        }
        assert!(!filter_matches("*va*", "vb.txt"));
        assert!(filter_matches("va*.jp*", "vacation.JPEG"));
        assert!(!filter_matches("va*.jp*", "vacation.png"));
        assert!(filter_matches("*.png", "a.png"));
        assert!(filter_matches("*.png", ".png"));
        assert!(!filter_matches("*.png", "a.png.bak"));
        assert!(filter_matches("a?c", "abc"));
        assert!(!filter_matches("a?c", "ac"));
        assert!(filter_matches("*", "x"));
        assert!(filter_matches("*a*b*", "xxaxxbxx"));
        assert!(!filter_matches("*a*b", "xxaxxbxx"));
        assert!(filter_matches("[x", "[x]"));
    }
}
