//! Theme presets and user palette persistence for the RustyNeko native UI.
//!
//! Colors are stored as packed `0xRRGGBB` integers so the config remains
//! human-readable and independent from egui's internal serialization.

use crate::locale::{localized_format, text};
use eframe::egui::{self, Color32, Stroke, Visuals};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

const CONFIG_FILE: &str = "theme.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThemeColors {
    pub background: u32,
    pub surface: u32,
    pub surface_alt: u32,
    pub border: u32,
    pub text: u32,
    pub muted_text: u32,
    pub accent: u32,
    pub accent_hover: u32,
    pub success: u32,
}

impl ThemeColors {
    pub const fn rustyneko() -> Self {
        Self {
            background: 0x091124,
            surface: 0x101C38,
            surface_alt: 0x18284D,
            border: 0x283E70,
            text: 0xF7F2EC,
            muted_text: 0x98A8CC,
            accent: 0xF96E11,
            accent_hover: 0xFFA24D,
            success: 0x73D0A6,
        }
    }

    pub const fn midnight() -> Self {
        Self {
            background: 0x11151D,
            surface: 0x1B2230,
            surface_alt: 0x252E3D,
            border: 0x354153,
            text: 0xF1F4FA,
            muted_text: 0x9AA8BA,
            accent: 0x8B7CFF,
            accent_hover: 0xA69AFF,
            success: 0x76D5AE,
        }
    }

    pub const fn inkstone() -> Self {
        Self {
            background: 0x17191C,
            surface: 0x22262B,
            surface_alt: 0x30363D,
            border: 0x414951,
            text: 0xF2F1EE,
            muted_text: 0xAAA9A5,
            accent: 0xE2A34A,
            accent_hover: 0xF2BC70,
            success: 0x8BC9A1,
        }
    }

    pub const fn plum() -> Self {
        Self {
            background: 0x17131D,
            surface: 0x241C2D,
            surface_alt: 0x34273F,
            border: 0x4A3859,
            text: 0xF6EFFB,
            muted_text: 0xB6A6C3,
            accent: 0xD17BEA,
            accent_hover: 0xE39BF5,
            success: 0x7ED6B1,
        }
    }

    pub const fn canopy() -> Self {
        Self {
            background: 0x111B17,
            surface: 0x192820,
            surface_alt: 0x23372C,
            border: 0x385548,
            text: 0xE9F5EC,
            muted_text: 0xA2BAAB,
            accent: 0x89CD96,
            accent_hover: 0xA9E2B1,
            success: 0xA6DDBA,
        }
    }

    pub const fn deep_sea() -> Self {
        Self {
            background: 0x0B1920,
            surface: 0x102630,
            surface_alt: 0x173541,
            border: 0x2F5160,
            text: 0xE3F4F7,
            muted_text: 0x9DBAC3,
            accent: 0x67CFE5,
            accent_hover: 0x92E2F0,
            success: 0x8EDAC1,
        }
    }

    pub const fn ember() -> Self {
        Self {
            background: 0x1C1414,
            surface: 0x2A1D1D,
            surface_alt: 0x3A2827,
            border: 0x59403D,
            text: 0xFFF0E8,
            muted_text: 0xCEADA5,
            accent: 0xF39783,
            accent_hover: 0xFFB4A3,
            success: 0x9BD5AB,
        }
    }

    pub const fn daylight() -> Self {
        Self {
            background: 0xF5F6FA,
            surface: 0xFFFFFF,
            surface_alt: 0xE8ECF4,
            border: 0xCBD3E1,
            text: 0x1A202C,
            muted_text: 0x5A6578,
            accent: 0x5B4CE6,
            accent_hover: 0x4536CC,
            success: 0x1D8F5A,
        }
    }

    pub const fn paper() -> Self {
        Self {
            background: 0xF4EFE6,
            surface: 0xFCF9F2,
            surface_alt: 0xEAE2D3,
            border: 0xD2C7B4,
            text: 0x2B241B,
            muted_text: 0x6E6254,
            accent: 0xB85C38,
            accent_hover: 0x9B4625,
            success: 0x2E7D5B,
        }
    }

