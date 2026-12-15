# Configuration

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

![The built-in themes, dark on the top row and light on the bottom](themes.png)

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
