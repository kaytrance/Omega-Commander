//! User configuration: loading, saving and path helpers.
//!
//! The config lives in `config_dir()/config.toml`. Every field has a default,
//! so a partial file is valid and missing keys fall back to defaults.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::entries::SortMode;
use crate::theme::CustomColors;

const APP_DIR: &str = "omegacommander";
const CONFIG_FILE: &str = "config.toml";

/// Which columns a pane shows. The name column is always shown.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Columns {
    pub name: bool,
    pub size: bool,
    pub modified: bool,
    pub file_type: bool,
}

impl Default for Columns {
    fn default() -> Self {
        Columns {
            name: true,
            size: true,
            modified: true,
            file_type: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    pub left_path: String,
    pub right_path: String,
    pub left_columns: Columns,
    pub right_columns: Columns,
    pub sort: SortMode,
    pub sort_descending: bool,
    pub show_hidden: bool,
    pub use_trash: bool,
    pub editor: Option<String>,
    pub editor_in_terminal: Option<bool>,
    pub terminal: Option<String>,
    pub font_path: Option<String>,
    /// Font for all text: a TTF/OTF path or an installed family name.
    /// Unset means egui's bundled Hack.
    pub ui_font: Option<String>,
    pub font_size: f32,
    pub ui_theme: String,
    #[serde(flatten)]
    pub ui_colors: CustomColors,
    /// Overrides the default `~/.cache/wal/colors.json`.
    pub wal_colors_path: Option<String>,
    pub confirm_delete: bool,
    pub confirm_overwrite: bool,
    /// Pane that has focus at startup.
    pub active_pane: PaneSide,
    /// Start with both panes or only the focused one.
    pub pane_layout: PaneLayout,
    /// Folders listed in the F2 favourites window.
    pub favourites: Vec<String>,
    /// Programs that Enter uses for files, keyed by extension without the
    /// dot. A key can list several extensions separated by commas.
    pub open_with: BTreeMap<String, String>,
    /// Sorts that some folders open with instead of `sort`.
    pub sorting_defaults: SortingDefaults,
}

/// Per-folder sort defaults, written as comma-separated folder lists.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct SortingDefaults {
    /// Folders that open sorted by modification time, newest first.
    pub by_date_desc: String,
}

impl SortingDefaults {
    /// The folders of `by_date_desc`, with `~` expanded.
    pub fn by_date_desc_dirs(&self) -> Vec<PathBuf> {
        split_folders(&self.by_date_desc)
    }
}

fn split_folders(list: &str) -> Vec<PathBuf> {
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_tilde)
        .collect()
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PaneSide {
    Left,
    #[default]
    Right,
}

/// How many panes the window shows. Alt+F1 and Alt+F2 switch it for the
/// session.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PaneLayout {
    #[default]
    Dual,
    Single,
}

impl PaneSide {
    pub fn index(self) -> usize {
        match self {
            PaneSide::Left => 0,
            PaneSide::Right => 1,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            left_path: "~".to_string(),
            right_path: "~".to_string(),
            left_columns: Columns::default(),
            right_columns: Columns::default(),
            sort: SortMode::Type,
            sort_descending: false,
            show_hidden: false,
            use_trash: true,
            editor: None,
            editor_in_terminal: None,
            terminal: None,
            font_path: None,
            ui_font: None,
            font_size: 14.0,
            ui_theme: "wal".to_string(),
            ui_colors: CustomColors::default(),
            wal_colors_path: None,
            confirm_delete: true,
            confirm_overwrite: true,
            active_pane: PaneSide::Right,
            pane_layout: PaneLayout::Dual,
            favourites: Vec::new(),
            open_with: BTreeMap::new(),
            sorting_defaults: SortingDefaults::default(),
        }
    }
}

/// `$XDG_CONFIG_HOME/omegacommander` if that variable is set to an absolute
/// path, otherwise `dirs::config_dir()/omegacommander` (`~/.config` on Linux,
/// `~/Library/Application Support` on macOS, `%APPDATA%` on Windows).
pub fn config_dir() -> PathBuf {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    config_dir_from(xdg, dirs::config_dir())
}

fn config_dir_from(xdg: Option<PathBuf>, platform: Option<PathBuf>) -> PathBuf {
    let base = xdg
        .filter(|p| p.is_absolute())
        .or(platform)
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_DIR)
}

pub fn config_path() -> PathBuf {
    config_dir().join(CONFIG_FILE)
}

