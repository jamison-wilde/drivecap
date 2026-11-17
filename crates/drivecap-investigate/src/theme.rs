//! Colours for the window, light and dark, built on the card's palette
//! tokens (`drivecap_cli::palette`) so both surfaces read as one app.
//! Follows the system theme: [`Theme::current`] re-reads the registry
//! (uncached, like the card) and the app polls it.

use drivecap_cli::config::ColorOverrides;
use drivecap_cli::palette::{Palette, Rgb, Rgba};
use drivecap_snap::classify::Safety;
use egui::Color32;

/// Every colour the window paints with.
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    /// Dark mode.
    pub dark: bool,
    /// Window background.
    pub surface: Color32,
    /// Panels a step off the background (table stripes, bars' track).
    pub raised: Color32,
    /// Main text.
    pub text: Color32,
    /// Secondary text.
    pub secondary: Color32,
    /// Muted text and grid lines.
    pub muted: Color32,
    /// Hover wash.
    pub hover: Color32,
    /// Accent (selected tab, size bars).
    pub accent: Color32,
    /// Growth (space consumed).
    pub grow: Color32,
    /// Shrinkage (space freed), as text.
    pub shrink: Color32,
    /// Shrinkage as a breakdown-bar fill (light enough for dark text).
    pub shrink_fill: Color32,
    /// Unattributed and outside-the-tree boxes.
    pub grey: Color32,
    /// The warning colour (drive-health note).
    pub warning: Color32,
    /// Breakdown bar's growth segments, largest first.
    pub grow_ramp: [Color32; 4],
    /// Treemap base hues, one per top-level box.
    pub hues: [Color32; 6],
    /// Text drawn on coloured boxes and segments.
    pub on_colour: Color32,
}

fn c(rgb: Rgb) -> Color32 {
    Color32::from_rgb(rgb.0, rgb.1, rgb.2)
}

fn ca(p: &Palette, x: Rgba) -> Color32 {
    c(p.flat(x, p.surface))
}

const fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

impl Theme {
    /// The system's current theme.
    pub fn current() -> Theme {
        Theme::new(drivecap_cli::theme::read_dark_mode())
    }

    /// The light or dark theme.
    pub fn new(dark: bool) -> Theme {
        let p = Palette::new(dark, &ColorOverrides::default());
        if dark {
            Theme {
                dark,
                surface: hex(0x202124),
                raised: c(p.surface),
                text: c(p.text),
                secondary: c(p.text_secondary),
                muted: c(p.muted),
                hover: ca(&p, p.hover),
                accent: hex(0x8AB4F8),
                grow: hex(0xF28B82),
                shrink: hex(0x81C995),
                shrink_fill: hex(0x81C995),
                grey: hex(0x9AA0A6),
                warning: c(p.warning),
                grow_ramp: [hex(0xF28B82), hex(0xFCAD70), hex(0xFDD663), hex(0xF6AEA9)],
                hues: [
                    hex(0x8AB4F8),
                    hex(0xF28B82),
                    hex(0xC58AF9),
                    hex(0x81C995),
                    hex(0xFDD663),
                    hex(0x78D9EC),
                ],
                on_colour: hex(0x111111),
            }
        } else {
            Theme {
                dark,
                surface: c(p.surface),
                raised: hex(0xEDEDED),
                text: c(p.text),
                secondary: c(p.text_secondary),
                muted: c(p.muted),
                hover: ca(&p, p.hover),
                accent: hex(0x1A73E8),
                grow: hex(0xC5221F),
                shrink: hex(0x188038),
                shrink_fill: hex(0x81C995),
                grey: hex(0x9AA0A6),
                warning: c(p.warning_text),
                grow_ramp: [hex(0xEE675C), hex(0xFA903E), hex(0xFCC934), hex(0xF6AEA9)],
                hues: [
                    hex(0x8AB4F8),
                    hex(0xF28B82),
                    hex(0xC58AF9),
                    hex(0x81C995),
                    hex(0xFDD663),
                    hex(0x78D9EC),
                ],
                on_colour: hex(0x111111),
            }
        }
    }

    /// A safety chip's `(background, text)`.
    pub fn chip(&self, s: Safety) -> (Color32, Color32) {
        match (s, self.dark) {
            (Safety::LikelySafe, true) => (hex(0x1E3A2A), hex(0x81C995)),
            (Safety::CheckFirst, true) => (hex(0x3D3320), hex(0xFDD663)),
            (Safety::System, true) => (hex(0x333333), hex(0xBBBBBB)),
            (Safety::LikelySafe, false) => (hex(0xE6F4EA), hex(0x137333)),
            (Safety::CheckFirst, false) => (hex(0xFEF7E0), hex(0x8A5100)),
            (Safety::System, false) => (hex(0xE8EAED), hex(0x3C4043)),
        }
    }

    /// egui's visuals in these colours.
    pub fn visuals(&self) -> egui::Visuals {
        let mut v = if self.dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        v.panel_fill = self.surface;
        v.window_fill = self.raised;
        v.extreme_bg_color = self.raised;
        v.faint_bg_color = self.raised;
        v.override_text_color = Some(self.text);
        v.hyperlink_color = self.accent;
        v.selection.bg_fill = self.accent.gamma_multiply(0.35);
        v.selection.stroke.color = self.accent;
        v.widgets.hovered.weak_bg_fill = self.hover;
        v.widgets.noninteractive.bg_stroke.color = self.muted.gamma_multiply(0.4);
        v
    }
}
