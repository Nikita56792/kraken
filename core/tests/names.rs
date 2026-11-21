//! Name semantics of the volume: case- and normalization-insensitive, case-preserving (as APFS
//! by default), AppleDouble companions cleaned up with their directory.

use kraken_core::meta::{ROOT_INO, fold_name, is_appledouble};
use kraken_core::profile::Profile;
use kraken_core::store::Store;
use std::path::PathBuf;

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-names-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn settings() -> kraken_core::profile::Settings {
    let mut s = Profile::Balanced.settings();
    s.cache_bytes = 16 << 20;
    s.threads = 2;
    s
}

fn names(st: &Store, dir: u64) -> Vec<String> {
    let mut v: Vec<String> = st.read_dir(dir).unwrap().into_iter().map(|(n, _)| String::from_utf8(n).unwrap()).collect();
    v.sort();
    v
}

#[test]
fn fold_matches_case_and_unicode_normalization() {
    assert_eq!(fold_name(b"libPcre2-8.0.dylib"), fold_name(b"libpcre2-8.0.dylib"));
    // "й" precomposed (U+0439) vs decomposed (и + U+0306), and upper case
    assert_eq!(fold_name("Файл-й.txt".as_bytes()), fold_name("файл-и\u{306}.TXT".as_bytes()));
    assert_ne!(fold_name(b"a.txt"), fold_name(b"b.txt"));
    assert!(is_appledouble(b"._foo.pth") && !is_appledouble(b"._") && !is_appledouble(b".foo"));
}

