//! File icons and Nerd Font loading.
//!
//! The icon glyphs come from a Nerd Font loaded at runtime and added to egui as
//! the last fallback font. Without one we use plain symbols from egui's
//! bundled Hack font, which [`install_fonts`] also adds to the proportional
//! family.
//!
//! Every Nerd Font codepoint below was checked against the cmap and glyph
//! names of the installed Nerd Fonts (JetBrainsMono, Iosevka, Terminess,
//! UbuntuMono, DroidSansM and Symbols), see the test `nerd_codepoints_exist`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily};

use crate::entries::Entry;

/// Name under which the Nerd Font is registered in egui.
const NERD_FONT_NAME: &str = "omegacommander-nerd-font";

/// Name under which the configured UI font is registered in egui.
const UI_FONT_NAME: &str = "omegacommander-ui-font";

/// Font family used to draw file icons: the Nerd Font first, then the text
/// fonts. Kept apart from the text families so a UI font with its own glyphs
/// in the private-use area (PragmataPro has some) cannot replace the icons.
const ICON_FAMILY: &str = "omegacommander-icons";

/// Name of egui's bundled monospace font in [`FontDefinitions::default`].
const HACK: &str = "Hack";

/// The font family to draw icons with.
pub fn icon_family() -> FontFamily {
    FontFamily::Name(ICON_FAMILY.into())
}

/// Lowercases and drops spaces, dashes and underscores, so "Pragmata Pro",
/// "pragmata-pro" and "PragmataPro" compare equal.
fn normalize_font_name(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Finds the file for the `ui_font` setting: a path to a TTF/OTF file, or a
/// font family name such as "PragmataPro" or "JetBrains Mono".
///
/// A name is looked up with `fc-match` where fontconfig is installed (Linux,
/// BSD, macOS with Homebrew), then by file name in the font folders, where
/// "JetBrains Mono" matches JetBrainsMono.ttf or JetBrainsMono-Regular.ttf.
pub fn resolve_ui_font(spec: &str) -> Result<PathBuf, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("ui_font is empty".into());
    }
    let path = expand_home(spec);
    if path.is_file() {
        return Ok(path);
    }
    if let Some(p) = fc_match(spec) {
        return Ok(p);
    }
    find_font_file_by_name(&default_font_dirs(), spec)
        .ok_or_else(|| format!("ui_font \"{spec}\": no such font file or installed font"))
}

/// Asks fontconfig for `name`. fc-match always answers with its closest
/// match, so the answer counts only when one of its family names is `name`.
fn fc_match(name: &str) -> Option<PathBuf> {
    let out = std::process::Command::new("fc-match")
        .args(["-f", "%{file}\n%{family}", name])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let file = PathBuf::from(lines.next()?.trim());
    let families = lines.next().unwrap_or("");
    // "PragmataPro:style=Bold" asks for a family plus a style.
    let wanted = normalize_font_name(name.split(':').next().unwrap_or(name));
    let matches = families
        .split(',')
        .any(|f| normalize_font_name(f) == wanted);
    (matches && file.is_file()).then_some(file)
}

/// A .ttf/.otf file under `dirs` named after `name`: an exact stem match
/// first, then `<name>-Regular`.
fn find_font_file_by_name(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    let wanted = normalize_font_name(name);
    let regular = format!("{wanted}regular");
    let mut fallback = None;
    for dir in dirs.iter().filter(|d| d.is_dir()) {
        let walker = walkdir::WalkDir::new(dir)
            .follow_links(true)
            .max_depth(MAX_SEARCH_DEPTH)
            .sort_by_file_name();
        for entry in walker.into_iter().filter_map(Result::ok) {
            let path = entry.path();
            let is_font = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("ttf") || e.eq_ignore_ascii_case("otf"));
            if !entry.file_type().is_file() || !is_font {
                continue;
            }
            let stem = normalize_font_name(&path.file_stem().unwrap_or_default().to_string_lossy());
            if stem == wanted {
                return Some(path.to_path_buf());
            }
            if stem == regular && fallback.is_none() {
                fallback = Some(path.to_path_buf());
            }
        }
    }
    fallback
}

/// Fonts directories deeper than this are not searched.
const MAX_SEARCH_DEPTH: usize = 6;

// ---------------------------------------------------------------------------
// Font discovery
// ---------------------------------------------------------------------------

/// Finds the Nerd Font to load.
///
/// `config_font_path` wins when it points at an existing file. If it is set
/// but missing, a warning goes to stderr and the system font dirs are searched.
#[allow(dead_code)] // contract API; the app tries all candidates
pub fn find_nerd_font(config_font_path: Option<&str>) -> Option<PathBuf> {
    find_nerd_font_candidates(config_font_path)
        .into_iter()
        .next()
}

/// All Nerd Font files worth trying, best first: `font_path` from the
/// config (if it is a file), then the system fonts by score.
pub fn find_nerd_font_candidates(config_font_path: Option<&str>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(raw) = config_font_path.map(str::trim).filter(|s| !s.is_empty()) {
        let path = expand_home(raw);
        if path.is_file() {
            out.push(path);
        } else {
            eprintln!(
                "omegacommander: font_path {} is not a file, searching system fonts",
                path.display()
            );
        }
    }
    out.extend(search_dirs_ranked(&default_font_dirs()));
    out
}

/// Searches `dirs` recursively and returns the best scoring Nerd Font file.
///
/// On equal scores the file found first wins, so earlier dirs take priority.
#[allow(dead_code)] // contract API; the app uses search_dirs_ranked
pub fn search_dirs(dirs: &[PathBuf]) -> Option<PathBuf> {
    search_dirs_ranked(dirs).into_iter().next()
}

/// Every Nerd Font file under `dirs`, best score first. On equal scores the
/// file found first comes first.
pub fn search_dirs_ranked(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut found: Vec<(i32, PathBuf)> = Vec::new();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let walker = walkdir::WalkDir::new(dir)
            .follow_links(true)
            .max_depth(MAX_SEARCH_DEPTH)
            .sort_by_file_name();
        for entry in walker.into_iter().filter_map(Result::ok) {
            if !entry.file_type().is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str() else {
                continue;
            };
            let Some(score) = font_score(name) else {
                continue;
            };
            found.push((score, entry.into_path()));
        }
    }
    // Stable sort keeps the discovery order among equal scores.
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    found.into_iter().map(|(_, p)| p).collect()
}

