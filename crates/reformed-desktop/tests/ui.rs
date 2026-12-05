//! The window's screens, driven through the accessibility tree with no display.
//! The harness also fails any step that leaves an input widget unnamed.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::OnceLock;

use eframe::egui::{Event, FontDefinitions, Key, ThemePreference};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use reformed_desktop::ui::{self, AppState, Screen};
use reformed_desktop::{fonts, palette};

fn system_fonts() -> Option<FontDefinitions> {
    static FONTS: OnceLock<Option<FontDefinitions>> = OnceLock::new();
    FONTS.get_or_init(fonts::system_ui_fonts).clone()
}

fn harness_with(fonts: Option<FontDefinitions>) -> Harness<'static, AppState> {
    let builder = Harness::builder();
    // With no font every glyph is missing; the window must still open.
    let builder = if fonts.is_some() {
        builder
    } else {
        builder.allow_missing_glyphs()
    };
    // Fonts must be installed before the harness draws its first frame.
    let state = Rc::new(Cell::new(None));
    let setup_state = Rc::clone(&state);
    let mut harness = builder
        .with_context_setup(move |ctx| setup_state.set(Some(ui::setup(ctx, fonts))))
        .build_ui_state(ui::show, AppState::default());
    *harness.state_mut() = state.take().expect("setup ran");
    harness.run();
    harness
}

fn harness() -> Harness<'static, AppState> {
    let fonts = system_fonts();
    assert!(fonts.is_some(), "this machine should have a system UI font");
    harness_with(fonts)
}

fn tab_to(harness: &mut Harness<'_, AppState>, label: &str) {
    for _ in 0..8 {
        if harness.get_by_label(label).is_focused() {
            return;
        }
        harness.key_press(Key::Tab);
        harness.run();
    }
    panic!("Tab never reached {label:?}");
}

#[test]
fn about_is_reachable_by_keyboard_alone() {
    let mut harness = harness();
    assert_eq!(harness.state().screen, Screen::Home);

    tab_to(&mut harness, "About");
    harness.key_press(Key::Enter);
    harness.run();
    assert_eq!(harness.state().screen, Screen::About);
    harness.get_by_label(&format!("Version {}", env!("CARGO_PKG_VERSION")));
    harness.get_by_label("Licence: MIT");
    harness.get_by_label("Source code: https://github.com/yungSNAT/reformed-agent");
    assert!(harness.get_by_label("Back").is_focused());

    harness.key_press(Key::Escape);
    harness.run();
    assert_eq!(harness.state().screen, Screen::Home);
    assert!(harness.get_by_label("About").is_focused());

    tab_to(&mut harness, "About");
    harness.key_press(Key::Space);
    harness.run();
    harness.key_press(Key::Enter);
    harness.run();
    assert_eq!(
        harness.state().screen,
        Screen::Home,
        "Enter on Back returns"
    );
}

#[test]
fn every_widget_on_every_screen_has_an_accessible_name() {
    let mut harness = harness();
    assert!(harness.unnamed_widgets().is_empty());
    harness.get_by_label("About").click();
    harness.run();
    assert_eq!(harness.state().screen, Screen::About);
    assert!(harness.unnamed_widgets().is_empty());
}

#[test]
fn light_theme_buttons_draw_platinum_text_on_purple() {
    use eframe::egui::{epaint::Primitive, Shape};

    let mut harness = harness();
    harness.state_mut().theme = ThemePreference::Light;
    harness.run();
    assert_eq!(harness.ctx.theme(), eframe::egui::Theme::Light);
    let bounds = harness.get_by_label("About").rect();
    let shapes = &harness.output().shapes;
    assert!(shapes.iter().any(|shape| matches!(&shape.shape,
        Shape::Rect(rect) if rect.rect.contains(bounds.center()) && rect.fill == palette::TYRIAN_PURPLE
    )));
    let label = shapes
        .iter()
        .find(|shape| {
            matches!(&shape.shape,
                Shape::Text(text) if text.galley.text() == "About"
            )
        })
        .expect("About button text");
    let primitives = harness
        .ctx
        .tessellate(vec![label.clone()], harness.output().pixels_per_point);
    assert!(primitives.iter().any(|p| matches!(&p.primitive,
        Primitive::Mesh(mesh) if !mesh.vertices.is_empty() && mesh.vertices.iter().all(|v| v.color == palette::PLATINUM)
    )));
}

#[test]
fn theme_switch_cycles_and_changes_the_palette() {
    let mut harness = harness();
    assert_eq!(harness.state().theme, ThemePreference::System);

    for (label, next, canvas) in [
        (
            "Colour theme: Match system",
            ThemePreference::Light,
            Some(palette::LIGHT.canvas),
        ),
        (
            "Colour theme: Light",
            ThemePreference::Dark,
            Some(palette::DARK.canvas),
        ),
        ("Colour theme: Dark", ThemePreference::System, None),
    ] {
        tab_to(&mut harness, label);
        harness.key_press(Key::Enter);
        harness.run();
        assert_eq!(harness.state().theme, next);
        assert_eq!(harness.ctx.options(|o| o.theme_preference), next);
        if let Some(canvas) = canvas {
            assert_eq!(harness.ctx.global_style().visuals.panel_fill, canvas);
        }
    }
}

#[test]
fn typing_the_motto_on_the_about_screen_reveals_it() {
    let mut harness = harness();
    harness.event(Event::Text("semper".into()));
    harness.run();
    assert!(harness.query_by_label(ui::MOTTO).is_none(), "only on About");

    harness.get_by_label("About").click();
    harness.run();
    harness.event(Event::Text("Sempé SEMPER".into()));
    harness.run();
    harness.get_by_label(ui::MOTTO);
}

#[test]
fn no_system_font_says_so_in_the_window() {
    let harness = harness_with(None);
    assert!(harness.state().font_notice);
    harness.get_by_label(fonts::NO_FONT_MESSAGE);
}

#[test]
fn fonts_come_from_the_system_or_not_at_all() {
    assert!(fonts::ui_font_definitions(&fontdb::Database::new()).is_none());

    let definitions = system_fonts().expect("a system UI font");
    let proportional = &definitions.families[&eframe::egui::FontFamily::Proportional];
    assert!(!proportional.is_empty());
    assert_eq!(
        proportional,
        &definitions.families[&eframe::egui::FontFamily::Monospace]
    );
    assert!(proportional
        .iter()
        .all(|name| definitions.font_data.contains_key(name)));
}
