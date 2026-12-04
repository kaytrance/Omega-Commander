# OmegaCommander

A dual-pane file manager in the style of Total Commander, Norton Commander and
Midnight Commander. It is written in Rust with egui.

![OmegaCommander with /etc in the left pane and /boot in the right](review.png)

## Features

- Two panes. Tab switches between them.
- A ".." row at the top of every listing goes up one level.
- Columns you can show or hide per pane. Name, size and modified are on by
  default, and you can add a type column. Right-click a column header to
  change them.
- Sorting by type (the default: folders first, then files by name), name,
  extension, size or modification time. Click a header to sort by it, and
  click it again to reverse the order.
- File type icons from a Nerd Font, with plain Unicode symbols when no Nerd
  Font is installed.
- Colors from pywal (`~/.cache/wal/colors.json`). When wal writes new colors
  the app picks them up within two seconds. Without wal it follows the
  system's dark or light setting.
- A built-in viewer (F3) with text and hex modes. It reads at most the first
  8 MiB, so a multi-gigabyte file opens straight away.
- Copy, move, delete and find run on a background thread with a progress
  dialog and a Cancel button. The window keeps responding while they run.
- Delete moves files to the system trash by default.
- The panes reload when the directory changes on disk.

## Keys

The bar at the bottom shows F1 to F10. Holding Alt, Shift or Ctrl relabels
the buttons with what each key does under that modifier; keys with nothing
bound are blank.

| Key | Action |
|---|---|
| Tab | Switch pane |
| Up / Down, PgUp / PgDn, Home / End | Move the cursor |
| Enter | Open a folder, or open a file with the default application |
| Backspace, Ctrl+PgUp | Go to the parent folder |
| Alt+Left | Go back to the previous folder |
| Insert | Mark or unmark the entry and move down |
| Space | Same as Insert; on a folder, also computes its total size (shown in the Size column) |
| Shift+Up / Shift+Down | Mark while moving |
| Ctrl+A, Num + | Mark all |
| Ctrl+D, Num - | Unmark all |
| * | Invert marks |
| Ctrl+R | Reload the pane |
| F1 | Help screen with all keys (F1, Enter or Esc closes it) |
| F2 | Favourites: jump to a saved folder, add the active pane's folder, remove entries |
| Ctrl+F1, Ctrl+H | Show or hide hidden files and folders in both panes (shown faded) |
| Ctrl+F3 / F4 / F5 / F6 | Sort by type / extension / time / size |
| F3 | View the file |
| F4 | Edit the file in an external editor |
| F5 | Copy to the other pane |
| F6 | Move to the other pane, or rename (edit the target to a new name) |
| Shift+F6 | Rename in place |
| F7 | Create a folder (`a/b/c` creates nested folders) |
| F8, Delete | Move to trash, after confirming |
| Shift+F8, Shift+Delete | Delete permanently, after confirming |
| Alt+F7 | Find files |
| F10, Ctrl+Q | Quit |

Typing a letter or digit opens a quick filter for the active pane. It is
case insensitive and shown in the pane's status line. Without wildcards it
matches the start of the name, so `va` shows `Varu.txt` and `vacation.jpg`.
With `*` or `?` the pattern has to match the whole name: `*va*` shows
`avad.txt`, `varu.txt` and `zzva.pic`, `va*.jp*` shows `vacation.jpeg`, and
`*.png` shows `a.png` but not `a.png.bak`. While the filter is open,
Backspace deletes a character and `*`, `+` and `-` go into the pattern
instead of changing the marks. To start a pattern with `*`, type any letter,
delete it, then type `*`. Esc or moving to another folder closes the
filter. Operations ignore marked entries that the filter hides.

Mouse: click a row to select it, double-click to open, Ctrl+click to mark.
Click the path bar to type a path.

Operations act on the marked entries, or on the entry under the cursor when
nothing is marked. They never act on "..".

In dialogs, Enter confirms and Esc cancels. When a copy or move hits an
existing file, the prompt takes O (overwrite), S (skip), A (overwrite all),
L (skip all) or Esc (cancel the whole operation).

In the viewer, Esc, F3 or q closes it, F4 or h switches between text and hex,
w toggles line wrap, and the arrow keys, PgUp, PgDn, Space, Home and End
scroll.

In the find window, Enter in a text field starts the search. Once results are
listed, Up and Down pick one and Enter (or a double-click) opens its folder in
the active pane with the cursor on the file. A pattern containing `*`, `?`,
`[` or `{` is a glob such as `*.rs`. Anything else matches as part of the
name. Both ignore case. "Containing text" searches file contents and skips
binary files and files over 16 MiB.

## Configuration

The config file is `config.toml` in:

- Linux: `$XDG_CONFIG_HOME/omegacommander/`, which is usually
  `~/.config/omegacommander/`
- macOS: `~/Library/Application Support/omegacommander/`
- Windows: `%APPDATA%\omegacommander\`

The app writes a default file on first start. Any key you leave out takes its
default. If the file has a syntax error, the app prints the error and starts
with defaults, and it leaves your file alone.

The app saves column, sort and favourites changes back to this file. It never changes `show_hidden` or the
start paths. Saving rewrites the whole file, so comments you add will be
lost.

Every key, with its default:

```toml
# Start folders for the panes.
left_path = "~"
right_path = "~"
# Pane focused at startup: "left" or "right".
active_pane = "right"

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

# pywal colors. When unset: ~/.cache/wal/colors.json, then ~/.cache/wal/colors.
# wal_colors_path = "~/.cache/wal/colors.json"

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

## Fonts

All text uses one monospace font: `ui_font` if set, otherwise the bundled
Hack. Characters the font lacks come from egui's bundled fonts. Icons are drawn
with the Nerd Font first, so a UI font with its own symbols cannot replace them.
If `ui_font` cannot be found or loaded, the status line says so and Hack is used.

## Icons and Nerd Fonts

Icons need a Nerd Font. Without `font_path`, the app looks for a file with
"NerdFont" or "Nerd Font" in its name and prefers the Mono Regular variant. It
searches these folders:

- Linux: `~/.local/share/fonts`, `~/.fonts`, `/usr/local/share/fonts`,
  `/usr/share/fonts`
- macOS: `~/Library/Fonts`, `/Library/Fonts`
- Windows: `%LOCALAPPDATA%\Microsoft\Windows\Fonts`, `C:\Windows\Fonts`

Any font from <https://www.nerdfonts.com> works. On Arch, for example:
`pacman -S ttf-jetbrains-mono-nerd`. If no Nerd Font turns up, the panes show
simple symbols and the status bar says "no Nerd Font found".

## Building

You need Rust 1.88 or newer (edition 2024 and let chains).

```sh
cargo build --release
./target/release/omegacommander
cargo test
```

Linux needs the usual windowing libraries. On Debian or Ubuntu:

```sh
sudo apt install libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev \
  libxrandr-dev libxi-dev libgl1-mesa-dev
```

Both Wayland and X11 work.

macOS: install Xcode command line tools (`xcode-select --install`), then
`cargo build --release`.

Windows: install Rust with the MSVC toolchain from <https://rustup.rs>, then
`cargo build --release`. Release builds open without a console window.

Only the Linux build has been tested. The code keeps platform-specific parts
behind `cfg` gates for macOS and Windows, but nobody has compiled it on those
systems yet.

## Known limits

- Times show in UTC, because the standard library has no way to get the local
  time zone.
- The status line does not show free disk space.
- Hard links are not detected as "same file" on Windows during copy.
