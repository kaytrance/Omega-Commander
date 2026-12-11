//! Built-in file viewer (F3).
//!
//! Reads at most [`MAX_VIEW_BYTES`] from the start of the file on a background
//! thread, so even multi-gigabyte files open instantly. Content is shown either
//! as text (lossy UTF-8, line numbers, optional soft wrap) or as a hex dump.
//! Both modes are virtualized with `ScrollArea::show_rows`: only the visible
//! rows are laid out each frame, using precomputed row start offsets.
//!
//! Text in a few known languages gets syntax colors from `egui_extras`'
//! built-in highlighter. It runs on a background thread once per file and
//! produces color runs that each visible row slices by byte offset.

use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use eframe::egui;
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Key, Modifiers, RichText, TextStyle};
use egui_extras::syntax_highlighting::{self, CodeTheme, TokenType};

/// Maximum number of bytes read from a file for viewing.
pub const MAX_VIEW_BYTES: usize = 8 * 1024 * 1024;

/// Bytes shown per hex dump row.
pub const HEX_BYTES_PER_ROW: usize = 16;

/// Number of leading bytes inspected by [`is_binary`].
const BINARY_SAMPLE: usize = 64 * 1024;

/// In no-wrap mode, rows longer than this many bytes are cut and end with "…".
/// Laying out a multi-megabyte single line every frame would stall the UI.
const NOWRAP_MAX_BYTES: usize = 4096;

/// If the longest line is longer than this (in chars), the viewer starts in wrap mode.
const AUTO_WRAP_CHARS: usize = 2000;

const TAB_WIDTH: usize = 4;

/// Text larger than this (in bytes) is shown without syntax colors.
const HIGHLIGHT_MAX_BYTES: usize = 1024 * 1024;

/// How the content is rendered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Text,
    Hex,
}

/// File content prepared for display. Built off the UI thread.
#[derive(Debug)]
pub struct Loaded {
    /// Raw bytes (at most `MAX_VIEW_BYTES`).
    pub data: Vec<u8>,
    /// Full size of the file on disk.
    pub file_size: u64,
    /// True when `data` holds only the start of the file.
    pub truncated: bool,
    /// Binary content detected (viewer starts in hex mode).
    pub binary: bool,
    /// Display text: lossy UTF-8, tabs expanded, `\r` removed, control chars replaced.
    pub text: String,
    /// Byte offset in `text` where each line starts.
    pub line_starts: Vec<usize>,
    /// Length of the longest line, in chars.
    pub max_line_chars: usize,
}

/// Reads at most `limit` bytes from the start of `path`.
/// Returns the bytes and the full file size.
pub fn read_head(path: &Path, limit: usize) -> io::Result<(Vec<u8>, u64)> {
    // Opening a FIFO blocks until a writer appears, and devices have no
    // useful size, so only regular files are read.
    let pre = std::fs::metadata(path)?;
    if pre.is_dir() {
        return Err(io::Error::other("is a directory"));
    }
    if !pre.is_file() {
        return Err(io::Error::other(
            "not a regular file (pipe, socket or device)",
        ));
    }
    let file = File::open(path)?;
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(io::Error::other("is a directory"));
    }
    let file_size = meta.len();
    let cap = (file_size.min(limit as u64)) as usize;
    let mut data = Vec::with_capacity(cap);
    // `take` keeps us bounded even when metadata lies (procfs, growing files).
    file.take(limit as u64).read_to_end(&mut data)?;
    let file_size = file_size.max(data.len() as u64);
    Ok((data, file_size))
}

/// Heuristic binary detection on the first [`BINARY_SAMPLE`] bytes:
/// any NUL byte, more than 10% invalid UTF-8, or more than 30% control
/// characters (other than tab, newline, carriage return, form feed, escape).
pub fn is_binary(data: &[u8]) -> bool {
    let sample = &data[..data.len().min(BINARY_SAMPLE)];
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    let mut invalid = 0usize;
    let mut rest = sample;
    loop {
        match std::str::from_utf8(rest) {
            Ok(_) => break,
            Err(e) => match e.error_len() {
                Some(n) => {
                    invalid += n;
                    rest = &rest[e.valid_up_to() + n..];
                }
                // Incomplete sequence at the end: the sample cut a char in half.
                None => break,
            },
        }
    }
    let control = sample
        .iter()
        .filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0c | 0x1b))
        .count();
    invalid * 10 > sample.len() || control * 10 > sample.len() * 3
}

/// Converts raw bytes to display text: lossy UTF-8, tabs expanded to the next
/// multiple of [`TAB_WIDTH`] columns, `\r` dropped, other control chars shown as `.`.
pub fn decode_text(data: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(data);
    let mut out = String::with_capacity(lossy.len());
    let mut col = 0usize;
    for c in lossy.chars() {
        match c {
            '\n' => {
                out.push('\n');
                col = 0;
            }
            '\r' => {}
            '\t' => {
                let n = TAB_WIDTH - col % TAB_WIDTH;
                out.extend(std::iter::repeat_n(' ', n));
                col += n;
            }
            c if c.is_control() => {
                out.push('.');
                col += 1;
            }
            c => {
                out.push(c);
                col += 1;
            }
        }
    }
    out
}

/// Byte offsets where lines start. A trailing newline does not open an extra
/// empty line. Empty text has a single empty line.
pub fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' && i + 1 < text.len() {
            starts.push(i + 1);
        }
    }
    starts
}

/// End of the row starting at `starts[i]`, excluding a trailing newline.
fn row_end(text: &str, starts: &[usize], i: usize) -> usize {
    let mut end = starts.get(i + 1).copied().unwrap_or(text.len());
    if end > starts[i] && text.as_bytes()[end - 1] == b'\n' {
        end -= 1;
    }
    end
}

/// Text of row `i` (without the newline).
pub(crate) fn row_text<'a>(text: &'a str, starts: &[usize], i: usize) -> &'a str {
    &text[starts[i]..row_end(text, starts, i)]
}

/// Splits lines into visual rows of at most `cols` chars. Returns the byte
/// offset where each visual row starts. Lines whose byte length fits in
/// `cols` are not scanned, so this is cheap for ordinary text.
pub fn wrap_row_starts(text: &str, line_starts: &[usize], cols: usize) -> Vec<usize> {
    let cols = cols.max(1);
    let mut rows = Vec::with_capacity(line_starts.len());
    for i in 0..line_starts.len() {
        let start = line_starts[i];
        let end = row_end(text, line_starts, i);
        rows.push(start);
        if end - start <= cols {
            continue;
        }
        for (n, (off, _)) in text[start..end].char_indices().enumerate() {
            if n > 0 && n % cols == 0 {
                rows.push(start + off);
            }
        }
    }
    rows
}

