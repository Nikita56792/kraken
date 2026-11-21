//! `kraken-nfs --frontend kfs` as a process on a real mount. Needs the KrakenFS kext loaded
//! (`/dev/krakenfs0`) and its helper installed, so it is ignored by default:
//!
//!   cargo test --release --test kfs_mount -- --ignored --nocapture
//!
//! `KRAKEN_TEST_FRONTEND=macfuse` runs it on macFUSE instead (a `--features macfuse` build).
//! The full check (app bundle copy, xattrs, exec, mmap, speed) is bench/kfs_smoke.sh.

use kraken_core::profile::Profile;
use kraken_core::store::Store;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Env {
    root: PathBuf,
    mnt: PathBuf,
    child: Option<Child>,
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(c) = self.child.as_mut() {
            unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
            let t0 = Instant::now();
            while c.try_wait().ok().flatten().is_none() && t0.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        if mounted(&self.mnt) {
            let c = std::ffi::CString::new(self.mnt.as_os_str().as_encoded_bytes()).unwrap();
            unsafe { libc::unmount(c.as_ptr(), libc::MNT_FORCE) };
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Something other than the parent's file system is mounted at `p`.
fn mounted(p: &Path) -> bool {
    let (Ok(a), Some(parent)) = (fs::metadata(p), p.parent()) else { return false };
    fs::metadata(parent).is_ok_and(|b| a.dev() != b.dev())
}

fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool, what: &str) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore]
fn kfs_mount_roundtrip() {
    let frontend = std::env::var("KRAKEN_TEST_FRONTEND").unwrap_or_else(|_| "kfs".into());
    if frontend == "kfs" && !Path::new("/dev/krakenfs0").exists() {
        eprintln!("skipped: /dev/krakenfs0 does not exist (KrakenFS kext not loaded)");
        return;
    }
    let root = std::env::temp_dir().join(format!("kraken-kfs-mount-{}", std::process::id())).canonicalize_or_self();
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let (store, mnt) = (root.join("store"), root.join("mnt"));
    fs::create_dir_all(&mnt).unwrap();
    drop(Store::create(&store, Profile::Balanced.settings()).unwrap());
    let mut e = Env { root: root.clone(), mnt: mnt.clone(), child: None };
    let log = fs::File::create(root.join("server.log")).unwrap();
    e.child = Some(Command::new(env!("CARGO_BIN_EXE_kraken-nfs"))
        .arg(&store).args(["--auto", "--status-every", "1", "--frontend", &frontend, "--mountpoint"]).arg(&mnt).args(["--volname", "KfsTest"])
        .stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap());
    wait_for(Duration::from_secs(60), || mounted(&mnt), "the mount");

    let f = mnt.join("Hello.txt");
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(&f, &data).unwrap();
    assert_eq!(fs::read(mnt.join("hello.TXT")).unwrap(), data, "case-insensitive lookup");
    xattr_roundtrip(&f);
    fs::rename(&f, mnt.join("renamed.txt")).unwrap();
    fs::hard_link(mnt.join("renamed.txt"), mnt.join("hard.txt")).unwrap();
    assert_eq!(fs::metadata(mnt.join("hard.txt")).unwrap().nlink(), 2);
    std::os::unix::fs::symlink("renamed.txt", mnt.join("sym")).unwrap();
    assert_eq!(fs::read(mnt.join("sym")).unwrap(), data);
    fs::create_dir(mnt.join("dir")).unwrap();
    let names: Vec<String> = fs::read_dir(&mnt).unwrap().map(|d| d.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert!(names.contains(&"dir".to_string()) && names.contains(&"renamed.txt".to_string()), "{names:?}");
    // Open, unlink, still readable.
    let fh = fs::File::open(mnt.join("hard.txt")).unwrap();
    fs::remove_file(mnt.join("hard.txt")).unwrap();
    let mut back = vec![0u8; 10];
    std::os::unix::fs::FileExt::read_exact_at(&fh, &mut back, 1000).unwrap();
    assert_eq!(back, data[1000..1010]);
    drop(fh);

    // SIGTERM: unmounts, checkpoints, exits 0.
    let mut c = e.child.take().unwrap();
    unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
    let t0 = Instant::now();
    let status = loop {
        if let Some(s) = c.try_wait().unwrap() {
            break s;
        }
        assert!(t0.elapsed() < Duration::from_secs(60), "server did not stop");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}: {}", fs::read_to_string(root.join("server.log")).unwrap_or_default());
    assert!(!mounted(&mnt), "still mounted after exit");
    let st = Store::open(&store, Profile::Balanced.settings()).unwrap();
    let ino = st.lookup("renamed.txt").unwrap().expect("file survived the restart");
    assert_eq!(st.read_file(ino).unwrap(), data);
}

/// Without the kext (or with the wrong build for macfuse) the server reports why, closes the
/// store cleanly (status "stopped", no unclean-shutdown marker) and exits 1 — nothing mounted.
#[test]
fn kfs_mount_failure_is_clean() {
    let root = std::env::temp_dir().join(format!("kraken-kfs-fail-{}", std::process::id())).canonicalize_or_self();
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let (store, mnt) = (root.join("store"), root.join("mnt"));
    drop(Store::create(&store, Profile::Balanced.settings()).unwrap());
    let mut e = Env { root: root.clone(), mnt: mnt.clone(), child: None };
    let frontends: &[&str] = if Path::new("/dev/krakenfs0").exists() { &["macfuse"] } else { &["kfs", "macfuse"] };
    for fe in frontends {
        if *fe == "macfuse" && cfg!(feature = "macfuse") {
            continue;
        }
        let out = Command::new(env!("CARGO_BIN_EXE_kraken-nfs"))
            .arg(&store).args(["--auto", "--frontend", fe, "--mountpoint"]).arg(&mnt).stdin(Stdio::null()).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{fe}: {err}");
        // kfs: no kext (a macfuse build refuses kfs: other wire format); macfuse: not built in.
        assert!(err.contains(if *fe == "kfs" && !cfg!(feature = "macfuse") { "/dev/krakenfs0 does not exist" } else { "--features macfuse" }), "{fe}: {err}");
        assert!(!mounted(&mnt));
        let status: serde_json::Value = serde_json::from_slice(&fs::read(store.join("status.json")).unwrap()).unwrap();
        assert_eq!(status["state"], "stopped");
        assert_eq!(status["port"], 0);
        assert!(!store.join("kraken.open").exists(), "store closed cleanly");
    }
    e.child = None;
}

fn xattr_roundtrip(f: &Path) {
    let p = std::ffi::CString::new(f.as_os_str().as_encoded_bytes()).unwrap();
    let name = c"com.apple.quarantine";
    let v = b"0081;5f000000;Test;";
    assert_eq!(unsafe { libc::setxattr(p.as_ptr(), name.as_ptr(), v.as_ptr() as *const _, v.len(), 0, 0) }, 0, "setxattr: {}", std::io::Error::last_os_error());
    let mut buf = [0u8; 64];
    let n = unsafe { libc::getxattr(p.as_ptr(), name.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len(), 0, 0) };
    assert_eq!(&buf[..n as usize], v);
    let rf = c"com.apple.ResourceFork";
    let fork: Vec<u8> = (0..200_000u32).map(|i| (i * 7) as u8).collect();
    assert_eq!(unsafe { libc::setxattr(p.as_ptr(), rf.as_ptr(), fork.as_ptr() as *const _, fork.len(), 0, 0) }, 0);
    let mut back = vec![0u8; fork.len()];
    let n = unsafe { libc::getxattr(p.as_ptr(), rf.as_ptr(), back.as_mut_ptr() as *mut _, back.len(), 0, 0) };
    assert_eq!(n as usize, fork.len());
    assert_eq!(back, fork);
    // Through the named-fork path the kernel reads the fork in chunks at positions.
    let rsrc = f.join("..namedfork/rsrc");
    if let Ok(d) = fs::read(&rsrc) {
        assert_eq!(d, fork, "..namedfork/rsrc");
    }
}

trait CanonOrSelf {
    fn canonicalize_or_self(self) -> PathBuf;
}
impl CanonOrSelf for PathBuf {
    fn canonicalize_or_self(self) -> PathBuf {
        let parent = self.parent().and_then(|p| p.canonicalize().ok());
        match (parent, self.file_name()) {
            (Some(p), Some(n)) => p.join(n),
            _ => self,
        }
    }
}
