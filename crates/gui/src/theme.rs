//! Design-system tokens for the Digital Wellbeing GUI.
//!
//! All colors are sourced from the active [`gpui_component`] theme
//! (`cx.theme()`) so the shell stays consistent with the component library's
//! dark/light modes. We expose a thin ergonomic layer + a spacing/radius scale
//! so every screen shares one visual language instead of ad-hoc `hsla()` calls.

use std::collections::HashMap;

use gpui::*;
use gpui_component::theme::Theme;

/// Spacing scale (px). Use these instead of magic numbers.
/// Returned as `Pixels` because gpui's length methods take `impl Into<DefiniteLength>`.
pub mod sp {
    use gpui::px;

    pub const XS: gpui::Pixels = px(4.0);
    pub const SM: gpui::Pixels = px(8.0);
    pub const MD: gpui::Pixels = px(12.0);
    pub const LG: gpui::Pixels = px(16.0);
    pub const XL: gpui::Pixels = px(24.0);
    pub const X2: gpui::Pixels = px(32.0);
}

/// Radius scale (px). Mirrors the component library's `Theme.radius`.
/// Returned as `Pixels` because gpui's `rounded()` expects `AbsoluteLength`.
pub mod rad {
    use gpui::px;

    pub fn sm() -> gpui::Pixels {
        px(4.0)
    }
    pub fn md() -> gpui::Pixels {
        px(8.0)
    }
    pub fn lg() -> gpui::Pixels {
        px(12.0)
    }
    pub fn full() -> gpui::Pixels {
        px(9999.0)
    }
}

/// Content-area padding for a layout tier: `sp::MD` in Compact,
/// `sp::LG` (the regular padding the tier math assumed) otherwise.
pub fn content_padding(tier: crate::appshell::LayoutTier) -> gpui::Pixels {
    match tier {
        crate::appshell::LayoutTier::Compact => sp::MD,
        crate::appshell::LayoutTier::Regular | crate::appshell::LayoutTier::Wide => sp::LG,
    }
}

/// Read the live theme from any context that exposes `theme()`.
///
/// `cx` here is anything implementing `gpui_component::theme::Theme`
/// (e.g. `&App`, `&mut App`, `&Window`).
pub fn theme_of(cx: &App) -> &Theme {
    Theme::global(cx)
}

/// Semantic surface used for cards / panels: the kit group-box token.
pub fn surface(cx: &App) -> Hsla {
    Theme::global(cx).group_box
}

/// Chart series color by index from the kit `chart_1..chart_5` palette.
pub fn chart_color(cx: &App, index: usize) -> Hsla {
    let t = Theme::global(cx);
    match index % 5 {
        0 => t.chart_1,
        1 => t.chart_2,
        2 => t.chart_3,
        3 => t.chart_4,
        _ => t.chart_5,
    }
}

/// Card border color.
pub fn border(cx: &App) -> Hsla {
    Theme::global(cx).border
}

/// Primary text (headings, values).
pub fn text_primary(cx: &App) -> Hsla {
    Theme::global(cx).foreground
}

/// Secondary text (labels, captions).
pub fn text_secondary(cx: &App) -> Hsla {
    Theme::global(cx).muted_foreground
}

/// Muted / tertiary text (hints, disabled).
pub fn text_muted(cx: &App) -> Hsla {
    with_alpha(Theme::global(cx).muted_foreground, 0.75)
}

/// Brand accent (links, active indicators, highlights).
pub fn accent(cx: &App) -> Hsla {
    Theme::global(cx).accent
}

/// Destructive / blocked state.
pub fn danger(cx: &App) -> Hsla {
    Theme::global(cx).danger
}

/// Positive / allowed state.
pub fn success(cx: &App) -> Hsla {
    Theme::global(cx).success
}

/// Warning / caution state.
pub fn warning(cx: &App) -> Hsla {
    Theme::global(cx).warning
}

/// Info / neutral state.
pub fn info(cx: &App) -> Hsla {
    Theme::global(cx).info
}

/// Chart label text — foreground at 70% opacity for clear readability on
/// chart backgrounds without overwhelming the chart data.
pub fn chart_text(cx: &App) -> Hsla {
    let fg = Theme::global(cx).foreground;
    with_alpha(fg, 0.70)
}

/// Medium-emphasis label text for metadata like percentages and counts.
pub fn text_label(cx: &App) -> Hsla {
    with_alpha(Theme::global(cx).muted_foreground, 0.85)
}

/// Primary indicator color for small foreground elements (dots, badges).
pub fn primary(cx: &App) -> Hsla {
    Theme::global(cx).chart_1
}

/// Secondary indicator color for small foreground elements.
pub fn secondary(cx: &App) -> Hsla {
    Theme::global(cx).chart_2
}

fn with_alpha(mut c: Hsla, a: f32) -> Hsla {
    c.a = a.clamp(0.0, 1.0);
    c
}

/// Build a deterministic, pleasant Hsla from a string seed.
///
/// Used for per-app / per-category series colors where no explicit color is
/// provided. Produces saturated, mid-lightness hues.
pub fn color_from_str(seed: &str) -> Hsla {
    let hash: u32 = seed
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));

    // Map 32-bit hash to 0.0..1.0 (gpui's hsla expects 0-1 range)
    let hue = (hash % 360) as f32 / 360.0;
    let saturation = 0.7; // Keep fixed for nice, vibrant colors
    let lightness = 0.5; // Keep fixed for good contrast against text

    hsla(hue, saturation, lightness, 1.0)
}

thread_local! {
    /// Memoized `parse_hex` results. Deliberate exception to the
    /// no-hidden-singletons rule, owned here: the function is pure, the
    /// cache is output-transparent and thread-confined, and inputs are
    /// the fixed category palette (a handful of hex strings). Growth is
    /// additionally capped in `parse_hex` (stops caching past 128 keys).
    static PARSE_HEX_CACHE: std::cell::RefCell<HashMap<String, Option<Hsla>>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Parse `#rrggbb` into `Hsla` (memoized). Returns `None` on malformed input.
pub fn parse_hex(hex: &str) -> Option<Hsla> {
    PARSE_HEX_CACHE.with(|cache| {
        if let Some(cached) = cache.borrow().get(hex) {
            return *cached;
        }
        let parsed = parse_hex_uncached(hex);
        let mut cache = cache.borrow_mut();
        if cache.len() < 128 {
            cache.insert(hex.to_string(), parsed);
        }
        parsed
    })
}

fn parse_hex_uncached(hex: &str) -> Option<Hsla> {
    let hex = hex.trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(rgb_to_hsla(r, g, b))
}

fn rgb_to_hsla(r: u8, g: u8, b: u8) -> Hsla {
    let (rf, gf, bf) = (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0);
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let l = (max + min) / 2.0;
    let delta = max - min;

    let h = if delta == 0.0 {
        0.0
    } else if max == rf {
        60.0 * ((gf - bf) / delta)
    } else if max == gf {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };

    let s = if delta == 0.0 {
        0.0
    } else {
        delta / (1.0 - (2.0 * l - 1.0).abs())
    };

    // rem_euclid here smoothly handles negative degree angles (e.g. -30.0 -> 330.0)
    // Divide by 360 because gpui's hsla expects hue in 0..1 range
    hsla(h.rem_euclid(360.0) / 360.0, s, l, 1.0)
}