/// Scores a font file name, or returns `None` if it is not a Nerd Font.
///
/// Mono variants beat proportional ones, regular weight beats styled ones, and
/// TTF beats OTF.
fn font_score(file_name: &str) -> Option<i32> {
    let lower = file_name.to_ascii_lowercase();
    let is_ttf = lower.ends_with(".ttf");
    if !is_ttf && !lower.ends_with(".otf") {
        return None;
    }
    let compact: String = lower.chars().filter(|c| *c != ' ' && *c != '_').collect();
    if !compact.contains("nerdfont") {
        return None;
    }
    let mut score = 0;
    if compact.contains("nerdfontmono") {
        score += 4;
    } else if compact.contains("nerdfontpropo") {
        score -= 1;
    }
    if compact.contains("regular") {
        score += 3;
    }
    const STYLES: [&str; 11] = [
        "bold",
        "italic",
        "oblique",
        "light",
        "thin",
        "medium",
        "semibold",
        "black",
        "heavy",
        "condensed",
        "extended",
    ];
    if STYLES.iter().any(|s| compact.contains(s)) {
        score -= 5;
    }
    if is_ttf {
        score += 1;
    }
    Some(score)
}

/// Font dirs for the current OS, user dirs first.
pub fn default_font_dirs() -> Vec<PathBuf> {
    let mut dirs_out = Vec::new();
    let home = dirs::home_dir();

    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs_out.push(
                PathBuf::from(local)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Fonts"),
            );
        }
        let windir = std::env::var_os("WINDIR")
            .or_else(|| std::env::var_os("SystemRoot"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        dirs_out.push(windir.join("Fonts"));
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(h) = &home {
            dirs_out.push(h.join("Library").join("Fonts"));
        }
        dirs_out.push(PathBuf::from("/Library/Fonts"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(data) = dirs::data_dir() {
            dirs_out.push(data.join("fonts"));
        }
        if let Some(h) = &home {
            dirs_out.push(h.join(".local").join("share").join("fonts"));
            dirs_out.push(h.join(".fonts"));
        }
        dirs_out.push(PathBuf::from("/usr/local/share/fonts"));
        dirs_out.push(PathBuf::from("/usr/share/fonts"));
    }

    let _ = &home;
    dirs_out.dedup();
    dirs_out
}

fn expand_home(s: &str) -> PathBuf {
    if s == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(s));
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\"))
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(s)
}

/// True if `bytes` starts like a TrueType, OpenType or font collection file.
fn looks_like_font(bytes: &[u8]) -> bool {
    matches!(
        bytes.get(..4),
        Some([0x00, 0x01, 0x00, 0x00]) | Some(b"OTTO") | Some(b"true") | Some(b"ttcf")
    )
}

/// Tries the font in a throwaway context before installing it in the app.
/// egui can skip an invalid font and render placeholders, so also check
/// that it found usable characters in the configured font.
fn font_is_usable(bytes: &[u8]) -> bool {
    let mut defs = FontDefinitions::empty();
    defs.font_data.insert(
        "probe".to_owned(),
        Arc::new(FontData::from_owned(bytes.to_vec())),
    );
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        defs.families.insert(family, vec!["probe".to_owned()]);
    }
    let ctx = egui::Context::default();
    ctx.set_fonts(defs);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("Ab1 \u{f07b}");
            ui.monospace("Ab1");
        });
        // epaint panics when undelivered texture updates are dropped.
        out.textures_delta.clear();
        ctx.fonts_mut(|fonts| !fonts.characters(&FontFamily::Proportional).is_empty())
    }))
    .unwrap_or(false)
}

/// Reads and checks a font file. Problems go to stderr.
fn read_font(path: &Path) -> Option<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) if looks_like_font(&bytes) && font_is_usable(&bytes) => Some(bytes),
        Ok(bytes) if looks_like_font(&bytes) => {
            eprintln!(
                "omegacommander: {} is damaged or not usable, skipping it",
                path.display()
            );
            None
        }
        Ok(_) => {
            eprintln!("omegacommander: {} is not a TTF/OTF font", path.display());
            None
        }
        Err(e) => {
            eprintln!("omegacommander: cannot read font {}: {e}", path.display());
            None
        }
    }
}

/// Builds the font set. All text is monospace: both egui families get the
/// UI font if one is set, then egui's Hack, then egui's other bundled fonts
/// for missing characters, then the Nerd Font. The icon family puts the Nerd
/// Font first.
fn font_definitions(ui_font: Option<Vec<u8>>, nerd_font: Option<Vec<u8>>) -> FontDefinitions {
    let mut defs = FontDefinitions::default();
    // egui's monospace list: Hack, then fallbacks (Ubuntu-Light, emoji).
    let mut text: Vec<String> = defs
        .families
        .get(&FontFamily::Monospace)
        .cloned()
        .unwrap_or_default();
    if !text.iter().any(|n| n == HACK) && defs.font_data.contains_key(HACK) {
        text.insert(0, HACK.to_owned());
    }
    if let Some(bytes) = ui_font {
        defs.font_data.insert(
            UI_FONT_NAME.to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        text.insert(0, UI_FONT_NAME.to_owned());
    }
    let mut icons = text.clone();
    if let Some(bytes) = nerd_font {
        defs.font_data.insert(
            NERD_FONT_NAME.to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        text.push(NERD_FONT_NAME.to_owned());
        icons.insert(0, NERD_FONT_NAME.to_owned());
    }
    defs.families.insert(FontFamily::Proportional, text.clone());
    defs.families.insert(FontFamily::Monospace, text);
    defs.families.insert(icon_family(), icons);
    defs
}

/// Installs the app's fonts into `ctx` and returns whether the Nerd Font at
/// `font_path` loaded. Call it once at startup, and pass `false` on to
/// [`icon_for`] when it returns `false`.
///
/// This replaces the context's font definitions. egui's bundled fonts stay
/// first, so the Nerd Font only supplies glyphs they lack, which are the
/// icons. Without a Nerd Font it still adds Hack to the proportional family
/// so the fallback icons render in either family.
#[allow(dead_code)] // contract API; the app uses install_first_usable_font
pub fn install_fonts(ctx: &egui::Context, font_path: Option<&Path>) -> bool {
    install_first_usable_font(ctx, font_path)
}

/// Like [`install_fonts`], but tries each candidate in order and loads the
/// first one that reads and renders. Returns whether a Nerd Font loaded.
pub fn install_first_usable_font<'a>(
    ctx: &egui::Context,
    candidates: impl IntoIterator<Item = &'a Path>,
) -> bool {
    install_app_fonts(ctx, None, candidates).0
}

/// Installs the UI font (if given and usable) and the first usable Nerd Font
/// candidate. Returns (Nerd Font loaded, UI font loaded).
pub fn install_app_fonts<'a>(
    ctx: &egui::Context,
    ui_font: Option<&Path>,
    nerd_candidates: impl IntoIterator<Item = &'a Path>,
) -> (bool, bool) {
    let ui = ui_font.and_then(read_font);
    let nerd = nerd_candidates.into_iter().find_map(read_font);
    let loaded = (nerd.is_some(), ui.is_some());
    ctx.set_fonts(font_definitions(ui, nerd));
    loaded
}