    pub const fn sakura() -> Self {
        Self {
            background: 0xFDF4F7,
            surface: 0xFFFFFF,
            surface_alt: 0xF7E4EB,
            border: 0xE5C6D2,
            text: 0x2E1A22,
            muted_text: 0x765865,
            accent: 0xC83E6B,
            accent_hover: 0xA82B54,
            success: 0x1E8759,
        }
    }

    pub const fn mint() -> Self {
        Self {
            background: 0xF2FBF6,
            surface: 0xFFFFFF,
            surface_alt: 0xDFF3E8,
            border: 0xB9DFCC,
            text: 0x162921,
            muted_text: 0x4E6D5F,
            accent: 0x15805A,
            accent_hover: 0x0E6647,
            success: 0x1F8E54,
        }
    }

    pub const fn sky() -> Self {
        Self {
            background: 0xF0F7FD,
            surface: 0xFFFFFF,
            surface_alt: 0xDFEEFA,
            border: 0xBBD7EE,
            text: 0x152536,
            muted_text: 0x4E6880,
            accent: 0x0E74B8,
            accent_hover: 0x0A5B94,
            success: 0x19875D,
        }
    }

    pub const fn lavender() -> Self {
        Self {
            background: 0xF6F3FC,
            surface: 0xFFFFFF,
            surface_alt: 0xEAE3F9,
            border: 0xCFC2EB,
            text: 0x221B35,
            muted_text: 0x63587E,
            accent: 0x7C3AED,
            accent_hover: 0x6427D1,
            success: 0x1D8B5B,
        }
    }

    pub(crate) fn color(value: u32) -> Color32 {
        Color32::from_rgb(
            ((value >> 16) & 0xFF) as u8,
            ((value >> 8) & 0xFF) as u8,
            (value & 0xFF) as u8,
        )
    }

    #[allow(dead_code)] // kept for the compact array format and tests
    pub fn to_hex_array_json(&self) -> String {
        let hex = |c: u32| format!("\"#{:06X}\"", c & 0x00FF_FFFF);
        format!(
            "[{}, {}, {}, {}, {}, {}, {}, {}, {}]",
            hex(self.background),
            hex(self.surface),
            hex(self.surface_alt),
            hex(self.border),
            hex(self.text),
            hex(self.muted_text),
            hex(self.accent),
            hex(self.accent_hover),
            hex(self.success),
        )
    }

    /// Human-readable custom theme code: one labelled field per line so it is
    /// clear which value is being edited. `parse_theme_json` accepts this object
    /// form (as well as the compact hex array).
    pub fn to_tagged_json(&self) -> String {
        let hex = |c: u32| format!("#{:06X}", c & 0x00FF_FFFF);
        format!(
            concat!(
                "{{\n",
                "  \"background\": \"{}\",\n",
                "  \"surface\": \"{}\",\n",
                "  \"surface_alt\": \"{}\",\n",
                "  \"border\": \"{}\",\n",
                "  \"text\": \"{}\",\n",
                "  \"muted_text\": \"{}\",\n",
                "  \"accent\": \"{}\",\n",
                "  \"accent_hover\": \"{}\",\n",
                "  \"success\": \"{}\"\n",
                "}}"
            ),
            hex(self.background),
            hex(self.surface),
            hex(self.surface_alt),
            hex(self.border),
            hex(self.text),
            hex(self.muted_text),
            hex(self.accent),
            hex(self.accent_hover),
            hex(self.success),
        )
    }

