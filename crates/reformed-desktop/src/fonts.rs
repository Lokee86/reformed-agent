//! The system's own UI font, with CJK and emoji fallbacks; no font ships with
//! the app.

use std::sync::Arc;

use eframe::egui::{FontData, FontDefinitions, FontFamily};
use fontdb::{Database, Family, Query};

/// Shown in the window and on stderr when no usable font is found.
pub const NO_FONT_MESSAGE: &str = "No system font was found, so text may not show. \
     Install a common font such as Noto Sans or DejaVu Sans, then restart Reformed Agent Desktop.";

/// The first family found in each list is loaded, in this order. Colour-only
/// emoji fonts are left out: egui draws outlines.
const FALLBACK_CHAINS: [&[&str]; 3] = [
    &[
        "Segoe UI",
        "Helvetica Neue",
        "Cantarell",
        "Noto Sans",
        "Ubuntu",
        "DejaVu Sans",
        "Liberation Sans",
        "Arial",
    ],
    &[
        "Microsoft YaHei",
        "PingFang SC",
        "Hiragino Sans",
        "Noto Sans CJK SC",
        "Source Han Sans SC",
        "WenQuanYi Micro Hei",
    ],
    &[
        "Segoe UI Emoji",
        "Segoe UI Symbol",
        "Apple Symbols",
        "Noto Emoji",
        "Noto Sans Symbols 2",
    ],
];

/// The installed fonts, read once at start-up.
pub fn system_ui_fonts() -> Option<FontDefinitions> {
    let mut database = Database::new();
    database.load_system_fonts();
    ui_font_definitions(&database)
}

/// One font from each fallback chain that `database` holds, used for both
/// proportional and monospace text. When it holds none of them, its generic
/// sans-serif face or else any face; `None` only for an empty database.
pub fn ui_font_definitions(database: &Database) -> Option<FontDefinitions> {
    definitions_from(database, &FALLBACK_CHAINS)
}

fn definitions_from(database: &Database, chains: &[&[&str]]) -> Option<FontDefinitions> {
    let mut definitions = FontDefinitions::empty();
    let mut found: Vec<_> = chains
        .iter()
        .filter_map(|chain| chain.iter().find_map(|name| load(database, name)))
        .collect();
    // No listed font: the user's own sans-serif, then any face at all.
    if found.is_empty() {
        found.extend(any_face(database));
    }
    for (name, data) in found {
        definitions.font_data.insert(name.clone(), Arc::new(data));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            definitions
                .families
                .entry(family)
                .or_default()
                .push(name.clone());
        }
    }
    (!definitions.font_data.is_empty()).then_some(definitions)
}

fn load(database: &Database, name: &str) -> Option<(String, FontData)> {
    let families = [Family::Name(name)];
    let id = database.query(&Query {
        families: &families,
        ..Query::default()
    })?;
    face(database, id, name)
}

/// The generic sans-serif face (fontdb takes it from the user's configuration),
/// or failing that the first face installed.
fn any_face(database: &Database) -> Option<(String, FontData)> {
    let families = [Family::SansSerif];
    let id = database
        .query(&Query {
            families: &families,
            ..Query::default()
        })
        .or_else(|| database.faces().next().map(|info| info.id))?;
    let name = database.face(id)?.post_script_name.clone();
    face(database, id, &name)
}

fn face(database: &Database, id: fontdb::ID, name: &str) -> Option<(String, FontData)> {
    database.with_face_data(id, |bytes, index| {
        (
            name.to_owned(),
            FontData {
                index,
                ..FontData::from_owned(bytes.to_vec())
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database holding only the first installed face, whatever its name.
    fn single_face() -> Database {
        let mut installed = Database::new();
        installed.load_system_fonts();
        let id = installed.faces().next().expect("an installed font").id;
        let mut one = Database::new();
        installed.with_face_data(id, |bytes, _| one.load_font_data(bytes.to_vec()));
        assert_eq!(one.len(), 1);
        one
    }

    #[test]
    fn a_font_on_no_list_is_used_rather_than_none() {
        let unlisted: [&[&str]; 1] = [&["No Such Family"]];
        let mut database = single_face();
        // Generic sans-serif names no family here, so any face serves.
        let any = definitions_from(&database, &unlisted).expect("the only face");
        assert_eq!(any.font_data.len(), 1);

        let family = database.faces().next().unwrap().families[0].0.clone();
        database.set_sans_serif_family(family);
        let sans = definitions_from(&database, &unlisted).expect("the sans-serif face");
        assert_eq!(sans.font_data.len(), 1);

        assert!(definitions_from(&Database::new(), &unlisted).is_none());
    }
}