// ---------------------------------------------------------------------------
// Icon mapping
// ---------------------------------------------------------------------------

/// What kind of file an entry is, for picking an icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IconKind {
    Parent,
    Folder,
    FolderLink,
    FolderGit,
    FolderConfig,
    FolderGithub,
    FolderNpm,
    FileLink,
    File,
    Text,
    Rust,
    Python,
    JavaScript,
    TypeScript,
    React,
    Go,
    C,
    Cpp,
    CHeader,
    CppHeader,
    CSharp,
    Java,
    Kotlin,
    Scala,
    Swift,
    Ruby,
    Php,
    Perl,
    Lua,
    Haskell,
    Elixir,
    Elm,
    OCaml,
    Clojure,
    Dart,
    Zig,
    Nim,
    R,
    Julia,
    Vim,
    Nix,
    Asm,
    Wasm,
    Shell,
    PowerShell,
    Markdown,
    Json,
    Toml,
    Yaml,
    Xml,
    Html,
    Css,
    Sass,
    Less,
    Vue,
    Svelte,
    Config,
    Csv,
    Database,
    Image,
    Svg,
    Audio,
    Video,
    Archive,
    DiskImage,
    Pdf,
    Word,
    Excel,
    PowerPoint,
    Font,
    Tex,
    Executable,
    Lock,
    Git,
    Docker,
    Makefile,
    License,
    Terraform,
    Gradle,
    Key,
    Certificate,
}

/// Returns the icon glyph and an optional color for `entry`.
///
/// `nerd` selects Nerd Font glyphs; otherwise symbols from egui's bundled
/// fonts are used. `None` as color means "use the theme's color".
pub fn icon_for(entry: &Entry, nerd: bool) -> (&'static str, Option<Color32>) {
    let kind = classify(entry);
    let glyph = if nerd {
        nerd_glyph(kind)
    } else {
        fallback_glyph(kind)
    };
    (glyph, color_for(kind))
}

/// Picks the icon kind from the entry's flags and file name.
pub(crate) fn classify(entry: &Entry) -> IconKind {
    if entry.is_parent {
        return IconKind::Parent;
    }
    let lower = entry.name.to_lowercase();
    if entry.is_dir {
        if entry.is_symlink {
            return IconKind::FolderLink;
        }
        return match lower.as_str() {
            ".git" => IconKind::FolderGit,
            ".config" => IconKind::FolderConfig,
            ".github" => IconKind::FolderGithub,
            "node_modules" => IconKind::FolderNpm,
            _ => IconKind::Folder,
        };
    }
    if let Some(kind) = kind_by_file_name(&lower) {
        return kind;
    }
    let kind = kind_by_extension(&extension_of(&lower));
    // A symlink to an ordinary file gets the link icon; a link to e.g. a
    // script keeps its type icon, which is more useful.
    if entry.is_symlink && matches!(kind, IconKind::File) {
        return IconKind::FileLink;
    }
    kind
}

