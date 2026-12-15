# OmegaCommander

A dual-pane file manager in the style of Total Commander, Norton Commander and
Midnight Commander. It is written in Rust with egui.

![OmegaCommander with /etc in the left pane and /boot in the right](review.png)

## Features

- Single- and dual-pane layouts. Open a folder in either pane or show the
  same folder in both.
- Jump to a typed or pasted path. A file path opens its folder with the
  cursor on the file.
- Columns you can show or hide per pane. Name, size and modified are on by
  default, and you can add a type column. Right-click a column header to
  change them.
- UI colors from pywal, built-in light and dark themes, or a custom terminal
  palette. The theme selector previews changes live.
- Sorting by type (the default: folders first, then files by name), name,
  extension, size or modification time. Click a header to sort by it, and
  click it again to reverse the order. Sorting by modification time starts
  with the newest files on top.
- File type icons from a Nerd Font, with plain Unicode symbols when no Nerd
  Font is installed.
- A built-in viewer and external editor. The viewer colors the syntax of
  C/C++, JavaScript/TypeScript, JSON, Markdown, Python, Rust, shell, SQL, TOML
  and YAML files up to 1 MiB. It picks the language from the file extension
  or the `#!` line. Fenced code blocks in Markdown get colors too when the
  fence names one of these languages.
- Zip, 7z, RAR, ARJ, tar, tar.gz and tar.bz2 archives open like folders.
- Quick view previews the file or folder under the cursor in the other pane.
  Text and binary files show as in the viewer, images are scaled to fit, and
  folders show their file count and total size.
- Open files with the desktop's default application or set a program per
  extension. On Linux and macOS, run executable programs and `#!` scripts
  directly.
- Mark and unmark entries individually, by pattern, or all at once.
- Copy, move, delete, find, extract and pack run on a background thread with
  a progress dialog and a Cancel button. The window keeps responding while
  they run.

## Themes

![The built-in themes, dark on the top row and light on the bottom](docs/themes.png)

Press `Ctrl+F10` to open the theme selector.

## Installing

The quickest way on any system is `cargo install`. Prebuilt packages
exist for x86_64 Linux only.

### From crates.io

This works on Linux, macOS and Windows. It needs a current stable Rust
toolchain from [rustup](https://rustup.rs).

```sh
cargo install --locked omegacommander
```

Cargo puts the binary in `~/.cargo/bin`. On Linux, install the X11 and
Wayland headers first. On Debian and Ubuntu:

```sh
sudo apt install build-essential libxkbcommon-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev
```

### Linux packages

Download the file for your distribution from the
[latest release](https://github.com/kaytrance/Omega-Commander/releases/latest),
then install it from the download folder. Replace `VERSION` with the
release number, such as `0.7.1`.

Debian and Ubuntu:

```sh
sudo apt install ./omegacommander_VERSION-1_amd64.deb
```

Fedora:

```sh
sudo dnf install ./omegacommander-VERSION-1.x86_64.rpm
```

openSUSE:

```sh
sudo zypper install ./omegacommander-VERSION-1.x86_64.rpm
```

Arch Linux and derivatives:

```sh
sudo pacman -U ./omegacommander-VERSION-1-x86_64.pkg.tar.zst
```

Each package puts `omegacommander` in `/usr/bin` and adds a menu entry.

### Other Linux distributions

`omegacommander-VERSION-x86_64-linux-gnu.tar.gz` holds the binary and a
`.desktop` file. It runs on distributions with glibc 2.35 or later, which
means Ubuntu 22.04, Debian 12, Fedora 36 or newer.

```sh
tar xzf omegacommander-VERSION-x86_64-linux-gnu.tar.gz
cd omegacommander-VERSION-x86_64-linux-gnu
install -Dm755 omegacommander ~/.local/bin/omegacommander
install -Dm644 omegacommander.desktop ~/.local/share/applications/omegacommander.desktop
```

Make sure `~/.local/bin` is in your `PATH`.

### Checking the download

Every release has a `SHA256SUMS` file. Put it next to the downloaded
package and run:

```sh
sha256sum --check --ignore-missing SHA256SUMS
```

### From source

```sh
git clone https://github.com/kaytrance/Omega-Commander.git
cd Omega-Commander
cargo build --release --locked
./target/release/omegacommander
```

On Arch, `makepkg -si` in `packaging/aur` builds and installs a package
from the release tag named by `pkgver` in its `PKGBUILD`.

### Icons

File type icons need a Nerd Font, such as JetBrainsMono Nerd Font
(`ttf-jetbrains-mono-nerd` on Arch). Without one, the app shows plain
Unicode symbols.

## Documentation

- [Keyboard shortcuts](docs/keyboard.md)
- [Configuration and themes](docs/configuration.md)