fn max_line_chars(text: &str, line_starts: &[usize]) -> usize {
    (0..line_starts.len())
        .map(|i| {
            let s = row_text(text, line_starts, i);
            // Byte length bounds char count; count chars only when it matters.
            if s.len() <= AUTO_WRAP_CHARS {
                s.len().min(s.chars().count())
            } else {
                s.chars().count()
            }
        })
        .max()
        .unwrap_or(0)
}

/// Number of hex rows needed for `len` bytes (at least one, for the empty file).
pub fn hex_row_count(len: usize) -> usize {
    len.div_ceil(HEX_BYTES_PER_ROW).max(1)
}

/// The three columns of a hex dump row starting at `offset`:
/// offset (8 hex digits), hex bytes (two groups of 8), and ASCII (`.` for non-printables).
/// The hex column is padded so the ASCII column lines up on a short last row.
pub fn hex_line_parts(data: &[u8], offset: usize) -> (String, String, String) {
    let start = offset.min(data.len());
    let end = (offset + HEX_BYTES_PER_ROW).min(data.len());
    let chunk = &data[start..end];
    let off = format!("{offset:08X}");
    let mut hex = String::with_capacity(HEX_BYTES_PER_ROW * 3 + 1);
    for i in 0..HEX_BYTES_PER_ROW {
        if i == HEX_BYTES_PER_ROW / 2 {
            hex.push(' ');
        }
        match chunk.get(i) {
            Some(b) => hex.push_str(&format!("{b:02X}")),
            None => hex.push_str("  "),
        }
        if i + 1 < HEX_BYTES_PER_ROW {
            hex.push(' ');
        }
    }
    let ascii = chunk
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            }
        })
        .collect();
    (off, hex, ascii)
}

/// One formatted hex dump row: `OFFSET  HEX  |ASCII|`.
#[allow(dead_code)] // used by tests and kept as public API
pub fn format_hex_line(data: &[u8], offset: usize) -> String {
    let (off, hex, ascii) = hex_line_parts(data, offset);
    format!("{off}  {hex}  |{ascii}|")
}

/// Human-readable byte size used in the viewer header.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

/// Reads and prepares a file for display. Blocking; the viewer calls it on a worker thread.
pub fn load(path: &Path, limit: usize) -> Result<Loaded, String> {
    let (data, file_size) = crate::archive::read_head(path, limit).map_err(|e| e.to_string())?;
    let truncated = (data.len() as u64) < file_size;
    let binary = is_binary(&data);
    // Binary files go straight to hex; skip building a text view nobody asked for
    // yet. It is built lazily if the user switches to text mode.
    let (text, line_starts, max_chars) = if binary {
        (String::new(), vec![0], 0)
    } else {
        prepare_text(&data)
    };
    Ok(Loaded {
        data,
        file_size,
        truncated,
        binary,
        text,
        line_starts,
        max_line_chars: max_chars,
    })
}

fn prepare_text(data: &[u8]) -> (String, Vec<usize>, usize) {
    let text = decode_text(data);
    let starts = compute_line_starts(&text);
    let max = max_line_chars(&text, &starts);
    (text, starts, max)
}

/// Language name used for Markdown. `egui_extras` has no Markdown support, so
/// the viewer colors it itself (see [`push_markdown_spans`]).
const MARKDOWN: &str = "md";

/// Language for a file extension or a fenced code block's info string
/// ("rust", "python"). Names are `egui_extras`' language names, or [`MARKDOWN`].
fn language_for_name(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "c" | "h" | "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" | "c++" => Some("cpp"),
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" | "javascript"
        | "typescript" => Some("js"),
        "json" | "jsonc" | "json5" => Some("json"),
        "py" | "pyi" | "pyw" | "python" => Some("py"),
        "rs" | "rust" => Some("rs"),
        "sh" | "bash" | "zsh" | "shell" => Some("sh"),
        "sql" => Some("sql"),
        "toml" => Some("toml"),
        "yaml" | "yml" => Some("yaml"),
        "md" | "markdown" => Some(MARKDOWN),
        _ => None,
    }
}

/// Language to highlight `path` as, picked from the extension, the file name
/// or, failing that, a `#!` line. `None` means no syntax colors.
pub fn highlight_language(path: &Path, text: &str) -> Option<&'static str> {
    if let Some(lang) = path
        .extension()
        .and_then(|e| e.to_str())
        .and_then(language_for_name)
    {
        return Some(lang);
    }
    match path.file_name().and_then(|n| n.to_str()) {
        Some("Cargo.lock") => return Some("toml"),
        Some(".bashrc" | ".bash_profile" | ".profile" | ".zshrc" | "PKGBUILD") => {
            return Some("sh");
        }
        _ => {}
    }
    // "#!/bin/sh", "#!/usr/bin/env python3", "#!/usr/bin/env -S node --flag"
    let shebang = text.lines().next()?.strip_prefix("#!")?;
    let prog = shebang
        .split_whitespace()
        .map(|w| w.rsplit('/').next().unwrap_or(w))
        .find(|w| *w != "env" && !w.starts_with('-'))?;
    match prog {
        "sh" | "bash" | "zsh" | "dash" => Some("sh"),
        "node" => Some("js"),
        p if p.starts_with("python") => Some("py"),
        _ => None,
    }
}

/// Color of the text from `start` up to the next span's `start`. `None` is
/// the normal text color.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Span {
    start: usize,
    color: Option<Color32>,
}

/// Appends a span, keeping `spans` sorted and free of no-op color changes.
/// A span at the same offset as the last one replaces it.
fn push_span(spans: &mut Vec<Span>, start: usize, color: Option<Color32>) {
    if spans.last().is_some_and(|s| s.start == start) {
        spans.pop();
    }
    if spans.last().and_then(|s| s.color) != color {
        spans.push(Span { start, color });
    }
}

/// Highlights `text` as `language` and returns its color runs, sorted by
/// `start`. Uses a private egui context, so calling it from another thread
/// never locks the UI's context.
fn compute_spans(text: &str, language: &str, theme: &CodeTheme) -> Vec<Span> {
    let ctx = egui::Context::default();
    let mut spans = Vec::new();
    if language == MARKDOWN {
        push_markdown_spans(&mut spans, &ctx, text, theme);
    } else {
        push_code_spans(&mut spans, &ctx, text, 0, language, theme);
    }
    spans
}