/// Lowercase extension after the last dot, "" for none or for dotfiles such
/// as ".bashrc".
fn extension_of(lower_name: &str) -> String {
    Path::new(lower_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_string()
}

fn kind_by_file_name(lower: &str) -> Option<IconKind> {
    use IconKind::*;
    let kind = match lower {
        ".gitignore" | ".gitattributes" | ".gitmodules" | ".gitconfig" | ".gitkeep"
        | ".mailmap" => Git,
        "dockerfile"
        | "containerfile"
        | ".dockerignore"
        | "docker-compose.yml"
        | "docker-compose.yaml"
        | "compose.yml"
        | "compose.yaml" => Docker,
        "makefile" | "gnumakefile" | "cmakelists.txt" | "justfile" => Makefile,
        "license" | "license.md" | "license.txt" | "licence" | "copying" | "unlicense" => License,
        ".bashrc" | ".bash_profile" | ".bash_logout" | ".profile" | ".zshrc" | ".zprofile"
        | ".zshenv" => Shell,
        ".vimrc" | ".gvimrc" => Vim,
        ".editorconfig" | ".env" | ".npmrc" | ".prettierrc" | ".eslintrc" => Config,
        "pkgbuild" => Shell,
        "flake.nix" | "default.nix" | "shell.nix" => Nix,
        _ if lower.ends_with(".lock") || lower == "package-lock.json" => Lock,
        _ => return None,
    };
    Some(kind)
}

fn kind_by_extension(ext: &str) -> IconKind {
    use IconKind::*;
    match ext {
        "rs" => Rust,
        "py" | "pyw" | "pyi" | "pyc" | "ipynb" => Python,
        "js" | "mjs" | "cjs" => JavaScript,
        "ts" | "mts" | "cts" => TypeScript,
        "jsx" | "tsx" => React,
        "go" => Go,
        "c" => C,
        "cpp" | "cc" | "cxx" | "c++" => Cpp,
        "h" => CHeader,
        "hpp" | "hh" | "hxx" => CppHeader,
        "cs" => CSharp,
        "java" | "jar" | "class" => Java,
        "kt" | "kts" => Kotlin,
        "scala" | "sc" => Scala,
        "swift" => Swift,
        "rb" | "gemspec" => Ruby,
        "php" => Php,
        "pl" | "pm" => Perl,
        "lua" => Lua,
        "hs" | "lhs" => Haskell,
        "ex" | "exs" | "eex" | "heex" => Elixir,
        "elm" => Elm,
        "ml" | "mli" => OCaml,
        "clj" | "cljs" | "cljc" | "edn" => Clojure,
        "dart" => Dart,
        "zig" => Zig,
        "nim" => Nim,
        "r" | "rmd" => R,
        "jl" => Julia,
        "vim" => Vim,
        "nix" => Nix,
        "asm" | "s" | "nasm" => Asm,
        "wasm" | "wat" => Wasm,
        "sh" | "bash" | "zsh" | "fish" | "ksh" | "csh" => Shell,
        "ps1" | "psm1" | "psd1" => PowerShell,
        "bat" | "cmd" | "exe" | "msi" | "com" | "appimage" | "bin" | "run" | "out" | "elf"
        | "app" | "apk" | "deb" | "rpm" => Executable,
        "md" | "markdown" | "mdx" | "rst" => Markdown,
        "txt" | "log" | "nfo" | "text" => Text,
        "json" | "jsonc" | "json5" | "geojson" => Json,
        "toml" => Toml,
        "yaml" | "yml" => Yaml,
        "xml" | "xsd" | "xsl" | "xslt" | "plist" | "xaml" => Xml,
        "html" | "htm" | "xhtml" => Html,
        "css" => Css,
        "scss" | "sass" => Sass,
        "less" => Less,
        "vue" => Vue,
        "svelte" => Svelte,
        "ini" | "cfg" | "conf" | "config" | "properties" | "desktop" | "service" | "env" => Config,
        "csv" | "tsv" => Csv,
        "db" | "sqlite" | "sqlite3" | "sql" | "mdb" => Database,
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico" | "tif" | "tiff" | "avif"
        | "heic" | "psd" | "xcf" | "raw" | "cr2" | "nef" => Image,
        "svg" => Svg,
        "mp3" | "flac" | "ogg" | "opus" | "wav" | "m4a" | "aac" | "wma" | "aiff" | "mid"
        | "midi" => Audio,
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg" => Video,
        "zip" | "tar" | "gz" | "tgz" | "xz" | "txz" | "bz2" | "tbz2" | "7z" | "rar" | "zst"
        | "lz" | "lzma" | "lz4" | "cab" | "z" | "crate" => Archive,
        "iso" | "img" | "dmg" | "vhd" | "vmdk" | "qcow2" => DiskImage,
        "pdf" | "djvu" | "epub" => Pdf,
        "doc" | "docx" | "odt" | "rtf" => Word,
        "xls" | "xlsx" | "ods" => Excel,
        "ppt" | "pptx" | "odp" => PowerPoint,
        "ttf" | "otf" | "woff" | "woff2" | "eot" => Font,
        "tex" | "sty" | "cls" | "bib" => Tex,
        "lock" => Lock,
        "tf" | "tfvars" | "hcl" => Terraform,
        "gradle" => Gradle,
        "key" | "pub" | "gpg" | "asc" | "kdbx" => Key,
        "pem" | "crt" | "cer" | "der" | "p12" | "pfx" | "csr" => Certificate,
        _ => File,
    }
}

/// Nerd Font glyph for each kind. Names are the Nerd Fonts glyph names.
fn nerd_glyph(kind: IconKind) -> &'static str {
    use IconKind::*;
    match kind {
        Parent => "\u{f148}",       // nf-fa-level_up
        Folder => "\u{f07b}",       // nf-fa-folder
        FolderLink => "\u{f482}",   // nf-oct-file_symlink_directory
        FolderGit => "\u{e5fb}",    // nf-custom-folder_git_branch
        FolderConfig => "\u{e5fc}", // nf-custom-folder_config
        FolderGithub => "\u{e5fd}", // nf-custom-folder_github
        FolderNpm => "\u{e5fa}",    // nf-custom-folder_npm
        FileLink => "\u{f481}",     // nf-oct-file_symlink_file
        File => "\u{f016}",         // nf-fa-file_o
        Text => "\u{f0f6}",         // nf-fa-file_text_o
        Rust => "\u{e7a8}",         // nf-dev-rust
        Python => "\u{e606}",       // nf-seti-python
        JavaScript => "\u{e60c}",   // nf-seti-javascript
        TypeScript => "\u{e628}",   // nf-seti-typescript
        React => "\u{e625}",        // nf-seti-react
        Go => "\u{e627}",           // nf-seti-go
        C => "\u{e61e}",            // nf-custom-c
        Cpp => "\u{e61d}",          // nf-custom-cpp
        CHeader => "\u{e649}",      // nf-seti-c
        CppHeader => "\u{e646}",    // nf-seti-cpp
        CSharp => "\u{e648}",       // nf-seti-c_sharp
        Java => "\u{e738}",         // nf-dev-java
        Kotlin => "\u{e634}",       // nf-seti-kotlin
        Scala => "\u{e68e}",        // nf-seti-scala
        Swift => "\u{e699}",        // nf-seti-swift
        Ruby => "\u{e605}",         // nf-seti-ruby
        Php => "\u{e608}",          // nf-seti-php
        Perl => "\u{e67e}",         // nf-seti-perl
        Lua => "\u{e620}",          // nf-seti-lua
        Haskell => "\u{e61f}",      // nf-seti-haskell
        Elixir => "\u{e62d}",       // nf-seti-elixir
        Elm => "\u{e62c}",          // nf-seti-elm
        OCaml => "\u{e67a}",        // nf-seti-ocaml
        Clojure => "\u{e642}",      // nf-seti-clojure
        Dart => "\u{e64c}",         // nf-seti-dart
        Zig => "\u{e6a9}",          // nf-seti-zig
        Nim => "\u{e677}",          // nf-seti-nim
        R => "\u{e68a}",            // nf-seti-r
        Julia => "\u{e624}",        // nf-seti-julia
        Vim => "\u{e7c5}",          // nf-dev-vim
        Nix => "\u{f313}",          // nf-linux-nixos
        Asm => "\u{e637}",          // nf-seti-asm
        Wasm => "\u{e6a1}",         // nf-seti-wasm
        Shell => "\u{e691}",        // nf-seti-shell
        PowerShell => "\u{e683}",   // nf-seti-powershell
        Markdown => "\u{e609}",     // nf-seti-markdown
        Json => "\u{f0626}",        // nf-md-code_json
        Toml => "\u{e6b2}",         // nf-custom-toml
        Yaml => "\u{e6a8}",         // nf-seti-yml
        Xml => "\u{e619}",          // nf-seti-xml
        Html => "\u{e60e}",         // nf-seti-html
        Css => "\u{e614}",          // nf-seti-css
        Sass => "\u{e603}",         // nf-seti-sass
        Less => "\u{e60b}",         // nf-seti-less
        Vue => "\u{e6a0}",          // nf-seti-vue
        Svelte => "\u{e697}",       // nf-seti-svelte
        Config => "\u{e615}",       // nf-seti-config
        Csv => "\u{e64a}",          // nf-seti-csv
        Database => "\u{e64d}",     // nf-seti-db
        Image => "\u{f021f}",       // nf-md-file_image
        Svg => "\u{e698}",          // nf-seti-svg
        Audio => "\u{f0223}",       // nf-md-file_music
        Video => "\u{f022b}",       // nf-md-file_video
        Archive => "\u{f1c6}",      // nf-fa-file_zipper
        DiskImage => "\u{f05ee}",   // nf-md-disc
        Pdf => "\u{f1c1}",          // nf-fa-file_pdf_o
        Word => "\u{f1c2}",         // nf-fa-file_word_o
        Excel => "\u{f1c3}",        // nf-fa-file_excel_o
        PowerPoint => "\u{f1c4}",   // nf-fa-file_powerpoint_o
        Font => "\u{e659}",         // nf-seti-font
        Tex => "\u{e69b}",          // nf-seti-tex
        Executable => "\u{f08c6}",  // nf-md-application
        Lock => "\u{f023}",         // nf-fa-lock
        Git => "\u{e702}",          // nf-dev-git
        Docker => "\u{e650}",       // nf-seti-docker
        Makefile => "\u{e673}",     // nf-seti-makefile
        License => "\u{e60a}",      // nf-seti-license
        Terraform => "\u{e69a}",    // nf-seti-terraform
        Gradle => "\u{e660}",       // nf-seti-gradle
        Key => "\u{f0306}",         // nf-md-key
        Certificate => "\u{f1186}", // nf-md-file_certificate
    }
}

