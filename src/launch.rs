//! Starting external programs: the system opener (Enter on a file) and the
//! external editor (F4).
//!
//! Command resolution is done by pure functions that take the environment as
//! parameters, so it can be tested without touching the real environment.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::Config;

/// Editors that need a terminal to run in.
const TERMINAL_EDITORS: &[&str] = &[
    "vi",
    "vim",
    "nvim",
    "neovim",
    "nano",
    "pico",
    "micro",
    "hx",
    "helix",
    "kak",
    "joe",
    "jed",
    "ne",
    "mcedit",
    "ed",
    "mg",
    "emacs-nox",
    "amp",
    "kibi",
    "tilde",
    "dte",
    "zile",
    "jove",
];

/// Terminals tried in order when neither `config.terminal` nor `$TERMINAL` is set.
#[cfg(all(unix, not(target_os = "macos")))]
const DEFAULT_TERMINALS: &[&str] = &[
    "alacritty",
    "foot",
    "kitty",
    "wezterm",
    "ghostty",
    "gnome-terminal",
    "konsole",
    "xfce4-terminal",
    "x-terminal-emulator",
    "xterm",
];

/// Splits a command line into words. Supports single and double quotes and
/// backslash escapes outside single quotes. Good enough for editor settings
/// like `code --wait` or `"C:\Program Files\Foo\foo.exe" -n`.
pub fn split_command(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('"') if c == '\\' => match chars.peek() {
                Some(&n) if n == '"' || n == '\\' => {
                    cur.push(n);
                    chars.next();
                }
                _ => cur.push(c),
            },
            Some(_) => cur.push(c),
            None => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    in_word = true;
                }
                c if c.is_whitespace() => {
                    if in_word {
                        out.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                // Backslashes are kept literally outside quotes so Windows
                // paths survive.
                c => {
                    cur.push(c);
                    in_word = true;
                }
            },
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

/// File name of a program without directory and `.exe`.
fn program_name(prog: &str) -> String {
    let base = Path::new(prog)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| prog.to_string());
    let lower = base.to_lowercase();
    lower
        .strip_suffix(".exe")
        .map(str::to_string)
        .unwrap_or(lower)
}

/// Whether `argv` is an editor that needs a terminal.
pub fn is_terminal_editor(argv: &[String]) -> bool {
    let Some(prog) = argv.first() else {
        return false;
    };
    let name = program_name(prog);
    if name == "emacs" {
        return argv
            .iter()
            .any(|a| a == "-nw" || a == "--no-window-system" || a == "-t");
    }
    TERMINAL_EDITORS.contains(&name.as_str())
}

/// The flag a known terminal needs before the command to run, if any.
/// `None` means the terminal is not known; `-e` is assumed.
fn terminal_exec_args(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "alacritty"
        | "foot"
        | "konsole"
        | "xterm"
        | "urxvt"
        | "rxvt"
        | "st"
        | "ghostty"
        | "x-terminal-emulator"
        | "terminator"
        | "tilix"
        | "lxterminal"
        | "sakura" => &["-e"],
        // kitty takes the program as plain trailing arguments.
        "kitty" => &[],
        "wezterm" => &["start", "--"],
        "gnome-terminal" | "kgx" | "ptyxis" => &["--"],
        "xfce4-terminal" | "mate-terminal" => &["-x"],
        "wt" => &["--"],
        _ => return None,
    })
}

/// Builds the argv that runs `cmd` inside `terminal`.
///
/// A terminal given as a single known program name gets its exec flag added
/// (`kitty` -> `kitty -e`). A terminal given with arguments (`wezterm start --`)
/// is used as written, and the command is appended. A single unknown name gets
/// `-e`.
pub fn wrap_in_terminal(terminal: &str, cmd: &[String]) -> Vec<String> {
    let mut argv = split_command(terminal);
    if argv.len() == 1 {
        let name = program_name(&argv[0]);
        let flags = terminal_exec_args(&name).unwrap_or(&["-e"]);
        argv.extend(flags.iter().map(|s| s.to_string()));
    }
    argv.extend(cmd.iter().cloned());
    argv
}

