# OmegaCommander

A dual-pane file manager in the style of Total Commander, Norton Commander and
Midnight Commander. It is written in Rust with egui.

![OmegaCommander with /etc in the left pane and /boot in the right](review.png)

## Features

- Two panes. Tab switches between them. Ctrl+Left or Ctrl+Right shows the
  folder under the cursor in the left or right pane. On ".." or a file it
  shows the current pane's folder instead. Alt+F1 shows only the active
  pane, and Tab then switches which pane is shown. Alt+F2 shows both again.
- Shift+F2 asks for a path and opens it in the active pane. You can type
  or paste it, with or without surrounding quotes. A file path opens its
  folder with the cursor on the file.
- Columns you can show or hide per pane. Name, size and modified are on by
  default, and you can add a type column. Right-click a column header to
  change them.
- UI colors from pywal, built-in light and dark themes, or a custom terminal
  palette. Ctrl+F10 opens the theme selector for a live preview.
- Sorting by type (the default: folders first, then files by name), name,
  extension, size or modification time. Click a header to sort by it, and
  click it again to reverse the order. Sorting by modification time (Ctrl+F5
  or the header) starts with the newest files on top.
- File type icons from a Nerd Font, with plain Unicode symbols when no Nerd
  Font is installed.
- A built-in viewer, external editor. The viewer (F3) colors the syntax of
  C/C++, JavaScript/TypeScript, JSON, Markdown, Python, Rust, shell, SQL, TOML
  and YAML files up to 1 MiB. It picks the language from the file extension
  or the `#!` line. Fenced code blocks in Markdown get colors too when the
  fence names one of these languages.
- Zip, 7z, RAR, ARJ, tar, tar.gz and tar.bz2 archives open like folders.
  See Archives.
- Quick view (Shift+F3): the other pane previews the file or folder under the
  cursor. Text and binary files show as in the viewer, images are scaled to
  fit, and folders show their file count and total size.
- Enter on a file opens it with the program set for its extension in
  `[open_with]`, otherwise with the desktop's default application. On Linux
  and macOS, Enter runs executable programs and `#!` scripts.
- `+` and `-` mark and unmark by pattern, such as `*.jpg;*.png`. Ctrl+A and
  Ctrl+D mark and unmark everything.
- Copy, move, delete, find, extract and pack run on a background thread with
  a progress dialog and a Cancel button. The window keeps responding while
  they run.

## Keys

The bar at the bottom shows F1 to F10. Holding Alt, Shift or Ctrl relabels
the buttons with what each key does under that modifier; keys with nothing
bound are blank. Press F1 for all commands.

## Archives

Enter on a `.zip`, `.7z`, `.rar`, `.arj`, `.tar`, `.tar.gz`, `.tgz`,
`.tar.bz2` or `.tbz2` file opens it as a folder.
Backspace at its top level leaves it. Archives are read-only:

- F5 extracts the selection to the other pane, with the usual overwrite
  prompts.
- F3 and quick view (Shift+F3) show a file inside without extracting it.
- Enter on a file inside extracts it to a temp folder and opens it with its
  default application.
- Alt+F5 packs the selection into a new archive. The name's extension picks
  the format: `.zip` (the default), `.tar`, `.tar.gz` or `.tar.bz2`. 7z,
  RAR and ARJ are read-only.

7z, RAR and ARJ are read with the pure-Rust `unarc-rs` crate, so no
external tools are needed. It decodes one whole file into memory at a time,
so F3 and quick view skip files bigger than 256 MiB inside these formats.
F5 still extracts them.

Extracting from an encrypted archive asks for the password at the first
encrypted file and asks again if it is wrong. Esc cancels the extraction.
This works for zip (ZipCrypto and AES), 7z, RAR and ARJ. F3 and quick view
do not ask, so view encrypted files by extracting them. A 7z or RAR archive
that also encrypts its file list cannot be opened.

Symlinks inside an archive are extracted last, and nothing is written
through a symlink below the target folder. Entries whose names climb out of
the archive with `..` are not listed.

## Configuration

The config file is `config.toml` in:

- Linux: `$XDG_CONFIG_HOME/omegacommander/`, which is usually
  `~/.config/omegacommander/`
- macOS: `~/Library/Application Support/omegacommander/`
- Windows: `%APPDATA%\omegacommander\`

The app writes a default file on first start. Any key you leave out takes its
default. If the file has a syntax error, the app prints the error and starts
with defaults, and it leaves your file alone.

Every key, with its default:

```toml
# Start folders for the panes.
left_path = "~"
right_path = "~"
# Pane focused at startup: "left" or "right".
active_pane = "right"
# Panes shown at startup: "dual" or "single" (only the focused pane).
# Alt+F1 and Alt+F2 switch between them for the session.
pane_layout = "dual"

# Folders in the F2 favourites window. The window's buttons edit this list.
favourites = []

# Sort for both panes: "type", "name", "extension", "size" or "modified".
sort = "type"
sort_descending = false
# Show hidden files and folders at startup. Ctrl+F1 toggles them for the
# session without changing this value.
show_hidden = false

# F8 moves to the trash. Set to false to delete permanently.
use_trash = true
confirm_delete = true
# false overwrites existing files on copy/move without asking.
confirm_overwrite = true

