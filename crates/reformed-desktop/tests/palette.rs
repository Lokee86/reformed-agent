//! WCAG 2 contrast for every colour pair the palette promises and every pair
//! the themes draw: 4.5:1 for text, 3:1 for strokes and fills that are not text.

use eframe::egui::{Color32, Stroke, Theme};
use reformed_desktop::palette::{self, PLATINUM};

const TEXT: f64 = 4.5;
const NON_TEXT: f64 = 3.0;

fn luminance(colour: Color32) -> f64 {
    let channel = |value: u8| {
        let c = f64::from(value) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(colour.r()) + 0.7152 * channel(colour.g()) + 0.0722 * channel(colour.b())
}

fn contrast(a: Color32, b: Color32) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Fails on the first pair under `minimum`, naming both colours.
fn check(minimum: f64, pairs: &[(Color32, Color32)]) {
    for &(fg, bg) in pairs {
        let ratio = contrast(fg, bg);
        assert!(
            ratio >= minimum,
            "{fg:?} on {bg:?}: {ratio:.2}:1 < {minimum}:1"
        );
    }
}

#[test]
fn contrast_formula_matches_wcag() {
    assert!((contrast(Color32::BLACK, Color32::WHITE) - 21.0).abs() < 1e-9);
    assert!((contrast(PLATINUM, palette::BLACK) - 16.53).abs() < 0.01);
}

#[test]
fn every_palette_pair_meets_its_minimum() {
    for r in [palette::DARK, palette::LIGHT] {
        check(
            TEXT,
            &[(r.text, r.canvas), (r.neutral_text, r.neutral_fill)],
        );
        let strokes = [r.frame, r.connector, palette::DECISION_RED];
        check(NON_TEXT, &strokes.map(|stroke| (stroke, r.canvas)));
    }
    let fills = [
        palette::TYRIAN_PURPLE,
        palette::ST_PATRICKS_BLUE,
        palette::CRIMSON,
        palette::RHODESIAN_GREEN,
    ];
    check(TEXT, &fills.map(|fill| (PLATINUM, fill)));
    check(NON_TEXT, &[(palette::TYRIAN_PURPLE, palette::LIGHT.canvas)]);
}

#[test]
fn every_drawn_pair_meets_its_minimum() {
    for (theme, roles) in [(Theme::Dark, palette::DARK), (Theme::Light, palette::LIGHT)] {
        let v = palette::visuals(theme);
        let (canvas, w) = (v.panel_fill, &v.widgets);
        assert_eq!((v.dark_mode, canvas), (theme == Theme::Dark, roles.canvas));
        check(TEXT, &[(w.noninteractive.fg_stroke.color, canvas)]);
        check(
            NON_TEXT,
            &[
                (w.noninteractive.bg_stroke.color, canvas),
                (v.window_stroke.color, v.window_fill),
            ],
        );
        for s in [w.inactive, w.hovered, w.active, w.open] {
            // Default controls must remain readable on both widget fills.
            check(
                TEXT,
                &[
                    (s.fg_stroke.color, s.weak_bg_fill),
                    (s.fg_stroke.color, s.bg_fill),
                ],
            );
            check(NON_TEXT, &[(s.bg_stroke.color, canvas)]);
        }
        // Keyboard focus: a 2-pixel ring in the frame colour.
        assert_eq!(w.active.bg_stroke, Stroke::new(2.0, palette::DARK_GOLD));
        // Strong text is drawn on the canvas as well.
        check(TEXT, &[(v.strong_text_color(), canvas)]);
    }
}

#[test]
fn every_colour_a_widget_can_draw_is_a_palette_constant() {
    let constants = [
        palette::BLACK,
        PLATINUM,
        palette::DARK_GOLD,
        palette::TYRIAN_PURPLE,
        palette::ST_PATRICKS_BLUE,
        palette::DECISION_RED,
        palette::CRIMSON,
        palette::RHODESIAN_GREEN,
        palette::ONYX,
        palette::NEUTRAL_TEXT,
        palette::BRIGHT_GOLD,
    ];
    for theme in [Theme::Dark, Theme::Light] {
        let v = palette::visuals(theme);
        let w = &v.widgets;
        let mut drawn = vec![v.panel_fill, v.window_fill, v.window_stroke.color];
        for s in [w.noninteractive, w.inactive, w.hovered, w.active, w.open] {
            drawn.extend([
                s.bg_fill,
                s.weak_bg_fill,
                s.fg_stroke.color,
                s.bg_stroke.color,
            ]);
        }
        for colour in drawn {
            assert!(constants.contains(&colour), "{theme:?}: {colour:?}");
        }
    }
}

#[test]
fn hover_and_focus_look_different_from_idle_on_both_themes() {
    for theme in [Theme::Dark, Theme::Light] {
        let w = palette::visuals(theme).widgets;
        let outline = |s: &eframe::egui::style::WidgetVisuals| (s.bg_stroke, s.expansion);
        assert_ne!(outline(&w.hovered), outline(&w.inactive), "{theme:?} hover");
        assert_ne!(outline(&w.active), outline(&w.inactive), "{theme:?} focus");
        // Focus is more than a thicker border: the ring stands off the widget.
        assert!(w.active.expansion > w.hovered.expansion, "{theme:?}");
    }
}