    pub fn to_egui(&self) -> Visuals {
        let background = Self::color(self.background);
        let surface = Self::color(self.surface);
        let surface_alt = Self::color(self.surface_alt);
        let border = Self::color(self.border);
        let text = Self::color(self.text);
        let accent = Self::color(self.accent);
        let accent_hover = Self::color(self.accent_hover);
        let hover_fill = surface_alt.lerp_to_gamma(accent, 0.16);
        let selected_fill = surface_alt.lerp_to_gamma(accent, 0.28);

        let is_light = {
            let r = f32::from(background.r());
            let g = f32::from(background.g());
            let b = f32::from(background.b());
            (0.299 * r + 0.587 * g + 0.114 * b) > 128.0
        };
        let mut visuals = if is_light {
            Visuals::light()
        } else {
            Visuals::dark()
        };
        visuals.panel_fill = background;
        visuals.window_fill = surface;
        visuals.window_stroke = Stroke::new(1.0_f32, border);
        visuals.extreme_bg_color = if is_light {
            background.lerp_to_gamma(Color32::WHITE, 0.32)
        } else {
            background.lerp_to_gamma(Color32::BLACK, 0.32)
        };
        visuals.faint_bg_color = surface;
        visuals.widgets.noninteractive.bg_fill = surface;
        visuals.widgets.noninteractive.weak_bg_fill = surface;
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, text);
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, border);
        visuals.widgets.inactive.bg_fill = surface_alt;
        visuals.widgets.inactive.weak_bg_fill = surface_alt;
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, text);
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, border);
        visuals.widgets.hovered.bg_fill = hover_fill;
        visuals.widgets.hovered.weak_bg_fill = hover_fill;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, accent);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, text);
        visuals.widgets.active.bg_fill = selected_fill;
        visuals.widgets.active.weak_bg_fill = selected_fill;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, accent_hover);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, text);
        visuals.widgets.open.bg_fill = hover_fill;
        visuals.widgets.open.weak_bg_fill = hover_fill;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, accent);
        visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, text);
        visuals.selection.bg_fill = selected_fill;
        visuals.selection.stroke = Stroke::new(1.0_f32, text);
        visuals.hyperlink_color = accent_hover;
        visuals
    }
}

/// How strongly muted/secondary text is blended toward the panel background.
/// Stored as the bits of an `f32` in `0.0..=1.0` (default: 0.6).
static SMALL_TEXT_CONTRAST: AtomicU32 = AtomicU32::new(0.6_f32.to_bits());
static SUCCESS_COLOR: AtomicU32 = AtomicU32::new(0x73D0A6);

fn set_small_text_contrast(value: f32) {
    SMALL_TEXT_CONTRAST.store(value.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
}

/// Theme-aware success color for "downloaded"/"in favorites" labels. The
/// palette value is dark enough on light themes and light enough on dark ones.
pub fn success_text() -> Color32 {
    ThemeColors::color(SUCCESS_COLOR.load(Ordering::Relaxed))
}

/// Muted text that stays readable on both dark and light themes.
///
/// egui's own `weak_text_color()` fades text toward white, which makes dark
/// text on light themes nearly invisible. Blending toward the panel background
/// keeps the hue and guarantees a controlled contrast.
pub fn weak_text(visuals: &Visuals) -> Color32 {
    let contrast = f32::from_bits(SMALL_TEXT_CONTRAST.load(Ordering::Relaxed)).clamp(0.0, 1.0);
    let fade = (1.0 - contrast) * 0.55;
    visuals.text_color().lerp_to_gamma(visuals.panel_fill, fade)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum ThemeChoice {
    #[default]
    RustyNeko,
    Midnight,
    Inkstone,
    Plum,
    Canopy,
    DeepSea,
    Ember,
    Daylight,
    Paper,
    Sakura,
    Mint,
    Sky,
    Lavender,
    Custom,
}

impl ThemeChoice {
    pub fn colors(&self, custom: &ThemeColors) -> ThemeColors {
        match self {
            Self::RustyNeko => ThemeColors::rustyneko(),
            Self::Midnight => ThemeColors::midnight(),
            Self::Inkstone => ThemeColors::inkstone(),
            Self::Plum => ThemeColors::plum(),
            Self::Canopy => ThemeColors::canopy(),
            Self::DeepSea => ThemeColors::deep_sea(),
            Self::Ember => ThemeColors::ember(),
            Self::Daylight => ThemeColors::daylight(),
            Self::Paper => ThemeColors::paper(),
            Self::Sakura => ThemeColors::sakura(),
            Self::Mint => ThemeColors::mint(),
            Self::Sky => ThemeColors::sky(),
            Self::Lavender => ThemeColors::lavender(),
            Self::Custom => custom.clone(),
        }
    }

    pub const ALL: [Self; 14] = [
        Self::RustyNeko,
        Self::Midnight,
        Self::Inkstone,
        Self::Plum,
        Self::Canopy,
        Self::DeepSea,
        Self::Ember,
        Self::Daylight,
        Self::Paper,
        Self::Sakura,
        Self::Mint,
        Self::Sky,
        Self::Lavender,
        Self::Custom,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::RustyNeko => "RustyNeko",
            Self::Midnight => "Midnight",
            Self::Inkstone => "Inkstone",
            Self::Plum => "Plum",
            Self::Canopy => text("Canopée", "Canopy"),
            Self::DeepSea => text("Océan", "Deep Sea"),
            Self::Ember => text("Braise", "Ember"),
            Self::Daylight => text("Clair", "Daylight"),
            Self::Paper => text("Papier", "Paper"),
            Self::Sakura => "Sakura",
            Self::Mint => text("Menthe", "Mint"),
            Self::Sky => text("Ciel", "Sky"),
            Self::Lavender => text("Lavande", "Lavender"),
            Self::Custom => text("Personnalisé", "Custom"),
        }
    }
}

fn default_ui_scale() -> f32 {
    1.0
}

fn default_small_text_size() -> f32 {
    10.0
}

fn default_small_text_contrast() -> f32 {
    0.6
}

const CURRENT_DEFAULT_VERSION: u8 = 1;

fn legacy_default_version() -> u8 {
    0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub choice: ThemeChoice,
    pub custom: ThemeColors,
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    /// Font size for `TextStyle::Small` (egui's default is 9.0).
    #[serde(default = "default_small_text_size")]
    pub small_text_size: f32,
    /// 0.0 = very muted, 1.0 = same color as regular text.
    #[serde(default = "default_small_text_contrast")]
    pub small_text_contrast: f32,
    /// Tracks whether the one-time switch from Midnight to RustyNeko default has been applied.
    #[serde(default = "legacy_default_version")]
    pub default_version: u8,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            choice: ThemeChoice::RustyNeko,
            custom: ThemeColors::rustyneko(),
            ui_scale: 1.0,
            small_text_size: default_small_text_size(),
            small_text_contrast: default_small_text_contrast(),
            default_version: CURRENT_DEFAULT_VERSION,
        }
    }
}

