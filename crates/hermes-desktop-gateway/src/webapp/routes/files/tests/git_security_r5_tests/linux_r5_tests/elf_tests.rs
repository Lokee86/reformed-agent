//! The runtime files and ELF dependencies git is granted.

use super::super::super::super::git_sandbox_elf::{
    elf_deps, multiarch, musl_path_file, runtime_files, ElfDeps,
};
use super::super::super::super::git_sandbox_linux::{ACCESS_READ_EXEC_FILE, ACCESS_READ_FILE};
use super::*;

#[test]
fn runtime_files_are_the_loader_and_git_libraries_only() {
    let git_bin = resolve_git_binary().unwrap();
    let files = runtime_files(&git_bin, &[], None).unwrap();
    assert!(files.iter().all(|(f, _)| !f.is_dir()), "{files:?}");
    // Libraries are read and executed, the loader cache only read.
    assert!(
        files.iter().any(|(f, access)| {
            f.file_name().is_some_and(|n| n == "libc.so.6") && *access == ACCESS_READ_EXEC_FILE
        }),
        "{files:?}"
    );
    // A git that is missing starts nothing.
    assert_eq!(
        runtime_files(std::path::Path::new("/nonexistent"), &[], None),
        None
    );

    assert!(elf_deps(b"#!/bin/sh").is_none());
    let git = std::fs::read(&git_bin).unwrap();
    assert!(elf_deps(&git[..64]).is_none());
    let mut img = vec![0u8; 64 + 56];
    img[..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1]);
    assert_eq!(elf_deps(&img[..64]), Some(ElfDeps::default()));
    img[0x20] = 64;
    img[0x38] = 1;
    img[64] = 2;
    assert!(elf_deps(&img).is_none());
}

/// A little-endian ELF64 image with a loader, one `PT_LOAD` mapped at 0x1000 and the given
/// dynamic entries, each naming a string in the string table.
fn synthetic_elf(interp: &str, dynamic: &[(u64, &str)]) -> Vec<u8> {
    let strs_at = 64 + 3 * 56;
    let mut strs = vec![0u8];
    let mut intern = |s: &str| {
        let at = strs.len() as u64;
        strs.extend_from_slice(s.as_bytes());
        strs.push(0);
        at
    };
    let interp_at = strs_at as u64 + intern(interp);
    let mut dyns: Vec<(u64, u64)> = dynamic.iter().map(|&(t, s)| (t, intern(s))).collect();
    dyns.extend([(5, 0x1000 + strs_at as u64), (0, 0)]);
    let dyn_at = strs_at + strs.len();
    let dyn_len = (dyns.len() * 16) as u64;
    let mut img = vec![0u8; 64];
    img[..6].copy_from_slice(b"\x7fELF\x02\x01");
    img[0x20] = 64;
    img[0x38] = 3;
    for (p_type, offset, vaddr, filesz) in [
        (3u32, interp_at, 0u64, interp.len() as u64 + 1),
        (1, 0, 0x1000, dyn_at as u64 + dyn_len),
        (2, dyn_at as u64, 0, dyn_len),
    ] {
        let mut ph = [0u8; 56];
        ph[..4].copy_from_slice(&p_type.to_le_bytes());
        ph[8..16].copy_from_slice(&offset.to_le_bytes());
        ph[16..24].copy_from_slice(&vaddr.to_le_bytes());
        ph[32..40].copy_from_slice(&filesz.to_le_bytes());
        img.extend_from_slice(&ph);
    }
    img.extend_from_slice(&strs);
    for (tag, val) in dyns {
        img.extend_from_slice(&tag.to_le_bytes());
        img.extend_from_slice(&val.to_le_bytes());
    }
    img
}