/// Environment values that affect editor resolution.
#[derive(Clone, Debug, Default)]
pub struct EditorEnv {
    pub visual: Option<String>,
    pub editor: Option<String>,
    pub terminal: Option<String>,
}

impl EditorEnv {
    pub fn from_process() -> Self {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        EditorEnv {
            visual: get("VISUAL"),
            editor: get("EDITOR"),
            terminal: get("TERMINAL"),
        }
    }
}

/// How to open a file for editing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditPlan {
    /// Run this argv (the file path is already appended).
    Run(Vec<String>),
    /// No editor configured: use the system opener.
    SystemOpener,
}

/// Picks the editor: `config.editor`, then `$VISUAL`, then `$EDITOR`, then the
/// system opener. A terminal editor (or `editor_in_terminal = true`) is
/// wrapped in a terminal; `editor_in_terminal = false` turns detection off.
/// `find_terminal` is called only when a terminal is needed and none is
/// configured; it returns the first available terminal program.
pub fn plan_edit(
    config: &Config,
    env: &EditorEnv,
    path: &Path,
    find_terminal: &dyn Fn() -> Option<String>,
) -> Result<EditPlan, String> {
    let spec = config
        .editor
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env.visual.clone())
        .or_else(|| env.editor.clone());
    let Some(spec) = spec else {
        return Ok(EditPlan::SystemOpener);
    };
    let mut argv = split_command(&spec);
    if argv.is_empty() {
        return Ok(EditPlan::SystemOpener);
    }
    let needs_terminal = config
        .editor_in_terminal
        .unwrap_or_else(|| is_terminal_editor(&argv));
    argv.push(path.to_string_lossy().into_owned());
    if !needs_terminal {
        return Ok(EditPlan::Run(argv));
    }
    let terminal = config
        .terminal
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env.terminal.clone())
        .or_else(find_terminal);
    match terminal {
        Some(t) => Ok(EditPlan::Run(wrap_in_terminal(&t, &argv))),
        None => platform_terminal_fallback(&argv),
    }
}

#[cfg(target_os = "macos")]
fn platform_terminal_fallback(argv: &[String]) -> Result<EditPlan, String> {
    // Terminal.app via AppleScript; quote each word for the shell.
    let cmd = argv
        .iter()
        .map(|a| format!("'{}'", a.replace('\'', "'\\''")))
        .collect::<Vec<_>>()
        .join(" ");
    let script = format!(
        "tell application \"Terminal\" to do script \"{}\"",
        cmd.replace('\\', "\\\\").replace('"', "\\\"")
    );
    Ok(EditPlan::Run(vec![
        "osascript".into(),
        "-e".into(),
        script,
        "-e".into(),
        "tell application \"Terminal\" to activate".into(),
    ]))
}

#[cfg(windows)]
fn platform_terminal_fallback(argv: &[String]) -> Result<EditPlan, String> {
    // conhost.exe opens a console window and runs the rest of its command
    // line in it. Unlike `cmd /C start`, nothing here is parsed by cmd.exe,
    // so `&`, `^`, `%` and `|` in file names stay literal.
    let mut v: Vec<String> = vec!["conhost.exe".into()];
    v.extend(argv.iter().cloned());
    Ok(EditPlan::Run(v))
}

#[cfg(not(any(target_os = "macos", windows)))]
fn platform_terminal_fallback(argv: &[String]) -> Result<EditPlan, String> {
    Err(format!(
        "{} needs a terminal, but none was found; set `terminal` in {}",
        argv.first().map(String::as_str).unwrap_or("editor"),
        crate::config::config_path().display()
    ))
}