#[test]
fn lookups_creates_and_removes_ignore_case() {
    let root = tmp("ci");
    let st = Store::create(&root, settings()).unwrap();
    let (fw, _) = st.mkdir(ROOT_INO, b"Frameworks", 0o755).unwrap();
    let (lib, _) = st.create_file(fw, b"libPcre2-8.0.dylib", 0o644, true).unwrap();
    st.write_at(lib, 0, b"mach-o").unwrap();
    // dyld asks for another spelling
    assert_eq!(st.lookup("/frameworks/libpcre2-8.0.dylib").unwrap(), Some(lib));
    assert_eq!(st.lookup_child(fw, b"LIBPCRE2-8.0.DYLIB").unwrap(), Some(lib));
    // O_CREAT of another spelling opens the existing file; O_EXCL / mkdir / symlink / link refuse
    assert_eq!(st.create_file(fw, b"libpcre2-8.0.dylib", 0o644, false).unwrap().0, lib);
    assert!(st.create_file(fw, b"LibPcre2-8.0.dylib", 0o644, true).is_err());
    assert!(st.mkdir(fw, b"LIBPCRE2-8.0.DYLIB", 0o755).is_err());
    assert!(st.symlink(fw, b"libpcre2-8.0.DYLIB", b"x", 0o755).is_err());
    assert!(st.link(lib, fw, b"LIBpcre2-8.0.dylib").is_err());
    assert_eq!(names(&st, fw), vec!["libPcre2-8.0.dylib"], "the stored spelling is kept");
    // unlink through another spelling
    st.unlink(fw, b"LIBPCRE2-8.0.dylib").unwrap();
    assert_eq!(st.lookup_child(fw, b"libPcre2-8.0.dylib").unwrap(), None);
    assert_eq!(st.lookup_child(fw, b"libpcre2-8.0.dylib").unwrap(), None);
    // and the name is free again in any spelling
    let (again, _) = st.create_file(fw, b"LIBPCRE2-8.0.DYLIB", 0o644, true).unwrap();
    assert_eq!(st.lookup_child(fw, b"libPcre2-8.0.dylib").unwrap(), Some(again));
    // Unicode normalization
    let (u, _) = st.create_file(ROOT_INO, "Файл-й.txt".as_bytes(), 0o644, true).unwrap();
    assert_eq!(st.lookup_child(ROOT_INO, "файл-и\u{306}.TXT".as_bytes()).unwrap(), Some(u));
    drop(st);
    // the index is persistent
    let st = Store::open(&root, settings()).unwrap();
    assert_eq!(st.lookup("/FRAMEWORKS/libpcre2-8.0.dylib").unwrap(), Some(again));
    drop(st);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn renames_change_case_and_replace_other_spellings() {
    let root = tmp("rename");
    let st = Store::create(&root, settings()).unwrap();
    let (a, _) = st.create_file(ROOT_INO, b"readme.md", 0o644, true).unwrap();
    // case-only rename: the entry keeps its inode and takes the new spelling
    st.rename(ROOT_INO, b"readme.md", ROOT_INO, b"README.md").unwrap();
    assert_eq!(names(&st, ROOT_INO), vec!["README.md"]);
    assert_eq!(st.lookup_child(ROOT_INO, b"readme.md").unwrap(), Some(a));
    assert_eq!(st.lookup_child(ROOT_INO, b"README.md").unwrap(), Some(a));
    // renaming onto another spelling of an existing different file replaces it
    let (b, _) = st.create_file(ROOT_INO, b"Notes.txt", 0o644, true).unwrap();
    st.write_at(b, 0, b"old").unwrap();
    let (c, _) = st.create_file(ROOT_INO, b"draft.tmp", 0o644, true).unwrap();
    st.write_at(c, 0, b"new").unwrap();
    st.rename(ROOT_INO, b"draft.tmp", ROOT_INO, b"notes.txt").unwrap();
    assert_eq!(names(&st, ROOT_INO), vec!["README.md", "notes.txt"]);
    assert_eq!(st.lookup_child(ROOT_INO, b"NOTES.TXT").unwrap(), Some(c));
    assert!(st.stat(b).is_err(), "the replaced file is gone");
    // moving to another directory under another spelling
    let (d, _) = st.mkdir(ROOT_INO, b"Docs", 0o755).unwrap();
    st.rename(ROOT_INO, b"NOTES.txt", d, b"Notes.TXT").unwrap();
    assert_eq!(names(&st, d), vec!["Notes.TXT"]);
    assert_eq!(st.lookup("/docs/notes.txt").unwrap(), Some(c));
    drop(st);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn rmdir_takes_leftover_appledouble_files_along() {
    let root = tmp("rmdir");
    let st = Store::create(&root, settings()).unwrap();
    let (d, _) = st.mkdir(ROOT_INO, b"site-packages", 0o755).unwrap();
    let (p, _) = st.create_file(d, b"._distutils-precedence.pth", 0o644, true).unwrap();
    st.write_at(p, 0, &[0x00, 0x05, 0x16, 0x07, 0xb0]).unwrap();
    st.rmdir(ROOT_INO, b"site-packages").unwrap();
    assert_eq!(st.lookup_child(ROOT_INO, b"site-packages").unwrap(), None);
    assert!(st.stat(p).is_err());
    // a real file still keeps a directory from being removed
    let (d2, _) = st.mkdir(ROOT_INO, b"lib", 0o755).unwrap();
    st.create_file(d2, b"._a", 0o644, true).unwrap();
    st.create_file(d2, b"a", 0o644, true).unwrap();
    assert!(st.rmdir(ROOT_INO, b"lib").is_err());
    drop(st);
    std::fs::remove_dir_all(&root).unwrap();
}

/// Names are limited like on APFS — 255 characters, not bytes: a Russian article title of 228
/// letters (398 bytes of UTF-8, copied from the user's Desktop) is a valid name; so are 255
/// emoji (1 020 bytes). 256 characters, or more than 1 023 bytes, are not.
#[test]
fn names_are_limited_in_characters_like_apfs() {
    let d = tmp("longnames");
    let st = Store::create(&d.join("store"), settings()).unwrap();
    let title = "Фомина, Т. Г., Филиппова, Е. В., Бурмистрова-Савенкова, А. В., & Моросанова, В. И. (2024). Стресс в образовательной среде и его влияние на академическую успешность и психологическое благополучие обучающихся. Национальный п.pdf";
    assert!(title.len() > 255 && title.chars().count() <= 255, "{} bytes, {} chars", title.len(), title.chars().count());
    let (f, _) = st.create_file(ROOT_INO, title.as_bytes(), 0o644, true).unwrap();
    assert_eq!(st.lookup_child(ROOT_INO, title.as_bytes()).unwrap(), Some(f));
    assert_eq!(st.lookup_child(ROOT_INO, title.to_uppercase().as_bytes()).unwrap(), Some(f), "case-insensitive as well");
    assert!(names(&st, ROOT_INO).contains(&title.to_string()));
    let renamed = format!("{title}.bak");
    st.rename(ROOT_INO, title.as_bytes(), ROOT_INO, renamed.as_bytes()).unwrap();
    let (dir, _) = st.mkdir(ROOT_INO, "я".repeat(255).as_bytes(), 0o755).unwrap();
    st.symlink(dir, "🦑".repeat(255).as_bytes(), b"x", 0o755).unwrap();
    for bad in ["я".repeat(256), "🦑".repeat(256), "a".repeat(256)] {
        let e = st.create_file(ROOT_INO, bad.as_bytes(), 0o644, true).unwrap_err();
        assert!(matches!(kraken_core::store::FsError::of(&e), Some(kraken_core::store::FsError::NameTooLong)), "{e:#}");
    }
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    drop(st);
    let _ = std::fs::remove_dir_all(&d);
}
