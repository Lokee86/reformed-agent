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

/// Minimal OpenType font bytes with a format-12 cmap covering `ranges` (sorted ascending).
fn synthetic_sfnt_with_offset(ranges: &[(char, char)], cmap_offset: u32) -> Vec<u8> {
    let subtable_len = 16 + 12 * ranges.len() as u32;
    let cmap_len = 12 + subtable_len;
    let header = [0x0001_0000, 0x0001_0010, 0];
    let table = [u32::from_be_bytes(*b"cmap"), 0, cmap_offset, cmap_len];
    let cmap = [
        1,
        0x0003_000a,
        12,
        0x000c_0000,
        subtable_len,
        0,
        ranges.len() as u32,
    ];
    let mut next_glyph = 1u32;
    let mut groups = Vec::with_capacity(ranges.len() * 3);
    for &(first, last) in ranges {
        let (start, end) = (u32::from(first), u32::from(last));
        groups.extend([start, end, next_glyph]);
        next_glyph += end - start + 1;
    }
    header
        .into_iter()
        .chain(table)
        .chain(cmap)
        .chain(groups)
        .flat_map(u32::to_be_bytes)
        .collect()
}

fn push_synthetic_face(
    database: &mut Database,
    template: &fontdb::FaceInfo,
    name: &str,
    ranges: &[(char, char)],
) {
    let mut face = template.clone();
    face.families.truncate(1);
    face.families[0].0 = name.into();
    face.post_script_name = name.into();
    face.index = 0;
    face.source = fontdb::Source::Binary(Arc::new(synthetic_sfnt_with_offset(ranges, 28)));
    database.push_face_info(face);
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
    for name in ["Symbol", "Noto Sans CJK SC"] {
        let mut face = source.clone();
        face.families.truncate(1);
        face.families[0].0 = name.into();
        face.post_script_name = name.replace(' ', "");
        database.push_face_info(face);
    }
    database.set_sans_serif_family("Noto Sans CJK SC");
    let chain = [FallbackChain {
        families: &["Noto Sans CJK SC"],
        required_char: None,
    }];
    let fonts = definitions_from(&database, &["Missing UI family"], &chain).unwrap();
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
    let chain = [FallbackChain {
        families: &["Symbols"],
        required_char: None,
    }];
    let fonts = definitions_from(&database, &["Missing UI family"], &chain).unwrap();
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
        push_synthetic_face(&mut database, &source, name, &[(first, last)]);
        let fonts = ui_font_definitions(&database).unwrap();
        assert_eq!(fonts.families[&FontFamily::Proportional], [name]);
    }
}

#[test]
fn fallback_chain_latin_face_is_picked_for_ui_when_preferred_ui_is_missing() {
    let source = single_face().faces().next().unwrap().clone();
    let mut database = Database::new();
    push_synthetic_face(&mut database, &source, "Noto Sans Thai", &[('ก', 'ก')]);
    push_synthetic_face(&mut database, &source, "Loma", &[('a', 'z')]);

    let fonts = ui_font_definitions(&database).expect("Loma UI + Thai fallback");
    assert_eq!(
        fonts.families[&FontFamily::Proportional],
        ["Loma", "Noto Sans Thai"]
    );
    assert_eq!(
        fonts.families[&FontFamily::Monospace],
        ["Loma", "Noto Sans Thai"]
    );
}

