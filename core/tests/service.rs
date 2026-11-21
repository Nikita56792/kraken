use kraken_core::apfs::{self, clone_info};
use kraken_core::service::{self, Config, RunLock, RunOptions, ServicePaths, State};
use std::ffi::CString;
use std::fs;
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

const UF_COMPRESSED: u32 = 0x20;

struct Env {
    root: PathBuf,
    tree: PathBuf,
    paths: ServicePaths,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Config dir + data tree under the temp dir; one [[path]] with no age limit and no open-file
/// census (fresh files, test-owned).
fn env(tag: &str, extra: &str) -> Env {
    let root = std::env::temp_dir().join(format!("kraken-svc-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let tree = root.join("tree");
    fs::create_dir_all(root.join("cfg")).unwrap();
    fs::create_dir_all(&tree).unwrap();
    let config = root.join("cfg/tier1.toml");
    fs::write(&config, format!("[schedule]\ninterval = \"1h\"\n[resources]\nmax_threads = 2\n[[path]]\npath = \"{}\"\nmin_age = \"0\"\nskip_open = false\n{extra}\n", tree.display())).unwrap();
    let paths = ServicePaths::new(&config, None).unwrap();
    Env { root, tree, paths }
}

fn text(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| b"the quick brown fox jumps over the lazy dog 0123456789\n"[(i + seed as usize) % 55]).collect()
}

fn run(e: &Env, dry_run: bool) -> service::RunSummary {
    run_with(e, dry_run, &AtomicBool::new(false), &|_| {})
}

fn run_with(e: &Env, dry_run: bool, stop: &AtomicBool, progress: &(dyn Fn(&str) + Sync)) -> service::RunSummary {
    let cfg = Config::load(&e.paths.config).unwrap();
    // Tests run wherever CI happens to be (battery, warm): the policy itself is unit-tested.
    let ro = RunOptions { dry_run, force: true, threads: Some(2), stop, progress };
    service::run_once(&e.paths, &cfg, &ro).unwrap()
}

fn compressed(p: &Path) -> bool {
    fs::symlink_metadata(p).unwrap().st_flags() & UF_COMPRESSED != 0
}

fn clonefile(src: &Path, dst: &Path) {
    let (s, d) = (CString::new(src.as_os_str().as_bytes()).unwrap(), CString::new(dst.as_os_str().as_bytes()).unwrap());
    assert_eq!(unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) }, 0, "clonefile: {}", std::io::Error::last_os_error());
}

fn temp_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().unwrap().to_string_lossy().contains(".kraken-") {
                out.push(p);
            }
        }
    }
    out
}

