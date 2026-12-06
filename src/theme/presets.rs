use eframe::egui::Color32;

use super::Palette;

pub enum PaletteSource {
    Wal,
    BuiltIn(Palette),
    Custom,
}

pub struct UiTheme {
    pub name: &'static str,
    pub label: &'static str,
    pub source: PaletteSource,
}

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const fn preset(
    name: &'static str,
    label: &'static str,
    background: u32,
    foreground: u32,
    cursor: u32,
    ansi: [u32; 16],
) -> UiTheme {
    let mut colors = [Color32::BLACK; 16];
    let mut i = 0;
    while i < colors.len() {
        colors[i] = rgb(ansi[i]);
        i += 1;
    }
    UiTheme {
        name,
        label,
        source: PaletteSource::BuiltIn(Palette {
            background: rgb(background),
            foreground: rgb(foreground),
            cursor: rgb(cursor),
            colors,
        }),
    }
}

const SOLARIZED_ANSI: [u32; 16] = [
    0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5, 0x002b36,
    0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
];

pub const WAL_THEME: usize = 0;

// Dark presets, then light presets, with Custom last in the selector.
pub static THEMES: [UiTheme; 11] = [
    UiTheme {
        name: "wal",
        label: "Wal",
        source: PaletteSource::Wal,
    },
    preset(
        "dracula",
        "Dracula",
        0x282a36,
        0xf8f8f2,
        0xf8f8f2,
        [
            0x21222c, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd, 0xf8f8f2,
            0x6272a4, 0xff6e6e, 0x69ff94, 0xffffa5, 0xd6acff, 0xff92df, 0xa4ffff, 0xffffff,
        ],
    ),
    preset(
        "nord",
        "Nord",
        0x2e3440,
        0xd8dee9,
        0xd8dee9,
        [
            0x3b4252, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe5e9f0,
            0x4c566a, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x8fbcbb, 0xeceff4,
        ],
    ),
    preset(
        "catppuccin_mocha",
        "Catppuccin Mocha",
        0x1e1e2e,
        0xcdd6f4,
        0xf5e0dc,
        [
            0x45475a, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xa6adc8,
            0x585b70, 0xf37799, 0x89d88b, 0xebd391, 0x74a8fc, 0xf2aede, 0x6bd7ca, 0xbac2de,
        ],
    ),
    preset(
        "rose_pine",
        "Rosé Pine",
        0x191724,
        0xe0def4,
        0x524f67,
        [
            0x26233a, 0xeb6f92, 0x31748f, 0xf6c177, 0x9ccfd8, 0xc4a7e7, 0xebbcba, 0xe0def4,
            0x6e6a86, 0xeb6f92, 0x31748f, 0xf6c177, 0x9ccfd8, 0xc4a7e7, 0xebbcba, 0xe0def4,
        ],
    ),
    preset(
        "solarized_dark",
        "Solarized Dark",
        0x002b36,
        0x839496,
        0x839496,
        SOLARIZED_ANSI,
    ),
    preset(
        "solarized_light",
        "Solarized Light",
        0xfdf6e3,
        0x586e75,
        0x586e75,
        SOLARIZED_ANSI,
    ),
    preset(
        "catppuccin_latte",
        "Catppuccin Latte",
        0xeff1f5,
        0x4c4f69,
        0xdc8a78,
        [
            0xbcc0cc, 0xd20f39, 0x40a02b, 0xdf8e1d, 0x1e66f5, 0xea76cb, 0x179299, 0x5c5f77,
            0xacb0be, 0xd20f39, 0x40a02b, 0xdf8e1d, 0x1e66f5, 0xea76cb, 0x179299, 0x6c6f85,
        ],
    ),
    preset(
        "github_light",
        "GitHub Light",
        0xffffff,
        0x0e1116,
        0x0e1116,
        [
            0x24292f, 0xcf222e, 0x116329, 0x4d2d00, 0x0969da, 0x8250df, 0x1b7c83, 0x6e7781,
            0x57606a, 0xa40e26, 0x1a7f37, 0x633c01, 0x218bff, 0xa475f9, 0x3192aa, 0x8c959f,
        ],
    ),
    preset(
        "gruvbox_light",
        "Gruvbox Light",
        0xfbf1c7,
        0x3c3836,
        0x3c3836,
        [
            0xfbf1c7, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0x7c6f64,
            0x928374, 0x9d0006, 0x79740e, 0xb57614, 0x076678, 0x8f3f71, 0x427b58, 0x3c3836,
        ],
    ),
    UiTheme {
        name: "custom",
        label: "Custom",
        source: PaletteSource::Custom,
    },
];
