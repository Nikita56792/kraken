//! Moving onto the disk and linking back: verified copies that keep links, modes and extended
//! attributes; resumable; refuses trees in use or not removable; splits what does not fit in the
//! free space; stops cleanly. (A plain directory stands in for the mounted disk.)

use kraken_core::relocate::{destination, is_forceable, relocate_opts, relocate_with, RESERVE, STOP};
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Mutex;

/// STOP is process-wide: the tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-relocate-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::create_dir_all(d.join("disk")).unwrap();
    d.canonicalize().unwrap()
}

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect()
}

fn plenty() -> u64 {
    u64::MAX / 2
}

fn set_xattr(p: &Path, name: &str, value: &[u8]) {
    let (cp, cn) = (std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap(), std::ffi::CString::new(name).unwrap());
    assert_eq!(unsafe { libc::setxattr(cp.as_ptr(), cn.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) }, 0);
}

fn get_xattr(p: &Path, name: &str) -> Vec<u8> {
    let (cp, cn) = (std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap(), std::ffi::CString::new(name).unwrap());
    let mut buf = vec![0u8; 256];
    let n = unsafe { libc::getxattr(cp.as_ptr(), cn.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, 0) };
    buf.truncate(n.max(0) as usize);
    buf
}

/// Project/{a.bin (xattr), run.sh (0755), link.txt -> sub/deep/t1.txt, empty/, sub/deep/t1.txt}
fn project(root: &Path) -> PathBuf {
    let p = root.join("src/Project");
    std::fs::create_dir_all(p.join("sub/deep")).unwrap();
    std::fs::create_dir_all(p.join("empty")).unwrap();
    std::fs::write(p.join("sub/deep/t1.txt"), b"hello").unwrap();
    std::fs::write(p.join("a.bin"), noise(300_000, 3)).unwrap();
    set_xattr(&p.join("a.bin"), "com.kraken.test", b"kept");
    std::fs::write(p.join("run.sh"), b"#!/bin/sh\necho ok\n").unwrap();
    std::fs::set_permissions(p.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("sub/deep/t1.txt", p.join("link.txt")).unwrap();
    p
}

fn is_link(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
}

#[test]
fn moves_verified_and_links_back() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("move");
    let src = project(&root);
    let ev = RefCell::new(vec![]);
    let dst = relocate_with(&src, &root.join("disk"), &plenty, &|v| ev.borrow_mut().push(v)).unwrap();
    assert_eq!(dst, destination(&src, &root.join("disk")));
    assert!(is_link(&src) && std::fs::read_link(&src).unwrap() == dst);
    // everything reachable through the old path, as it was
    assert_eq!(std::fs::read(src.join("sub/deep/t1.txt")).unwrap(), b"hello");
    assert_eq!(std::fs::read(src.join("a.bin")).unwrap(), noise(300_000, 3));
    assert_eq!(std::fs::read_link(dst.join("link.txt")).unwrap(), Path::new("sub/deep/t1.txt"));
    assert_eq!(std::fs::read(src.join("link.txt")).unwrap(), b"hello");
    assert_eq!(std::fs::metadata(dst.join("run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(get_xattr(&dst.join("a.bin"), "com.kraken.test"), b"kept");
    assert!(dst.join("empty").is_dir());
    assert!(!root.join("src/.Project.kraken-moving").exists());
    let ev = ev.into_inner();
    let done = ev.last().unwrap();
    assert_eq!(done["event"], "done");
    assert_eq!(done["files"], 3);
    assert_eq!(done["bytes"], 300_000 + 5 + 18);
    assert_eq!(ev.iter().filter(|v| v["event"] == "unit").count(), 5);
    // a second move of the same item is refused; the link stays
    let e = relocate_with(&src, &root.join("disk"), &plenty, &|_| {}).unwrap_err();
    assert!(format!("{e:#}").contains("already a link"), "{e:#}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn resumes_an_interrupted_move() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("resume");
    let src = project(&root);
    let dst = destination(&src, &root.join("disk"));
    // interrupted after the first child: a.bin already copied and linked
    std::fs::create_dir_all(&dst).unwrap();
    std::process::Command::new("/usr/bin/ditto").arg(src.join("a.bin")).arg(dst.join("a.bin")).status().unwrap();
    std::fs::remove_file(src.join("a.bin")).unwrap();
    std::os::unix::fs::symlink(dst.join("a.bin"), src.join("a.bin")).unwrap();
    let ev = RefCell::new(vec![]);
    relocate_with(&src, &root.join("disk"), &plenty, &|v| ev.borrow_mut().push(v)).unwrap();
    let ev = ev.into_inner();
    assert_eq!(ev.iter().filter(|v| v["event"] == "unit").count(), 4, "a.bin is not moved twice");
    assert_eq!(ev.last().unwrap()["bytes"], 5 + 18);
    assert_eq!(std::fs::read(src.join("a.bin")).unwrap(), noise(300_000, 3));

    // interrupted between renaming the folder of links aside and linking its old name
    let old = root.join("src/.Project.kraken-moving");
    std::fs::remove_file(&src).unwrap();
    std::fs::create_dir(&old).unwrap();
    for n in ["a.bin", "run.sh", "sub"] {
        std::os::unix::fs::symlink(dst.join(n), old.join(n)).unwrap();
    }
    relocate_with(&src, &root.join("disk"), &plenty, &|_| {}).unwrap();
    assert!(is_link(&src) && !old.exists());
    assert_eq!(std::fs::read(src.join("sub/deep/t1.txt")).unwrap(), b"hello");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn refuses_trees_in_use_or_not_removable() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("busy");
    let src = project(&root);
    let dst = destination(&src, &root.join("disk"));
    let mut sleeper = std::process::Command::new("/bin/sleep").arg("30").current_dir(src.join("sub")).spawn().unwrap();
    let e = relocate_with(&src, &root.join("disk"), &plenty, &|_| {}).unwrap_err();
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    assert!(format!("{e:#}").contains("in use") && format!("{e:#}").contains("sleep"), "{e:#}");
    assert!(is_forceable(&e), "Move Anyway is offered");
    assert!(!is_link(&src) && !is_link(&src.join("a.bin")) && !dst.exists());

    // Another user's folder inside (here: pretended): refused before anything is copied, Move
    // Anyway offered.
    unsafe { std::env::set_var("KRAKEN_RELOCATE_TEST_FOREIGN", src.join("sub/deep")) };
    let e = relocate_with(&src, &root.join("disk"), &plenty, &|_| {}).unwrap_err();
    unsafe { std::env::remove_var("KRAKEN_RELOCATE_TEST_FOREIGN") };
    assert!(format!("{e:#}").contains("Move Anyway") && format!("{e:#}").contains("sub/deep"), "{e:#}");
    assert!(is_forceable(&e));
    assert_eq!(kraken_core::relocate::needs_admin(&e), vec![src.join("sub/deep")], "an administrator can hand it over");
    assert!(!is_link(&src.join("a.bin")) && !dst.exists(), "nothing moved before the check");
    // The folder holding the item is another user's: not even a forced move can.
    unsafe { std::env::set_var("KRAKEN_RELOCATE_TEST_FOREIGN", src.parent().unwrap()) };
    let e = relocate_opts(&src, &root.join("disk"), &plenty, true, false, &|_| {}).unwrap_err();
    unsafe { std::env::remove_var("KRAKEN_RELOCATE_TEST_FOREIGN") };
    assert!(!is_forceable(&e) && format!("{e:#}").contains("administrator"), "{e:#}");
    assert!(!dst.exists());
    std::fs::remove_dir_all(&root).unwrap();
}

fn mode(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
}

/// Read-only folders and files of the user's own (an archived export) move without asking:
/// the copy keeps every mode, the originals are removed, a link is left; a read-only folder that
/// holds the item keeps its mode too.
#[test]
fn moves_read_only_trees_of_ours_and_keeps_their_modes() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("readonly");
    let src = project(&root);
    for f in ["a.bin", "run.sh", "sub/deep/t1.txt"] {
        let m = mode(&src.join(f)) & 0o555;
        std::fs::set_permissions(src.join(f), std::fs::Permissions::from_mode(m)).unwrap();
    }
    for d in ["sub/deep", "sub", "empty", ""] {
        std::fs::set_permissions(src.join(d), std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    let holder = root.join("src");
    std::fs::set_permissions(&holder, std::fs::Permissions::from_mode(0o555)).unwrap();
    let r = relocate_with(&src, &root.join("disk"), &plenty, &|_| {});
    std::fs::set_permissions(&holder, std::fs::Permissions::from_mode(0o755)).ok();
    let dst = r.unwrap();
    assert!(is_link(&src), "a link is left in place");
    assert_eq!(std::fs::read(src.join("sub/deep/t1.txt")).unwrap(), b"hello");
    for (p, m) in [("", 0o555), ("sub", 0o555), ("sub/deep", 0o555), ("empty", 0o555), ("run.sh", 0o555), ("a.bin", 0o444), ("sub/deep/t1.txt", 0o444)] {
        assert_eq!(mode(&dst.join(p)), m, "mode of {p:?} in the copy");
    }
    assert_eq!(get_xattr(&dst.join("a.bin"), "com.kraken.test"), b"kept");
    let _ = std::process::Command::new("/bin/chmod").arg("-R").arg("u+w").arg(&root).status();
    std::fs::remove_dir_all(&root).unwrap();
}

/// "Move Anyway" over items that cannot be removed (another user's folder, here pretended) and
/// Finder-locked ones: the locked items are unlocked and moved, the other user's folder stays in
/// place, and its folders stay real folders holding links to everything that moved.
#[test]
fn force_moves_everything_else_and_leaves_what_it_cannot_remove() {
    use std::os::macos::fs::MetadataExt;
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("forcekeep");
    let src = project(&root);
    std::fs::create_dir_all(src.join("sub/root-made/inner")).unwrap();
    std::fs::write(src.join("sub/root-made/inner/x"), b"theirs").unwrap();
    std::fs::write(src.join("locked.txt"), b"locked").unwrap();
    let c = std::ffi::CString::new(src.join("locked.txt").as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::chflags(c.as_ptr(), libc::UF_IMMUTABLE) }, 0);
    unsafe { std::env::set_var("KRAKEN_RELOCATE_TEST_FOREIGN", src.join("sub/root-made")) };
    let e = relocate_with(&src, &root.join("disk"), &plenty, &|_| {}).unwrap_err();
    assert!(is_forceable(&e) && format!("{e:#}").contains("locked"), "{e:#}");
    assert_eq!(kraken_core::relocate::needs_admin(&e), vec![src.join("sub/root-made")]);
    let events = RefCell::new(vec![]);
    let r = relocate_opts(&src, &root.join("disk"), &plenty, true, false, &|v| events.borrow_mut().push(v));
    unsafe { std::env::remove_var("KRAKEN_RELOCATE_TEST_FOREIGN") };
    let dst = r.unwrap();
    // What stays: the other user's folder, as it was; its holders are real folders.
    assert!(!is_link(&src) && !is_link(&src.join("sub")), "folders holding what stays are real folders");
    assert_eq!(std::fs::read(src.join("sub/root-made/inner/x")).unwrap(), b"theirs");
    assert!(!dst.join("sub/root-made").exists(), "not copied");
    // Everything else moved and is reached through links.
    for f in ["a.bin", "run.sh", "empty", "sub/deep", "locked.txt"] {
        assert!(is_link(&src.join(f)), "{f} is a link");
    }
    assert!(is_link(&src.join("link.txt")) || std::fs::read_link(src.join("link.txt")).is_ok());
    assert_eq!(std::fs::read(src.join("sub/deep/t1.txt")).unwrap(), b"hello");
    assert_eq!(std::fs::read(src.join("locked.txt")).unwrap(), b"locked");
    assert_ne!(std::fs::symlink_metadata(dst.join("locked.txt")).unwrap().st_flags() & libc::UF_IMMUTABLE, 0, "the copy stays locked");
    let done = events.borrow().iter().find(|e| e["event"] == "done").cloned().unwrap();
    assert_eq!(done["left"].as_array().unwrap().len(), 1, "{done}");
    assert!(done["left"][0].as_str().unwrap().ends_with("sub/root-made"), "{done}");
    // Running it again changes nothing and fails nothing (resume over links).
    unsafe { std::env::set_var("KRAKEN_RELOCATE_TEST_FOREIGN", src.join("sub/root-made")) };
    let again = relocate_opts(&src, &root.join("disk"), &plenty, true, false, &|_| {});
    unsafe { std::env::remove_var("KRAKEN_RELOCATE_TEST_FOREIGN") };
    again.unwrap();
    let cc = std::ffi::CString::new(dst.join("locked.txt").as_os_str().as_encoded_bytes()).unwrap();
    unsafe { libc::chflags(cc.as_ptr(), 0) };
    std::fs::remove_dir_all(&root).unwrap();
}

/// "Move Anyway" (`kraken move --force`): a tree a program has open (its cwd, an open file) is
/// moved all the same — copied, verified, replaced by a link; the program keeps its old copy.
#[test]
fn force_moves_a_tree_in_use() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("force");
    let src = project(&root);
    let before = std::fs::read(src.join("sub/deep/t1.txt")).unwrap();
    let mut sleeper = std::process::Command::new("/bin/sleep").arg("30").current_dir(src.join("sub")).spawn().unwrap();
    let held = std::fs::File::open(src.join("a.bin")).unwrap();
    let events = RefCell::new(vec![]);
    let r = relocate_opts(&src, &root.join("disk"), &plenty, true, false, &|v| events.borrow_mut().push(v));
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    drop(held);
    let dst = r.unwrap();
    assert!(events.borrow().iter().any(|e| e["event"] == "busy_ignored"), "the override is reported");
    assert!(is_link(&src), "a link is left in place");
    assert_eq!(std::fs::read(src.join("sub/deep/t1.txt")).unwrap(), before, "read through the link");
    assert_eq!(std::fs::read(dst.join("sub/deep/t1.txt")).unwrap(), before);
    std::fs::remove_dir_all(&root).unwrap();
}

/// Items of another drive (Free Up Space on an external SSD): copied, verified, deleted — no link
/// is left (the drive may travel to another Mac); an interrupted move continues with the rest.
#[test]
fn moves_without_links_from_another_drive() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("nolink");
    let src = project(&root);
    let want = std::fs::read(src.join("sub/deep/t1.txt")).unwrap();
    let dst = relocate_opts(&src, &root.join("disk"), &plenty, false, true, &|_| {}).unwrap();
    assert!(std::fs::symlink_metadata(&src).is_err(), "nothing is left in its place");
    assert_eq!(std::fs::read(dst.join("sub/deep/t1.txt")).unwrap(), want);
    // A single file, too.
    std::fs::write(root.join("big.iso"), vec![7u8; 300_000]).unwrap();
    let d = relocate_opts(&root.join("big.iso"), &root.join("disk"), &plenty, false, true, &|_| {}).unwrap();
    assert!(std::fs::symlink_metadata(root.join("big.iso")).is_err());
    assert_eq!(std::fs::read(d).unwrap(), vec![7u8; 300_000]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn splits_what_does_not_fit_and_refuses_a_file_that_cannot() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("space");
    let big = root.join("src/Big");
    std::fs::create_dir_all(big.join("part1")).unwrap();
    for k in 0..3 {
        std::fs::write(big.join(format!("part1/f{k}")), noise(1 << 20, 10 + k)).unwrap();
    }
    std::fs::write(big.join("part2"), noise(1 << 20, 20)).unwrap();
    // room for 2.5 MiB at a time: Big (4 MiB) and part1 (3 MiB) are moved piece by piece
    let free = || RESERVE + (5 << 19);
    let ev = RefCell::new(vec![]);
    let dst = relocate_with(&big, &root.join("disk"), &free, &|v| ev.borrow_mut().push(v)).unwrap();
    let units: Vec<String> = ev.borrow().iter().filter(|v| v["event"] == "unit").map(|v| v["unit"].as_str().unwrap().to_string()).collect();
    assert_eq!(units, vec!["part1/f0", "part1/f1", "part1/f2", "part2"]);
    assert!(is_link(&big) && !is_link(&dst.join("part1")) && dst.join("part1").is_dir());
    assert_eq!(std::fs::read(big.join("part1/f2")).unwrap(), noise(1 << 20, 12));
    assert!(!root.join("src/Big/.part1.kraken-moving").exists() && !root.join("src/.Big.kraken-moving").exists());
    assert_eq!(ev.borrow().last().unwrap()["bytes"], 4 << 20);

    let file = root.join("src/image.raw");
    std::fs::write(&file, noise(4 << 20, 30)).unwrap();
    let e = relocate_with(&file, &root.join("disk"), &free, &|_| {}).unwrap_err();
    assert!(format!("{e:#}").contains("not enough free space"), "{e:#}");
    assert!(!is_link(&file) && !destination(&file, &root.join("disk")).exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn stops_cleanly_and_continues() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("stop");
    let src = project(&root);
    let dst = destination(&src, &root.join("disk"));
    // stop requested while the first part copies: that copy is removed, the original kept
    let e = relocate_with(&src, &root.join("disk"), &plenty, &|v| {
        if v["event"] == "copying" {
            STOP.store(true, Ordering::Relaxed);
        }
    })
    .unwrap_err();
    STOP.store(false, Ordering::Relaxed);
    assert!(format!("{e:#}").contains("stopped"), "{e:#}");
    assert!(!is_link(&src) && !is_link(&src.join("a.bin")));
    assert_eq!(std::fs::read_dir(&dst).map(|d| d.count()).unwrap_or(0), 0, "no partial copy left");

    // stop between parts: the moved part stays linked, the next run continues
    let first = RefCell::new(true);
    let e = relocate_with(&src, &root.join("disk"), &plenty, &|v| {
        if v["event"] == "unit" && first.replace(false) {
            STOP.store(true, Ordering::Relaxed);
        }
    })
    .unwrap_err();
    STOP.store(false, Ordering::Relaxed);
    assert!(format!("{e:#}").contains("stopped"), "{e:#}");
    assert!(is_link(&src.join("a.bin")) && !is_link(&src.join("sub")));
    relocate_with(&src, &root.join("disk"), &plenty, &|_| {}).unwrap();
    assert!(is_link(&src));
    assert_eq!(std::fs::read(src.join("a.bin")).unwrap(), noise(300_000, 3));
    std::fs::remove_dir_all(&root).unwrap();
}
