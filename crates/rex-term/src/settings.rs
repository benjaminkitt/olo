//! What of an app's settings a terminal's drawing reads: the size of its text and which
//! of Olo's terminal themes it is in. Each app keeps these where it keeps its own
//! (Rex: its pane in Preferences; Agent Armada: its own file) and says them through
//! [`TermChoices`].

use serde::{Deserialize, Serialize};

/// Whether a terminal follows the look's mode, or stays light or dark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SchemeChoice {
    #[default]
    Auto,
    Light,
    Dark,
}

/// The size the terminals' text comes at, in points.
pub const TEXT_SIZE: f32 = olo_protocol::REX_TEXT_SIZE;
/// The least and the most Bigger and Smaller take it to: the pane's own
/// (`olo_protocol::REX_TEXT_SIZES`).
pub const TEXT_SIZES: (f32, f32) = (olo_protocol::REX_TEXT_SIZES[0], olo_protocol::REX_TEXT_SIZES[olo_protocol::REX_TEXT_SIZES.len() - 1]);
/// Around a terminal's text, in points (across, down).
pub const PADDING: (f32, f32) = (olo_kit_base::metrics::WINDOW_INSET, 6.0);
/// The least contrast a terminal's text is drawn with against what is
/// behind it.
pub const MINIMUM_CONTRAST: f32 = 4.5;

/// A selection can borrow either colour from the cell before selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionColor {
    #[default]
    Theme,
    CellForeground,
    CellBackground,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PaddingFill {
    Off,
    #[default]
    Automatic,
    Always,
}

/// The saved style of a cursor or focus move. The desktop can suspend
/// both without replacing the style in the terminal's cached metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionStyle {
    Snappy,
    Natural,
}

impl MotionStyle {
    pub fn duration(self) -> std::time::Duration {
        std::time::Duration::from_millis(match self {
            Self::Snappy => 100,
            Self::Natural => 200,
        })
    }

    /// Distance travelled at a fraction of the duration. Opacity and
    /// deadlines use elapsed time because the spring passes its target.
    pub fn travel(self, t: f32) -> f32 {
        if t >= 1. {
            return 1.;
        }
        match self {
            Self::Snappy => 1. - (1. - t) * (1. - t),
            Self::Natural => {
                // A damped spring, stopped at its second crossing. Its
                // only overshoot is exp(-π), about 4.3% of the distance.
                let phase = t * (7. * std::f32::consts::FRAC_PI_4);
                let (sin, cos) = phase.sin_cos();
                1. - (-phase).exp() * (sin + cos)
            }
        }
    }
}

/// Built-in cursor effects drawn by the terminal. No shader files are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorEffect {
    Warp,
    Sweep,
    Comet,
    Blaze,
    BlazeTapered,
    BlazeNoTrail,
    Rainbow,
    Gradient,
    Frozen,
}

/// Percentages follow the selected font's measured advance. A device pixel
/// stays one pixel when the window moves to a screen with another scale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpacingUnit {
    #[default]
    Points,
    Pixels,
    Percent,
}

impl SpacingUnit {
    pub fn points(self, spacing: f32, advance: f32, scale: f32) -> f32 {
        match self {
            Self::Points => spacing,
            Self::Pixels => spacing / scale,
            Self::Percent => advance * spacing / 100.,
        }
    }
}

/// Optional choices for the terminal renderer. The defaults preserve the native panes.
#[derive(Debug, Clone, PartialEq)]
pub struct PaneStyle {
    pub face: Option<String>,
    /// Prefer a terminal family if the selected family is unavailable.
    pub mono_fallback: bool,
    pub spacing_unit: SpacingUnit,
    pub bold: bool,
    pub italic: bool,
    pub synthesize: bool,
    pub smoothing: bool,
    pub fallbacks: std::sync::Arc<[String]>,
    pub ligatures: bool,
    pub cursor: Option<olo_rex_vt::CursorStyle>,
    pub blink_ms: Option<u32>,
    pub cursor_effect: Option<(CursorEffect, std::time::Duration)>,
    pub display_p3: bool,
    pub force_palette: bool,
    pub smooth_resize: bool,
    pub resize_motion: Option<std::time::Duration>,
    pub selection_fg: SelectionColor,
    pub selection_bg: SelectionColor,
    pub smooth_scroll: bool,
    pub copy_on_select: bool,
    pub selection_corners: bool,
    pub inactive_background: f32,
    pub inactive_content: f32,
    pub padding_fill: PaddingFill,
    pub program_background: bool,
    pub terminal_anchor_bottom: bool,
}

impl Default for PaneStyle {
    fn default() -> Self {
        Self {
            face: None,
            mono_fallback: false,
            spacing_unit: SpacingUnit::Points,
            bold: true,
            italic: true,
            synthesize: false,
            smoothing: true,
            fallbacks: Default::default(),
            ligatures: false,
            cursor: None,
            blink_ms: None,
            cursor_effect: None,
            display_p3: false,
            force_palette: false,
            smooth_resize: false,
            resize_motion: None,
            selection_fg: SelectionColor::Theme,
            selection_bg: SelectionColor::Theme,
            smooth_scroll: true,
            copy_on_select: false,
            selection_corners: false,
            inactive_background: 1.0,
            inactive_content: 1.0,
            padding_fill: PaddingFill::Automatic,
            program_background: true,
            terminal_anchor_bottom: false,
        }
    }
}

/// The person's choices for their terminals, as an app keeps them.
pub trait TermChoices {
    /// The text's size, in points.
    fn font_size(&self) -> f32;
    fn pane_style(&self) -> PaneStyle {
        PaneStyle::default()
    }
    fn font_family(&self) -> Option<&str> {
        None
    }
    /// A multiple of the font's ascent plus descent.
    fn line_height(&self) -> f32 {
        1.0
    }
    /// Extra spacing between cells in the pane style's spacing unit.
    fn char_spacing(&self) -> f32 {
        0.0
    }
    fn padding(&self) -> (f32, f32) {
        PADDING
    }
    fn minimum_contrast(&self) -> f32 {
        MINIMUM_CONTRAST
    }
    fn bold_is_bright(&self) -> bool {
        false
    }
    fn scheme_choice(&self) -> SchemeChoice;
    /// The colours for light and for dark, by their id among Olo's
    /// (`olo_theme::looks::terminal`); none: the look's own, followed.
    fn light_theme_id(&self) -> Option<&str>;
    fn dark_theme_id(&self) -> Option<&str>;
}

/// The choices alone, for an app that has no more of them than these.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TermLook {
    pub font_size: f32,
    pub scheme_choice: SchemeChoice,
    pub light_theme_id: Option<String>,
    pub dark_theme_id: Option<String>,
}

impl Default for TermLook {
    fn default() -> Self {
        TermLook { font_size: TEXT_SIZE, scheme_choice: SchemeChoice::Auto, light_theme_id: None, dark_theme_id: None }
    }
}

impl TermChoices for TermLook {
    fn font_size(&self) -> f32 {
        self.font_size
    }

    fn scheme_choice(&self) -> SchemeChoice {
        self.scheme_choice
    }

    fn light_theme_id(&self) -> Option<&str> {
        self.light_theme_id.as_deref()
    }

    fn dark_theme_id(&self) -> Option<&str> {
        self.dark_theme_id.as_deref()
    }
}