/// Highlights `code`, which starts at byte `offset` of the whole text, with
/// `egui_extras`' highlighter.
fn push_code_spans(
    spans: &mut Vec<Span>,
    ctx: &egui::Context,
    code: &str,
    offset: usize,
    language: &str,
    theme: &CodeTheme,
) {
    let job = syntax_highlighting::highlight(ctx, &egui::Style::default(), theme, code, language);
    for section in &job.sections {
        let color = section.format.color;
        // Whitespace is transparent. Letting it keep the previous color
        // merges neighbouring runs of one color.
        if color != Color32::TRANSPARENT {
            let start: usize = section.byte_range.start.into();
            push_span(spans, offset + start, Some(color));
        }
    }
}

/// Colors for Markdown, taken from the code theme so they match other files.
struct MdColors {
    heading: Option<Color32>,
    marker: Option<Color32>,
    code: Option<Color32>,
    dim: Option<Color32>,
    emphasis: Option<Color32>,
    link: Option<Color32>,
}

/// Colors Markdown line by line: headings, block quotes, rules, list markers,
/// fenced code blocks (highlighted when the info string names a known
/// language), inline code, `**bold**`/`*italic*` and `[links](url)`.
fn push_markdown_spans(spans: &mut Vec<Span>, ctx: &egui::Context, text: &str, theme: &CodeTheme) {
    let color = |t| Some(theme.format(t).color);
    let c = MdColors {
        heading: color(TokenType::Keyword),
        marker: color(TokenType::Keyword),
        code: color(TokenType::StringLiteral),
        dim: color(TokenType::Comment),
        emphasis: color(TokenType::Function),
        link: color(TokenType::Literal),
    };
    // Open fence: its char, its length, the code language, where the code starts.
    let mut fence: Option<(u8, usize, Option<&'static str>, usize)> = None;
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        let start = pos;
        pos += line.len();
        let body = line.trim_end_matches('\n');
        let indent = body.len() - body.trim_start_matches(' ').len();
        let trimmed = &body[indent..];

        if let Some((ch, len, lang, code_start)) = fence {
            if indent < 4 && closes_fence(trimmed, ch, len) {
                if let Some(lang) = lang {
                    push_code_spans(
                        spans,
                        ctx,
                        &text[code_start..start],
                        code_start,
                        lang,
                        theme,
                    );
                }
                push_span(spans, start, c.dim);
                push_span(spans, pos, None);
                fence = None;
            }
            continue;
        }
        if indent < 4
            && let Some((ch, len, info)) = opens_fence(trimmed)
        {
            let lang = info
                .split_whitespace()
                .next()
                .and_then(language_for_name)
                .filter(|l| *l != MARKDOWN);
            push_span(spans, start, c.dim);
            push_span(spans, pos, if lang.is_some() { None } else { c.code });
            fence = Some((ch, len, lang, pos));
            continue;
        }
        let whole_line = if is_heading(trimmed) {
            Some(c.heading)
        } else if trimmed.starts_with('>') || is_rule(trimmed) {
            Some(c.dim)
        } else {
            None
        };
        if let Some(color) = whole_line {
            push_span(spans, start, color);
            push_span(spans, pos, None);
            continue;
        }
        let mut rest = start + indent;
        if let Some(n) = list_marker_len(trimmed) {
            push_span(spans, rest, c.marker);
            push_span(spans, rest + n, None);
            rest += n;
        }
        push_inline_spans(spans, &text[rest..start + body.len()], rest, &c);
    }
    // A fence left open runs to the end of the text.
    if let Some((_, _, Some(lang), code_start)) = fence {
        push_code_spans(spans, ctx, &text[code_start..], code_start, lang, theme);
    }
}

/// "```rust" or "~~~": the fence char, the fence length and the info string.
fn opens_fence(line: &str) -> Option<(u8, usize, &str)> {
    let ch = *line.as_bytes().first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = run_len(line.as_bytes(), 0, ch);
    let info = &line[len..];
    // A backtick fence's info string cannot hold backticks: "```x```" is inline code.
    (len >= 3 && !(ch == b'`' && info.contains('`'))).then_some((ch, len, info.trim()))
}

fn closes_fence(line: &str, ch: u8, len: usize) -> bool {
    let n = run_len(line.as_bytes(), 0, ch);
    n >= len && line[n..].trim().is_empty()
}

/// "# Title" up to "###### Title".
fn is_heading(line: &str) -> bool {
    let n = run_len(line.as_bytes(), 0, b'#');
    (1..=6).contains(&n)
        && line[n..]
            .chars()
            .next()
            .is_none_or(|c| c == ' ' || c == '\t')
}

/// A thematic break ("---", "* * *") or a setext heading underline ("===").
fn is_rule(line: &str) -> bool {
    let Some(ch) = line.chars().next() else {
        return false;
    };
    matches!(ch, '-' | '*' | '_' | '=')
        && line.chars().all(|c| c == ch || c == ' ')
        && line.chars().filter(|&c| c == ch).count() >= 3
}

/// Byte length of a list marker and the space after it: "- ", "* ", "+ ",
/// "1. " or "1) ".
fn list_marker_len(line: &str) -> Option<usize> {
    let b = line.as_bytes();
    let digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
    let n = match b.get(digits)? {
        b'-' | b'*' | b'+' if digits == 0 => 1,
        b'.' | b')' if (1..=9).contains(&digits) => digits + 1,
        _ => return None,
    };
    matches!(b.get(n), Some(b' ' | b'\t')).then_some(n + 1)
}

/// Number of `ch` bytes in a row starting at `b[i]`.
fn run_len(b: &[u8], i: usize, ch: u8) -> usize {
    b[i..].iter().take_while(|&&c| c == ch).count()
}