fn log_lines(e: &Env) -> Vec<serde_json::Value> {
    fs::read_to_string(&e.paths.log).unwrap_or_default().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn incremental_state_skips_unchanged_and_reprocesses_changed() {
    let e = env("incr", "");
    fs::create_dir_all(e.tree.join("sub")).unwrap();
    for i in 0..40u8 {
        fs::write(e.tree.join(format!("sub/f{i}.txt")), text(120_000 + i as usize * 1000, i)).unwrap();
    }
    let mut noise = vec![0u8; 200_000];
    let mut s = 7u64;
    for b in noise.iter_mut() { s ^= s << 13; s ^= s >> 7; s ^= s << 17; *b = s as u8; }
    fs::write(e.tree.join("noise.bin"), &noise).unwrap();

    let r1 = run(&e, false);
    assert_eq!(r1.status, "ok", "{r1:?}");
    assert_eq!((r1.files, r1.unchanged, r1.compressed, r1.errors), (41, 0, 40, 0), "{r1:?}");
    let (st, _) = State::load(&e.paths.state).unwrap();
    assert_eq!(st.tracked_files(), 41, "incompressible files are remembered too");
    assert_eq!((st.runs, st.files_compressed, st.bytes_saved), (1, 40, r1.bytes_saved));

    // Rerun: nothing is read or rewritten, the state is unchanged.
    let before = fs::read(&e.paths.state).unwrap();
    let r2 = run(&e, false);
    assert_eq!((r2.files, r2.unchanged, r2.compressed, r2.cloned), (41, 41, 0, 0), "{r2:?}");
    assert_eq!(r2.paths[0].skipped.get(apfs::SKIP_UNCHANGED), Some(&41));
    assert!(!r2.paths[0].skipped.contains_key("incompressible"), "known files must not be re-read: {r2:?}");
    let (st2, _) = State::load(&e.paths.state).unwrap();
    assert_eq!(st2.runs, 2);
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&before).unwrap()["roots"], serde_json::to_value(&st2.roots).unwrap());

    // A rewritten file (new content, same size) and a new file are picked up; the rest stays known.
    fs::write(e.tree.join("sub/f3.txt"), text(123_000, 200)).unwrap();
    fs::write(e.tree.join("new.txt"), text(150_000, 9)).unwrap();
    let r3 = run(&e, false);
    assert_eq!((r3.files, r3.unchanged, r3.compressed), (42, 40, 2), "{r3:?}");
    assert!(compressed(&e.tree.join("sub/f3.txt")) && compressed(&e.tree.join("new.txt")));
    assert_eq!(fs::read(e.tree.join("sub/f3.txt")).unwrap(), text(123_000, 200));

    // A deleted file leaves the state.
    fs::remove_file(e.tree.join("sub/f5.txt")).unwrap();
    let r4 = run(&e, false);
    assert_eq!((r4.files, r4.unchanged), (41, 41), "{r4:?}");
    let (st4, _) = State::load(&e.paths.state).unwrap();
    assert_eq!(st4.tracked_files(), 41);
    assert_eq!(st4.runs, 4);
    assert_eq!(st4.files_compressed, 42);
    // One JSON line per run.
    let lines = log_lines(&e);
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[3]["status"], "ok");
    assert_eq!(lines[3]["unchanged"], 41);
}

#[test]
fn changed_options_invalidate_state() {
    let e = env("fp", "compress = false\n");
    fs::write(e.tree.join("a.txt"), text(200_000, 1)).unwrap();
    let r1 = run(&e, false);
    assert_eq!((r1.compressed, r1.unchanged), (0, 0), "{r1:?}");
    let r2 = run(&e, false);
    assert_eq!(r2.unchanged, 1, "{r2:?}");
    // Turning compression on must re-examine the tree.
    let cfg = fs::read_to_string(&e.paths.config).unwrap().replace("compress = false", "compress = true");
    fs::write(&e.paths.config, cfg).unwrap();
    let r3 = run(&e, false);
    assert_eq!((r3.compressed, r3.unchanged), (1, 0), "{r3:?}");
    assert!(compressed(&e.tree.join("a.txt")));
}

#[test]
fn clones_are_not_reproposed() {
    let e = env("clone", "");
    let body = text(400_000, 3);
    fs::write(e.tree.join("a.txt"), &body).unwrap();
    fs::write(e.tree.join("b.txt"), &body).unwrap();
    let r1 = run(&e, false);
    assert_eq!((r1.compressed, r1.cloned), (1, 1), "{r1:?}");
    let ci_a = clone_info(&e.tree.join("a.txt")).unwrap();
    let ci_b = clone_info(&e.tree.join("b.txt")).unwrap();
    assert!(ci_a.fully_shared() && ci_b.fully_shared() && ci_a.clone_id == ci_b.clone_id, "{ci_a:?} {ci_b:?}");

    // Same tree, no state (fresh config dir): dedup sees the pair again but must not re-clone.
    let e2 = env("clone2", "");
    fs::remove_dir_all(&e2.tree).unwrap();
    clonefile(&e.tree, &e2.tree); // directory clone keeps clone ids
    let d = run(&e2, true);
    assert_eq!((d.compressed, d.cloned), (0, 0), "{d:?}");
    assert_eq!(d.paths[0].already_shared, 1, "{d:?}");
    assert_eq!(d.paths[0].skipped.get(apfs::SKIP_SHARED), Some(&1));

    // A third identical file made with clonefile is already shared; a plain copy is not.
    clonefile(&e.tree.join("a.txt"), &e.tree.join("c.txt"));
    fs::write(e.tree.join("d.txt"), &body).unwrap();
    let r2 = run(&e, false);
    assert_eq!((r2.cloned, r2.paths[0].already_shared, r2.errors), (1, 2, 0), "{r2:?}");
    assert_eq!(fs::read(e.tree.join("d.txt")).unwrap(), body);
    assert!(compressed(&e.tree.join("d.txt")), "clone inherits the source's compression");
    let ci_d = clone_info(&e.tree.join("d.txt")).unwrap();
    assert!(ci_d.fully_shared() && ci_d.clone_id == ci_a.clone_id);
    // And now everything is known.
    let r3 = run(&e, false);
    assert_eq!((r3.files, r3.unchanged, r3.cloned, r3.compressed), (4, 4, 0, 0), "{r3:?}");
}