impl Config {
    /// Loads the config from `config_path()`. Writes a default file if none
    /// exists. On a parse error, reports to stderr and returns defaults
    /// without touching the user's file.
    #[allow(dead_code)] // contract API; main uses load_checked
    pub fn load() -> Config {
        Self::load_checked().0
    }

    /// Like [`Config::load`], but also returns the parse error when the
    /// existing file could not be read. The caller must not save over the
    /// file in that case, or the user's settings are lost.
    pub fn load_checked() -> (Config, Option<String>) {
        Self::load_or_init(&config_path())
    }

    fn load_or_init(path: &Path) -> (Config, Option<String>) {
        if !path.exists() {
            let cfg = Config::default();
            if let Err(e) = cfg.save_to(path) {
                eprintln!("omegacommander: could not write default config: {e}");
            }
            return (cfg, None);
        }
        match Self::load_from(path) {
            Ok(cfg) => (cfg, None),
            Err(e) => {
                eprintln!("omegacommander: {e}; using defaults");
                (Config::default(), Some(e))
            }
        }
    }

    pub fn load_from(path: &Path) -> Result<Config, String> {
        let text =
            fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&text).map_err(|e| format!("invalid config {}: {e}", path.display()))?;
        cfg.normalize();
        Ok(cfg)
    }

    #[allow(dead_code)] // contract API; the app saves through save_to
    pub fn save(&self) -> Result<(), String> {
        self.save_to(&config_path())
    }

    /// Writes the config atomically (temp file in the same dir, then rename),
    /// creating parent directories as needed.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        let text =
            toml::to_string_pretty(self).map_err(|e| format!("cannot serialize config: {e}"))?;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("cannot write {}: {e}", path.display())
        })
    }

    /// Clamps values a hand-edited file could break.
    fn normalize(&mut self) {
        self.left_columns.name = true;
        self.right_columns.name = true;
        if !self.font_size.is_finite() || self.font_size < 6.0 {
            self.font_size = Config::default().font_size;
        } else if self.font_size > 72.0 {
            self.font_size = 72.0;
        }
    }
}

/// Expands a leading `~` (`~`, `~/x`, and `~\x` on Windows) to the home
/// directory. Other strings, including `~user`, are returned unchanged.
pub fn expand_tilde(s: &str) -> PathBuf {
    expand_tilde_with(s, dirs::home_dir())
}

/// `p` for display, with the home folder written as `~`: `~`, `~/dev`.
/// The inverse of [`expand_tilde`]. Other paths are shown as they are.
pub fn tilde_path(p: &Path) -> String {
    tilde_path_with(p, dirs::home_dir().as_deref())
}

fn tilde_path_with(p: &Path, home: Option<&Path>) -> String {
    match home
        .filter(|h| h.parent().is_some())
        .and_then(|h| p.strip_prefix(h).ok())
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        None => p.display().to_string(),
    }
}

fn expand_tilde_with(s: &str, home: Option<PathBuf>) -> PathBuf {
    let Some(home) = home else {
        return PathBuf::from(s);
    };
    if s == "~" {
        return home;
    }
    let rest = s.strip_prefix("~/").or_else(|| {
        if cfg!(windows) {
            s.strip_prefix("~\\")
        } else {
            None
        }
    });
    match rest {
        Some(rest) => home.join(rest),
        None => PathBuf::from(s),
    }
}

/// Expands `~` and returns the path if it is an existing directory, else the
/// home directory (or `/` / the current dir as a last resort).
pub fn resolve_start_path(s: &str) -> PathBuf {
    resolve_start_path_with(s, dirs::home_dir())
}