/// Plain symbols present in egui's bundled Hack font, for when no Nerd Font
/// is installed. They render in proportional text only after
/// [`install_fonts`] adds Hack to that family. Checked by the test `fallback_glyphs_exist`.
fn fallback_glyph(kind: IconKind) -> &'static str {
    use IconKind::*;
    match kind {
        Parent => "↰",
        Folder | FolderGit | FolderConfig | FolderGithub | FolderNpm => "▣",
        FolderLink => "⇒",
        FileLink => "→",
        File => "□",
        Text | Markdown | Pdf | Word | Tex | License => "¶",
        Rust | Python | JavaScript | TypeScript | React | Go | C | Cpp | CHeader | CppHeader
        | CSharp | Java | Kotlin | Scala | Swift | Ruby | Php | Perl | Lua | Haskell | Elixir
        | Elm | OCaml | Clojure | Dart | Zig | Nim | R | Julia | Vim | Nix | Asm | Wasm | Html
        | Css | Sass | Less | Vue | Svelte => "λ",
        Shell | PowerShell | Makefile | Docker | Terraform | Gradle => "$",
        Json | Toml | Yaml | Xml | Config => "≡",
        Csv | Excel | Database => "▤",
        PowerPoint => "▥",
        Image | Svg => "▦",
        Audio => "♪",
        Video => "▷",
        Archive => "▩",
        DiskImage => "◙",
        Font => "Ω",
        Executable => "▶",
        Lock | Key | Certificate => "§",
        Git => "±",
    }
}

const fn rgb(hex: u32) -> Option<Color32> {
    Some(Color32::from_rgb(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
    ))
}

/// Brand-ish accent color per kind. Folders, plain files and links return
/// `None` so the pane can use its theme colors for them.
fn color_for(kind: IconKind) -> Option<Color32> {
    use IconKind::*;
    match kind {
        Parent | Folder | FolderLink | FileLink | File | Text => None,
        FolderGit | Git => rgb(0xf14e32),
        FolderConfig | Config => rgb(0x6d8086),
        FolderGithub => rgb(0x8b949e),
        FolderNpm => rgb(0xcb3837),
        Rust => rgb(0xdea584),
        Python => rgb(0x3572a5),
        JavaScript => rgb(0xf1e05a),
        TypeScript => rgb(0x3178c6),
        React => rgb(0x61dafb),
        Go => rgb(0x00add8),
        C | CHeader => rgb(0x599eff),
        Cpp | CppHeader => rgb(0xf34b7d),
        CSharp => rgb(0x68217a),
        Java => rgb(0xcc3e44),
        Kotlin => rgb(0x7f52ff),
        Scala => rgb(0xcc3e44),
        Swift => rgb(0xf05138),
        Ruby => rgb(0xcc342d),
        Php => rgb(0x777bb4),
        Perl => rgb(0x519aba),
        Lua => rgb(0x51a0cf),
        Haskell => rgb(0xa074c4),
        Elixir => rgb(0xa074c4),
        Elm => rgb(0x60b5cc),
        OCaml => rgb(0xe37933),
        Clojure => rgb(0x8dc149),
        Dart => rgb(0x03589c),
        Zig => rgb(0xf69a1b),
        Nim => rgb(0xf3d400),
        R => rgb(0x2266ba),
        Julia => rgb(0xa270ba),
        Vim => rgb(0x019833),
        Nix => rgb(0x7ebae4),
        Asm => rgb(0x0091bd),
        Wasm => rgb(0x654ff0),
        Shell => rgb(0x89e051),
        PowerShell => rgb(0x4273ca),
        Markdown => rgb(0x519aba),
        Json => rgb(0xcbcb41),
        Toml => rgb(0x9c4221),
        Yaml => rgb(0xcb171e),
        Xml => rgb(0xe37933),
        Html => rgb(0xe44d26),
        Css => rgb(0x42a5f5),
        Sass => rgb(0xf55385),
        Less => rgb(0x563d7c),
        Vue => rgb(0x8dc149),
        Svelte => rgb(0xff3e00),
        Csv => rgb(0x89e051),
        Database => rgb(0xdad8d8),
        Image | Svg => rgb(0xa074c4),
        Audio => rgb(0x00afff),
        Video => rgb(0xfd971f),
        Archive | DiskImage => rgb(0xeca517),
        Pdf => rgb(0xb30b00),
        Word => rgb(0x185abd),
        Excel => rgb(0x207245),
        PowerPoint => rgb(0xcb4a32),
        Font => rgb(0xececec),
        Tex => rgb(0x3d6117),
        Executable => rgb(0x9f0500),
        Lock => rgb(0xbbbbbb),
        Docker => rgb(0x458ee6),
        Makefile => rgb(0x6d8086),
        License => rgb(0xd0bf41),
        Terraform => rgb(0x5f43e9),
        Gradle => rgb(0x005f87),
        Key | Certificate => rgb(0xe6c84a),
    }
}

