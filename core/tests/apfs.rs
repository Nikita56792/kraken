use kraken_core::apfs::{decompress, optimize, DcCodec, Options};
use std::ffi::CString;
use std::fs;
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const UF_COMPRESSED: u32 = 0x20;
const XATTR_SHOWCOMPRESSION: libc::c_int = 0x20;

/// Options for tests on freshly written trees: no age limit, no open-file census
/// (both are exercised by dedicated tests below).
fn opts(codec: DcCodec) -> Options {
    Options { codec, apply: true, dedup: true, compress: true, min_gain: 0.10, min_age: Duration::ZERO, exclude: vec![], skip_open: false }
}

fn tmp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("kraken-apfs-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

/// decmpfs compression_type of a compressed file (11/12 LZFSE, 13/14 LZBITMAP).
fn decmpfs_type(p: &Path) -> Option<u32> {
    let (cp, cn) = (CString::new(p.as_os_str().as_bytes()).unwrap(), CString::new("com.apple.decmpfs").unwrap());
    let mut buf = vec![0u8; 4096]; // inline files carry their compressed payload in the xattr
    let n = unsafe { libc::getxattr(cp.as_ptr(), cn.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len(), 0, XATTR_SHOWCOMPRESSION) };
    (n >= 8).then(|| u32::from_le_bytes(buf[4..8].try_into().unwrap()))
}

fn set_xattr(p: &Path, name: &str, val: &[u8]) {
    let (cp, cn) = (CString::new(p.as_os_str().as_bytes()).unwrap(), CString::new(name).unwrap());
    assert_eq!(unsafe { libc::setxattr(cp.as_ptr(), cn.as_ptr(), val.as_ptr() as *const _, val.len(), 0, 0) }, 0);
}

fn get_xattr(p: &Path, name: &str) -> Option<Vec<u8>> {
    let (cp, cn) = (CString::new(p.as_os_str().as_bytes()).unwrap(), CString::new(name).unwrap());
    let mut buf = vec![0u8; 4096];
    let n = unsafe { libc::getxattr(cp.as_ptr(), cn.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len(), 0, 0) };
    (n >= 0).then(|| { buf.truncate(n as usize); buf })
}

fn text(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| b"the quick brown fox jumps over the lazy dog 0123456789\n"[(i + seed as usize) % 55]).collect()
}

fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>, u32, i64, i64, i64)> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let md = fs::symlink_metadata(&p).unwrap();
            if md.is_dir() {
                stack.push(p);
            } else if md.is_file() {
                out.push((p.clone(), fs::read(&p).unwrap(), md.permissions().mode(), md.st_mtime(), md.st_mtime_nsec(), md.st_birthtime()));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn optimize_preserves_content_and_metadata_then_undo() {
    let root = std::env::temp_dir().join(format!("kraken-apfs-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("x/y")).unwrap();
    let big = text(900_000, 1);
    fs::write(root.join("x/big.txt"), &big).unwrap();
    fs::write(root.join("x/y/dup1.txt"), &big).unwrap();
    fs::write(root.join("dup2.txt"), &big).unwrap();
    fs::write(root.join("small.txt"), text(3000, 5)).unwrap(); // inline decmpfs candidate
    fs::write(root.join("x/exec.sh"), b"#!/bin/sh\necho kraken-ok\n".repeat(200)).unwrap();
    fs::set_permissions(root.join("x/exec.sh"), fs::Permissions::from_mode(0o751)).unwrap();
    let mut noise = vec![0u8; 300_000];
    let mut s = 99u64;
    for b in noise.iter_mut() { s ^= s << 13; s ^= s >> 7; s ^= s << 17; *b = s as u8; }
    fs::write(root.join("noise.bin"), &noise).unwrap();
    fs::hard_link(root.join("x/big.txt"), root.join("hardlink.txt")).unwrap();
    set_xattr(&root.join("x/y/dup1.txt"), "user.kraken.tag", b"dup1-own-value");
    set_xattr(&root.join("small.txt"), "com.example.meta", b"keep me");
    let before = snapshot(&root);

    let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
    let opt = opts(DcCodec::Lzfse);
    let rep = optimize(&root, &opt, &pool, &|_| {}).unwrap();
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert!(rep.compressed_files >= 3, "{rep:?}");
    assert!(rep.dup_files >= 1, "{rep:?}");

    let after = snapshot(&root);
    assert_eq!(before.len(), after.len());
    for (b, a) in before.iter().zip(&after) {
        assert_eq!(b.0, a.0);
        assert!(b.1 == a.1, "content changed: {}", a.0.display());
        assert_eq!((b.2, b.3, b.4, b.5), (a.2, a.3, a.4, a.5), "metadata changed: {}", a.0.display());
    }
    let flags = |p: &str| fs::symlink_metadata(root.join(p)).unwrap().st_flags();
    assert_ne!(flags("small.txt") & UF_COMPRESSED, 0, "small text file should be compressed (inline)");
    assert_ne!(flags("x/y/dup1.txt") & UF_COMPRESSED, 0, "duplicate should be a clone of the compressed source");
    assert_eq!(flags("noise.bin") & UF_COMPRESSED, 0, "incompressible data must be left alone");
    assert_eq!(flags("x/big.txt") & UF_COMPRESSED, 0, "hard-linked file must be skipped");
    assert_eq!(get_xattr(&root.join("x/y/dup1.txt"), "user.kraken.tag").as_deref(), Some(&b"dup1-own-value"[..]));
    assert_eq!(get_xattr(&root.join("dup2.txt"), "user.kraken.tag"), None, "clone must not inherit another file's xattrs");
    assert_eq!(get_xattr(&root.join("small.txt"), "com.example.meta").as_deref(), Some(&b"keep me"[..]));
    let out = std::process::Command::new(root.join("x/exec.sh")).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("kraken-ok"), "compressed script must execute");

    // Second run finds nothing new to do.
    let rep2 = optimize(&root, &Options { apply: false, ..opt.clone() }, &pool, &|_| {}).unwrap();
    assert_eq!(rep2.compressed_files, 0, "{rep2:?}");

    // Undo restores plain files with identical content and metadata.
    let (n, errors) = decompress(&root, true, &pool).unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert!(n >= 3);
    let undone = snapshot(&root);
    for (b, a) in before.iter().zip(&undone) {
        assert!(b.1 == a.1 && (b.2, b.3, b.4, b.5) == (a.2, a.3, a.4, a.5), "undo changed {}", a.0.display());
        assert_eq!(fs::symlink_metadata(&a.0).unwrap().st_flags() & UF_COMPRESSED, 0);
    }
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn auto_policy_picks_codec_by_size() {
    let root = tmp_root("auto");
    fs::write(root.join("big.txt"), text(2 << 20, 3)).unwrap(); // >= 1 MiB -> LZBITMAP
    fs::write(root.join("mid.txt"), text(600_000, 4)).unwrap(); // < 1 MiB -> LZFSE, resource fork
    fs::write(root.join("tiny.txt"), text(2500, 5)).unwrap(); // < 1 MiB -> LZFSE, inline
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let rep = optimize(&root, &opts(DcCodec::Auto), &pool, &|_| {}).unwrap();
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.compressed_files, 3, "{rep:?}");
    assert_eq!(rep.codec_files.get("lzbitmap"), Some(&1), "{rep:?}");
    assert_eq!(rep.codec_files.get("lzfse"), Some(&2), "{rep:?}");
    assert_eq!(decmpfs_type(&root.join("big.txt")), Some(14));
    assert_eq!(decmpfs_type(&root.join("mid.txt")), Some(12));
    assert_eq!(decmpfs_type(&root.join("tiny.txt")), Some(11));
    for (name, seed, len) in [("big.txt", 3, 2 << 20), ("mid.txt", 4, 600_000), ("tiny.txt", 5, 2500)] {
        assert!(fs::read(root.join(name)).unwrap() == text(len, seed), "content of {name}");
    }
    // Explicit codecs still work and win over the size policy.
    let root2 = tmp_root("auto2");
    fs::write(root2.join("big.txt"), text(2 << 20, 3)).unwrap();
    fs::write(root2.join("tiny.txt"), text(2500, 5)).unwrap();
    optimize(&root2, &opts(DcCodec::Lzbitmap), &pool, &|_| {}).unwrap();
    assert_eq!(decmpfs_type(&root2.join("big.txt")), Some(14));
    assert_eq!(decmpfs_type(&root2.join("tiny.txt")), Some(13));
    fs::remove_dir_all(&root).unwrap();
    fs::remove_dir_all(&root2).unwrap();
}

#[test]
fn min_age_leaves_fresh_files_alone() {
    let root = tmp_root("minage");
    fs::write(root.join("a.txt"), text(500_000, 1)).unwrap();
    fs::write(root.join("b.txt"), text(500_000, 1)).unwrap(); // duplicate of a
    fs::write(root.join("c.txt"), text(50_000, 2)).unwrap();
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let opt = Options { min_age: Duration::from_secs(600), ..opts(DcCodec::Auto) };
    let rep = optimize(&root, &opt, &pool, &|_| {}).unwrap();
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!((rep.compressed_files, rep.dup_files), (0, 0), "{rep:?}");
    assert_eq!(rep.skipped.get("modified less than --min-age ago"), Some(&3), "{rep:?}");
    for f in ["a.txt", "b.txt", "c.txt"] {
        assert_eq!(fs::symlink_metadata(root.join(f)).unwrap().st_flags() & UF_COMPRESSED, 0, "{f} must be untouched");
    }
    // Same tree, no age limit: everything is processed.
    let rep = optimize(&root, &opts(DcCodec::Auto), &pool, &|_| {}).unwrap();
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!((rep.compressed_files, rep.dup_files), (2, 1), "{rep:?}");
    // A rerun must not report already-compressed files as "too young" (their ctime is fresh).
    let rep = optimize(&root, &Options { min_age: Duration::from_secs(600), apply: false, ..opts(DcCodec::Auto) }, &pool, &|_| {}).unwrap();
    assert_eq!(rep.skipped.get("modified less than --min-age ago"), None, "{rep:?}");
    assert_eq!(rep.compressed_files, 0, "{rep:?}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn exclude_globs_skip_files_and_prune_dirs() {
    let root = tmp_root("exclude");
    fs::create_dir_all(root.join("Library/Caches/sub")).unwrap();
    fs::write(root.join("keep.txt"), text(300_000, 1)).unwrap();
    fs::write(root.join("db.sqlite"), text(300_000, 2)).unwrap();
    fs::write(root.join("db.sqlite-wal"), text(300_000, 3)).unwrap();
    fs::write(root.join("Library/Caches/a.txt"), text(300_000, 4)).unwrap();
    fs::write(root.join("Library/Caches/sub/b.txt"), text(300_000, 5)).unwrap();
    fs::write(root.join("Library/other.txt"), text(300_000, 6)).unwrap();
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let compressed = |p: &str| fs::symlink_metadata(root.join(p)).unwrap().st_flags() & UF_COMPRESSED != 0;

    // Dry run with path-style globs: files under Caches match individually.
    let opt = Options { apply: false, exclude: vec!["*.sqlite*".into(), "*/Caches/*".into()], ..opts(DcCodec::Auto) };
    let rep = optimize(&root, &opt, &pool, &|_| {}).unwrap();
    assert_eq!(rep.files, 2, "only keep.txt and Library/other.txt are scanned: {rep:?}");
    assert_eq!(rep.skipped.get("excluded by --exclude (files + pruned dirs)"), Some(&4), "{rep:?}");
    // A bare name prunes the directory (counted once) and never descends into it.
    let opt = Options { exclude: vec!["*.sqlite*".into(), "Caches".into()], ..opts(DcCodec::Auto) };
    let rep = optimize(&root, &opt, &pool, &|_| {}).unwrap();
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.skipped.get("excluded by --exclude (files + pruned dirs)"), Some(&3), "{rep:?}");
    assert_eq!(rep.compressed_files, 2, "{rep:?}");
    assert!(compressed("keep.txt") && compressed("Library/other.txt"));
    for p in ["db.sqlite", "db.sqlite-wal", "Library/Caches/a.txt", "Library/Caches/sub/b.txt"] {
        assert!(!compressed(p), "{p} must be excluded");
    }
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn second_run_does_not_repropose_clones() {
    let root = tmp_root("reclone");
    let body = text(500_000, 7);
    fs::write(root.join("a.txt"), &body).unwrap();
    fs::write(root.join("b.txt"), &body).unwrap();
    fs::write(root.join("c.txt"), &body).unwrap();
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let rep = optimize(&root, &opts(DcCodec::Auto), &pool, &|_| {}).unwrap();
    assert_eq!((rep.compressed_files, rep.dup_files, rep.errors.len()), (1, 2, 0), "{rep:?}");
    // Dry run right after: the two clones share every block with their source (APFS
    // EF_SHARES_ALL_BLOCKS, same clone id) and are not proposed again.
    let dry = optimize(&root, &Options { apply: false, ..opts(DcCodec::Auto) }, &pool, &|_| {}).unwrap();
    assert_eq!((dry.compressed_files, dry.dup_files, dry.already_shared), (0, 0, 2), "{dry:?}");
    assert_eq!(dry.skipped.get(kraken_core::apfs::SKIP_SHARED), Some(&2));
    // A clone that was written to (copy-on-write, now decompressed) is a real duplicate again.
    let mut f = fs::OpenOptions::new().write(true).open(root.join("c.txt")).unwrap();
    std::io::Write::write_all(&mut f, &body[..10]).unwrap(); // same bytes, but the write un-shares
    drop(f);
    assert_eq!(fs::symlink_metadata(root.join("c.txt")).unwrap().st_flags() & UF_COMPRESSED, 0);
    let dry = optimize(&root, &Options { apply: false, ..opts(DcCodec::Auto) }, &pool, &|_| {}).unwrap();
    assert_eq!((dry.dup_files, dry.already_shared), (1, 1), "{dry:?}");
    let rep = optimize(&root, &opts(DcCodec::Auto), &pool, &|_| {}).unwrap();
    assert_eq!((rep.dup_files, rep.errors.len()), (1, 0), "{rep:?}");
    assert!(fs::read(root.join("c.txt")).unwrap() == body);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn files_open_in_another_process_are_skipped() {
    let root = tmp_root("open");
    fs::write(root.join("reading.txt"), text(300_000, 1)).unwrap();
    fs::write(root.join("writing.txt"), text(300_000, 2)).unwrap();
    fs::write(root.join("free.txt"), text(300_000, 3)).unwrap();
    // A child process holds one file open for reading (stdin) and one for appending (stdout).
    let mut child = std::process::Command::new("/bin/sleep").arg("60")
        .stdin(fs::File::open(root.join("reading.txt")).unwrap())
        .stdout(fs::OpenOptions::new().append(true).open(root.join("writing.txt")).unwrap())
        .spawn().unwrap();
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let opt = Options { skip_open: true, ..opts(DcCodec::Auto) };
    let rep = optimize(&root, &opt, &pool, &|_| {}).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.skipped.get("open by another process"), Some(&1), "{rep:?}");
    assert_eq!(rep.skipped.get("open for writing by another process"), Some(&1), "{rep:?}");
    assert_eq!(rep.compressed_files, 1, "{rep:?}");
    let compressed = |p: &str| fs::symlink_metadata(root.join(p)).unwrap().st_flags() & UF_COMPRESSED != 0;
    assert!(compressed("free.txt") && !compressed("reading.txt") && !compressed("writing.txt"));
    // Once closed, the census no longer lists them.
    let rep = optimize(&root, &opt, &pool, &|_| {}).unwrap();
    assert_eq!(rep.compressed_files, 2, "{rep:?}");
    fs::remove_dir_all(&root).unwrap();
}