#[test]
fn multilingual_script_chains_load_in_exact_order_and_skip_missing() {
    let source = single_face().faces().next().unwrap().clone();
    let mut database = Database::new();
    let installed: &[(&str, &[(char, char)])] = &[
        ("Noto Sans", &[('a', 'z')]),
        ("Noto Sans CJK SC", &[('中', '中')]),
        ("Noto Sans CJK TC", &[('繁', '繁')]),
        ("Noto Sans CJK KR", &[('한', '한')]),
        ("Noto Sans Thai", &[('ก', 'ก')]),
        ("Noto Sans Arabic", &[('ا', 'ا')]),
        ("Noto Sans Devanagari", &[('अ', 'अ')]),
        ("Noto Sans Hebrew", &[('א', 'א')]),
        ("Noto Emoji", &[('★', '★')]),
    ];
    for (name, ranges) in installed {
        push_synthetic_face(&mut database, &source, name, ranges);
    }

    let fonts = ui_font_definitions(&database).expect("installed script faces");
    let expected: Vec<&str> = installed.iter().map(|(name, _)| *name).collect();
    assert_eq!(fonts.families[&FontFamily::Proportional], expected);
    assert_eq!(fonts.families[&FontFamily::Monospace], expected);
    assert_eq!(fonts.font_data.len(), expected.len());
}

#[test]
fn shared_system_face_deduplicates_when_covering_scripts_and_falls_through_otherwise() {
    let source = single_face().faces().next().unwrap().clone();

    // Shared Segoe UI covering Latin + Arabic + Hebrew satisfies all three chains once.
    let mut covered = Database::new();
    push_synthetic_face(
        &mut covered,
        &source,
        "Segoe UI",
        &[('a', 'z'), ('א', 'א'), ('ا', 'ا')],
    );
    let fonts = ui_font_definitions(&covered).expect("covered shared face");
    assert_eq!(fonts.families[&FontFamily::Proportional], ["Segoe UI"]);
    assert_eq!(fonts.font_data.len(), 1);

    // Latin-only Segoe UI must NOT short-circuit Arabic or Hebrew chains.
    let mut partial = Database::new();
    push_synthetic_face(&mut partial, &source, "Segoe UI", &[('a', 'z')]);
    push_synthetic_face(&mut partial, &source, "Noto Sans Arabic", &[('ا', 'ا')]);
    push_synthetic_face(&mut partial, &source, "Noto Sans Hebrew", &[('א', 'א')]);
    let fonts = ui_font_definitions(&partial).expect("fallthrough script faces");
    let expected = ["Segoe UI", "Noto Sans Arabic", "Noto Sans Hebrew"];
    assert_eq!(fonts.families[&FontFamily::Proportional], expected);
    assert_eq!(fonts.families[&FontFamily::Monospace], expected);
    assert_eq!(fonts.font_data.len(), 3);

    // Empty database yields None, confirming no implicit fallback is synthesized.
    assert!(ui_font_definitions(&Database::new()).is_none());
}

#[test]
fn ttc_collection_faces_share_one_backed_blob_without_copying_bytes() {
    let source = single_face().faces().next().unwrap().clone();
    let dir = tempfile::tempdir().unwrap();
    let ttc_path = dir.path().join("cjk.ttc");

    // 20-byte TTC v1 header (2 faces pointing at sfnt at offset 20; cmap at offset 48).
    let mut ttc = Vec::new();
    ttc.extend_from_slice(b"ttcf");
    for word in [0x0001_0000u32, 2, 20, 20] {
        ttc.extend_from_slice(&word.to_be_bytes());
    }
    ttc.extend_from_slice(&synthetic_sfnt_with_offset(
        &[('中', '中'), ('繁', '繁')],
        48,
    ));
    std::fs::write(&ttc_path, &ttc).unwrap();

    let mut database = Database::new();
    for (name, index) in [("Noto Sans CJK SC", 0), ("Noto Sans CJK TC", 1)] {
        let mut face = source.clone();
        face.families.truncate(1);
        face.families[0].0 = name.into();
        face.post_script_name = name.into();
        face.index = index;
        face.source = fontdb::Source::File(ttc_path.clone());
        database.push_face_info(face);
    }
    let fonts = ui_font_definitions(&database).expect("ttc faces");
    let sc = &fonts.font_data["Noto Sans CJK SC"];
    let tc = &fonts.font_data["Noto Sans CJK TC"];
    assert!(
        Arc::ptr_eq(&sc.font, &tc.font),
        "TTC faces must share one Arc blob"
    );
    assert_eq!((sc.index, tc.index), (0, 1));
}