#[test]
fn builtin_excludes_and_protected_roots() {
    let e = env("excl", "excludes = [\"*.log\"]\n");
    let mk = |p: &str, seed: u8| {
        let f = e.tree.join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, text(100_000, seed)).unwrap();
    };
    mk("keep.txt", 1);
    mk("notes.log", 2);
    mk("db.sqlite", 3);
    mk("db.sqlite-wal", 4);
    mk("store.db", 5);
    mk("index-shm", 6);
    mk("image.dmg", 7);
    mk("Library/Mobile Documents/com~apple~CloudDocs/doc.txt", 8);
    mk("Library/CloudStorage/Dropbox/doc.txt", 9);
    mk("Pictures/Photos Library.photoslibrary/originals/1.txt", 10);
    mk("Library/Mail/V10/msg.emlx", 11);
    mk("vm.utm/Data/disk.qcow2", 12);
    let r = run(&e, false);
    assert_eq!((r.files, r.compressed, r.errors), (1, 1, 0), "{r:?}");
    assert!(compressed(&e.tree.join("keep.txt")));
    for p in ["notes.log", "db.sqlite", "db.sqlite-wal", "store.db", "index-shm", "image.dmg", "Library/Mobile Documents/com~apple~CloudDocs/doc.txt",
        "Library/CloudStorage/Dropbox/doc.txt", "Pictures/Photos Library.photoslibrary/originals/1.txt", "Library/Mail/V10/msg.emlx", "vm.utm/Data/disk.qcow2"] {
        assert!(!compressed(&e.tree.join(p)), "{p} must be excluded");
    }
    // A configured root inside a protected location is refused (nothing in it is touched).
    let lib = e.tree.join("Pictures/Photos Library.photoslibrary");
    let cfg = fs::read_to_string(&e.paths.config).unwrap().replace(&format!("path = \"{}\"", e.tree.display()), &format!("path = \"{}\"", lib.display()));
    fs::write(&e.paths.config, cfg).unwrap();
    let r = run(&e, false);
    assert_eq!(r.status, "partial", "{r:?}");
    assert!(r.paths[0].fatal.as_deref().unwrap().contains("protected"), "{r:?}");
    assert!(!compressed(&lib.join("originals/1.txt")));
    for p in ["/System", "/Library/Apple", "/private/var/db"] {
        assert!(service::resolve_root(p).is_err(), "{p}");
    }
}

#[test]
fn lock_prevents_concurrent_runs() {
    let e = env("lock", "");
    fs::write(e.tree.join("a.txt"), text(100_000, 1)).unwrap();
    let held = RunLock::acquire(&e.paths.lock).unwrap();
    assert_eq!(RunLock::holder(&e.paths.lock).as_deref(), Some(std::process::id().to_string().as_str()));
    let cfg = Config::load(&e.paths.config).unwrap();
    let ro = RunOptions { dry_run: false, force: true, threads: Some(2), stop: &AtomicBool::new(false), progress: &|_| {} };
    let err = service::run_once(&e.paths, &cfg, &ro).unwrap_err().to_string();
    assert!(err.contains("another kraken service run is in progress"), "{err}");
    assert!(!compressed(&e.tree.join("a.txt")));
    assert!(!e.paths.state.exists());
    drop(held);
    assert_eq!(RunLock::holder(&e.paths.lock), None);
    let r = run(&e, false);
    assert_eq!(r.compressed, 1, "{r:?}");
}