/// Colors inline code, emphasis and links in `line`, which starts at byte
/// `offset` of the whole text. All markers are ASCII, so every span starts on
/// a char boundary.
fn push_inline_spans(spans: &mut Vec<Span>, line: &str, offset: usize, c: &MdColors) {
    let b = line.as_bytes();
    let find = |from: usize, pat: &[u8]| {
        b.get(from..)
            .and_then(|tail| tail.windows(pat.len()).position(|w| w == pat))
            .map(|k| from + k)
    };
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'`' => {
                let n = run_len(b, i, b'`');
                // The closing run must have exactly the same length.
                let mut from = i + n;
                let mut close = None;
                while let Some(j) = find(from, &b[i..i + n]) {
                    let m = run_len(b, j, b'`');
                    if m == n {
                        close = Some(j);
                        break;
                    }
                    from = j + m;
                }
                match close {
                    Some(j) => {
                        push_span(spans, offset + i, c.code);
                        push_span(spans, offset + j + n, None);
                        i = j + n;
                    }
                    None => i += n,
                }
            }
            ch @ (b'*' | b'_') => {
                let run = run_len(b, i, ch);
                let n = run.min(2);
                // "_" inside a word, as in snake_case, is not emphasis.
                let intraword = |k: usize| b.get(k).is_some_and(u8::is_ascii_alphanumeric);
                let opens = b.get(i + run).is_some_and(|c| !c.is_ascii_whitespace())
                    && !(ch == b'_' && i > 0 && intraword(i - 1));
                let mut close = None;
                if opens {
                    let mut from = i + run + 1;
                    while let Some(j) = find(from, &b[i..i + n]) {
                        if !b[j - 1].is_ascii_whitespace() && !(ch == b'_' && intraword(j + n)) {
                            close = Some(j);
                            break;
                        }
                        from = j + 1;
                    }
                }
                match close {
                    Some(j) => {
                        push_span(spans, offset + i, c.emphasis);
                        push_span(spans, offset + j + n, None);
                        i = j + n;
                    }
                    None => i += run,
                }
            }
            b'[' => {
                let link = find(i + 1, b"](").and_then(|k| Some((k, find(k + 2, b")")?)));
                match link {
                    Some((k, end)) => {
                        // Include the "!" of an image.
                        let from = if i > 0 && b[i - 1] == b'!' { i - 1 } else { i };
                        push_span(spans, offset + from, c.link);
                        push_span(spans, offset + k + 1, c.dim);
                        push_span(spans, offset + end + 1, None);
                        i = end + 1;
                    }
                    None => i += 1,
                }
            }
            _ => i += 1,
        }
    }
}

/// Splits the text at `start..start + len` into colored runs. Ranges are
/// relative to `start`. Text outside any colored span gets `default`.
fn row_runs(
    spans: &[Span],
    start: usize,
    len: usize,
    default: Color32,
) -> Vec<(Range<usize>, Color32)> {
    let end = start + len;
    let mut i = spans.partition_point(|s| s.start <= start);
    let mut color = if i == 0 { None } else { spans[i - 1].color };
    let mut pos = start;
    let mut runs = Vec::new();
    while pos < end {
        let next = spans.get(i).map_or(end, |s| s.start.min(end));
        runs.push((pos - start..next - start, color.unwrap_or(default)));
        if next < end {
            color = spans[i].color;
            i += 1;
        }
        pos = next;
    }
    runs
}

/// Syntax colors for the text view.
enum Highlight {
    /// Not computed yet, or the dark/light theme changed since.
    Stale,
    /// No colors for this file: unknown language, binary, or too large.
    Off,
    Pending {
        dark: bool,
        rx: Receiver<Vec<Span>>,
    },
    Ready {
        dark: bool,
        spans: Vec<Span>,
    },
}

enum State {
    Loading(Receiver<Result<Loaded, String>>),
    Ready(Box<Loaded>),
    Failed(String),
}

/// The F3 viewer. Create with [`Viewer::open`], draw every frame with
/// [`Viewer::show`] until it returns `false`.
pub struct Viewer {
    path: PathBuf,
    state: State,
    mode: ViewMode,
    wrap: bool,
    /// Text built lazily for binary files when switching to text mode.
    text_ready: bool,
    /// Visual row starts for wrap mode, and the column count they were built for.
    wrap_rows: Vec<usize>,
    wrap_cols: usize,
    /// Pending scroll offset to apply next frame (keyboard navigation).
    scroll_to: Option<f32>,
    last_offset: f32,
    last_view_height: f32,
    last_content_height: f32,
    reset_scroll: bool,
    highlight: Highlight,
}

impl Viewer {
    /// Starts loading `path` on a background thread and returns immediately.
    pub fn open(path: &Path) -> Viewer {
        let (tx, rx) = mpsc::channel();
        let p = path.to_path_buf();
        std::thread::Builder::new()
            .name("viewer-load".into())
            .spawn(move || {
                let _ = tx.send(load(&p, MAX_VIEW_BYTES));
            })
            .map(|_| ())
            .unwrap_or_else(|e| eprintln!("viewer: cannot spawn loader thread: {e}"));
        Self::with_state(path, State::Loading(rx))
    }

    /// Loads synchronously with a custom byte limit. Used by tests.
    #[cfg(test)]
    pub fn open_sync(path: &Path, limit: usize) -> Viewer {
        let state = match load(path, limit) {
            Ok(l) => State::Ready(Box::new(l)),
            Err(e) => State::Failed(e),
        };
        let mut v = Self::with_state(path, State::Failed(String::new()));
        v.set_state(state);
        v
    }

    fn with_state(path: &Path, state: State) -> Viewer {
        Viewer {
            path: path.to_path_buf(),
            state,
            mode: ViewMode::Text,
            wrap: false,
            text_ready: false,
            wrap_rows: Vec::new(),
            wrap_cols: 0,
            scroll_to: None,
            last_offset: 0.0,
            last_view_height: 0.0,
            last_content_height: 0.0,
            reset_scroll: true,
            highlight: Highlight::Stale,
        }
    }

    fn set_state(&mut self, state: State) {
        if let State::Ready(l) = &state {
            self.mode = if l.binary {
                ViewMode::Hex
            } else {
                ViewMode::Text
            };
            self.text_ready = !l.binary;
            self.wrap = l.max_line_chars > AUTO_WRAP_CHARS;
        }
        self.state = state;
        self.wrap_cols = 0;
        self.reset_scroll = true;
        self.highlight = Highlight::Stale;
    }

    #[allow(dead_code)] // accessor used by tests
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[allow(dead_code)] // accessor used by tests
    pub fn mode(&self) -> ViewMode {
        self.mode
    }

