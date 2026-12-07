//! The JPEG XL option of a running `kraken-nfs --auto`: `kraken disk set-option jpeg-xl on|off`
//! (config + control socket) converts the JPEGs already on the disk in the background and
//! restores them again; status.json `media` reports it; the files stay bit-identical. A restart
//! with the option in disk.toml resumes the job.

use kraken_core::disk::{self, DiskConfig, DiskPaths};
use kraken_core::meta::ROOT_INO;
use kraken_core::profile::Profile;
use kraken_core::store::{SealConfig, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Test servers of this file only use this port (the 11200–11219 test range).
const PORT: u16 = 11207;

struct Env {
    root: PathBuf,
    child: Option<Child>,
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(c) = self.child.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if std::thread::panicking() {
            eprintln!("kept {} for inspection (server.log)", self.root.display());
        } else {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool, what: &str) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn status(store: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&fs::read(store.join("status.json")).ok()?).ok()
}

fn start(e: &mut Env, store: &Path, cfg: &Path) -> u32 {
    let log = fs::File::create(e.root.join("server.log")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_kraken-nfs"))
        .arg(store)
        .args(["--auto", "--port", &PORT.to_string(), "--status-every", "1", "--tick", "0.2", "--idle-secs", "0", "--scrub-every", "604800", "--ignore-conditions", "--config", cfg.to_str().unwrap()])
        .stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap();
    let pid = child.id();
    e.child = Some(child);
    wait_for(Duration::from_secs(30), || status(store).is_some_and(|s| s["pid"] == pid && s["state"] == "running") && std::net::TcpStream::connect(("127.0.0.1", PORT)).is_ok(), "server up");
    pid
}

fn stop(e: &mut Env) {
    let mut c = e.child.take().unwrap();
    unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
    let t0 = Instant::now();
    while c.try_wait().unwrap().is_none() {
        assert!(t0.elapsed() < Duration::from_secs(60), "kraken-nfs did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn jpeg(dir: &Path, i: u64) -> Vec<u8> {
    let (w, h) = (360usize + 16 * i as usize, 240usize);
    let row = (w * 3).div_ceil(4) * 4;
    let mut s = i * 0x9E37_79B9 + 1;
    let mut px = vec![0u8; row * h];
    for y in 0..h {
        for x in 0..w {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let o = y * row + x * 3;
            px[o] = (x * 255 / w) as u8 ^ (s as u8 & 0x1F);
            px[o + 1] = (y * 255 / h) as u8 ^ ((s >> 8) as u8 & 0x1F);
            px[o + 2] = (x + y) as u8;
        }
    }
    let mut bmp = b"BM".to_vec();
    bmp.extend_from_slice(&((54 + px.len()) as u32).to_le_bytes());
    bmp.extend_from_slice(&[0, 0, 0, 0]);
    bmp.extend_from_slice(&54u32.to_le_bytes());
    for v in [40u32, w as u32, h as u32] {
        bmp.extend_from_slice(&v.to_le_bytes());
    }
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&24u16.to_le_bytes());
    for v in [0u32, px.len() as u32, 2835, 2835, 0, 0] {
        bmp.extend_from_slice(&v.to_le_bytes());
    }
    bmp.extend_from_slice(&px);
    let (b, j) = (dir.join(format!("{i}.bmp")), dir.join(format!("{i}.jpg")));
    fs::write(&b, &bmp).unwrap();
    assert!(Command::new("/usr/bin/sips").args(["-s", "format", "jpeg"]).arg(&b).arg("--out").arg(&j).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success());
    fs::read(&j).unwrap()
}

fn media(store: &Path) -> serde_json::Value {
    status(store).map(|s| s["media"].clone()).unwrap_or_default()
}

#[test]
fn jpeg_xl_option_converts_and_restores_existing_files() {
    let root = std::env::temp_dir().join(format!("kraken-nfs-media-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut e = Env { root: root.clone(), child: None };
    let store = root.join("store");
    let cfg_path = root.join("disk.toml");
    DiskConfig { store: store.to_string_lossy().into_owned(), mountpoint: root.join("mnt").to_string_lossy().into_owned(), name: "T".into(), port: PORT, profile: "balanced".into(), jpeg_xl: false, fast_unpack: None, frontend: "auto".into(), kext_features: vec![] }
        .save(&cfg_path)
        .unwrap();
    let paths = DiskPaths::new(&cfg_path).unwrap();
    let files: Vec<(String, Vec<u8>)> = (0..10).map(|i| (format!("photo{i:02}.JPG"), jpeg(&root, i))).collect();
    {
        let mut s = Profile::Balanced.settings();
        s.threads = 4;
        let st = Store::create(&store, s).unwrap();
        let dir = st.mkdir(ROOT_INO, b"Photos", 0o755).unwrap().0;
        for (name, data) in &files {
            let (ino, _) = st.create_file(dir, name.as_bytes(), 0o644, false).unwrap();
            st.write_at(ino, 0, data).unwrap();
        }
        st.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }).unwrap();
    }
    let n = files.len() as u64;

    start(&mut e, &store, &cfg_path);
    wait_for(Duration::from_secs(20), || media(&store)["jpeg_files"] == n, "status counts the JPEGs");
    let m = media(&store);
    assert_eq!((m["jpeg_xl"].as_bool(), m["jpeg_converted"].as_u64(), m["jpeg_pending"].as_u64()), (Some(false), Some(0), Some(n)), "{m}");

    // On: config written, server told over the control socket, existing files converted.
    let msg = disk::set_option(&paths, "jpeg-xl", "on").unwrap();
    assert!(msg.contains("applied live"), "{msg}");
    assert!(DiskConfig::load(&cfg_path).unwrap().jpeg_xl);
    wait_for(Duration::from_secs(120), || { let m = media(&store); m["jpeg_converted"] == n && m["job"] == "idle" }, "all JPEGs converted");
    let m = media(&store);
    assert!(m["jpeg_xl"] == true && m["jpeg_pending"] == 0 && m["jpeg_saved_bytes"].as_u64().unwrap() > 0, "{m}");

    // Restart with the option in disk.toml, off in between: the restore job runs at start.
    stop(&mut e);
    DiskConfig { jpeg_xl: false, ..DiskConfig::load(&cfg_path).unwrap() }.save(&cfg_path).unwrap();
    start(&mut e, &store, &cfg_path);
    wait_for(Duration::from_secs(120), || { let m = media(&store); m["jpeg_converted"] == 0 && m["jpeg_files"] == n && m["job"] == "idle" }, "all JPEGs restored");
    // And on again through the socket, then off again — toggling with files present.
    disk::set_option(&paths, "jpeg_xl", "true").unwrap();
    wait_for(Duration::from_secs(120), || media(&store)["jpeg_converted"] == n, "converted again");
    disk::set_option(&paths, "jpeg-xl", "off").unwrap();
    wait_for(Duration::from_secs(120), || media(&store)["jpeg_converted"] == 0 && media(&store)["job"] == "idle", "restored again");
    assert!(disk::set_option(&paths, "jpeg-xl", "maybe").is_err());
    let log = fs::read_to_string(store.join("maintenance.log")).unwrap();
    assert!(log.contains("\"media_convert\"") && log.contains("\"media_restore\"") && log.contains("\"media_option\""), "events logged");
    stop(&mut e);

    let st = Store::open(&store, Profile::Balanced.settings()).unwrap();
    let dir = st.lookup("/Photos").unwrap().unwrap();
    for (name, data) in &files {
        let ino = st.lookup_child(dir, name.as_bytes()).unwrap().unwrap();
        assert!(!st.stat(ino).unwrap().media);
        assert!(st.read_file(ino).unwrap() == *data, "{name}");
    }
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "{problems:?}");
}