#[test]
fn dry_run_changes_nothing() {
    let e = env("dry", "");
    let body = text(300_000, 2);
    fs::write(e.tree.join("a.txt"), &body).unwrap();
    fs::write(e.tree.join("b.txt"), &body).unwrap();
    fs::write(e.tree.join("c.txt"), text(50_000, 3)).unwrap();
    let snap = |p: &str| { let m = fs::symlink_metadata(e.tree.join(p)).unwrap(); (m.st_ino(), m.st_blocks(), m.st_flags(), m.st_mtime(), m.st_ctime_nsec()) };
    let before: Vec<_> = ["a.txt", "b.txt", "c.txt"].iter().map(|p| snap(p)).collect();
    let d = run(&e, true);
    assert!(d.dry_run);
    assert_eq!((d.compressed, d.cloned), (2, 1), "{d:?}");
    assert!(d.bytes_saved > 0);
    let after: Vec<_> = ["a.txt", "b.txt", "c.txt"].iter().map(|p| snap(p)).collect();
    assert_eq!(before, after, "dry run must not touch files");
    assert!(!e.paths.state.exists(), "dry run must not write state");
    assert!(temp_files(&e.tree).is_empty());
    let lines = log_lines(&e);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["dry_run"], true);
    // A second dry run proposes the same thing (nothing was applied).
    let d2 = run(&e, true);
    assert_eq!((d2.compressed, d2.cloned), (2, 1), "{d2:?}");
    // Applying then a dry run: nothing left to propose.
    let r = run(&e, false);
    assert_eq!((r.compressed, r.cloned), (2, 1), "{r:?}");
    let d3 = run(&e, true);
    assert_eq!((d3.compressed, d3.cloned, d3.unchanged), (0, 0, 3), "{d3:?}");
    let (st, _) = State::load(&e.paths.state).unwrap();
    assert_eq!(st.runs, 1, "dry runs are not counted");
}

#[test]
fn stop_request_finishes_cleanly() {
    let e = env("stop", "");
    let body = text(300_000, 4);
    for i in 0..6 {
        fs::write(e.tree.join(format!("f{i}.txt")), text(200_000 + i * 100, i as u8)).unwrap();
    }
    fs::write(e.tree.join("dup1.txt"), &body).unwrap();
    fs::write(e.tree.join("dup2.txt"), &body).unwrap();
    // Stop as soon as the clone phase starts: compression finished, cloning does not begin.
    let stop = AtomicBool::new(false);
    let progress = |m: &str| if m.ends_with("cloning duplicates") { stop.store(true, Relaxed) };
    let r = run_with(&e, false, &stop, &progress);
    assert_eq!(r.status, "stopped", "{r:?}");
    assert_eq!(r.reason.as_deref(), Some("signal"));
    assert_eq!((r.compressed, r.cloned), (7, 0), "{r:?}");
    assert!(temp_files(&e.tree).is_empty(), "no temp files may survive a stop");
    assert!(compressed(&e.tree.join("f0.txt")) && !compressed(&e.tree.join("dup2.txt")));
    assert_eq!(log_lines(&e)[0]["status"], "stopped");
    // The next run picks up where it left off; done files are known.
    let r2 = run(&e, false);
    assert_eq!((r2.status.as_str(), r2.cloned, r2.compressed, r2.unchanged), ("ok", 1, 0, 7), "{r2:?}");
    assert!(compressed(&e.tree.join("dup2.txt")));
}