impl ThemeConfig {
    pub fn colors(&self) -> ThemeColors {
        self.choice.colors(&self.custom)
    }

    pub fn apply(&self, ctx: &egui::Context) {
        let colors = self.colors();
        let bg = ThemeColors::color(colors.background);
        let is_light =
            (0.299 * f32::from(bg.r()) + 0.587 * f32::from(bg.g()) + 0.114 * f32::from(bg.b()))
                > 128.0;
        ctx.options_mut(|o| {
            o.theme_preference = if is_light {
                egui::ThemePreference::Light
            } else {
                egui::ThemePreference::Dark
            };
        });
        ctx.set_visuals(colors.to_egui());
        let small_size = self.small_text_size.clamp(8.0, 16.0);
        ctx.style_mut(|style| {
            // egui keeps a separate Style for light and dark themes. Apply the
            // layout metrics shared by both, otherwise switching palettes
            // changes spacing/alignment (and loses the small-text size).
            style.spacing.item_spacing = egui::vec2(9.0, 7.0);
            style.spacing.scroll = egui::style::ScrollStyle::solid();
            style.visuals.widgets.active.bg_stroke = Stroke::NONE;
            style.text_styles.insert(
                egui::TextStyle::Small,
                egui::FontId::proportional(small_size),
            );
        });
        set_small_text_contrast(self.small_text_contrast);
        SUCCESS_COLOR.store(colors.success, Ordering::Relaxed);
        ctx.set_zoom_factor(self.ui_scale.clamp(0.8, 1.5));
    }

    pub fn load() -> Self {
        Self::load_from(&config_path())
    }

    pub fn load_from(path: &Path) -> Self {
        let Some(mut config) = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
        else {
            return Self::default();
        };
        if config.default_version < CURRENT_DEFAULT_VERSION {
            config.default_version = CURRENT_DEFAULT_VERSION;
            if config.choice == ThemeChoice::Midnight {
                config.choice = ThemeChoice::RustyNeko;
                config.custom = ThemeColors::rustyneko();
            }
            let _ = config.save_to(path);
        }
        config
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&config_path())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        write_config_file(path, &bytes)
    }
}