    #[allow(dead_code)] // accessor used by tests
    pub fn wrap(&self) -> bool {
        self.wrap
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.state, State::Loading(_))
    }

    /// Loaded content, if loading finished successfully.
    pub fn loaded(&self) -> Option<&Loaded> {
        match &self.state {
            State::Ready(l) => Some(l),
            _ => None,
        }
    }

    #[allow(dead_code)] // accessor used by tests
    pub fn error(&self) -> Option<&str> {
        match &self.state {
            State::Failed(e) => Some(e),
            _ => None,
        }
    }

    /// True when only the start of the file is shown.
    pub fn is_truncated(&self) -> bool {
        self.loaded().is_some_and(|l| l.truncated)
    }

    /// Switches between text and hex mode.
    pub fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            ViewMode::Text => ViewMode::Hex,
            ViewMode::Hex => ViewMode::Text,
        };
        if self.mode == ViewMode::Text {
            self.ensure_text();
        }
        self.reset_scroll = true;
    }

    pub fn toggle_wrap(&mut self) {
        self.wrap = !self.wrap;
        self.wrap_cols = 0;
        self.reset_scroll = true;
    }

    fn ensure_text(&mut self) {
        if self.text_ready {
            return;
        }
        if let State::Ready(l) = &mut self.state {
            let (text, starts, max) = prepare_text(&l.data);
            l.text = text;
            l.line_starts = starts;
            l.max_line_chars = max;
            self.text_ready = true;
            self.wrap_cols = 0;
        }
    }

    /// Starts, polls or restarts syntax highlighting for the text view.
    fn update_highlight(&mut self, ui: &egui::Ui) {
        let dark = ui.visuals().dark_mode;
        match &self.highlight {
            Highlight::Off => return,
            Highlight::Ready { dark: d, .. } if *d == dark => return,
            Highlight::Pending { dark: d, rx } if *d == dark => {
                self.highlight = match rx.try_recv() {
                    Ok(spans) => Highlight::Ready { dark, spans },
                    Err(TryRecvError::Disconnected) => Highlight::Off,
                    Err(TryRecvError::Empty) => {
                        ui.ctx().request_repaint_after(Duration::from_millis(30));
                        return;
                    }
                };
                return;
            }
            _ => {}
        }
        let State::Ready(l) = &self.state else { return };
        let lang = if l.binary || l.text.len() > HIGHLIGHT_MAX_BYTES {
            None
        } else {
            highlight_language(&self.path, &l.text)
        };
        let Some(lang) = lang else {
            self.highlight = Highlight::Off;
            return;
        };
        let text = l.text.clone();
        let theme = CodeTheme::from_style(ui.style());
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("viewer-highlight".into())
            .spawn(move || {
                let _ = tx.send(compute_spans(&text, lang, &theme));
            });
        self.highlight = match spawned {
            Ok(_) => {
                ui.ctx().request_repaint_after(Duration::from_millis(30));
                Highlight::Pending { dark, rx }
            }
            Err(e) => {
                eprintln!("viewer: cannot spawn highlighter thread: {e}");
                Highlight::Off
            }
        };
    }

    /// Short status line, e.g. "showing first 8.0 MiB of 2.0 GiB".
    pub fn status_text(&self) -> String {
        match &self.state {
            State::Loading(_) => "loading…".to_owned(),
            State::Failed(e) => format!("error: {e}"),
            State::Ready(l) => {
                let lines = if self.mode == ViewMode::Text && self.text_ready {
                    format!(", {} lines", l.line_starts.len())
                } else {
                    String::new()
                };
                if l.truncated {
                    format!(
                        "showing first {} of {}{lines}",
                        human_size(l.data.len() as u64),
                        human_size(l.file_size)
                    )
                } else {
                    format!("{}{lines}", human_size(l.file_size))
                }
            }
        }
    }

    fn poll(&mut self) {
        if let State::Loading(rx) = &self.state {
            let next = match rx.try_recv() {
                Ok(Ok(l)) => Some(State::Ready(Box::new(l))),
                Ok(Err(e)) => Some(State::Failed(e)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(State::Failed("loader thread stopped unexpectedly".into()))
                }
            };
            if let Some(s) = next {
                self.set_state(s);
            }
        }
    }

    /// Handles viewer keys. Returns false when the viewer should close.
    /// Keys are consumed so the file panes underneath do not react to them.
    fn handle_keys(&mut self, ui: &mut egui::Ui, row_h: f32) -> bool {
        let mut open = true;
        let mut toggle_mode = false;
        let mut toggle_wrap = false;
        let mut delta: Option<f32> = None;
        let mut jump: Option<f32> = None;
        let page = (self.last_view_height - row_h).max(row_h);
        ui.input_mut(|i| {
            for key in [Key::Escape, Key::F3, Key::Q] {
                if i.consume_key(Modifiers::NONE, key) {
                    open = false;
                }
            }
            if i.consume_key(Modifiers::NONE, Key::F4) || i.consume_key(Modifiers::NONE, Key::H) {
                toggle_mode = true;
            }
            if i.consume_key(Modifiers::NONE, Key::W) {
                toggle_wrap = true;
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                delta = Some(row_h);
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                delta = Some(-row_h);
            }
            if i.consume_key(Modifiers::NONE, Key::PageDown)
                || i.consume_key(Modifiers::NONE, Key::Space)
            {
                delta = Some(page);
            }
            if i.consume_key(Modifiers::NONE, Key::PageUp) {
                delta = Some(-page);
            }
            if i.consume_key(Modifiers::NONE, Key::Home) {
                jump = Some(0.0);
            }
            if i.consume_key(Modifiers::NONE, Key::End) {
                jump = Some(f32::MAX);
            }
        });
        if toggle_mode {
            self.toggle_mode();
        }
        if toggle_wrap && self.mode == ViewMode::Text {
            self.toggle_wrap();
        }
        let max = (self.last_content_height - self.last_view_height).max(0.0);
        if let Some(d) = delta {
            self.scroll_to = Some((self.last_offset + d).clamp(0.0, max));
        }
        if let Some(j) = jump {
            self.scroll_to = Some(j.min(max));
        }
        open
    }

    /// Draws the viewer over the whole area of `ui` (call it instead of the
    /// panes while the viewer is open). Returns false once the user closes it.
    pub fn show(&mut self, ui: &mut egui::Ui) -> bool {
        self.poll();
        if self.is_loading() {
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }
        let font_id = TextStyle::Monospace.resolve(ui.style());
        let row_h = ui.text_style_height(&TextStyle::Monospace);
        let mut open = self.handle_keys(ui, row_h);

        egui::Panel::top("viewer_header").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(self.path.display().to_string()).strong());
                ui.separator();
                let status = self.status_text();
                if self.is_truncated() {
                    ui.label(RichText::new(status).color(ui.visuals().warn_fg_color));
                } else {
                    ui.label(status);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("✖ Close").clicked() {
                        open = false;
                    }
                    let ready = self.loaded().is_some();
                    let text_mode = self.mode == ViewMode::Text;
                    if ui
                        .add_enabled(
                            ready && text_mode,
                            egui::Button::selectable(self.wrap, "Wrap"),
                        )
                        .clicked()
                    {
                        self.toggle_wrap();
                    }
                    if ui
                        .add_enabled(ready, egui::Button::selectable(!text_mode, "Hex"))
                        .clicked()
                        && text_mode
                    {
                        self.toggle_mode();
                    }
                    if ui
                        .add_enabled(ready, egui::Button::selectable(text_mode, "Text"))
                        .clicked()
                        && !text_mode
                    {
                        self.toggle_mode();
                    }
                });
            });
        });
        egui::Panel::bottom("viewer_footer").show(ui, |ui| {
            ui.label(
                RichText::new(
                    "Esc/F3/q close   F4/h text/hex   w wrap   ↑↓ PgUp PgDn Space Home End scroll",
                )
                .weak(),
            );
        });
        egui::CentralPanel::default().show(ui, |ui| match &self.state {
            State::Loading(_) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading…");
                });
            }
            State::Failed(e) => {
                let msg = format!("Cannot open {}: {e}", self.path.display());
                ui.colored_label(ui.visuals().error_fg_color, msg);
            }
            State::Ready(_) => match self.mode {
                ViewMode::Text => self.show_text(ui, &font_id, row_h),
                ViewMode::Hex => self.show_hex(ui, &font_id, row_h),
            },
        });
        open
    }

    fn scroll_area(&mut self, wrap: bool) -> egui::ScrollArea {
        let base = if wrap {
            egui::ScrollArea::vertical()
        } else {
            egui::ScrollArea::both()
        };
        let mut area = base
            .id_salt(("viewer_scroll", self.mode == ViewMode::Hex, wrap))
            .auto_shrink([false, false]);
        if self.reset_scroll {
            self.reset_scroll = false;
            self.scroll_to.get_or_insert(0.0);
        }
        if let Some(y) = self.scroll_to.take() {
            area = area.vertical_scroll_offset(y);
        }
        area
    }

    fn remember_scroll<R>(&mut self, out: &egui::scroll_area::ScrollAreaOutput<R>) {
        self.last_offset = out.state.clamped_offset().y;
        self.last_view_height = out.inner_rect.height();
        self.last_content_height = out.content_size.y;
    }

    fn show_text(&mut self, ui: &mut egui::Ui, font_id: &FontId, row_h: f32) {
        let fg = ui.visuals().text_color();
        let weak = ui.visuals().weak_text_color();
        self.update_highlight(ui);
        let State::Ready(l) = &self.state else { return };
        let digits = l.line_starts.len().to_string().len();
        let gutter_chars = digits + 1;

        if self.wrap {
            let char_w = ui.ctx().fonts_mut(|f| f.glyph_width(font_id, '0')).max(1.0);
            let avail = ui.available_width() - ui.spacing().scroll.bar_width - 4.0;
            let cols = ((avail / char_w) as usize)
                .saturating_sub(gutter_chars)
                .max(8);
            if cols != self.wrap_cols {
                self.wrap_rows = wrap_row_starts(&l.text, &l.line_starts, cols);
                self.wrap_cols = cols;
            }
        }
        let wrap = self.wrap;
        let area = self.scroll_area(wrap);
        let State::Ready(l) = &self.state else { return };
        let rows: &[usize] = if wrap {
            &self.wrap_rows
        } else {
            &l.line_starts
        };
        let text = l.text.as_str();
        let line_starts = l.line_starts.as_slice();
        let spans: &[Span] = match &self.highlight {
            Highlight::Ready { spans, .. } => spans,
            _ => &[],
        };

        let out = area.show_rows(ui, row_h, rows.len(), |ui, range| {
            for r in range {
                let start = rows[r];
                let mut s = row_text(text, rows, r);
                let mut cut = false;
                if !wrap && s.len() > NOWRAP_MAX_BYTES {
                    s = &s[..s.floor_char_boundary(NOWRAP_MAX_BYTES)];
                    cut = true;
                }
                // Line number only on the first visual row of a line.
                let gutter = match line_starts.binary_search(&start) {
                    Ok(line) => format!("{:>digits$} ", line + 1),
                    Err(_) => " ".repeat(gutter_chars),
                };
                let mut job = LayoutJob::default();
                job.append(&gutter, 0.0, fmt(font_id, weak));
                for (range, color) in row_runs(spans, start, s.len(), fg) {
                    job.append(&s[range], 0.0, fmt(font_id, color));
                }
                if cut {
                    job.append("…", 0.0, fmt(font_id, weak));
                }
                ui.add(egui::Label::new(job).extend());
            }
        });
        self.remember_scroll(&out);
    }

    fn show_hex(&mut self, ui: &mut egui::Ui, font_id: &FontId, row_h: f32) {
        let fg = ui.visuals().text_color();
        let weak = ui.visuals().weak_text_color();
        let accent = ui.visuals().hyperlink_color;
        let area = self.scroll_area(false);
        let State::Ready(l) = &self.state else { return };
        let data = l.data.as_slice();
        let out = area.show_rows(ui, row_h, hex_row_count(data.len()), |ui, range| {
            for r in range {
                let (off, hex, ascii) = hex_line_parts(data, r * HEX_BYTES_PER_ROW);
                let mut job = LayoutJob::default();
                job.append(&off, 0.0, fmt(font_id, weak));
                job.append(&hex, 16.0, fmt(font_id, fg));
                job.append(&ascii, 16.0, fmt(font_id, accent));
                ui.add(egui::Label::new(job).extend());
            }
        });
        self.remember_scroll(&out);
    }
}