#[test]
fn elf_deps_reads_needed_and_search_paths_of_a_synthetic_image() {
    let img = synthetic_elf(
        "/lib/ld-musl-x86_64.so.1",
        &[
            (1, "libz.so.1"),
            (29, "$ORIGIN/../lib:/opt/rt"),
            (15, "/opt/old"),
        ],
    );
    let want = ElfDeps {
        interp: Some("/lib/ld-musl-x86_64.so.1".into()),
        needed: vec!["libz.so.1".into()],
        search: vec!["$ORIGIN/../lib:/opt/rt".into()],
    };
    assert_eq!(elf_deps(&img), Some(want));
    // DT_RPATH counts only without DT_RUNPATH, as for the loader.
    let rpath_only = synthetic_elf("/lib/ld.so", &[(15, "/opt/old")]);
    let search = elf_deps(&rpath_only).unwrap().search;
    assert_eq!(search, ["/opt/old"]);

    assert_eq!(multiarch("x86_64", true), "x86_64-linux-gnu");
    assert_eq!(multiarch("powerpc64", true), "powerpc64le-linux-gnu");
    assert_eq!(multiarch("powerpc64", false), "powerpc64-linux-gnu");
    assert_eq!(
        musl_path_file("/lib/ld-musl-aarch64.so.1"),
        Some(PathBuf::from("/etc/ld-musl-aarch64.path"))
    );
    assert_eq!(musl_path_file("/lib64/ld-linux-x86-64.so.2"), None);
}

#[test]
fn runtime_files_resolve_runpath_and_skip_unsafe_or_missing_names() {
    let t = tree();
    let lib_dir = t.outside.join("rt");
    std::fs::create_dir_all(&lib_dir).unwrap();
    // An ELF header with no program headers: a library that loads nothing more.
    let mut no_deps = vec![0u8; 64];
    no_deps[..6].copy_from_slice(b"\x7fELF\x02\x01");
    std::fs::write(lib_dir.join("libfake.so"), no_deps).unwrap();
    std::fs::write(lib_dir.join("escape.so"), "").unwrap();
    let runpath = format!("$ORIGIN/lib:relative:{}", lib_dir.display());
    let bin = t.outside.join("git");
    let musl_loader = "/lib/ld-musl-x86_64.so.1";
    std::fs::write(
        &bin,
        synthetic_elf(
            musl_loader,
            &[
                (1, "libfake.so"),
                (1, "libmissing.so.9"),
                (1, "/etc/passwd"),
                (1, "../rt/escape.so"),
                (29, &runpath),
            ],
        ),
    )
    .unwrap();
    let files = runtime_files(&bin, &[], None).unwrap();
    let exec = |p: PathBuf| (p, ACCESS_READ_EXEC_FILE);
    assert!(
        files.contains(&exec(lib_dir.join("libfake.so"))),
        "{files:?}"
    );
    let musl_loader = PathBuf::from(musl_loader);
    assert_eq!(
        files.contains(&exec(musl_loader.clone())),
        musl_loader.is_file()
    );
    for refused in ["/etc/passwd", "escape.so", "libmissing.so.9", "relative"] {
        assert!(
            !files
                .iter()
                .any(|(f, _)| f.to_string_lossy().contains(refused)),
            "{refused}: {files:?}"
        );
    }
    let musl_path = PathBuf::from("/etc/ld-musl-x86_64.path");
    let musl_path_read = (musl_path.clone(), ACCESS_READ_FILE);
    assert_eq!(files.contains(&musl_path_read), musl_path.is_file());
    // A library that is not an ELF refuses them all.
    std::fs::write(lib_dir.join("libfake.so"), "not an ELF").unwrap();
    assert_eq!(runtime_files(&bin, &[], None), None);

    // A loader that is a directory or a relative path is never granted.
    for interp in [lib_dir.to_str().unwrap(), "Cargo.toml"] {
        std::fs::write(&bin, synthetic_elf(interp, &[])).unwrap();
        let cache_only = Some(vec![(PathBuf::from("/etc/ld.so.cache"), ACCESS_READ_FILE)]);
        assert_eq!(runtime_files(&bin, &[], None), cache_only, "{interp}");
    }
}
