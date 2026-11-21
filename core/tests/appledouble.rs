//! AppleDouble absorption: `._name` files made by macOS itself — copyfile's writer (`ditto` +
//! `unzip`) and the kernel's (a FAT disk image: the same xnu code that keeps extended attributes
//! for the NFS client) — are absorbed into a store and every attribute is compared byte for byte
//! with what macOS reports for the original file.

use kraken_core::meta::ROOT_INO;
use kraken_core::profile::Profile;
use kraken_core::store::{parse_appledouble, CommitConfig, SealConfig, Store, XATTR_FINDERINFO, XATTR_RESOURCEFORK};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tmp(tag: &str) -> Tmp {
    let d = std::env::temp_dir().join(format!("kraken-ad-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    Tmp(d)
}

fn settings() -> kraken_core::profile::Settings {
    let mut s = Profile::Balanced.settings();
    s.cache_bytes = 16 << 20;
    s.threads = 2;
    s
}

type Attrs = BTreeMap<String, Vec<u8>>;

fn run(cmd: &str, args: &[&std::ffi::OsStr]) {
    let out = Command::new(cmd).args(args).output().unwrap();
    assert!(out.status.success(), "{cmd} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn xattr_w(path: &Path, name: &str, value: &[u8]) {
    let hex: String = value.iter().map(|b| format!("{b:02x}")).collect();
    run("/usr/bin/xattr", &["-wx".as_ref(), name.as_ref(), hex.as_ref(), path.as_os_str()]);
}

/// What macOS reports for `path`: `xattr` (names) and `xattr -px` (values).
fn macos_xattrs(path: &Path) -> Attrs {
    let out = Command::new("/usr/bin/xattr").arg("-s").arg(path).output().unwrap();
    assert!(out.status.success(), "xattr {}", path.display());
    let mut m = Attrs::new();
    for name in String::from_utf8(out.stdout).unwrap().lines().filter(|l| !l.is_empty()) {
        let v = Command::new("/usr/bin/xattr").args(["-s", "-px", name]).arg(path).output().unwrap();
        assert!(v.status.success(), "xattr -px {name} {}", path.display());
        m.insert(name.to_string(), unhex(&String::from_utf8(v.stdout).unwrap()));
    }
    m
}

fn unhex(s: &str) -> Vec<u8> {
    let digits: Vec<u8> = s.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
    digits.chunks(2).map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap()).collect()
}

fn store_xattrs(st: &Store, ino: u64) -> Attrs {
    st.xattrs(ino).unwrap().into_iter().collect()
}

fn put_file(st: &Store, dir: u64, name: &[u8], data: &[u8]) -> u64 {
    let (ino, _) = st.create_file(dir, name, 0o644, true).unwrap();
    st.write_at(ino, 0, data).unwrap();
    ino
}

/// An AppleDouble file in the kernel's layout (xnu vfs_xattr.c): Finder Info entry at 50 holding
/// the ATTR block, resource fork last (a 286-byte "empty" fork when `rsrc` is None).
fn build_ad(finder: &[u8; 32], attrs: &[(&str, &[u8])], rsrc: Option<&[u8]>) -> Vec<u8> {
    let mut entries = vec![];
    let mut p = 120usize;
    for (name, _) in attrs {
        p += (11 + name.len() + 1 + 3) & !3;
    }
    let mut data_at = p;
    for (name, value) in attrs {
        let mut e = vec![];
        e.extend_from_slice(&(data_at as u32).to_be_bytes());
        e.extend_from_slice(&(value.len() as u32).to_be_bytes());
        e.extend_from_slice(&0u16.to_be_bytes());
        e.push(name.len() as u8 + 1);
        e.extend_from_slice(name.as_bytes());
        e.push(0);
        e.resize((e.len() + 3) & !3, 0);
        entries.extend(e);
        data_at += value.len();
    }
    let total = data_at;
    let mut empty_fork = vec![0u8; 286];
    empty_fork[16..16 + 43].copy_from_slice(b"This resource fork intentionally left blank");
    let fork = rsrc.unwrap_or(&empty_fork);
    let mut b = vec![];
    b.extend_from_slice(&0x0005_1607u32.to_be_bytes());
    b.extend_from_slice(&0x0002_0000u32.to_be_bytes());
    b.extend_from_slice(b"Mac OS X        ");
    b.extend_from_slice(&2u16.to_be_bytes());
    for (id, off, len) in [(9u32, 50u32, (total - 50) as u32), (2, total as u32, fork.len() as u32)] {
        b.extend_from_slice(&id.to_be_bytes());
        b.extend_from_slice(&off.to_be_bytes());
        b.extend_from_slice(&len.to_be_bytes());
    }
    b.extend_from_slice(finder);
    b.extend_from_slice(&[0, 0]);
    b.extend_from_slice(b"ATTR");
    b.extend_from_slice(&0u32.to_be_bytes());
    b.extend_from_slice(&(total as u32).to_be_bytes());
    b.extend_from_slice(&(p as u32).to_be_bytes());
    b.extend_from_slice(&((total - p) as u32).to_be_bytes());
    b.extend_from_slice(&[0u8; 12]);
    b.extend_from_slice(&0u16.to_be_bytes());
    b.extend_from_slice(&(attrs.len() as u16).to_be_bytes());
    assert_eq!(b.len(), 120);
    b.extend(entries);
    for (_, value) in attrs {
        b.extend_from_slice(value);
    }
    b.extend_from_slice(fork);
    b
}

const TAG: [u8; 32] = *b"TEXTttxt\x01\x0c\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";

#[test]
fn parser_accepts_the_layout_and_rejects_damage() {
    let attrs: &[(&str, &[u8])] = &[("com.apple.quarantine", b"0081;66f5a1b2;Safari;"), ("org.x", b""), ("org.bin", &[0, 1, 2, 0, 255])];
    let ok = build_ad(&TAG, attrs, Some(b"fork bytes"));
    let got = parse_appledouble(&ok).unwrap();
    let want: Vec<(String, Vec<u8>)> = [(XATTR_FINDERINFO, &TAG[..])].into_iter().chain(attrs.iter().copied()).chain([(XATTR_RESOURCEFORK, &b"fork bytes"[..])])
        .map(|(k, v)| (k.to_string(), v.to_vec())).collect();
    assert_eq!(got, want);
    // Zero Finder Info and the kernel's "empty" fork are no attributes.
    assert_eq!(parse_appledouble(&build_ad(&[0; 32], &[], None)).unwrap(), vec![]);

    let bad = |f: &dyn Fn(&mut Vec<u8>)| {
        let mut b = ok.clone();
        f(&mut b);
        parse_appledouble(&b).is_err()
    };
    assert!(bad(&|b| b[3] = 0x08), "magic");
    assert!(bad(&|b| b[5] = 1), "version");
    assert!(bad(&|b| b.truncate(40)), "truncated entry table");
    assert!(bad(&|b| { let n = b.len(); b.truncate(n - 3) }), "resource fork beyond the end");
    assert!(bad(&|b| b[92..96].copy_from_slice(&0xffffu32.to_be_bytes())), "total size beyond the Finder Info entry");
    assert!(bad(&|b| b[120 + 10] = 200), "name length beyond total size");
    assert!(bad(&|b| b[120 + 11 + 20] = b'x'), "name not NUL-terminated");
    assert!(bad(&|b| b[120..124].copy_from_slice(&0xfff0u32.to_be_bytes())), "value outside");
    assert!(bad(&|b| b[120 + 11 + 5] = 0xff), "name not UTF-8");
    // An entry the macOS NFS client never writes (e.g. netatalk's id 11, AFP file info): a
    // foreign file, never absorbed.
    let mut foreign = ok.clone();
    foreign[26..30].copy_from_slice(&11u32.to_be_bytes());
    assert!(parse_appledouble(&foreign).unwrap_err().starts_with(kraken_core::store::FOREIGN_APPLEDOUBLE));
    let dup = build_ad(&TAG, &[("a.b", b"1"), ("a.b", b"2")], None);
    assert!(parse_appledouble(&dup).is_err(), "duplicate name");
    assert!(parse_appledouble(b"plain text, not AppleDouble").is_err());
}

/// `ditto -c -k --sequesterRsrc` packs the extended attributes into `__MACOSX/._name` (copyfile);
/// `/usr/bin/unzip` leaves them there. Placed next to their files — as the NFS client keeps them
/// — they are absorbed with every value intact.
#[test]
fn ditto_appledouble_files_are_absorbed_byte_for_byte() {
    let t = tmp("ditto");
    let orig = t.0.join("orig/pkg");
    fs::create_dir_all(orig.join("sub")).unwrap();
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let mut noise = |n: usize| -> Vec<u8> { (0..n).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect() };
    fs::write(orig.join("plain.txt"), b"hello\n").unwrap();
    xattr_w(&orig.join("plain.txt"), "com.apple.quarantine", b"0081;66f5a1b2;Safari;6D8B2C1E-0000-4000-8000-000000000001");
    xattr_w(&orig.join("plain.txt"), XATTR_FINDERINFO, &TAG);
    xattr_w(&orig.join("plain.txt"), "org.kraken.binary", &[0, 1, 2, 0, 0xff, 0]);
    xattr_w(&orig.join("plain.txt"), "org.kraken.big", &noise(5000));
    xattr_w(&orig.join("plain.txt"), "org.kraken.empty", b"");
    fs::write(orig.join("forked.bin"), b"data fork").unwrap();
    fs::write(orig.join("forked.bin/..namedfork/rsrc"), noise(10_000)).unwrap();
    xattr_w(&orig.join("forked.bin"), "org.kraken.ünïcödé name", b"v");
    xattr_w(&orig.join("sub"), "org.kraken.dir", b"yes");
    xattr_w(&orig.join("sub"), XATTR_FINDERINFO, &[0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let zip = t.0.join("a.zip");
    run("/usr/bin/ditto", &["-c".as_ref(), "-k".as_ref(), "--sequesterRsrc".as_ref(), "--keepParent".as_ref(), orig.as_os_str(), zip.as_os_str()]);
    let unz = t.0.join("unz");
    run("/usr/bin/unzip", &["-q".as_ref(), zip.as_os_str(), "-d".as_ref(), unz.as_os_str()]);
    let sidecars = unz.join("__MACOSX/pkg");

    let root_path = t.0.join("store");
    let st = Store::create(&root_path, settings()).unwrap();
    // Two copies: one sealed before absorption (the usual case), one still hot.
    let mut dirs = vec![];
    for (copy, seal) in [("sealed", true), ("hot", false)] {
        let (dir, _) = st.mkdir(ROOT_INO, copy.as_bytes(), 0o755).unwrap();
        for e in fs::read_dir(unz.join("pkg")).unwrap() {
            let e = e.unwrap();
            let name = e.file_name();
            if e.file_type().unwrap().is_dir() {
                st.mkdir(dir, name.as_encoded_bytes(), 0o755).unwrap();
            } else {
                put_file(&st, dir, name.as_encoded_bytes(), &fs::read(e.path()).unwrap());
            }
        }
        for e in fs::read_dir(&sidecars).unwrap() {
            let e = e.unwrap();
            put_file(&st, dir, e.file_name().as_encoded_bytes(), &fs::read(e.path()).unwrap());
        }
        if seal {
            st.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }).unwrap();
        }
        dirs.push(dir);
    }
    let sealed = dirs[0];
    // Edge cases next to them.
    let plain_ad = fs::read(sidecars.join("._plain.txt")).unwrap();
    put_file(&st, sealed, b"._orphan.txt", &plain_ad); // no companion
    put_file(&st, sealed, b"junk.txt", b"j");
    put_file(&st, sealed, b"._junk.txt", b"not AppleDouble at all"); // malformed
    put_file(&st, sealed, b"Case.TXT", b"c");
    put_file(&st, sealed, b"._case.txt", &plain_ad); // companion found case-insensitively
    let kept = put_file(&st, sealed, b"kept.txt", b"k");
    st.set_xattr(kept, "org.kraken.binary", b"mine").unwrap();
    put_file(&st, sealed, b"._kept.txt", &plain_ad); // the companion's (newer) value wins
    put_file(&st, sealed, b"dirad", b"d");
    st.mkdir(sealed, b"._dirad", 0o755).unwrap(); // a directory, not an AppleDouble file
    let n_ad = fs::read_dir(&sidecars).unwrap().count() as u64;
    assert_eq!(n_ad, 3, "ditto writes one per file or folder with attributes");

    let before = st.stats().unwrap().appledouble_files;
    let dry = st.absorb_appledouble(true).unwrap();
    assert_eq!((dry.candidates, dry.absorbed, dry.no_companion, dry.malformed, dry.not_a_file), (2 * n_ad + 5, 2 * n_ad + 2, 1, 1, 1), "{dry:#?}");
    assert_eq!(st.stats().unwrap().appledouble_files, before, "a dry run changes nothing");
    assert!(st.xattrs(st.lookup("/sealed/plain.txt").unwrap().unwrap()).unwrap().is_empty());

    let r = st.absorb_appledouble(false).unwrap();
    assert_eq!((r.absorbed, r.no_companion, r.malformed, r.not_a_file, r.changed, r.failed), (dry.absorbed, 1, 1, 1, 0, 0), "{r:#?}");
    assert_eq!((r.xattrs_added, r.xattrs_kept, r.conflicts), (dry.xattrs_added, 1, 1));
    assert_eq!(r.resource_forks, 2);
    assert!(r.examples.iter().any(|e| e.starts_with("/sealed/._orphan.txt: no companion")), "{:?}", r.examples);
    assert!(r.examples.iter().any(|e| e.starts_with("/sealed/._junk.txt: not an AppleDouble file")), "{:?}", r.examples);

    // copyfile stores the quarantine flag as libquarantine data ("q/" + value + NUL); the kernel
    // reports it as stored, and so does the store: everything else is the original's value.
    let expect = |p: &Path| -> Attrs {
        let mut m = macos_xattrs(p);
        if let Some(q) = m.get_mut("com.apple.quarantine") {
            *q = [&b"q/"[..], q, &[0]].concat();
        }
        m
    };
    let check = |st: &Store| {
        for copy in ["sealed", "hot"] {
            for name in ["plain.txt", "forked.bin", "sub"] {
                let ino = st.lookup(&format!("/{copy}/{name}")).unwrap().unwrap();
                assert_eq!(store_xattrs(st, ino), expect(&orig.join(name)), "{copy}/{name}");
                assert_eq!(st.lookup(&format!("/{copy}/._{name}")).unwrap(), None, "{copy}/._{name} removed");
            }
        }
        let fork = store_xattrs(st, st.lookup("/sealed/forked.bin").unwrap().unwrap()).remove(XATTR_RESOURCEFORK).unwrap();
        assert_eq!(fork, fs::read(orig.join("forked.bin/..namedfork/rsrc")).unwrap());
        assert_eq!(store_xattrs(st, st.lookup("/sealed/Case.TXT").unwrap().unwrap()), expect(&orig.join("plain.txt")));
        // the companion's value replaced "mine": it is newer (written over NFS after the native one)
        assert_eq!(store_xattrs(st, kept), expect(&orig.join("plain.txt")));
        assert!(st.lookup("/sealed/._orphan.txt").unwrap().is_some() && st.lookup("/sealed/._junk.txt").unwrap().is_some(), "left in place");
        assert_eq!(st.read_file(st.lookup("/sealed/plain.txt").unwrap().unwrap()).unwrap(), b"hello\n", "data untouched");
    };
    check(&st);
    assert_eq!(st.stats().unwrap().appledouble_files, before - r.absorbed);

    // Idempotent; and durable across a clean reopen.
    let again = st.absorb_appledouble(false).unwrap();
    assert_eq!((again.candidates, again.absorbed, again.left()), (3, 0, 3));
    drop(st);
    let st = Store::open(&root_path, settings()).unwrap();
    check(&st);
    let (errors, ..) = st.fsck().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
}

/// Each absorption is one intent-log record: after a crash before any redb checkpoint, replay
/// reproduces it exactly (attributes set and companion removed, together).
#[test]
fn absorption_is_replayed_after_a_crash() {
    let t = tmp("crash");
    let root_path = t.0.join("store");
    let st = Store::create(&root_path, settings()).unwrap();
    let (d, _) = st.mkdir(ROOT_INO, b"d", 0o755).unwrap();
    let a = put_file(&st, d, b"a.txt", b"a");
    let fork = vec![7u8; 3000];
    put_file(&st, d, b"._a.txt", &build_ad(&TAG, &[("com.apple.quarantine", b"0083;1;x;"), ("org.k", b"\0\x01")], Some(&fork)));
    let b = put_file(&st, d, b"b.txt", b"b");
    put_file(&st, d, b"._b.txt", &build_ad(&[0; 32], &[], None));
    st.checkpoint().unwrap();
    st.set_commit_config(CommitConfig { interval: Duration::from_secs(3600), checkpoint: Duration::from_secs(3600), ..Default::default() });
    let r = st.absorb_appledouble(false).unwrap();
    assert_eq!((r.absorbed, r.empty, r.xattrs_added, r.finder_info, r.resource_forks), (2, 1, 4, 1, 1), "{r:#?}");
    st.simulate_crash();

    let st = Store::open(&root_path, settings()).unwrap();
    let want: Attrs = [(XATTR_FINDERINFO, &TAG[..]), ("com.apple.quarantine", b"0083;1;x;"), ("org.k", b"\0\x01"), (XATTR_RESOURCEFORK, &fork[..])]
        .into_iter().map(|(k, v)| (k.to_string(), v.to_vec())).collect();
    assert_eq!(store_xattrs(&st, a), want);
    assert!(store_xattrs(&st, b).is_empty());
    assert_eq!(st.read_dir(d).unwrap().into_iter().map(|(n, _)| String::from_utf8(n).unwrap()).collect::<Vec<_>>(), vec!["a.txt", "b.txt"]);
    let (errors, ..) = st.fsck().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(st.absorb_appledouble(false).unwrap().candidates, 0);
}

/// Detaches the disk image at drop.
struct Image(PathBuf);

impl Drop for Image {
    fn drop(&mut self) {
        let _ = Command::new("/usr/bin/hdiutil").arg("detach").arg("-force").arg(&self.0).output();
    }
}

/// The kernel's own writer: on a FAT volume (no native extended attributes) macOS keeps them in
/// `._name` files exactly as it does over NFS.
#[test]
fn kernel_appledouble_files_from_a_fat_volume_are_absorbed_byte_for_byte() {
    let t = tmp("fat");
    let img = t.0.join("fat.dmg");
    let mnt = t.0.join("mnt");
    fs::create_dir_all(&mnt).unwrap();
    let created = Command::new("/usr/bin/hdiutil").args(["create", "-quiet", "-size", "8m", "-fs", "MS-DOS", "-volname", "KADTEST", "-layout", "NONE"]).arg(&img).output().unwrap();
    if !created.status.success() {
        eprintln!("skipped: hdiutil create: {}", String::from_utf8_lossy(&created.stderr));
        return;
    }
    let attached = Command::new("/usr/bin/hdiutil").args(["attach", "-quiet", "-nobrowse", "-noverify", "-mountpoint"]).arg(&mnt).arg(&img).output().unwrap();
    if !attached.status.success() {
        eprintln!("skipped: hdiutil attach: {}", String::from_utf8_lossy(&attached.stderr));
        return;
    }
    let image = Image(mnt.clone());
    let files: &[(&str, &[(&str, &[u8])])] = &[
        ("a.txt", &[("com.apple.quarantine", b"0081;66f5a1b2;Safari;6D8B2C1E-0000-4000-8000-000000000001"), ("org.kraken.bin", &[0, 0, 9, 0]), (XATTR_FINDERINFO, &TAG)]),
        ("b.txt", &[("org.kraken.gone", b"x")]),
        ("c.txt", &[("org.kraken.big", &[0x5a; 20_000])]),
        ("d", &[("org.kraken.dir", b"folder")]),
    ];
    for (name, attrs) in files {
        let p = mnt.join(name);
        if *name == "d" { fs::create_dir(&p).unwrap() } else { fs::write(&p, name.as_bytes()).unwrap() }
        for (k, v) in *attrs {
            xattr_w(&p, k, v);
        }
    }
    run("/usr/bin/xattr", &["-d".as_ref(), "org.kraken.gone".as_ref(), mnt.join("b.txt").as_os_str()]); // leaves an attribute-less ._b.txt
    let mut seen = vec![];
    for (name, _) in files {
        let ad = mnt.join(format!("._{name}"));
        let raw = fs::read(&ad).unwrap_or_else(|e| panic!("{}: {e}", ad.display()));
        seen.push((name.to_string(), raw, macos_xattrs(&mnt.join(name))));
    }
    drop(image);

    let st = Store::create(&t.0.join("store"), settings()).unwrap();
    for (name, raw, kernel) in &seen {
        let parsed: Attrs = parse_appledouble(raw).unwrap_or_else(|e| panic!("._{name}: {e}")).into_iter().collect();
        assert_eq!(&parsed, kernel, "._{name}: parser vs kernel");
        if name == "d" { st.mkdir(ROOT_INO, name.as_bytes(), 0o755).unwrap(); } else { put_file(&st, ROOT_INO, name.as_bytes(), b"x"); }
        put_file(&st, ROOT_INO, format!("._{name}").as_bytes(), raw);
    }
    assert!(seen[0].2.contains_key("com.apple.quarantine") && seen[0].2[XATTR_FINDERINFO] == TAG, "{:?}", seen[0].2.keys());
    let r = st.absorb_appledouble(false).unwrap();
    assert_eq!((r.absorbed, r.left()), (files.len() as u64, 0), "{r:#?}");
    for (name, _, kernel) in &seen {
        assert_eq!(&store_xattrs(&st, st.lookup(name).unwrap().unwrap()), kernel, "{name}");
    }
}

/// `KRAKEN_APPLEDOUBLE_SAMPLES=<dir>`: `<dir>/<n>/` holds `._X` as read from the NFS volume, a
/// placeholder (or copy) of `X`, and `kernel.txt` ("name<TAB>hex" per attribute the kernel
/// reported for X on the NFS mount). Reports how many parse cleanly and absorbs them all.
#[test]
fn real_samples_parse_like_the_kernel_reads_them() {
    let Some(dir) = std::env::var_os("KRAKEN_APPLEDOUBLE_SAMPLES") else { return };
    let t = tmp("samples");
    let st = Store::create(&t.0.join("store"), settings()).unwrap();
    let (mut clean, mut differ, mut bad, mut names) = (0, 0, vec![], BTreeMap::<String, u64>::new());
    let mut expected = vec![];
    for e in fs::read_dir(&dir).unwrap() {
        let sample = e.unwrap().path();
        let kernel: Attrs = fs::read_to_string(sample.join("kernel.txt")).unwrap().lines().filter(|l| !l.is_empty())
            .map(|l| { let (k, v) = l.split_once('\t').unwrap(); (k.to_string(), unhex(v)) }).collect();
        let ad = fs::read_dir(&sample).unwrap().map(|e| e.unwrap().path()).find(|p| p.file_name().unwrap().as_encoded_bytes().starts_with(b"._")).unwrap();
        let companion = sample.join(&ad.file_name().unwrap().to_str().unwrap()[2..]);
        let raw = fs::read(&ad).unwrap();
        match parse_appledouble(&raw) {
            Ok(a) => {
                let a: Attrs = a.into_iter().collect();
                if a == kernel { clean += 1 } else { differ += 1; bad.push(format!("{}: parsed {:?} kernel {:?}", sample.display(), a.keys(), kernel.keys())) }
                for k in a.keys() {
                    *names.entry(k.clone()).or_default() += 1;
                }
            }
            Err(why) => bad.push(format!("{}: {why}", sample.display())),
        }
        let (d, _) = st.mkdir(ROOT_INO, sample.file_name().unwrap().as_encoded_bytes(), 0o755).unwrap();
        let name = companion.file_name().unwrap().as_encoded_bytes();
        let target = if companion.is_dir() { st.mkdir(d, name, 0o755).unwrap().0 } else { put_file(&st, d, name, &fs::read(&companion).unwrap()) };
        put_file(&st, d, ad.file_name().unwrap().as_encoded_bytes(), &raw);
        expected.push((target, kernel));
    }
    st.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }).unwrap();
    let r = st.absorb_appledouble(false).unwrap();
    let absorbed_ok = expected.iter().filter(|(ino, k)| &store_xattrs(&st, *ino) == k).count();
    println!("real samples: {} total, {clean} parse exactly as the kernel reads them, {differ} differ, {} unparsable; absorbed {} ({} attributes, {:.3}s), {absorbed_ok} match the kernel after absorption; attributes: {names:?}",
        expected.len(), bad.len() - differ, r.absorbed, r.xattrs_added, r.secs);
    for b in bad.iter().take(10) {
        println!("  {b}");
    }
    assert!(bad.is_empty(), "{bad:#?}");
    assert_eq!(absorbed_ok, expected.len());
}