#[test]
fn stale_temp_files_are_removed_and_other_volumes_not_crossed() {
    let e = env("stale", "");
    fs::write(e.tree.join("a.txt"), text(100_000, 1)).unwrap();
    let stale = e.tree.join(".a.txt.kraken-999999-0"); // pid 999999 is not alive
    fs::write(&stale, b"leftover").unwrap();
    let mine = e.tree.join(format!(".a.txt.kraken-{}-7", std::process::id()));
    fs::write(&mine, b"in use").unwrap();
    let r = run(&e, false);
    assert_eq!(r.paths[0].skipped.get("stale temp files removed"), Some(&1), "{r:?}");
    assert!(!stale.exists() && mine.exists());
    assert_eq!((r.files, r.compressed), (1, 1), "temp files are never optimized: {r:?}");
    fs::remove_file(&mine).unwrap();
    // Symlinks are never followed; a mount point under the root is reported and not entered.
    let e2 = env("vol", "");
    std::os::unix::fs::symlink("/", e2.tree.join("rootlink")).unwrap();
    fs::write(e2.tree.join("b.txt"), text(100_000, 2)).unwrap();
    let r2 = run(&e2, false);
    assert_eq!((r2.files, r2.compressed, r2.errors), (1, 1, 0), "{r2:?}");
    // /System/Volumes holds the other volumes of the container (VM, Preboot, Update, ...);
    // the Data volume shares the root's device id through the volume group, so exclude it.
    let mut opt = Config::load(&e2.paths.config).unwrap().paths[0].options(false).unwrap();
    opt.exclude.push("/System/Volumes/Data".into());
    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    let rep = apfs::optimize(Path::new("/System/Volumes"), &opt, &pool, &|_| {}).unwrap_or_else(|err| panic!("{err:#}"));
    assert_eq!(rep.files, 0, "{rep:?}");
    assert!(rep.skipped.get(apfs::SKIP_OTHER_VOLUME).is_some_and(|n| *n >= 3), "{rep:?}");
    assert_eq!(rep.skipped.get(apfs::SKIP_EXCLUDED), Some(&1), "{rep:?}");
    // Non-APFS roots are refused outright.
    assert!(apfs::optimize(Path::new("/dev"), &opt, &pool, &|_| {}).unwrap_err().to_string().contains("only works on APFS"));
}

#[test]
fn config_init_and_default_paths() {
    let e = env("cfg", "");
    let text = service::DEFAULT_CONFIG_TEXT;
    let cfg = Config::parse(text).unwrap();
    assert!(cfg.paths.is_empty());
    let p = ServicePaths::new(&e.root.join("cfg/other.toml"), Some(&cfg)).unwrap();
    assert_eq!(p.state, e.root.join("cfg/other-state.json"));
    assert_eq!(p.lock, e.root.join("cfg/other.lock"));
    assert_eq!(p.log, e.root.join("cfg/other.log"));
    let d = ServicePaths::new(&ServicePaths::default_config().unwrap(), Some(&cfg)).unwrap();
    assert!(d.log.ends_with("Library/Logs/Kraken/tier1.log"));
    assert!(d.state.ends_with("Library/Application Support/Kraken/tier1-state.json"));
    // Idle run with no paths: nothing happens, state records the attempt only.
    fs::write(&e.paths.config, text).unwrap();
    let r = run(&e, false);
    assert_eq!(r.status, "idle");
    let (st, _) = State::load(&e.paths.state).unwrap();
    assert_eq!(st.runs, 0);
    assert!(st.last_run.is_none() && st.last_attempt.is_some());
    // Corrupt state is moved aside, not trusted.
    fs::write(&e.paths.state, b"{not json").unwrap();
    let (st, warn) = State::load(&e.paths.state).unwrap();
    assert_eq!(st.runs, 0);
    assert!(warn.unwrap().contains("moved to"));
    assert!(!e.paths.state.exists());
    assert!(fs::read_dir(e.root.join("cfg")).unwrap().flatten().any(|f| f.file_name().to_string_lossy().contains("corrupt")));
}
