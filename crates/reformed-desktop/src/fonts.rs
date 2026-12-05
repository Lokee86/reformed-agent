//! The system's own UI font, with CJK and emoji fallbacks; no font ships with
//! the app.

use std::sync::Arc;

use eframe::egui::{FontData, FontDefinitions, FontFamily};
use fontdb::{Database, Family, Query};
use skrifa::MetadataProvider as _;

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
/// proportional and monospace text. If the preferred UI family is missing,
/// try the system sans-serif or another face before the CJK and emoji fonts.
pub fn ui_font_definitions(database: &Database) -> Option<FontDefinitions> {
    let [ui, cjk, emoji] = FALLBACK_CHAINS;
    definitions_from(database, ui, &[cjk, emoji])
}

fn covers_ui_letters(database: &Database, id: fontdb::ID) -> bool {
    database
        .with_face_data(id, |bytes, index| {
            skrifa::FontRef::from_index(bytes, index).is_ok_and(|face| {
                let map = face.charmap();
                ('a'..='z').all(|c| {
                    map.map(c)
                        .is_some_and(|glyph| glyph != skrifa::GlyphId::NOTDEF)
                })
            })
        })
        .unwrap_or(false)
}

fn definitions_from(
    database: &Database,
    ui: &[&str],
    fallbacks: &[&[&str]],
) -> Option<FontDefinitions> {
    let mut definitions = FontDefinitions::empty();
    let mut loaded = Vec::new();
    let mut add = |id, name: &str| {
        if loaded.contains(&id) {
            return true;
        }
        let Some(data) = database.with_face_data(id, |bytes, index| FontData {
            index,
            ..FontData::from_owned(bytes.to_vec())
        }) else {
            return false;
        };
        loaded.push(id);
        definitions
            .font_data
            .insert(name.to_owned(), Arc::new(data));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            definitions
                .families
                .entry(family)
                .or_default()
                .push(name.to_owned());
        }
        true
    };
    let query = |family| {
        database.query(&Query {
            families: &[family],
            ..Query::default()
        })
    };
    for (index, chain) in std::iter::once(ui)
        .chain(fallbacks.iter().copied())
        .enumerate()
    {
        let found = chain
            .iter()
            .any(|name| query(Family::Name(name)).is_some_and(|id| add(id, name)));
        if index == 0 && !found {
            // A configured CJK face is a text face even if a later fallback chain names it.
            let configured = query(Family::SansSerif).and_then(|id| database.face(id));
            let other = || {
                database.faces().filter(|info| {
                    !info.families.iter().any(|(name, _)| {
                        fallbacks.iter().any(|chain| chain.contains(&name.as_str()))
                    })
                })
            };
            configured
                .into_iter()
                .chain(other().filter(|info| covers_ui_letters(database, info.id)))
                .chain(other())
                .any(|info| add(info.id, &info.post_script_name));
        }
    }
    (!definitions.font_data.is_empty()).then_some(definitions)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database holding only the first installed face, whatever its name.
    fn single_face() -> Database {
        let mut installed = Database::new();
        installed.load_system_fonts();
        let face = installed.faces().next().expect("an installed font");
        let mut one = Database::new();
        one.push_face_info(face.clone());
        one
    }

    #[test]
    fn a_font_on_no_list_is_used_rather_than_none() {
        let unlisted = ["No Such Family"];
        let mut database = single_face();
        // Generic sans-serif names no family here, so any face serves.
        let any = definitions_from(&database, &unlisted, &[]).expect("the only face");
        assert_eq!(any.font_data.len(), 1);

        let family = database.faces().next().unwrap().families[0].0.clone();
        database.set_sans_serif_family(family);
        let sans = definitions_from(&database, &unlisted, &[]).expect("the sans-serif face");
        assert_eq!(sans.font_data.len(), 1);

        assert!(definitions_from(&Database::new(), &unlisted, &[]).is_none());
    }

    #[test]
    fn the_configured_sans_serif_leads_even_when_a_fallback_chain_names_it() {
        let source = single_face().faces().next().unwrap().clone();
        let mut database = Database::new();
        // A CJK desktop: no listed UI family, the configured sans-serif is a CJK face and a
        // symbol face is installed first.
        for name in ["Symbol", "Noto Sans CJK SC"] {
            let mut face = source.clone();
            face.families.truncate(1);
            face.families[0].0 = name.into();
            face.post_script_name = name.replace(' ', "");
            database.push_face_info(face);
        }
        database.set_sans_serif_family("Noto Sans CJK SC");
        let fonts =
            definitions_from(&database, &["Missing UI family"], &[&["Noto Sans CJK SC"]]).unwrap();
        assert_eq!(
            fonts.families[&FontFamily::Proportional],
            ["NotoSansCJKSC"],
            "the configured face should be loaded once"
        );
        assert_eq!(fonts.font_data.len(), 1);
    }

    #[test]
    fn a_missing_font_file_leaves_the_next_ui_family_available() {
        let mut database = single_face();
        let mut unavailable = database.faces().next().unwrap().clone();
        let readable = unavailable.families[0].0.clone();
        let directory = tempfile::tempdir().unwrap();
        unavailable.source = fontdb::Source::File(directory.path().join("removed.ttf"));
        unavailable.families.truncate(1);
        unavailable.families[0].0 = "Removed font".into();
        database.push_face_info(unavailable);
        let fonts = definitions_from(&database, &["Removed font", &readable], &[]).unwrap();
        assert_eq!(fonts.families[&FontFamily::Proportional], [readable]);
    }

    #[test]
    fn an_unlisted_text_face_precedes_a_listed_symbol_face() {
        let source = single_face().faces().next().unwrap().clone();
        let mut database = Database::new();
        for name in ["Symbols", "Unlisted UI"] {
            let mut face = source.clone();
            face.families.truncate(1);
            face.families[0].0 = name.into();
            face.post_script_name = name.into();
            database.push_face_info(face);
        }
        let fonts = definitions_from(&database, &["Missing UI family"], &[&["Symbols"]]).unwrap();
        assert_eq!(
            fonts.families[&FontFamily::Proportional],
            ["Unlisted UI", "Symbols"]
        );
    }

    #[test]
    fn an_unlisted_text_face_precedes_an_unlisted_symbol_face() {
        let source = single_face().faces().next().unwrap().clone();
        let mut database = Database::new();
        for (name, first, last) in [("Stars", '★', '★'), ("Letters", 'a', 'z')] {
            // An OpenType directory with a single cmap table. Its format 12 subtable maps
            // the given Unicode range to consecutive glyphs starting at glyph 1.
            let header = [0x0001_0000, 0x0001_0010, 0];
            let table = [u32::from_be_bytes(*b"cmap"), 0, 28, 40];
            let cmap = [1, 0x0003_000a, 12, 0x000c_0000, 28, 0, 1];
            let group = [u32::from(first), u32::from(last), 1];
            let mut face = source.clone();
            face.families.truncate(1);
            face.families[0].0 = name.into();
            face.post_script_name = name.into();
            face.index = 0;
            face.source = fontdb::Source::Binary(Arc::new(
                header
                    .into_iter()
                    .chain(table)
                    .chain(cmap)
                    .chain(group)
                    .flat_map(u32::to_be_bytes)
                    .collect::<Vec<_>>(),
            ));
            database.push_face_info(face);
            let fonts = ui_font_definitions(&database).unwrap();
            assert_eq!(fonts.families[&FontFamily::Proportional], [name]);
        }
    }
}
