//! The system's own UI font, with multilingual script and emoji fallbacks;
//! no font ships with the app.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{FontData, FontDefinitions, FontFamily};
use fontdb::{Database, Family, Query};
use skrifa::MetadataProvider as _;

/// Shown in the window and on stderr when no usable font is found.
pub const NO_FONT_MESSAGE: &str = "No system font was found, so text may not show. \
     Install a common font such as Noto Sans or DejaVu Sans, then restart Reformed Agent Desktop.";

type SharedBytes = Arc<dyn AsRef<[u8]> + Send + Sync>;

struct FallbackChain {
    families: &'static [&'static str],
    required_char: Option<char>,
}

/// Primary UI families (Latin / Cyrillic / Greek), tried in order.
const UI_FAMILIES: &[&str] = &[
    "Segoe UI",
    "Helvetica Neue",
    "Cantarell",
    "Noto Sans",
    "Ubuntu",
    "DejaVu Sans",
    "Liberation Sans",
    "Arial",
];

/// Script and emoji fallback chains loaded after the UI face, in this order.
/// Colour-only emoji fonts are left out: egui draws outlines.
const SCRIPT_FALLBACKS: &[FallbackChain] = &[
    // Simplified Chinese & Japanese
    FallbackChain {
        families: &[
            "Microsoft YaHei",
            "PingFang SC",
            "Hiragino Sans",
            "Noto Sans CJK SC",
            "Source Han Sans SC",
            "WenQuanYi Micro Hei",
        ],
        required_char: Some('中'),
    },
    // Traditional Chinese
    FallbackChain {
        families: &[
            "Microsoft JhengHei",
            "PingFang TC",
            "Noto Sans CJK TC",
            "Source Han Sans TC",
        ],
        required_char: Some('繁'),
    },
    // Korean
    FallbackChain {
        families: &[
            "Malgun Gothic",
            "Apple SD Gothic Neo",
            "Noto Sans CJK KR",
            "Source Han Sans KR",
            "UnDotum",
        ],
        required_char: Some('한'),
    },
    // Thai
    FallbackChain {
        families: &[
            "Leelawadee UI",
            "Thonburi",
            "Noto Sans Thai",
            "Loma",
            "Garuda",
        ],
        required_char: Some('ก'),
    },
    // Arabic
    FallbackChain {
        families: &["Segoe UI", "Geeza Pro", "Noto Sans Arabic", "DejaVu Sans"],
        required_char: Some('ا'),
    },
    // Devanagari
    FallbackChain {
        families: &[
            "Nirmala UI",
            "Kohinoor Devanagari",
            "Noto Sans Devanagari",
            "Lohit Devanagari",
        ],
        required_char: Some('अ'),
    },
    // Hebrew
    FallbackChain {
        families: &[
            "Segoe UI",
            "Arial Hebrew",
            "Noto Sans Hebrew",
            "DejaVu Sans",
        ],
        required_char: Some('א'),
    },
    // Emoji & symbols
    FallbackChain {
        families: &[
            "Segoe UI Emoji",
            "Segoe UI Symbol",
            "Apple Symbols",
            "Noto Emoji",
            "Noto Sans Symbols 2",
        ],
        required_char: None,
    },
];

/// The installed fonts, read once at start-up.
pub fn system_ui_fonts() -> Option<FontDefinitions> {
    let mut database = Database::new();
    database.load_system_fonts();
    ui_font_definitions(&database)
}

/// One font from each fallback chain that `database` holds, used for both
/// proportional and monospace text. If the preferred UI family is missing,
/// try the system sans-serif or another face before the script and emoji fallbacks.
pub fn ui_font_definitions(database: &Database) -> Option<FontDefinitions> {
    definitions_from(database, UI_FAMILIES, SCRIPT_FALLBACKS)
}

fn covers_chars(
    database: &Database,
    id: fontdb::ID,
    mut chars: impl Iterator<Item = char>,
) -> bool {
    database
        .with_face_data(id, |bytes, index| {
            skrifa::FontRef::from_index(bytes, index).is_ok_and(|face| {
                let map = face.charmap();
                chars.all(|c| {
                    map.map(c)
                        .is_some_and(|glyph| glyph != skrifa::GlyphId::NOTDEF)
                })
            })
        })
        .unwrap_or(false)
}