/// Whether `prog` is an executable reachable through `$PATH`.
pub fn in_path(prog: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        let p = dir.join(prog);
        if p.is_file() {
            return true;
        }
        cfg!(windows) && dir.join(format!("{prog}.exe")).is_file()
    })
}

/// The first default terminal found in `$PATH`.
pub fn find_terminal() -> Option<String> {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        DEFAULT_TERMINALS
            .iter()
            .find(|t| in_path(t))
            .map(|t| t.to_string())
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        None
    }
}

/// Starts `argv` detached from the UI: no stdio, and a thread reaps the
/// child so it does not linger as a zombie.
pub fn spawn_detached(argv: &[String], cwd: Option<&Path>) -> Result<(), String> {
    let (prog, args) = argv.split_first().ok_or("empty command")?;
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start {prog}: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// The argv that opens `path` with the desktop's default application.
#[cfg_attr(windows, allow(dead_code))] // Windows opens through explorer.exe directly
pub fn system_open_argv(path: &Path) -> Vec<String> {
    let p = path.to_string_lossy().into_owned();
    if cfg!(target_os = "macos") {
        vec!["open".into(), p]
    } else if cfg!(windows) {
        // Not `cmd /C start`: cmd.exe would treat `&`, `^` and `%` in the
        // file name as syntax.
        vec!["explorer.exe".into(), p]
    } else {
        vec!["xdg-open".into(), p]
    }
}

/// Opens `path` with the desktop's default application.
#[cfg(not(windows))]
pub fn open_with_system(path: &Path) -> Result<(), String> {
    spawn_detached(&system_open_argv(path), path.parent())
}

/// Opens `path` with the desktop's default application.
#[cfg(windows)]
pub fn open_with_system(path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    // explorer.exe splits its command line on commas, and std only quotes
    // arguments that contain spaces, so always quote the path. Windows file
    // names cannot contain `"`.
    let mut cmd = Command::new("explorer.exe");
    cmd.raw_arg(format!("\"{}\"", path.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = path.parent().filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start explorer.exe: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// The command from `config.open_with` for `path`'s extension, with the path
/// put in place of `%f`, or appended when there is no `%f`. Extensions match
/// without regard to case, and a longer one wins, so `tar.gz` beats `gz`.
pub fn open_with_argv(rules: &BTreeMap<String, String>, path: &Path) -> Option<Vec<String>> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    let mut best: Option<(usize, &str)> = None;
    for (keys, cmd) in rules {
        for ext in keys.split(',') {
            let ext = ext.trim().trim_start_matches('.').to_lowercase();
            if ext.is_empty() || !name.ends_with(&format!(".{ext}")) {
                continue;
            }
            if best.is_none_or(|(len, _)| ext.len() > len) {
                best = Some((ext.len(), cmd));
            }
        }
    }
    let mut argv = split_command(best?.1);
    if argv.is_empty() {
        return None;
    }
    let p = path.to_string_lossy();
    if argv.iter().any(|a| a.contains("%f")) {
        for a in &mut argv {
            *a = a.replace("%f", &p);
        }
    } else {
        argv.push(p.into_owned());
    }
    Some(argv)
}

/// True for a file with an execute bit that starts with an ELF header or a
/// `#!` line. Text files that only carry the bit, as on FAT or NTFS mounts,
/// do not count.
#[cfg(unix)]
pub fn is_runnable(path: &Path) -> bool {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return false;
    }
    let mut head = [0u8; 4];
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    match f.read(&mut head) {
        Ok(n) => head[..n].starts_with(b"\x7fELF") || head[..n].starts_with(b"#!"),
        Err(_) => false,
    }
}

#[cfg(not(unix))]
pub fn is_runnable(_path: &Path) -> bool {
    false
}

/// Opens a file on Enter: an `open_with` rule first, then runs the file if
/// it is a program, else the desktop's default application.
pub fn open_file(config: &Config, path: &Path) -> Result<(), String> {
    let dir = path.parent();
    if let Some(argv) = open_with_argv(&config.open_with, path) {
        return spawn_detached(&argv, dir);
    }
    if is_runnable(path) {
        return spawn_detached(&[path.to_string_lossy().into_owned()], dir);
    }
    open_with_system(path)
}

/// Opens `path` in the configured editor (F4).
pub fn edit_file(config: &Config, path: &Path) -> Result<String, String> {
    let plan = plan_edit(config, &EditorEnv::from_process(), path, &find_terminal)?;
    let dir: Option<PathBuf> = path.parent().map(Path::to_path_buf);
    match plan {
        EditPlan::SystemOpener => {
            open_with_system(path)?;
            Ok("opened with the system opener".to_string())
        }
        EditPlan::Run(argv) => {
            spawn_detached(&argv, dir.as_deref())?;
            Ok(format!("started {}", argv[0]))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn split_handles_quotes() {
        assert_eq!(split_command("code --wait"), s(&["code", "--wait"]));
        assert_eq!(split_command("  vim  "), s(&["vim"]));
        assert_eq!(
            split_command(r#""C:\Program Files\Ed\ed.exe" -n"#),
            s(&[r"C:\Program Files\Ed\ed.exe", "-n"])
        );
        assert_eq!(
            split_command("a 'b c' \"d\\\"e\""),
            s(&["a", "b c", "d\"e"])
        );
        assert_eq!(split_command("x ''"), s(&["x", ""]));
        assert!(split_command("   ").is_empty());
    }

    #[test]
    fn detects_terminal_editors() {
        assert!(is_terminal_editor(&s(&["vim"])));
        assert!(is_terminal_editor(&s(&["/usr/bin/nvim", "-u", "NONE"])));
        assert!(is_terminal_editor(&s(&["hx"])));
        assert!(!is_terminal_editor(&s(&["code", "--wait"])));
        assert!(!is_terminal_editor(&s(&["emacs"])));
        assert!(is_terminal_editor(&s(&["emacs", "-nw"])));
        assert!(!is_terminal_editor(&[]));
    }

    #[test]
    fn wraps_in_terminal() {
        let cmd = s(&["vim", "/f"]);
        assert_eq!(
            wrap_in_terminal("alacritty", &cmd),
            s(&["alacritty", "-e", "vim", "/f"])
        );
        assert_eq!(
            wrap_in_terminal("wezterm", &cmd),
            s(&["wezterm", "start", "--", "vim", "/f"])
        );
        assert_eq!(
            wrap_in_terminal("gnome-terminal", &cmd),
            s(&["gnome-terminal", "--", "vim", "/f"])
        );
        assert_eq!(
            wrap_in_terminal("myterm", &cmd),
            s(&["myterm", "-e", "vim", "/f"])
        );
        assert_eq!(
            wrap_in_terminal("foo --run", &cmd),
            s(&["foo", "--run", "vim", "/f"])
        );
    }

    fn no_term() -> Option<String> {
        None
    }

    #[test]
    fn plan_order_config_visual_editor_opener() {
        let p = Path::new("/x/file.txt");
        let mut cfg = Config::default();
        let env = EditorEnv {
            visual: Some("code -w".into()),
            editor: Some("nano".into()),
            terminal: Some("kitty".into()),
        };
        // $VISUAL beats $EDITOR.
        assert_eq!(
            plan_edit(&cfg, &env, p, &no_term).unwrap(),
            EditPlan::Run(s(&["code", "-w", "/x/file.txt"]))
        );
        // $EDITOR is a terminal editor -> wrapped in $TERMINAL.
        let env2 = EditorEnv {
            visual: None,
            ..env.clone()
        };
        assert_eq!(
            plan_edit(&cfg, &env2, p, &no_term).unwrap(),
            EditPlan::Run(s(&["kitty", "nano", "/x/file.txt"]))
        );
        // config.editor wins, config.terminal beats $TERMINAL.
        cfg.editor = Some("vim".into());
        cfg.terminal = Some("foot".into());
        assert_eq!(
            plan_edit(&cfg, &env, p, &no_term).unwrap(),
            EditPlan::Run(s(&["foot", "-e", "vim", "/x/file.txt"]))
        );
        // editor_in_terminal = false turns the wrapping off.
        cfg.editor_in_terminal = Some(false);
        assert_eq!(
            plan_edit(&cfg, &env, p, &no_term).unwrap(),
            EditPlan::Run(s(&["vim", "/x/file.txt"]))
        );
        // editor_in_terminal = true forces it for a GUI-looking name.
        cfg.editor = Some("myeditor".into());
        cfg.editor_in_terminal = Some(true);
        assert_eq!(
            plan_edit(&cfg, &env, p, &no_term).unwrap(),
            EditPlan::Run(s(&["foot", "-e", "myeditor", "/x/file.txt"]))
        );
        // Nothing configured -> system opener.
        let cfg = Config::default();
        assert_eq!(
            plan_edit(&cfg, &EditorEnv::default(), p, &no_term).unwrap(),
            EditPlan::SystemOpener
        );
    }

    #[test]
    fn plan_uses_found_terminal() {
        let cfg = Config {
            editor: Some("vim".into()),
            ..Config::default()
        };
        let found = || Some("xterm".to_string());
        assert_eq!(
            plan_edit(&cfg, &EditorEnv::default(), Path::new("/f"), &found).unwrap(),
            EditPlan::Run(s(&["xterm", "-e", "vim", "/f"]))
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn plan_errors_without_terminal_on_linux() {
        let cfg = Config {
            editor: Some("vim".into()),
            ..Config::default()
        };
        assert!(plan_edit(&cfg, &EditorEnv::default(), Path::new("/f"), &no_term).is_err());
    }

    #[test]
    fn system_open_argv_ends_with_path() {
        let argv = system_open_argv(Path::new("/a b/c.txt"));
        assert_eq!(argv.last().unwrap(), "/a b/c.txt");
        // Never routed through a shell that parses `&` or `%`.
        assert_ne!(argv[0], "cmd");
        assert_eq!(argv.len(), 2);
    }

    fn rules(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn open_with_matches_extension_case_insensitively() {
        let r = rules(&[("pdf", "evince")]);
        assert_eq!(
            open_with_argv(&r, Path::new("/d/Book.PDF")),
            Some(s(&["evince", "/d/Book.PDF"]))
        );
        assert_eq!(open_with_argv(&r, Path::new("/d/pdf")), None);
        assert_eq!(open_with_argv(&r, Path::new("/d/a.txt")), None);
    }

    #[test]
    fn open_with_key_lists_several_extensions() {
        let r = rules(&[("jpg, .png", "imv")]);
        assert_eq!(
            open_with_argv(&r, Path::new("/a.png")),
            Some(s(&["imv", "/a.png"]))
        );
    }

    #[test]
    fn open_with_prefers_longer_extension_and_substitutes_placeholder() {
        let r = rules(&[("gz", "zcat"), ("tar.gz", "ark --batch %f")]);
        assert_eq!(
            open_with_argv(&r, Path::new("/x.tar.gz")),
            Some(s(&["ark", "--batch", "/x.tar.gz"]))
        );
    }

    #[cfg(unix)]
    #[test]
    fn runnable_needs_exec_bit_and_program_header() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &[u8], mode: u32| {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p
        };
        assert!(is_runnable(&write("elf", b"\x7fELF\x02\x01", 0o755)));
        assert!(is_runnable(&write("sh", b"#!/bin/sh\n", 0o755)));
        assert!(!is_runnable(&write("noexec", b"\x7fELF\x02\x01", 0o644)));
        assert!(!is_runnable(&write("text", b"hello", 0o755)));
    }
}