fn resolve_start_path_with(s: &str, home: Option<PathBuf>) -> PathBuf {
    let trimmed = s.trim();
    if !trimmed.is_empty() {
        let p = expand_tilde_with(trimmed, home.clone());
        if p.is_dir() {
            return p;
        }
    }
    if let Some(h) = home.filter(|h| h.is_dir()) {
        return h;
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::tempdir;

    #[test]
    fn home_is_shown_as_tilde() {
        let home = Path::new("/home/me");
        let show = |p: &str| tilde_path_with(Path::new(p), Some(home));
        assert_eq!(show("/home/me"), "~");
        assert_eq!(
            show("/home/me/dev/x"),
            format!("~{0}dev{0}x", std::path::MAIN_SEPARATOR)
        );
        assert_eq!(show("/home/meow"), "/home/meow");
        assert_eq!(show("/etc"), "/etc");
        // A root home (some containers) is not abbreviated.
        assert_eq!(
            tilde_path_with(Path::new("/etc"), Some(Path::new("/"))),
            "/etc"
        );
        assert_eq!(tilde_path_with(home, None), "/home/me");
        // Round trip through expand_tilde.
        assert_eq!(
            expand_tilde_with(&show("/home/me/a"), Some(home.to_path_buf())),
            Path::new("/home/me/a")
        );
    }

    #[test]
    fn defaults() {
        let c = Config::default();
        assert_eq!(c.left_path, "~");
        assert_eq!(c.right_path, "~");
        assert_eq!(
            c.left_columns,
            Columns {
                name: true,
                size: true,
                modified: true,
                file_type: false
            }
        );
        assert_eq!(c.right_columns, c.left_columns);
        assert_eq!(c.sort, SortMode::Type);
        assert!(!c.sort_descending);
        assert!(!c.show_hidden);
        assert!(c.use_trash);
        assert!(c.editor.is_none());
        assert!(c.editor_in_terminal.is_none());
        assert!(c.terminal.is_none());
        assert!(c.font_path.is_none());
        assert_eq!(c.font_size, 14.0);
        assert_eq!(c.ui_theme, "wal");
        assert!(c.wal_colors_path.is_none());
        assert!(c.confirm_delete);
        assert!(c.confirm_overwrite);
        assert_eq!(c.active_pane, PaneSide::Right);
        assert!(c.favourites.is_empty());
    }

    #[test]
    fn active_pane_and_favourites_parse() {
        let c: Config =
            toml::from_str("active_pane = \"left\"\nfavourites = [\"~/src\", \"/tmp\"]\n").unwrap();
        assert_eq!(c.active_pane, PaneSide::Left);
        assert_eq!(c.active_pane.index(), 0);
        assert_eq!(c.favourites, vec!["~/src".to_string(), "/tmp".to_string()]);
    }

    #[test]
    fn sorting_defaults_parse_folder_list() {
        let c: Config =
            toml::from_str("[sorting_defaults]\nby_date_desc = \"/a, /b/ ,,\"\n").unwrap();
        assert_eq!(
            c.sorting_defaults.by_date_desc_dirs(),
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );
        assert!(
            Config::default()
                .sorting_defaults
                .by_date_desc_dirs()
                .is_empty()
        );
    }

    #[test]
    fn round_trip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested/sub/config.toml");
        let c = Config {
            left_path: "/tmp".into(),
            right_path: "~/src".into(),
            right_columns: Columns {
                name: true,
                size: false,
                modified: true,
                file_type: true,
            },
            sort: SortMode::Modified,
            sort_descending: true,
            show_hidden: true,
            use_trash: false,
            editor: Some("nvim".into()),
            editor_in_terminal: Some(true),
            terminal: Some("foot".into()),
            font_path: Some("/fonts/x.ttf".into()),
            font_size: 16.5,
            wal_colors_path: Some("/w/colors.json".into()),
            confirm_delete: false,
            confirm_overwrite: false,
            active_pane: PaneSide::Left,
            pane_layout: PaneLayout::Single,
            favourites: vec!["~/a".into(), "/b c".into()],
            sorting_defaults: SortingDefaults {
                by_date_desc: "~/Downloads, /tmp".into(),
            },
            ..Config::default()
        };
        c.save_to(&path).unwrap();
        assert!(!path.with_extension("toml.tmp").exists());
        let back = Config::load_from(&path).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn default_round_trip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        Config::default().save_to(&path).unwrap();
        assert_eq!(Config::load_from(&path).unwrap(), Config::default());
    }

    #[test]
    fn custom_colors_survive_saving_a_preset() {
        use std::fmt::Write as _;

        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut input = String::from("ui_theme = \"custom\"\nbackground = \"#abcdef\"\n");
        for i in 0..16 {
            writeln!(input, "color{i} = \"#{i:06x}\"").unwrap();
        }
        fs::write(&path, input).unwrap();
        let mut config = Config::load_from(&path).unwrap();
        let palette = config.ui_colors.palette().unwrap();
        assert_eq!(
            palette.background,
            crate::theme::parse_hex("#abcdef").unwrap()
        );
        assert_eq!(palette.foreground, palette.colors[15]);
        assert_eq!(palette.cursor, palette.foreground);
        for (i, color) in palette.colors.iter().enumerate() {
            assert_eq!(color.b(), i as u8);
        }

        config.ui_theme = "dracula".into();
        config.save_to(&path).unwrap();
        let saved = Config::load_from(&path).unwrap();
        assert_eq!(saved.ui_theme, "dracula");
        assert_eq!(saved.ui_colors.palette().unwrap(), palette);
    }

    #[test]
    fn partial_toml_fills_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "show_hidden = true\nsort = \"extension\"\n[left_columns]\nfile_type = true\n",
        )
        .unwrap();
        let c = Config::load_from(&path).unwrap();
        assert!(c.show_hidden);
        assert_eq!(c.sort, SortMode::Extension);
        assert!(c.left_columns.file_type);
        assert!(c.left_columns.size);
        assert!(c.left_columns.modified);
        assert_eq!(c.right_columns, Columns::default());
        assert_eq!(c.font_size, 14.0);
        assert!(c.use_trash);
        assert_eq!(c.left_path, "~");
    }

    #[test]
    fn empty_file_is_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "").unwrap();
        assert_eq!(Config::load_from(&path).unwrap(), Config::default());
    }

    #[test]
    fn name_column_forced_on_and_font_clamped() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "font_size = 1.0\n[right_columns]\nname = false\n").unwrap();
        let c = Config::load_from(&path).unwrap();
        assert!(c.right_columns.name);
        assert_eq!(c.font_size, 14.0);
        fs::write(&path, "font_size = 500.0\n").unwrap();
        assert_eq!(Config::load_from(&path).unwrap().font_size, 72.0);
    }

    #[test]
    fn invalid_toml_is_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "show_hidden = \"yes\"\n").unwrap();
        assert!(Config::load_from(&path).is_err());
        fs::write(&path, "sort = \"bogus\"\n").unwrap();
        assert!(Config::load_from(&path).is_err());
        assert!(Config::load_from(&dir.path().join("missing.toml")).is_err());
    }

    #[test]
    fn load_or_init_creates_default_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("omegacommander/config.toml");
        let (c, err) = Config::load_or_init(&path);
        assert_eq!(c, Config::default());
        assert!(err.is_none());
        assert!(path.is_file());
        assert_eq!(Config::load_from(&path).unwrap(), Config::default());
    }

    #[test]
    fn load_or_init_keeps_broken_user_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let broken = "this is = = not toml";
        fs::write(&path, broken).unwrap();
        let (c, err) = Config::load_or_init(&path);
        assert_eq!(c, Config::default());
        assert!(
            err.is_some(),
            "a parse error must be reported to the caller"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    }

    #[test]
    fn config_dir_resolution() {
        assert_eq!(
            config_dir_from(Some("/xdg".into()), Some("/plat".into())),
            PathBuf::from("/xdg/omegacommander")
        );
        assert_eq!(
            config_dir_from(Some("relative".into()), Some("/plat".into())),
            PathBuf::from("/plat/omegacommander")
        );
        assert_eq!(
            config_dir_from(None, Some("/plat".into())),
            PathBuf::from("/plat/omegacommander")
        );
        assert!(config_path().ends_with("omegacommander/config.toml"));
    }

    #[test]
    fn tilde_expansion() {
        let home = Some(PathBuf::from("/home/u"));
        assert_eq!(
            expand_tilde_with("~", home.clone()),
            PathBuf::from("/home/u")
        );
        assert_eq!(
            expand_tilde_with("~/a/b", home.clone()),
            PathBuf::from("/home/u/a/b")
        );
        assert_eq!(
            expand_tilde_with("/abs", home.clone()),
            PathBuf::from("/abs")
        );
        assert_eq!(
            expand_tilde_with("~other", home.clone()),
            PathBuf::from("~other")
        );
        assert_eq!(expand_tilde_with("a/~", home), PathBuf::from("a/~"));
        assert_eq!(expand_tilde_with("~/x", None), PathBuf::from("~/x"));
        if let Some(h) = dirs::home_dir() {
            assert_eq!(expand_tilde("~"), h);
        }
    }

    #[test]
    fn start_path_resolution() {
        let home = tempdir().unwrap();
        let sub = home.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let file = home.path().join("file.txt");
        fs::write(&file, "x").unwrap();
        let h = Some(home.path().to_path_buf());

        assert_eq!(resolve_start_path_with("~/sub", h.clone()), sub);
        assert_eq!(
            resolve_start_path_with(sub.to_str().unwrap(), h.clone()),
            sub
        );
        assert_eq!(resolve_start_path_with("~", h.clone()), home.path());
        assert_eq!(
            resolve_start_path_with("/definitely/not/here", h.clone()),
            home.path()
        );
        assert_eq!(
            resolve_start_path_with(file.to_str().unwrap(), h.clone()),
            home.path()
        );
        assert_eq!(resolve_start_path_with("", h.clone()), home.path());
        assert_eq!(resolve_start_path_with("   ", h), home.path());
        assert!(resolve_start_path_with("/definitely/not/here", None).is_dir());
    }
}