fn covers_ui_letters(database: &Database, id: fontdb::ID) -> bool {
    covers_chars(database, id, 'a'..='z')
}

fn query_family(database: &Database, family: Family<'_>) -> Option<fontdb::ID> {
    database.query(&Query {
        families: &[family],
        ..Query::default()
    })
}

/// Load a face's bytes once per backing file so distinct indices in a `.ttc`
/// collection share one `Arc` buffer instead of copying the file per script.
fn load_face_data(
    database: &Database,
    id: fontdb::ID,
    file_blobs: &mut HashMap<PathBuf, SharedBytes>,
) -> Option<FontData> {
    let info = database.face(id)?;
    let blob: SharedBytes = match &info.source {
        fontdb::Source::Binary(data) | fontdb::Source::SharedFile(_, data) => Arc::clone(data),
        fontdb::Source::File(path) => {
            if let Some(cached) = file_blobs.get(path) {
                Arc::clone(cached)
            } else {
                let shared: SharedBytes = Arc::new(std::fs::read(path).ok()?);
                file_blobs.insert(path.clone(), Arc::clone(&shared));
                shared
            }
        }
    };
    Some(FontData::from_blob(blob, info.index))
}

struct FontLoader<'a> {
    database: &'a Database,
    definitions: FontDefinitions,
    loaded: Vec<fontdb::ID>,
    file_blobs: HashMap<PathBuf, SharedBytes>,
}

impl<'a> FontLoader<'a> {
    fn new(database: &'a Database) -> Self {
        Self {
            database,
            definitions: FontDefinitions::empty(),
            loaded: Vec::new(),
            file_blobs: HashMap::new(),
        }
    }

    fn add(&mut self, id: fontdb::ID, name: &str) -> bool {
        if self.loaded.contains(&id) {
            return true;
        }
        let Some(data) = load_face_data(self.database, id, &mut self.file_blobs) else {
            return false;
        };
        self.loaded.push(id);
        self.definitions
            .font_data
            .insert(name.to_owned(), Arc::new(data));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            self.definitions
                .families
                .entry(family)
                .or_default()
                .push(name.to_owned());
        }
        true
    }

    fn finish(self) -> Option<FontDefinitions> {
        (!self.definitions.font_data.is_empty()).then_some(self.definitions)
    }
}

fn load_ui_fallback(database: &Database, fallbacks: &[FallbackChain], loader: &mut FontLoader<'_>) {
    // A configured CJK face is a text face even if a later fallback chain names it.
    let configured = query_family(database, Family::SansSerif).and_then(|id| database.face(id));
    let other = || {
        database.faces().filter(|info| {
            !info.families.iter().any(|(name, _)| {
                fallbacks
                    .iter()
                    .any(|chain| chain.families.contains(&name.as_str()))
            })
        })
    };
    configured
        .into_iter()
        .chain(other().filter(|info| covers_ui_letters(database, info.id)))
        .chain(
            database
                .faces()
                .filter(|info| covers_ui_letters(database, info.id)),
        )
        .chain(other())
        .any(|info| loader.add(info.id, &info.post_script_name));
}

fn definitions_from(
    database: &Database,
    ui: &[&str],
    fallbacks: &[FallbackChain],
) -> Option<FontDefinitions> {
    let mut loader = FontLoader::new(database);
    let ui_found = ui.iter().any(|name| {
        query_family(database, Family::Name(name)).is_some_and(|id| loader.add(id, name))
    });
    if !ui_found {
        load_ui_fallback(database, fallbacks, &mut loader);
    }
    for chain in fallbacks {
        chain.families.iter().any(|name| {
            query_family(database, Family::Name(name)).is_some_and(|id| {
                chain
                    .required_char
                    .is_none_or(|ch| covers_chars(database, id, std::iter::once(ch)))
                    && loader.add(id, name)
            })
        });
    }
    loader.finish()
}

#[cfg(test)]
#[path = "fonts_tests.rs"]
mod tests;