/// Write a configuration file atomically when possible, and fall back to a
/// direct rewrite when the OS/security software refuses to create a temporary
/// file in the target folder (observed under some sandboxed launches).
pub fn write_config_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let atomic = (|| -> std::io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(path).map_err(|error| error.error)?;
        Ok(())
    })();
    if atomic.is_ok() {
        return Ok(());
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn config_root() -> PathBuf {
    crate::storage::config_root()
}

pub fn config_path() -> PathBuf {
    config_root().join(CONFIG_FILE)
}

fn parse_color_value(raw: &serde_json::Value, key: &str) -> Result<u32, String> {
    if let Some(number) = raw.as_u64() {
        return u32::try_from(number)
            .map(|val| val & 0x00FF_FFFF)
            .map_err(|_| localized_format!("Couleur `{key}` invalide", "Invalid `{key}` color"));
    }
    if let Some(text) = raw.as_str() {
        let trimmed = text.trim();
        let hex = trimmed
            .strip_prefix('#')
            .or_else(|| trimmed.strip_prefix("0x"))
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        if hex.len() == 6 && hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return u32::from_str_radix(hex, 16).map_err(|_| {
                localized_format!("Couleur `{key}` invalide", "Invalid `{key}` color")
            });
        }
    }
    Err(localized_format!(
        "Couleur `{key}` invalide (attendu #RRGGBB ou entier)",
        "Invalid `{key}` color (expected #RRGGBB or an integer)"
    ))
}