/// Every kind, for tests and for anyone who wants to list the icon set.
#[cfg(test)]
pub(crate) const ALL_KINDS: &[IconKind] = {
    use IconKind::*;
    &[
        Parent,
        Folder,
        FolderLink,
        FolderGit,
        FolderConfig,
        FolderGithub,
        FolderNpm,
        FileLink,
        File,
        Text,
        Rust,
        Python,
        JavaScript,
        TypeScript,
        React,
        Go,
        C,
        Cpp,
        CHeader,
        CppHeader,
        CSharp,
        Java,
        Kotlin,
        Scala,
        Swift,
        Ruby,
        Php,
        Perl,
        Lua,
        Haskell,
        Elixir,
        Elm,
        OCaml,
        Clojure,
        Dart,
        Zig,
        Nim,
        R,
        Julia,
        Vim,
        Nix,
        Asm,
        Wasm,
        Shell,
        PowerShell,
        Markdown,
        Json,
        Toml,
        Yaml,
        Xml,
        Html,
        Css,
        Sass,
        Less,
        Vue,
        Svelte,
        Config,
        Csv,
        Database,
        Image,
        Svg,
        Audio,
        Video,
        Archive,
        DiskImage,
        Pdf,
        Word,
        Excel,
        PowerPoint,
        Font,
        Tex,
        Executable,
        Lock,
        Git,
        Docker,
        Makefile,
        License,
        Terraform,
        Gradle,
        Key,
        Certificate,
    ]
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn entry(name: &str, is_dir: bool) -> Entry {
        Entry {
            name: name.to_string(),
            path: PathBuf::from("/tmp").join(name),
            is_dir,
            is_symlink: false,
            is_parent: false,
            size: None,
            modified: None,
            hidden: name.starts_with('.'),
            readonly: false,
            executable: false,
        }
    }

    fn file(name: &str) -> Entry {
        entry(name, false)
    }

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"\x00\x01\x00\x00fake").unwrap();
    }

    // ----- classification ---------------------------------------------------

    #[test]
    fn parent_wins_over_everything() {
        let mut e = entry("..", true);
        e.is_parent = true;
        e.is_symlink = true;
        assert_eq!(classify(&e), IconKind::Parent);
        assert_eq!(icon_for(&e, true).0, "\u{f148}");
        assert_eq!(icon_for(&e, false).0, "↰");
    }

    #[test]
    fn folders() {
        assert_eq!(classify(&entry("src", true)), IconKind::Folder);
        assert_eq!(classify(&entry("Photos.jpg", true)), IconKind::Folder);
        assert_eq!(classify(&entry(".git", true)), IconKind::FolderGit);
        assert_eq!(classify(&entry(".config", true)), IconKind::FolderConfig);
        assert_eq!(classify(&entry("node_modules", true)), IconKind::FolderNpm);
        let mut link = entry("linked", true);
        link.is_symlink = true;
        assert_eq!(classify(&link), IconKind::FolderLink);
        assert_eq!(icon_for(&entry("src", true), true), ("\u{f07b}", None));
    }

    #[test]
    fn symlinks_to_files() {
        let mut plain = file("something");
        plain.is_symlink = true;
        assert_eq!(classify(&plain), IconKind::FileLink);
        // A typed file keeps its type icon even through a link.
        let mut script = file("run.sh");
        script.is_symlink = true;
        assert_eq!(classify(&script), IconKind::Shell);
    }

    #[test]
    fn extensions_map_to_kinds() {
        let cases = [
            ("main.rs", IconKind::Rust),
            ("app.py", IconKind::Python),
            ("index.js", IconKind::JavaScript),
            ("index.mjs", IconKind::JavaScript),
            ("types.ts", IconKind::TypeScript),
            ("App.tsx", IconKind::React),
            ("main.go", IconKind::Go),
            ("x.c", IconKind::C),
            ("x.cpp", IconKind::Cpp),
            ("x.h", IconKind::CHeader),
            ("x.hpp", IconKind::CppHeader),
            ("Main.java", IconKind::Java),
            ("build.sh", IconKind::Shell),
            ("conf.fish", IconKind::Shell),
            ("README.md", IconKind::Markdown),
            ("notes.txt", IconKind::Text),
            ("data.json", IconKind::Json),
            ("Cargo.toml", IconKind::Toml),
            ("ci.yml", IconKind::Yaml),
            ("ci.yaml", IconKind::Yaml),
            ("pom.xml", IconKind::Xml),
            ("index.html", IconKind::Html),
            ("style.css", IconKind::Css),
            ("photo.JPG", IconKind::Image),
            ("pic.png", IconKind::Image),
            ("logo.svg", IconKind::Svg),
            ("song.flac", IconKind::Audio),
            ("movie.mkv", IconKind::Video),
            ("a.zip", IconKind::Archive),
            ("a.tar", IconKind::Archive),
            ("a.tar.gz", IconKind::Archive),
            ("a.tar.xz", IconKind::Archive),
            ("a.7z", IconKind::Archive),
            ("a.rar", IconKind::Archive),
            ("a.tar.zst", IconKind::Archive),
            ("book.pdf", IconKind::Pdf),
            ("cv.docx", IconKind::Word),
            ("sheet.xlsx", IconKind::Excel),
            ("deck.pptx", IconKind::PowerPoint),
            ("setup.exe", IconKind::Executable),
            ("tool.AppImage", IconKind::Executable),
            ("yarn.lock", IconKind::Lock),
            ("app.db", IconKind::Database),
            ("font.ttf", IconKind::Font),
            ("arch.iso", IconKind::DiskImage),
            ("cert.pem", IconKind::Certificate),
            ("noext", IconKind::File),
            ("weird.qqqq", IconKind::File),
            ("trailingdot.", IconKind::File),
        ];
        for (name, want) in cases {
            assert_eq!(classify(&file(name)), want, "{name}");
        }
    }

    #[test]
    fn special_file_names() {
        let cases = [
            (".gitignore", IconKind::Git),
            (".gitmodules", IconKind::Git),
            ("Makefile", IconKind::Makefile),
            ("CMakeLists.txt", IconKind::Makefile),
            ("Dockerfile", IconKind::Docker),
            ("LICENSE", IconKind::License),
            ("LICENSE.md", IconKind::License),
            ("Cargo.lock", IconKind::Lock),
            ("package-lock.json", IconKind::Lock),
            (".bashrc", IconKind::Shell),
            (".vimrc", IconKind::Vim),
            ("flake.nix", IconKind::Nix),
            (".hidden_no_ext", IconKind::File),
        ];
        for (name, want) in cases {
            assert_eq!(classify(&file(name)), want, "{name}");
        }
    }

    #[test]
    fn extension_of_handles_dotfiles_and_compound() {
        assert_eq!(extension_of(".bashrc"), "");
        assert_eq!(extension_of("a.tar.gz"), "gz");
        assert_eq!(extension_of("noext"), "");
        assert_eq!(extension_of("x.rs"), "rs");
    }

    #[test]
    fn colors() {
        assert_eq!(icon_for(&file("main.rs"), true).1, rgb(0xdea584));
        assert_eq!(icon_for(&file("main.rs"), false).1, rgb(0xdea584));
        assert_eq!(icon_for(&file("plain"), true).1, None);
        assert_eq!(icon_for(&entry("dir", true), true).1, None);
    }

    #[test]
    fn every_kind_has_a_single_char_glyph() {
        for &kind in ALL_KINDS {
            for glyph in [nerd_glyph(kind), fallback_glyph(kind)] {
                assert_eq!(glyph.chars().count(), 1, "{kind:?} -> {glyph:?}");
            }
            // Nerd glyphs live in the private use areas.
            let c = nerd_glyph(kind).chars().next().unwrap() as u32;
            assert!(
                (0xe000..=0xf8ff).contains(&c) || (0xf0000..=0xffffd).contains(&c),
                "{kind:?} -> {c:x}"
            );
        }
    }

    #[test]
    fn nerd_and_fallback_differ() {
        let e = file("main.rs");
        assert_ne!(icon_for(&e, true).0, icon_for(&e, false).0);
    }

    /// Checks that each fallback glyph exists in egui's bundled fonts by
    /// asking egui itself whether the font has the glyph.
    #[test]
    fn fallback_glyphs_exist() {
        let ctx = egui::Context::default();
        assert!(!install_fonts(&ctx, None));
        ctx.run_ui(egui::RawInput::default(), |_| {})
            .textures_delta
            .clear();
        ctx.fonts_mut(|fonts| {
            for &kind in ALL_KINDS {
                let c = fallback_glyph(kind).chars().next().unwrap();
                for family in [FontFamily::Proportional, FontFamily::Monospace] {
                    let id = egui::FontId::new(14.0, family.clone());
                    assert!(fonts.has_glyph(&id, c), "{kind:?} {c:?} in {family:?}");
                }
            }
        });
    }

    /// Checks every Nerd glyph against an installed Nerd Font, when the
    /// machine has one. Skips quietly otherwise.
    #[test]
    fn nerd_codepoints_exist() {
        let Some(path) = search_dirs(&default_font_dirs()) else {
            eprintln!("no Nerd Font installed, skipping");
            return;
        };
        let ctx = egui::Context::default();
        assert!(install_fonts(&ctx, Some(&path)));
        ctx.run_ui(egui::RawInput::default(), |_| {})
            .textures_delta
            .clear();
        ctx.fonts_mut(|fonts| {
            for &kind in ALL_KINDS {
                let c = nerd_glyph(kind).chars().next().unwrap();
                let id = egui::FontId::new(14.0, FontFamily::Proportional);
                assert!(
                    fonts.has_glyph(&id, c),
                    "{kind:?} U+{:X} missing in {}",
                    c as u32,
                    path.display()
                );
            }
        });
    }

    // ----- font discovery ---------------------------------------------------

    #[test]
    fn score_rules() {
        assert_eq!(font_score("DejaVuSans.ttf"), None);
        assert_eq!(font_score("FooNerdFont-Regular.txt"), None);
        assert!(font_score("Foo Nerd Font Mono Regular.ttf").is_some());
        let mono = font_score("FooNerdFontMono-Regular.ttf").unwrap();
        let plain = font_score("FooNerdFont-Regular.ttf").unwrap();
        let propo = font_score("FooNerdFontPropo-Regular.ttf").unwrap();
        let bold = font_score("FooNerdFontMono-Bold.ttf").unwrap();
        let otf = font_score("FooNerdFontMono-Regular.otf").unwrap();
        assert!(mono > plain && plain > propo);
        assert!(mono > bold);
        assert!(mono > otf);
        assert!(font_score("FooNerdFontMono-SemiBold.ttf").unwrap() < mono);
    }

    #[test]
    fn search_finds_fake_font() {
        let tmp = tempfile::tempdir().unwrap();
        let font = tmp
            .path()
            .join("nested")
            .join("FooNerdFontMono-Regular.ttf");
        touch(&font);
        touch(&tmp.path().join("DejaVuSans.ttf"));
        assert_eq!(search_dirs(&[tmp.path().to_path_buf()]), Some(font));
    }

    #[test]
    fn search_prefers_mono_regular() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for name in [
            "AFooNerdFont-Regular.ttf",
            "BFooNerdFontMono-Bold.ttf",
            "CFooNerdFontMono-Italic.ttf",
            "DFooNerdFontPropo-Regular.ttf",
            "EFooNerdFontMono-Regular.otf",
            "FFooNerdFontMono-Regular.ttf",
        ] {
            touch(&dir.join(name));
        }
        assert_eq!(
            search_dirs(&[dir.to_path_buf()]),
            Some(dir.join("FFooNerdFontMono-Regular.ttf"))
        );
    }

    #[test]
    fn search_ties_go_to_first_dir() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        touch(&a.path().join("ANerdFontMono-Regular.ttf"));
        touch(&b.path().join("BNerdFontMono-Regular.ttf"));
        let got = search_dirs(&[b.path().to_path_buf(), a.path().to_path_buf()]);
        assert_eq!(got, Some(b.path().join("BNerdFontMono-Regular.ttf")));
    }

    #[test]
    fn search_empty_and_missing_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        touch(&tmp.path().join("Regular.ttf"));
        assert_eq!(search_dirs(&[tmp.path().to_path_buf()]), None);
        assert_eq!(search_dirs(&[tmp.path().join("does-not-exist")]), None);
        assert_eq!(search_dirs(&[]), None);
    }

    #[test]
    fn config_path_wins_and_missing_config_falls_back() {
        let tmp = tempfile::tempdir().unwrap();
        let custom = tmp.path().join("whatever.ttf");
        touch(&custom);
        assert_eq!(find_nerd_font(custom.to_str()), Some(custom.clone()));
        // A missing config path falls back to the system search, which is
        // the same as passing no config at all.
        let missing = tmp.path().join("nope.ttf");
        assert_eq!(find_nerd_font(missing.to_str()), find_nerd_font(None));
        assert_eq!(find_nerd_font(Some("  ")), find_nerd_font(None));
    }

    #[test]
    fn expand_home_works() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_home("~"), home);
        assert_eq!(expand_home("~/fonts/x.ttf"), home.join("fonts/x.ttf"));
        assert_eq!(expand_home("/abs/x.ttf"), PathBuf::from("/abs/x.ttf"));
    }

    #[test]
    fn install_rejects_bad_input() {
        let ctx = egui::Context::default();
        assert!(!install_fonts(&ctx, None));
        let tmp = tempfile::tempdir().unwrap();
        assert!(!install_fonts(&ctx, Some(&tmp.path().join("missing.ttf"))));
        let junk = tmp.path().join("junk.ttf");
        fs::write(&junk, b"not a font at all").unwrap();
        assert!(!install_fonts(&ctx, Some(&junk)));
    }

    #[test]
    fn nerd_font_goes_last_in_text_and_first_in_icons() {
        let defs = font_definitions(None, Some(b"\x00\x01\x00\x00".to_vec()));
        assert!(defs.font_data.contains_key(NERD_FONT_NAME));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            let names = &defs.families[&family];
            assert_eq!(names.first().map(String::as_str), Some(HACK), "{family:?}");
            assert_eq!(names.last().map(String::as_str), Some(NERD_FONT_NAME));
        }
        assert_eq!(defs.families[&icon_family()][0], NERD_FONT_NAME);
        let plain = font_definitions(None, None);
        assert!(!plain.font_data.contains_key(NERD_FONT_NAME));
        assert_eq!(plain.families[&FontFamily::Proportional][0], HACK);
    }

    #[test]
    fn ui_font_comes_first_in_text_families_only_after_nerd_in_icons() {
        let defs = font_definitions(Some(b"ui".to_vec()), Some(b"nerd".to_vec()));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            let names = &defs.families[&family];
            assert_eq!(names[0], UI_FONT_NAME);
            assert_eq!(names[1], HACK);
        }
        let icons = &defs.families[&icon_family()];
        assert_eq!(icons[0], NERD_FONT_NAME);
        assert_eq!(icons[1], UI_FONT_NAME);
    }

    #[test]
    fn font_names_normalize() {
        assert_eq!(normalize_font_name("JetBrains Mono"), "jetbrainsmono");
        assert_eq!(normalize_font_name("pragmata-pro_x"), "pragmataprox");
    }

    #[test]
    fn find_font_file_by_name_prefers_exact_then_regular() {
        let dir = tempfile::tempdir().unwrap();
        for n in [
            "FooMono-Bold.ttf",
            "FooMono-Regular.ttf",
            "Bar.otf",
            "Baz.txt",
        ] {
            std::fs::write(dir.path().join(n), b"x").unwrap();
        }
        let dirs = [dir.path().to_path_buf()];
        assert_eq!(
            find_font_file_by_name(&dirs, "Foo Mono")
                .unwrap()
                .file_name()
                .unwrap(),
            "FooMono-Regular.ttf"
        );
        assert_eq!(
            find_font_file_by_name(&dirs, "bar")
                .unwrap()
                .file_name()
                .unwrap(),
            "Bar.otf"
        );
        assert!(find_font_file_by_name(&dirs, "baz").is_none());
        std::fs::write(dir.path().join("FooMono.ttf"), b"x").unwrap();
        assert_eq!(
            find_font_file_by_name(&dirs, "FooMono")
                .unwrap()
                .file_name()
                .unwrap(),
            "FooMono.ttf"
        );
    }

    #[test]
    fn resolve_ui_font_accepts_paths_and_rejects_unknown_names() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x.ttf");
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(resolve_ui_font(f.to_str().unwrap()).unwrap(), f);
        assert!(resolve_ui_font("").is_err());
        assert!(resolve_ui_font("NoSuchFontFamilyXyz123").is_err());
    }

    #[test]
    fn font_magic() {
        assert!(looks_like_font(&[0, 1, 0, 0, 9]));
        assert!(looks_like_font(b"OTTO...."));
        assert!(looks_like_font(b"ttcf...."));
        assert!(!looks_like_font(b"PK\x03\x04"));
        assert!(!looks_like_font(b"ab"));
    }

    #[test]
    fn damaged_font_with_valid_magic_is_rejected_without_panic() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("BadNerdFontMono-Regular.ttf");
        std::fs::write(&bad, b"\x00\x01\x00\x00fake font data").unwrap();
        assert!(read_font(&bad).is_none());
        let ctx = egui::Context::default();
        assert!(!install_first_usable_font(&ctx, [bad.as_path()]));
    }

    #[test]
    fn usable_font_passes_probe_and_later_candidate_is_used() {
        let defs = FontDefinitions::default();
        let hack = defs.font_data.get(HACK).expect("egui ships Hack");
        let bytes: &[u8] = (*hack.font).as_ref();
        assert!(font_is_usable(bytes));

        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("BadNerdFontMono-Regular.ttf");
        std::fs::write(&bad, b"\x00\x01\x00\x00fake").unwrap();
        let good = dir.path().join("GoodNerdFont-Regular.ttf");
        std::fs::write(&good, bytes).unwrap();
        let ctx = egui::Context::default();
        assert!(install_first_usable_font(
            &ctx,
            [bad.as_path(), good.as_path()]
        ));
    }

    #[test]
    fn ranked_search_lists_all_candidates_best_first() {
        let dir = tempfile::tempdir().unwrap();
        for n in [
            "FooNerdFont-Bold.ttf",
            "FooNerdFontMono-Regular.ttf",
            "Other.ttf",
        ] {
            std::fs::write(dir.path().join(n), b"x").unwrap();
        }
        let v = search_dirs_ranked(&[dir.path().to_path_buf()]);
        assert_eq!(v.len(), 2);
        assert!(v[0].ends_with("FooNerdFontMono-Regular.ttf"));
    }

    #[test]
    fn default_dirs_not_empty() {
        assert!(!default_font_dirs().is_empty());
    }
}