fn fmt(font_id: &FontId, color: Color32) -> TextFormat {
    TextFormat {
        font_id: font_id.clone(),
        color,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_file(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
        let p = dir.join(name);
        File::create(&p).unwrap().write_all(data).unwrap();
        p
    }

    #[test]
    fn binary_detection() {
        assert!(!is_binary(b""));
        assert!(!is_binary(b"hello\nworld\n"));
        assert!(!is_binary("Привет, мир! ünïcödé\t\r\n".as_bytes()));
        assert!(!is_binary(b"\x1b[31mred\x1b[0m\n"));
        assert!(is_binary(b"abc\0def"));
        assert!(is_binary(&[0xff, 0xfe, 0xfd, 0xfc, 0x80, 0x81, b'a', b'b']));
        assert!(is_binary(&[1, 2, 3, 4, 5, 6, b'a', b'b']));
        // A few stray invalid bytes in mostly-text content stay text.
        let mut mostly = b"plain text line\n".repeat(50);
        mostly.push(0xff);
        assert!(!is_binary(&mostly));
    }

    #[test]
    fn binary_detection_ignores_cut_utf8_at_sample_end() {
        // Multi-byte char split by the sample/limit boundary is not "invalid".
        let s = "ж".repeat(10);
        let bytes = &s.as_bytes()[..s.len() - 1];
        assert!(!is_binary(bytes));
    }

    #[test]
    fn hex_line_full_row() {
        let data: Vec<u8> = (0x41..0x51).collect(); // 'A'..='P'
        assert_eq!(
            format_hex_line(&data, 0),
            "00000000  41 42 43 44 45 46 47 48  49 4A 4B 4C 4D 4E 4F 50  |ABCDEFGHIJKLMNOP|"
        );
    }

    #[test]
    fn hex_line_partial_row_and_nonprintable() {
        let mut data = vec![0u8; 16];
        data.extend_from_slice(&[b'h', b'i', 0x00, 0x7f, b' ']);
        let line = format_hex_line(&data, 16);
        assert_eq!(
            line,
            "00000010  68 69 00 7F 20                                    |hi.. |"
        );
        // ASCII column aligns with a full row.
        let full = format_hex_line(&data, 0);
        assert_eq!(line.find('|'), full.find('|'));
    }

    #[test]
    fn hex_row_counts() {
        assert_eq!(hex_row_count(0), 1);
        assert_eq!(hex_row_count(1), 1);
        assert_eq!(hex_row_count(16), 1);
        assert_eq!(hex_row_count(17), 2);
        assert_eq!(hex_line_parts(&[], 0).1.trim(), "");
    }

    #[test]
    fn decode_expands_tabs_and_strips_cr() {
        assert_eq!(decode_text(b"a\tb\r\n\tc"), "a   b\n    c");
        assert_eq!(decode_text(b"ab\x07c"), "ab.c");
        assert_eq!(decode_text(&[b'a', 0xff, b'b']), "a\u{FFFD}b");
    }

    #[test]
    fn line_starts_basic() {
        assert_eq!(compute_line_starts(""), vec![0]);
        assert_eq!(compute_line_starts("abc"), vec![0]);
        assert_eq!(compute_line_starts("abc\n"), vec![0]);
        assert_eq!(compute_line_starts("a\nbc\n\nd"), vec![0, 2, 5, 6]);
        let t = "a\nbc\n\nd";
        let s = compute_line_starts(t);
        let rows: Vec<&str> = (0..s.len()).map(|i| row_text(t, &s, i)).collect();
        assert_eq!(rows, vec!["a", "bc", "", "d"]);
    }

    #[test]
    fn wrapping_by_chars() {
        let t = "abcdefghij\nxy\n";
        let ls = compute_line_starts(t);
        let rows = wrap_row_starts(t, &ls, 4);
        let texts: Vec<&str> = (0..rows.len()).map(|i| row_text(t, &rows, i)).collect();
        assert_eq!(texts, vec!["abcd", "efgh", "ij", "xy"]);
        // Exact multiple does not produce an empty trailing row.
        let t2 = "abcdefgh";
        let rows2 = wrap_row_starts(t2, &compute_line_starts(t2), 4);
        assert_eq!(rows2, vec![0, 4]);
    }

    #[test]
    fn wrapping_counts_chars_not_bytes() {
        // 6 Cyrillic chars = 12 bytes; fits in 6 columns as one row.
        let t = "привет\nмир мир мир";
        let ls = compute_line_starts(t);
        let rows = wrap_row_starts(t, &ls, 6);
        let texts: Vec<&str> = (0..rows.len()).map(|i| row_text(t, &rows, i)).collect();
        assert_eq!(texts, vec!["привет", "мир ми", "р мир"]);
    }

    #[test]
    fn read_head_is_bounded_and_reports_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_file(dir.path(), "big.txt", &b"0123456789\n".repeat(1000));
        let (data, size) = read_head(&p, 100).unwrap();
        assert_eq!(data.len(), 100);
        assert_eq!(size, 11_000);

        let l = load(&p, 100).unwrap();
        assert!(l.truncated);
        assert!(!l.binary);
        assert_eq!(l.file_size, 11_000);

        let full = load(&p, MAX_VIEW_BYTES).unwrap();
        assert!(!full.truncated);
        assert_eq!(full.line_starts.len(), 1000);
    }

    #[cfg(unix)]
    #[test]
    fn read_head_refuses_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&p)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return; // no mkfifo on this system
        }
        // Would block forever in File::open if the FIFO were opened.
        assert!(read_head(&p, 100).is_err());
    }

    #[test]
    fn sparse_huge_file_reads_only_limit() {
        // A 3 GiB sparse file: must not be read in full.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("huge.bin");
        let f = File::create(&p).unwrap();
        f.set_len(3 * 1024 * 1024 * 1024).unwrap();
        let v = Viewer::open_sync(&p, 4096);
        let l = v.loaded().unwrap();
        assert_eq!(l.data.len(), 4096);
        assert!(v.is_truncated());
        assert!(l.binary); // all zero bytes
        assert_eq!(v.mode(), ViewMode::Hex);
        let status = v.status_text();
        assert!(
            status.contains("showing first 4.0 KiB of 3.0 GiB"),
            "{status}"
        );
    }

    #[test]
    fn viewer_modes_and_toggles() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_file(dir.path(), "a.rs", b"fn main() {}\n");
        let mut v = Viewer::open_sync(&p, MAX_VIEW_BYTES);
        assert_eq!(v.mode(), ViewMode::Text);
        assert!(!v.is_truncated());
        assert!(!v.wrap());
        v.toggle_mode();
        assert_eq!(v.mode(), ViewMode::Hex);
        v.toggle_mode();
        assert_eq!(v.mode(), ViewMode::Text);
        v.toggle_wrap();
        assert!(v.wrap());
        assert!(v.status_text().contains("1 lines"));
    }

    #[test]
    fn binary_file_builds_text_lazily() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_file(dir.path(), "x.bin", b"ab\0cd\nef");
        let mut v = Viewer::open_sync(&p, MAX_VIEW_BYTES);
        assert_eq!(v.mode(), ViewMode::Hex);
        assert!(v.loaded().unwrap().text.is_empty());
        v.toggle_mode();
        assert_eq!(v.mode(), ViewMode::Text);
        assert_eq!(v.loaded().unwrap().text, "ab.cd\nef");
        assert_eq!(v.loaded().unwrap().line_starts, vec![0, 6]);
    }

    #[test]
    fn long_single_line_auto_wraps() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_file(dir.path(), "min.js", &b"x".repeat(AUTO_WRAP_CHARS + 1));
        let v = Viewer::open_sync(&p, MAX_VIEW_BYTES);
        assert!(v.wrap());
    }

    #[test]
    fn errors_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let v = Viewer::open_sync(&dir.path().join("missing"), MAX_VIEW_BYTES);
        assert!(v.error().is_some());
        let v = Viewer::open_sync(dir.path(), MAX_VIEW_BYTES);
        assert!(v.error().unwrap().contains("directory"));
    }

    #[test]
    fn background_open_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_file(dir.path(), "t.txt", b"one\ntwo\n");
        let mut v = Viewer::open(&p);
        for _ in 0..200 {
            v.poll();
            if !v.is_loading() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(v.loaded().unwrap().line_starts.len(), 2);
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(8 * 1024 * 1024), "8.0 MiB");
    }

    #[test]
    fn highlight_language_from_extension_name_and_shebang() {
        let lang = |name: &str, text: &str| highlight_language(Path::new(name), text);
        assert_eq!(lang("main.RS", ""), Some("rs"));
        assert_eq!(lang("a/b/conf.yml", ""), Some("yaml"));
        assert_eq!(lang("Cargo.lock", ""), Some("toml"));
        assert_eq!(lang(".bashrc", ""), Some("sh"));
        assert_eq!(lang("run", "#!/usr/bin/env python3\nprint()"), Some("py"));
        assert_eq!(lang("run", "#!/bin/bash -e\n"), Some("sh"));
        assert_eq!(lang("run", "#!/usr/bin/env -S node --x\n"), Some("js"));
        assert_eq!(lang("notes.txt", "plain"), None);
        assert_eq!(lang("run", "#!/usr/bin/perl\n"), None);
    }

    #[test]
    fn spans_color_keywords_comments_and_strings() {
        let theme = CodeTheme::dark(12.0);
        let text = "fn main() { // hi\n    let s = \"x\";\n}\n";
        let spans = compute_spans(text, "rs", &theme);
        let color_at = |needle: &str| {
            let at = text.find(needle).unwrap();
            row_runs(&spans, at, 1, Color32::RED)[0].1
        };
        assert_eq!(color_at("fn"), color_at("let"));
        assert_ne!(color_at("fn"), color_at("// hi"));
        assert_ne!(color_at("\"x\""), color_at("fn"));
        assert_ne!(color_at("\"x\""), color_at("// hi"));
        assert!(spans.windows(2).all(|w| w[0].start < w[1].start));
    }

    #[test]
    fn row_runs_cover_the_row_and_split_at_spans() {
        let a = Color32::RED;
        let b = Color32::BLUE;
        let spans = [
            Span {
                start: 2,
                color: Some(a),
            },
            Span {
                start: 6,
                color: Some(b),
            },
        ];
        let fg = Color32::WHITE;
        assert_eq!(
            row_runs(&spans, 0, 8, fg),
            vec![(0..2, fg), (2..6, a), (6..8, b)]
        );
        // A row starting inside a span keeps that span's color.
        assert_eq!(row_runs(&spans, 4, 3, fg), vec![(0..2, a), (2..3, b)]);
        assert_eq!(row_runs(&spans, 7, 0, fg), vec![]);
        assert_eq!(row_runs(&[], 3, 4, fg), vec![(0..4, fg)]);
    }

    #[test]
    fn markdown_colors_block_and_inline_elements() {
        let theme = CodeTheme::dark(12.0);
        let tc = |t| theme.format(t).color;
        let fg = Color32::RED;
        let text = "# Title\n\
                    Plain `code` and **bold** and *it* and snake_case_name.\n\
                    - item [link](http://x)\n\
                    > quote\n\
                    ```rust\n\
                    fn main() {}\n\
                    ```\n\
                    ```\n\
                    raw text\n\
                    ```\n\
                    after\n";
        assert_eq!(
            highlight_language(Path::new("README.md"), text),
            Some(MARKDOWN)
        );
        let spans = compute_spans(text, MARKDOWN, &theme);
        let color_at = |needle: &str| {
            let at = text.find(needle).unwrap();
            row_runs(&spans, at, 1, fg)[0].1
        };
        assert_eq!(color_at("# Title"), tc(TokenType::Keyword));
        assert_eq!(color_at("Plain"), fg);
        assert_eq!(color_at("`code`"), tc(TokenType::StringLiteral));
        assert_eq!(color_at("**bold**"), tc(TokenType::Function));
        assert_eq!(color_at("*it*"), tc(TokenType::Function));
        assert_eq!(color_at("snake_case_name"), fg);
        assert_eq!(color_at("- item"), tc(TokenType::Keyword));
        assert_eq!(color_at("item"), fg);
        assert_eq!(color_at("[link]"), tc(TokenType::Literal));
        assert_eq!(color_at("(http"), tc(TokenType::Comment));
        assert_eq!(color_at("> quote"), tc(TokenType::Comment));
        assert_eq!(color_at("```rust"), tc(TokenType::Comment));
        assert_eq!(color_at("fn main"), tc(TokenType::Keyword));
        assert_eq!(color_at("raw text"), tc(TokenType::StringLiteral));
        assert_eq!(color_at("after"), fg);
        assert!(spans.windows(2).all(|w| w[0].start < w[1].start));
    }

    #[test]
    fn markdown_line_helpers() {
        assert!(is_heading("###### six"));
        assert!(is_heading("#"));
        assert!(!is_heading("####### seven"));
        assert!(!is_heading("#hashtag"));
        assert!(is_rule("---"));
        assert!(is_rule("* * *"));
        assert!(!is_rule("--"));
        assert_eq!(list_marker_len("- x"), Some(2));
        assert_eq!(list_marker_len("12. x"), Some(4));
        assert_eq!(list_marker_len("-x"), None);
        assert_eq!(opens_fence("~~~~ py"), Some((b'~', 4, "py")));
        assert_eq!(opens_fence("```a`b"), None);
        assert!(closes_fence("`````", b'`', 3));
        assert!(!closes_fence("``", b'`', 3));
        assert!(!closes_fence("``` x", b'`', 3));
    }

    #[test]
    fn markdown_unclosed_fence_runs_to_the_end() {
        let theme = CodeTheme::dark(12.0);
        let text = "```rust\nlet x = 1;\n";
        let spans = compute_spans(text, MARKDOWN, &theme);
        let at = text.find("let").unwrap();
        assert_eq!(
            row_runs(&spans, at, 1, Color32::RED)[0].1,
            theme.format(TokenType::Keyword).color
        );
    }

    #[test]
    fn highlighting_is_off_for_unknown_and_binary_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_file(dir.path(), "notes.txt", b"hello\n");
        let mut v = Viewer::open_sync(&p, MAX_VIEW_BYTES);
        egui::__run_test_ui(|ui| v.update_highlight(ui));
        assert!(matches!(v.highlight, Highlight::Off));

        let p = write_file(dir.path(), "blob.rs", &[0u8, 1, 2, 3, 0, 0, 0xff]);
        let mut v = Viewer::open_sync(&p, MAX_VIEW_BYTES);
        egui::__run_test_ui(|ui| v.update_highlight(ui));
        assert!(matches!(v.highlight, Highlight::Off));
    }
}