/// Parse a custom theme JSON payload, accepting a human-readable hex array
/// `[background, surface, surface_alt, border, text, muted_text, accent, accent_hover, success]`
/// as well as `ThemeColors` or `ThemeConfig` objects.
pub fn parse_theme_json(bytes: &[u8]) -> Result<ThemeColors, String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|error| {
        localized_format!(
            "JSON thème invalide : {error}",
            "Invalid theme JSON: {error}"
        )
    })?;
    let defaults = ThemeColors::rustyneko();

    if let Some(items) = value.as_array() {
        if items.is_empty() || items.len() > 9 {
            return Err(text(
                "Le tableau de thème doit contenir entre 1 et 9 couleurs",
                "Theme array must contain between 1 and 9 colors",
            )
            .to_owned());
        }
        const KEYS: [&str; 9] = [
            "background",
            "surface",
            "surface_alt",
            "border",
            "text",
            "muted_text",
            "accent",
            "accent_hover",
            "success",
        ];
        let mut values = [
            defaults.background,
            defaults.surface,
            defaults.surface_alt,
            defaults.border,
            defaults.text,
            defaults.muted_text,
            defaults.accent,
            defaults.accent_hover,
            defaults.success,
        ];
        for (idx, item) in items.iter().enumerate() {
            values[idx] = parse_color_value(item, KEYS[idx])?;
        }
        return Ok(ThemeColors {
            background: values[0],
            surface: values[1],
            surface_alt: values[2],
            border: values[3],
            text: values[4],
            muted_text: values[5],
            accent: values[6],
            accent_hover: values[7],
            success: values[8],
        });
    }

    let object = value
        .get("custom")
        .and_then(serde_json::Value::as_object)
        .or_else(|| value.as_object())
        .ok_or_else(|| {
            text("Format de thème JSON invalide", "Invalid theme JSON format").to_owned()
        })?;

    let read_color = |key: &str, fallback: u32| -> Result<u32, String> {
        let Some(raw) = object.get(key) else {
            return Ok(fallback);
        };
        parse_color_value(raw, key)
    };

    Ok(ThemeColors {
        background: read_color("background", defaults.background)?,
        surface: read_color("surface", defaults.surface)?,
        surface_alt: read_color("surface_alt", defaults.surface_alt)?,
        border: read_color("border", defaults.border)?,
        text: read_color("text", defaults.text)?,
        muted_text: read_color("muted_text", defaults.muted_text)?,
        accent: read_color("accent", defaults.accent)?,
        accent_hover: read_color("accent_hover", defaults.accent_hover)?,
        success: read_color("success", defaults.success)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_to_atomically_writes_and_replaces_theme_config() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("theme.json");
        let mut config = ThemeConfig::default();
        config.save_to(&path).unwrap();

        config.choice = ThemeChoice::Custom;
        config.custom.accent = 0x123456;
        config.save_to(&path).unwrap();

        let bytes = fs::read(&path).unwrap();
        let loaded: ThemeConfig = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(loaded.choice, ThemeChoice::Custom);
        assert_eq!(loaded.custom.accent, 0x123456);
    }

    #[test]
    fn parse_theme_json_supports_hex_strings_and_theme_config_wrapper() {
        let direct = br##"{
            "background": "#101214",
            "accent": "0x38BDF8",
            "success": 65280
        }"##;
        let parsed = parse_theme_json(direct).unwrap();
        assert_eq!(parsed.background, 0x101214);
        assert_eq!(parsed.accent, 0x38BDF8);
        assert_eq!(parsed.success, 65280);
        assert_eq!(parsed.surface, ThemeColors::rustyneko().surface);

        let wrapped = br##"{
            "choice": "Custom",
            "custom": {
                "background": "#010203",
                "text": "#FAFAFA"
            }
        }"##;
        let parsed_wrapped = parse_theme_json(wrapped).unwrap();
        assert_eq!(parsed_wrapped.background, 0x010203);
        assert_eq!(parsed_wrapped.text, 0xFAFAFA);
    }

    #[test]
    fn tagged_theme_json_is_labelled_and_roundtrips() {
        let sakura = ThemeColors::sakura();
        let code = sakura.to_tagged_json();
        assert!(code.contains("\"background\""));
        assert!(code.contains("\n  \"surface\""));
        assert!(code.contains("\"muted_text\""));
        let parsed = parse_theme_json(code.as_bytes()).unwrap();
        assert_eq!(parsed, sakura);
    }

    #[test]
    fn parse_theme_json_supports_hex_array_roundtrip() {
        let sakura = ThemeColors::sakura();
        let code = sakura.to_hex_array_json();
        assert!(code.starts_with("[\"#"));
        let parsed = parse_theme_json(code.as_bytes()).unwrap();
        assert_eq!(parsed, sakura);

        let partial = br##"["#101214", "#1B2230"]"##;
        let parsed_partial = parse_theme_json(partial).unwrap();
        assert_eq!(parsed_partial.background, 0x101214);
        assert_eq!(parsed_partial.surface, 0x1B2230);
        assert_eq!(parsed_partial.accent, ThemeColors::rustyneko().accent);
    }

    #[test]
    fn rustyneko_is_the_default_theme() {
        let config = ThemeConfig::default();
        assert_eq!(config.choice, ThemeChoice::RustyNeko);
        assert_eq!(config.colors(), ThemeColors::rustyneko());
        assert_eq!(ThemeChoice::ALL[0], ThemeChoice::RustyNeko);
    }

    #[test]
    fn load_from_migrates_legacy_midnight_default_once_and_preserves_explicit_choices() {
        let directory = tempfile::tempdir().unwrap();
        let legacy_midnight = directory.path().join("legacy-midnight.json");
        fs::write(&legacy_midnight, br#"{"choice":"Midnight","ui_scale":1.1}"#).unwrap();
        let migrated = ThemeConfig::load_from(&legacy_midnight);
        assert_eq!(migrated.choice, ThemeChoice::RustyNeko);
        assert_eq!(migrated.default_version, CURRENT_DEFAULT_VERSION);
        assert!((migrated.ui_scale - 1.1).abs() < f32::EPSILON);

        // Once migrated, explicitly choosing Midnight again is preserved.
        let mut explicit_midnight = migrated;
        explicit_midnight.choice = ThemeChoice::Midnight;
        explicit_midnight.save_to(&legacy_midnight).unwrap();
        let reloaded = ThemeConfig::load_from(&legacy_midnight);
        assert_eq!(reloaded.choice, ThemeChoice::Midnight);

        // Legacy files with a non-default preset keep that preset.
        let legacy_sakura = directory.path().join("legacy-sakura.json");
        fs::write(&legacy_sakura, br#"{"choice":"Sakura"}"#).unwrap();
        let kept = ThemeConfig::load_from(&legacy_sakura);
        assert_eq!(kept.choice, ThemeChoice::Sakura);
        assert_eq!(kept.default_version, CURRENT_DEFAULT_VERSION);
    }
}