# F4 editor. When unset: $VISUAL, then $EDITOR, then the system opener.
# editor = "code --wait"
# Run the editor inside a terminal. Unset means: only for terminal editors
# such as vim, nvim, nano, micro, helix.
# editor_in_terminal = true
# Terminal for terminal editors. Unset means $TERMINAL, then the first of
# alacritty, foot, kitty, wezterm, ghostty, gnome-terminal, konsole,
# xfce4-terminal, xterm found in PATH. A bare known name gets its flag added
# (kitty, alacritty -e, wezterm start --). Anything else is used as written,
# with the editor command appended.
# terminal = "alacritty"

# Nerd Font file for icons. When unset, the font folders are searched.
# font_path = "~/.local/share/fonts/JetBrainsMonoNerdFontMono-Regular.ttf"
# Font for all text: a TTF/OTF path or an installed family name, looked up
# with fc-match, then by file name in the font folders. When unset, the
# bundled Hack (monospace) is used.
# ui_font = "PragmataPro"
font_size = 14.0

# UI color source. See Themes for the built-in names and custom colors.
ui_theme = "wal"
# Optional override for the wal palette file.
# wal_colors_path = "~/.cache/wal/colors.json"

# Comma-separated folders that open sorted by modification time, newest first.
# Manual sorting in these folders lasts until you leave.
[sorting_defaults]
by_date_desc = ""
# by_date_desc = "~/Downloads, ~/Pictures/Screenshots"

# Programs that Enter uses, by file extension. A key can list several
# extensions separated by commas. The file path replaces %f, or is appended
# when the command has no %f. Files without a rule open with the desktop's
# default application.
[open_with]
# pdf = "evince"
# "jpg,png,webp" = "imv"
# "tar.gz" = "file-roller %f"

[left_columns]
name = true        # always shown
size = true
modified = true
file_type = false

[right_columns]
name = true
size = true
modified = true
file_type = false
```

## Themes

![The built-in themes, dark on the top row and light on the bottom](docs/themes.png)

Ctrl+F10 opens the theme selector and previews each theme as you move
through the list. To pick a theme in the config, set `ui_theme` to one of
these names:

- Dark: `dracula`, `nord`, `catppuccin_mocha`, `rose_pine`, `solarized_dark`
- Light: `solarized_light`, `catppuccin_latte`, `github_light`, `gruvbox_light`
- `wal` reads the pywal palette from `~/.cache/wal/colors.json` and reloads
  it when the file changes. The screenshot shows one wal palette. Yours
  follows your wallpaper.
- `custom` takes a terminal palette from top-level keys in `config.toml`:

```toml
ui_theme = "custom"
background = "#282a36"   # defaults to color0
foreground = "#f8f8f2"   # defaults to color15
cursor = "#f8f8f2"       # defaults to foreground
color0 = "#21222c"
# ... color1 to color14, all required
color15 = "#ffffff"
```

## Building

You need Rust 1.96 or newer.

```sh
cargo build --release --locked
./target/release/omegacommander
cargo test --locked
```

### Arch Linux

On x86_64, run `makepkg -s` in `packaging/aur` with `base-devel` installed
to build the package. Install it with `pacman` using the resulting filename.

```sh
sudo pacman -U ./omegacommander-VERSION-RELEASE-x86_64.pkg.tar.zst
```

## Installing a release

Each GitHub release has x86_64 Linux builds:

- `omegacommander_VERSION-1_amd64.deb` for Debian and Ubuntu:
  `sudo apt install ./omegacommander_VERSION-1_amd64.deb`
- `omegacommander-VERSION-1.x86_64.rpm` for Fedora and openSUSE. Install the
  local file with `dnf install` on Fedora or `zypper install` on openSUSE.
- `omegacommander-VERSION-1-x86_64.pkg.tar.zst` for Arch:
  `sudo pacman -U ./omegacommander-VERSION-1-x86_64.pkg.tar.zst`
- `omegacommander-VERSION-x86_64-linux-gnu.tar.gz` with the binary and a
  `.desktop` file, for distributions with glibc 2.35 or later

`SHA256SUMS` lists the checksum of each file.

Once the crate is published, `cargo install --locked omegacommander` builds
it from crates.io.

## Releasing

1. Set `version` in `Cargo.toml`, run `cargo build` to update `Cargo.lock`,
   and commit both.
2. Tag the commit and push `main` and the tag together:

   ```sh
   git tag -a v0.7.1 -m 'Release v0.7.1'
   git push --atomic origin main v0.7.1
   ```

`.github/workflows/release.yml` checks that the tag matches `Cargo.toml`,
runs the tests and builds the four packages. It then publishes a release with
the commits since the previous tag as its notes.

For optional crates.io publishing, sign in with GitHub and create a token
scoped to `omegacommander`. Enable `publish-new` for the first publish and
`publish-update` for subsequent releases. [crates.io API Tokens](https://crates.io/settings/tokens)

Save the token as the `CARGO_REGISTRY_TOKEN` repository secret under
Settings → Secrets and variables → Actions on GitHub.

`packaging/am/omegacommander` is the install script for
[AM](https://github.com/ivan-hc/AM). AM reads the latest GitHub release
itself, so a new release reaches AM users without any change to that script.
