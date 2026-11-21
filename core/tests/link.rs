//! `kraken link` (Finder ▸ Services ▸ "Kraken: Create Link"): names, absolute targets that
//! survive moving the link, programs and scripts seeing the original, no overwrites.

use kraken_core::link::{create, link_name};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn tmp(tag: &str) -> Tmp {
    let d = std::env::temp_dir().join(format!("kraken-link-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Tmp(d.canonicalize().unwrap())
}

#[test]
fn names_keep_real_extensions_and_package_extensions_only() {
    assert_eq!(link_name("report.pdf", false, false, 1), "report link.pdf");
    assert_eq!(link_name("report.pdf", false, false, 3), "report link 3.pdf");
    assert_eq!(link_name("Foo.app", true, false, 1), "Foo link.app");
    assert_eq!(link_name("Foo.APP", true, false, 2), "Foo link 2.APP");
    assert_eq!(link_name("archive.tar.gz", false, false, 1), "archive.tar link.gz");
    assert_eq!(link_name("run.sh", false, false, 1), "run link.sh");
    // not extensions: numbers, dot files, folders that are not packages, long or odd suffixes
    assert_eq!(link_name("Version 1.2.3", false, false, 1), "Version 1.2.3 link");
    assert_eq!(link_name(".bashrc", false, false, 1), ".bashrc link");
    assert_eq!(link_name("photos.old", true, false, 1), "photos.old link");
    assert_eq!(link_name("v1.2", true, false, 1), "v1.2 link");
    assert_eq!(link_name("Makefile", false, false, 1), "Makefile link");
    assert_eq!(link_name("a.b c", false, false, 1), "a.b c link");
    assert_eq!(link_name("x.verylongextension", false, false, 1), "x.verylongextension link");
    assert_eq!(link_name("trailing.", false, false, 1), "trailing. link");
    assert_eq!(link_name("two..dots", false, false, 1), "two..dots link");
    assert_eq!(link_name("Проект.key", true, false, 1), "Проект link.key");
    // elsewhere: the original name, then numbered
    assert_eq!(link_name("Foo.app", true, true, 1), "Foo.app");
    assert_eq!(link_name("Foo.app", true, true, 2), "Foo 2.app");
    assert_eq!(link_name("data", true, true, 2), "data 2");
}

#[test]
fn a_link_next_to_the_item_is_absolute_survives_a_move_and_is_the_original_for_programs() {
    let t = tmp("basic");
    let disk = t.0.join("Kraken Disk/tools");
    std::fs::create_dir_all(&disk).unwrap();
    // a script and a folder with a file
    let script = disk.join("hello.sh");
    std::fs::write(&script, "#!/bin/sh\necho \"hi from $(basename \"$0\")\"\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let folder = disk.join("Project v1.2");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("data.txt"), b"payload").unwrap();

    let m = create(&script, None).unwrap();
    assert_eq!(m.link, disk.join("hello link.sh"));
    assert_eq!(m.target, script);
    assert_eq!(std::fs::read_link(&m.link).unwrap(), script, "absolute target");
    let f = create(&folder, None).unwrap();
    assert_eq!(f.link, disk.join("Project v1.2 link"));

    // moved elsewhere (another folder, renamed): still the original for exec, read, chdir, stat
    let away = t.0.join("elsewhere/deeper");
    std::fs::create_dir_all(&away).unwrap();
    let moved = away.join("hello.sh");
    std::fs::rename(&m.link, &moved).unwrap();
    let out = Command::new(&moved).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi from hello.sh");
    let fm = away.join("Project");
    std::fs::rename(&f.link, &fm).unwrap();
    assert_eq!(std::fs::read(fm.join("data.txt")).unwrap(), b"payload");
    let out = Command::new("/bin/sh").arg("-c").arg("cd \"$1\" && cat data.txt").arg("sh").arg(&fm).output().unwrap();
    assert_eq!(out.stdout, b"payload");
    assert!(std::fs::metadata(&fm).unwrap().is_dir());
    // writing through the link writes the original
    std::fs::write(fm.join("new.txt"), b"x").unwrap();
    assert!(folder.join("new.txt").exists());
    // `cp -R` of the link keeps it a link (it can be copied around too; `ditto` would copy contents)
    let copied = t.0.join("copied");
    assert!(Command::new("/bin/cp").arg("-R").arg(&fm).arg(&copied).status().unwrap().success());
    assert_eq!(std::fs::read_link(&copied).unwrap(), folder);
    // deleting the link leaves the original alone
    std::fs::remove_file(&fm).unwrap();
    assert_eq!(std::fs::read(folder.join("data.txt")).unwrap(), b"payload");
}

#[test]
fn taken_names_are_skipped_never_overwritten() {
    let t = tmp("taken");
    let item = t.0.join("report.pdf");
    std::fs::write(&item, b"pdf").unwrap();
    std::fs::write(t.0.join("report link.pdf"), b"someone else's file").unwrap();
    let a = create(&item, None).unwrap();
    let b = create(&item, None).unwrap();
    assert_eq!(a.link, t.0.join("report link 2.pdf"));
    assert_eq!(b.link, t.0.join("report link 3.pdf"));
    assert_eq!(std::fs::read(t.0.join("report link.pdf")).unwrap(), b"someone else's file");
}

#[test]
fn links_in_another_folder_take_the_original_name() {
    let t = tmp("in");
    let app = t.0.join("disk/Foo.app/Contents");
    std::fs::create_dir_all(&app).unwrap();
    let apps = t.0.join("Applications");
    std::fs::create_dir_all(&apps).unwrap();
    let a = create(&t.0.join("disk/Foo.app"), Some(&apps)).unwrap();
    assert_eq!(a.link, apps.join("Foo.app"));
    let b = create(&t.0.join("disk/Foo.app"), Some(&apps)).unwrap();
    assert_eq!(b.link, apps.join("Foo 2.app"));
    // --in the item's own folder: never the item itself
    let c = create(&t.0.join("disk/Foo.app"), Some(&t.0.join("disk"))).unwrap();
    assert_eq!(c.link, t.0.join("disk/Foo 2.app"));
    assert!(std::fs::symlink_metadata(t.0.join("disk/Foo.app")).unwrap().is_dir());
    assert!(create(&t.0.join("disk/Foo.app"), Some(&t.0.join("missing"))).is_err());
}

#[test]
fn relative_paths_become_absolute_and_symlinks_are_linked_as_chosen() {
    let t = tmp("rel");
    std::fs::create_dir_all(t.0.join("a")).unwrap();
    std::fs::write(t.0.join("a/v2.txt"), b"two").unwrap();
    std::os::unix::fs::symlink("v2.txt", t.0.join("a/current.txt")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_kraken")).current_dir(t.0.join("a")).args(["link", "current.txt"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let l = t.0.join("a/current link.txt");
    assert_eq!(std::fs::read_link(&l).unwrap(), t.0.join("a/current.txt"));
    assert_eq!(std::fs::read(&l).unwrap(), b"two");
}

#[test]
fn cli_json_reports_links_and_errors_and_fails_on_any_error() {
    let t = tmp("cli");
    let f = t.0.join("x.bin");
    std::fs::write(&f, b"1").unwrap();
    let missing = t.0.join("nope.bin");
    let out = Command::new(env!("CARGO_BIN_EXE_kraken")).args(["link", "--json"]).arg(&f).arg(&missing).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["links"][0]["link"].as_str().unwrap(), t.0.join("x link.bin").to_str().unwrap());
    assert_eq!(v["links"][0]["target"].as_str().unwrap(), f.to_str().unwrap());
    assert_eq!(v["errors"][0]["path"].as_str().unwrap(), missing.to_str().unwrap());
    assert!(!Path::new(&t.0.join("nope link.bin")).exists());
    let out = Command::new(env!("CARGO_BIN_EXE_kraken")).args(["link", "/"]).output().unwrap();
    assert!(!out.status.success());
}

#[test]
fn a_link_made_from_a_link_points_at_the_original() {
    let t = tmp("chain");
    let disk = t.0.join("disk");
    std::fs::create_dir_all(disk.join("Foo.app/Contents")).unwrap();
    std::fs::write(disk.join("Foo.app/Contents/Info.plist"), b"x").unwrap();
    let first = create(&disk.join("Foo.app"), None).unwrap();
    let second = create(&first.link, None).unwrap();
    assert_eq!(second.link, disk.join("Foo link link.app"));
    assert_eq!(std::fs::read_link(&second.link).unwrap(), disk.join("Foo.app"), "follows the absolute link");
    // moving the first link away does not break the second
    std::fs::create_dir_all(t.0.join("Apps")).unwrap();
    std::fs::rename(&first.link, t.0.join("Apps/Foo.app")).unwrap();
    assert_eq!(std::fs::read(second.link.join("Contents/Info.plist")).unwrap(), b"x");
    // a dangling absolute link is linked as chosen (nothing to follow)
    std::os::unix::fs::symlink(t.0.join("gone"), disk.join("dangling")).unwrap();
    let d = create(&disk.join("dangling"), None).unwrap();
    assert_eq!(std::fs::read_link(&d.link).unwrap(), disk.join("dangling"));
}

#[test]
fn long_names_are_shortened_to_fit_and_dotdot_is_resolved() {
    let t = tmp("long");
    let long = format!("{}.txt", "я".repeat(125)); // 250 + 4 bytes: fits, " link" would not
    std::fs::write(t.0.join(&long), b"1").unwrap();
    let m = create(&t.0.join(&long), None).unwrap();
    let name = m.link.file_name().unwrap().to_str().unwrap().to_string();
    assert!(name.len() <= 255 && name.ends_with(" link.txt"), "{} bytes: {name}", name.len());
    assert_eq!(std::fs::read(&m.link).unwrap(), b"1");
    std::fs::create_dir_all(t.0.join("a/b")).unwrap();
    std::fs::write(t.0.join("a/f.txt"), b"f").unwrap();
    let m = create(&t.0.join("a/b/../f.txt"), None).unwrap();
    assert_eq!(m.target, t.0.join("a/f.txt"));
    assert_eq!(m.link, t.0.join("a/f link.txt"));
}
