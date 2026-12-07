//! `kraken-nfs --auto` as a process: starts, publishes status, maintains, stops cleanly.
//! (No mount: the maintenance acts on the store; mounting is exercised by `kraken disk`.)

use kraken_core::profile::Profile;
use kraken_core::store::{SealConfig, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn env(tag: &str) -> Env {
    let root = std::env::temp_dir().join(format!("kraken-nfs-auto-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    Env { root, child: None }
}

fn settings() -> kraken_core::profile::Settings {
    let mut s = Profile::Balanced.settings();
    s.cache_bytes = 16 << 20;
    s.threads = 2;
    s
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn start(e: &mut Env, store: &Path, extra: &[&str]) -> (u32, u16) {
    let port = free_port();
    let log = fs::File::create(e.root.join(format!("server-{port}.log"))).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_kraken-nfs"))
        .arg(store).args(["--auto", "--port", &port.to_string(), "--status-every", "1"]).args(extra)
        .stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap();
    let pid = child.id();
    e.child = Some(child);
    wait_for(Duration::from_secs(30), || status(store).is_some_and(|s| s["pid"] == pid && s["state"] == "running")
        && std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(), "server up");
    (pid, port)
}

fn stop(e: &mut Env) -> std::process::ExitStatus {
    let mut c = e.child.take().unwrap();
    unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
    let t0 = Instant::now();
    loop {
        if let Some(s) = c.try_wait().unwrap() {
            return s;
        }
        assert!(t0.elapsed() < Duration::from_secs(60), "kraken-nfs did not stop after SIGTERM");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool, what: &str) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn status(store: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&fs::read(store.join("status.json")).ok()?).ok()
}

fn events(store: &Path, pid: u32) -> Vec<serde_json::Value> {
    fs::read_to_string(store.join("maintenance.log")).unwrap_or_default().lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|v| v["pid"] == pid).collect()
}

fn has(ev: &[serde_json::Value], name: &str) -> Option<serde_json::Value> {
    ev.iter().find(|v| v["event"] == name).cloned()
}

#[test]
fn auto_starts_publishes_status_and_stops_cleanly() {
    let mut e = env("basic");
    let store = e.root.join("store");
    drop(Store::create(&store, settings()).unwrap());
    let (pid, port) = start(&mut e, &store, &["--tick", "0.5"]);
    let s = status(&store).unwrap();
    assert_eq!((s["auto"].as_bool(), s["profile"].as_str(), s["port"].as_u64()), (Some(true), Some("auto"), Some(port as u64)));
    // auto: balanced, eco on battery / heat — applied to the engine live from the start.
    assert!(["balanced", "eco"].contains(&s["active_profile"].as_str().unwrap()));
    assert_eq!(s["base_profile"], s["active_profile"]);
    for f in ["logical_bytes", "on_disk_bytes", "saved_bytes", "ratio", "files", "hot_bytes", "reclaimable_bytes", "ingest_backlog_files", "ingest_backlog_bytes", "recompressed_saved_bytes", "recompressing", "compacting"] {
        assert!(s.get(f).is_some(), "status.json lacks {f}");
    }
    assert_eq!((s["realtime"].as_bool(), s["restart_needed"].as_bool()), (Some(true), Some(false)));
    assert!(s["maintenance"]["first_seen_ts"].as_i64().is_some());
    let fsid = fs::read_to_string(store.join("nfs-fsid")).unwrap();
    let start_ev = has(&events(&store, pid), "start").expect("start event");
    assert_eq!(start_ev["auto"], true);
    // status.json is refreshed.
    let t = s["updated_at_ms"].as_i64().unwrap();
    wait_for(Duration::from_secs(10), || status(&store).is_some_and(|s| s["updated_at_ms"].as_i64().unwrap() > t), "status refresh");

    assert!(stop(&mut e).success());
    let ev = events(&store, pid);
    assert!(has(&ev, "stopping").is_some());
    assert_eq!(has(&ev, "stop").expect("stop event")["clean"], true);
    assert_eq!(status(&store).unwrap()["state"], "stopped");
    assert!(!store.join("kraken.open").exists(), "unclean shutdown marker left behind");
    // Reopens at once; the handle generation is stable across restarts.
    drop(Store::open(&store, settings()).unwrap());
    let (pid2, _) = start(&mut e, &store, &[]);
    assert_ne!(pid, pid2);
    assert_eq!(fs::read_to_string(store.join("nfs-fsid")).unwrap(), fsid);
    assert!(stop(&mut e).success());
}

#[test]
fn auto_scrubs_and_trains_dictionaries_once() {
    let mut e = env("maint");
    let tree = e.root.join("tree");
    for i in 0..400 {
        let d = tree.join(format!("d{}", i % 10));
        fs::create_dir_all(&d).unwrap();
        let words = ["alpha", "beta", "gamma", "kraken", "volume", "chunk", "parity", "scrub", "value", "name"];
        let text: String = (0..(60 + i * 7 % 500)).map(|j| words[(i * 31 + j * 17) % words.len()]).collect::<Vec<_>>().join(" ");
        fs::write(d.join(format!("f{i}.txt")), format!("# note {i}\n{text}\n")).unwrap();
        fs::write(d.join(format!("f{i}.json")), format!("{{\"id\": {i}, \"items\": [\"{}\"]}}", text.replace(' ', "\", \""))).unwrap();
    }
    let store = e.root.join("store");
    {
        let st = Store::create(&store, settings()).unwrap();
        st.import_tree(&tree, "tree", |_| {}).unwrap();
    }
    let fast = ["--tick", "0.2", "--idle-secs", "0", "--scrub-every", "0", "--ignore-conditions", "--dict-min-files", "100"];
    let (pid, _) = start(&mut e, &store, &fast);
    wait_for(Duration::from_secs(60), || { let ev = events(&store, pid); has(&ev, "scrub_done").is_some() && has(&ev, "dicts_trained").is_some() }, "scrub and dictionaries");
    let ev = events(&store, pid);
    let scrub = has(&ev, "scrub_done").unwrap();
    assert_eq!(scrub["ok"], true, "{scrub}");
    assert!(scrub["chunks"].as_u64().unwrap() > 0);
    let dicts = has(&ev, "dicts_trained").unwrap();
    assert_eq!(dicts["small_files"], 800);
    assert!(fs::read_dir(store.join("dicts")).unwrap().count() >= 2);
    assert!(!store.join(".dict-sample").exists(), "training sample left behind");
    wait_for(Duration::from_secs(10), || status(&store).is_some_and(|s| s["maintenance"]["last_scrub"].is_string() && s["maintenance"]["dicts"].as_array().is_some_and(|d| d.len() >= 2)), "status shows maintenance");
    let m: serde_json::Value = serde_json::from_slice(&fs::read(store.join("maintenance.json")).unwrap()).unwrap();
    assert_eq!(m["health"], "OK");
    assert!(m["last_scrub_result"].as_str().unwrap().starts_with("ok"));
    assert!(stop(&mut e).success());

    // Dictionaries are write-once: a restart scrubs again (once per start with --scrub-every 0)
    // but never retrains; the store still verifies with them loaded.
    let before: Vec<_> = fs::read_dir(store.join("dicts")).unwrap().map(|d| fs::read(d.unwrap().path()).unwrap()).collect();
    let (pid2, _) = start(&mut e, &store, &fast);
    wait_for(Duration::from_secs(60), || has(&events(&store, pid2), "scrub_done").is_some(), "second scrub");
    std::thread::sleep(Duration::from_millis(600));
    let ev2 = events(&store, pid2);
    assert!(has(&ev2, "dicts_start").is_none(), "dictionaries retrained: {ev2:?}");
    assert_eq!(has(&ev2, "scrub_done").unwrap()["ok"], true);
    let after: Vec<_> = fs::read_dir(store.join("dicts")).unwrap().map(|d| fs::read(d.unwrap().path()).unwrap()).collect();
    assert_eq!(before, after);
    assert!(stop(&mut e).success());
}

#[test]
fn sighup_rereads_the_profile() {
    let mut e = env("hup");
    let store = e.root.join("store");
    drop(Store::create(&store, settings()).unwrap());
    let cfg = e.root.join("disk.toml");
    let mnt = e.root.join("mnt");
    let write_cfg = |p: &str| kraken_core::disk::DiskConfig { store: store.to_string_lossy().into_owned(), mountpoint: mnt.to_string_lossy().into_owned(), name: "T".into(), port: 11199, profile: p.into(), frontend: "auto".into(), jpeg_xl: false, fast_unpack: None, kext_features: vec![] }.save(&cfg).unwrap();
    write_cfg("balanced");
    let (pid, _) = start(&mut e, &store, &["--profile", "balanced", "--config", cfg.to_str().unwrap(), "--ignore-conditions"]);
    assert_eq!(status(&store).unwrap()["active_profile"], "balanced");
    // Every change applies live: engine profile (base_profile) switches, no restart is needed,
    // the process stays the same.
    for (p, active) in [("eco", "eco"), ("max", "max"), ("auto", "balanced"), ("balanced", "balanced")] {
        write_cfg(p);
        unsafe { libc::kill(pid as i32, libc::SIGHUP) };
        wait_for(Duration::from_secs(10), || status(&store).is_some_and(|s| s["pid"] == pid && s["profile"] == p && s["active_profile"] == active
            && s["base_profile"] == active && s["restart_needed"] == false), &format!("{p} applied live after SIGHUP"));
    }
    let ev = events(&store, pid);
    let reloads: Vec<_> = ev.iter().filter(|v| v["event"] == "profile_reload").collect();
    assert_eq!(reloads.len(), 4);
    assert!(reloads.iter().all(|v| v["applied"] == "live" && v["restart_needed"] == false), "{reloads:?}");
    assert!(has(&ev, "profile").is_some_and(|v| v["applied"] == "live"));
    assert!(has(&ev, "profile_apply_failed").is_none());
    assert!(stop(&mut e).success(), "SIGHUP must not terminate the server");
}

#[test]
fn a_profile_the_engine_refuses_live_restarts_the_server_at_once() {
    let mut e = env("refuse");
    let store = e.root.join("store");
    drop(Store::create(&store, settings()).unwrap());
    let cfg = e.root.join("disk.toml");
    let mnt = e.root.join("mnt");
    let write_cfg = |p: &str| kraken_core::disk::DiskConfig { store: store.to_string_lossy().into_owned(), mountpoint: mnt.to_string_lossy().into_owned(), name: "T".into(), port: 11199, profile: p.into(), frontend: "auto".into(), jpeg_xl: false, fast_unpack: None, kext_features: vec![] }.save(&cfg).unwrap();
    write_cfg("balanced");
    let port = free_port();
    let log = fs::File::create(e.root.join("server.log")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_kraken-nfs"))
        .arg(&store).args(["--auto", "--port", &port.to_string(), "--status-every", "1", "--profile", "balanced", "--config", cfg.to_str().unwrap(), "--ignore-conditions"])
        .env("KRAKEN_TEST_REFUSE_LIVE_PROFILE", "1")
        .stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap();
    let pid = child.id();
    wait_for(Duration::from_secs(30), || status(&store).is_some_and(|s| s["pid"] == pid && s["state"] == "running"), "server up");
    // Same base (auto = balanced): nothing to restart even though the engine refuses changes.
    write_cfg("auto");
    unsafe { libc::kill(pid as i32, libc::SIGHUP) };
    wait_for(Duration::from_secs(10), || status(&store).is_some_and(|s| s["profile"] == "auto"), "auto");
    assert!(child.try_wait().unwrap().is_none());
    // Another base refused live: a clean stop with EXIT_RESTART, immediately (no waiting for idle).
    write_cfg("eco");
    let t0 = Instant::now();
    unsafe { libc::kill(pid as i32, libc::SIGHUP) };
    let code = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s.code();
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "server did not exit for the restart");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(code, Some(kraken_core::disk::EXIT_RESTART));
    let ev = events(&store, pid);
    assert!(has(&ev, "profile_apply_failed").is_some_and(|v| v["restart"] == true), "{ev:?}");
    assert_eq!(has(&ev, "stop").expect("clean stop")["clean"], true);
    assert!(!store.join("kraken.open").exists());
    // The supervisor starts it again with the configured profile: it runs eco from the start.
    let (_, _) = start(&mut e, &store, &["--profile", "eco", "--ignore-conditions"]);
    let s = status(&store).unwrap();
    assert_eq!((s["base_profile"].as_str(), s["restart_needed"].as_bool()), (Some("eco"), Some(false)));
    assert!(stop(&mut e).success());
}

/// Hot files of every kind (incompressible noise, text, a file that dedups against another) are
/// ingested within seconds in EVERY profile — no 30 s / 2 min wait, no whole-file decline.
#[test]
fn realtime_ingest_in_every_profile_leaves_nothing_pending() {
    let mut e = env("realtime");
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let noise: Vec<u8> = (0..3_000_000).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
    let text: Vec<u8> = (0..3_000_000).map(|i| b"sealed away 0123456789\n"[i % 23]).collect();
    for profile in ["max", "balanced", "eco", "auto"] {
        let store = e.root.join(format!("store-{profile}"));
        {
            let st = Store::create(&store, settings()).unwrap();
            let root = kraken_core::meta::ROOT_INO;
            for (name, data) in [(&b"noise.bin"[..], &noise), (b"text.txt", &text), (b"noise-copy.bin", &noise)] {
                let (ino, _) = st.create_file(root, name, 0o644, false).unwrap();
                st.write_at(ino, 0, data).unwrap();
            }
            assert_eq!(st.stats().unwrap().hot_files, 3);
        }
        let t0 = Instant::now();
        let (pid, _) = start(&mut e, &store, &["--profile", profile, "--status-every", "0.5", "--ignore-conditions"]);
        wait_for(Duration::from_secs(15), || status(&store).is_some_and(|s| {
            s["pid"] == pid && s["hot_files"] == 0 && s["pending_files"] == 0 && s["pending_bytes"] == 0 && s["plain_files"] == 0
                && s["ingest_backlog_files"] == 0 && s["ingest_backlog_bytes"] == 0
        }), &format!("{profile}: everything ingested"));
        let secs = t0.elapsed().as_secs_f64();
        assert!(secs < 10.0, "{profile}: ingest took {secs:.1}s");
        let s = status(&store).unwrap();
        assert_eq!(s["realtime"], true);
        // The duplicate noise costs nothing: stored ≈ one noise copy + compressed text.
        let seg = s["segment_bytes"].as_u64().unwrap();
        assert!(seg < noise.len() as u64 + 600_000, "{profile}: {seg} segment bytes");
        let ev = events(&store, pid);
        assert!(ev.iter().filter(|v| v["event"] == "seal").map(|v| v["sealed"].as_u64().unwrap()).sum::<u64>() >= 3, "{profile}: {ev:?}");
        assert!(stop(&mut e).success());
    }
}

/// A deleted file's segments are returned within one compaction check (30 s by default), in
/// every profile, without any tuning flag.
#[test]
fn deleted_data_is_reclaimed_within_a_minute() {
    let mut e = env("reclaim");
    let store = e.root.join("store");
    {
        let st = Store::create(&store, settings()).unwrap();
        let root = kraken_core::meta::ROOT_INO;
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let (ino, _) = st.create_file(root, b"big.bin", 0o644, false).unwrap();
        let mut off = 0u64;
        let mut buf = vec![0u8; 8 << 20];
        while off < 320 << 20 {
            for b in buf.iter_mut() { x ^= x << 13; x ^= x >> 7; x ^= x << 17; *b = x as u8; }
            st.write_at(ino, off, &buf).unwrap();
            off += buf.len() as u64;
        }
        let r = st.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }).unwrap();
        assert_eq!(r.sealed, 1, "{r:?}");
        st.unlink(root, b"big.bin").unwrap();
        let x = st.stats().unwrap();
        assert!(x.garbage_bytes >= 320 << 20 && x.segment_bytes >= 320 << 20, "{x:?}");
    }
    let before = kraken_core::disk::SpaceStats::of_store(&Store::open(&store, settings()).unwrap()).unwrap().on_disk_bytes;
    let t0 = Instant::now();
    let (pid, _) = start(&mut e, &store, &["--profile", "eco", "--status-every", "0.5", "--ignore-conditions"]);
    wait_for(Duration::from_secs(60), || status(&store).is_some_and(|s| s["on_disk_bytes"].as_u64().unwrap() < 32 << 20), "space returned");
    let secs = t0.elapsed().as_secs_f64();
    let ev = events(&store, pid);
    let c = has(&ev, "compact").expect("compact event");
    assert!(c["reclaimed_bytes"].as_i64().unwrap() >= 300 << 20, "{c}");
    eprintln!("reclaimed {} MB in {secs:.1}s ({c})", before >> 20);
    assert!(stop(&mut e).success());
}

/// Idle deep recompression is scheduled only while the volume is idle, and its result lands in
/// the event log, maintenance.json and status.json.
#[test]
fn idle_recompression_runs_only_when_idle() {
    let mut e = env("recompress");
    let tree = e.root.join("tree");
    fs::create_dir_all(&tree).unwrap();
    for i in 0..50 {
        fs::write(tree.join(format!("f{i}.txt")), format!("{i} kraken recompression sample line\n").repeat(2000)).unwrap();
    }
    let store = e.root.join("store");
    {
        let st = Store::create(&store, settings()).unwrap();
        st.import_tree(&tree, "tree", |_| {}).unwrap();
    }
    // Never idle long enough: no recompression.
    let (pid, _) = start(&mut e, &store, &["--tick", "0.2", "--idle-secs", "3600", "--scrub-every", "604800", "--ignore-conditions"]);
    std::thread::sleep(Duration::from_secs(2));
    assert!(has(&events(&store, pid), "recompress_done").is_none());
    assert_eq!(status(&store).unwrap()["recompressing"], false);
    assert!(stop(&mut e).success());
    // Idle at once: runs, is recorded, and is not repeated while nothing changes.
    let (pid, _) = start(&mut e, &store, &["--tick", "0.2", "--idle-secs", "0", "--scrub-every", "604800", "--ignore-conditions", "--recompress-mb", "16"]);
    wait_for(Duration::from_secs(30), || has(&events(&store, pid), "recompress_done").is_some_and(|v| v["complete"] == true), "recompression run");
    let done = has(&events(&store, pid), "recompress_done").unwrap();
    assert!(done["calls"].as_u64().unwrap() >= 1 && done["bytes_after"].as_u64().unwrap() <= done["bytes_before"].as_u64().unwrap(), "{done}");
    wait_for(Duration::from_secs(10), || status(&store).is_some_and(|s| s["maintenance"]["last_recompress_ts"].as_i64().is_some()
        && s["recompressed_saved_bytes"] == s["maintenance"]["recompressed_saved_bytes"]), "status shows recompression");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(events(&store, pid).iter().filter(|v| v["event"] == "recompress_done").count(), 1, "repeated without changes");
    assert!(stop(&mut e).success());
}

/// Control-socket `usage` queries work on cold cache, concurrent callers, `--sort stored`,
/// `--refresh`, and streaming `--progress` without ever deadlocking.
#[test]
fn control_socket_usage_concurrent_and_progress() {
    let mut e = env("usage");
    let tree = e.root.join("tree");
    fs::create_dir_all(tree.join("sub")).unwrap();
    for i in 0..40 {
        fs::write(tree.join("sub").join(format!("f{i}.txt")), format!("sample line {i}\n").repeat(200)).unwrap();
    }
    let store = e.root.join("store");
    {
        let st = Store::create(&store, settings()).unwrap();
        st.import_tree(&tree, "data", |_| {}).unwrap();
    }
    let cfg_path = e.root.join("disk.toml");
    kraken_core::disk::DiskConfig {
        store: store.to_string_lossy().into_owned(),
        mountpoint: e.root.join("mnt").to_string_lossy().into_owned(),
        name: "T".into(),
        port: 11218,
        profile: "balanced".into(),
        jpeg_xl: false,
        fast_unpack: None,
        frontend: "auto".into(),
        kext_features: vec![],
    }
    .save(&cfg_path)
    .unwrap();
    let paths = kraken_core::disk::DiskPaths::new(&cfg_path).unwrap();
    let (_, _) = start(&mut e, &store, &["--tick", "0.5", "--idle-secs", "3600", "--scrub-every", "604800", "--ignore-conditions"]);

    // 4 concurrent cold requests (must coalesce via build_lock without self-deadlock).
    let mut threads = vec![];
    for i in 0..4 {
        let p = paths.clone();
        let sort = if i % 2 == 0 { Some("logical") } else { Some("stored") };
        threads.push(std::thread::spawn(move || {
            let cb = |_stage: &str, _pct: u8| {};
            kraken_core::disk::usage_with_progress(&p, "/", 3, 24, sort, false, Some(&cb)).unwrap()
        }));
    }
    for t in threads {
        let v = t.join().unwrap();
        assert_eq!(v["files"].as_u64(), Some(40), "{v}");
    }
    // Explicit refresh with progress streaming must also succeed promptly.
    let v = kraken_core::disk::usage_with_progress(&paths, "/data", 2, 24, Some("stored"), true, Some(&|_s, _p| {})).unwrap();
    assert_eq!(v["files"].as_u64(), Some(40), "{v}");
    assert!(stop(&mut e).success());
}

/// Control-socket `fast_unpack`, `fast_evict`, and live `set_option("fast_unpack", ...)` work
/// in NFS mode, publish `fast_unpack` in `status.json`, and clean `<store>/fast-cache` on stop.
#[test]
fn control_socket_fast_unpack_and_status() {
    let mut e = env("fastunpack");
    let store = e.root.join("store");
    let ino = {
        let st = Store::create(&store, settings()).unwrap();
        let (ino, _) = st.create_file(kraken_core::meta::ROOT_INO, b"asset.bin", 0o644, false).unwrap();
        let data: Vec<u8> = (0..(300 << 10)).map(|i| (i % 251) as u8).collect();
        st.write_at(ino, 0, &data).unwrap();
        let r = st.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }).unwrap();
        assert!(r.failed.is_empty());
        ino
    };
    let (_, _) = start(&mut e, &store, &["--tick", "0.5", "--idle-secs", "3600", "--scrub-every", "604800", "--ignore-conditions"]);
    // Enabled by default in NFS mode and reported in status.json.
    let s = status(&store).unwrap();
    assert_eq!(s["fast_unpack"]["enabled"], true, "{s}");
    assert_eq!(s["fast_unpack"]["cached_files"], 0);

    // Explicit unpack via control socket.
    let r = kraken_core::disk::send_control(&store, &serde_json::json!({"cmd": "fast_unpack", "ino": ino})).unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["unpacked"], true, "{r}");
    assert_eq!(r["fast_unpack"]["cached_files"], 1, "{r}");
    assert_eq!(r["fast_unpack"]["cached_bytes"], 300 << 10, "{r}");

    // Explicit eviction via control socket.
    let r = kraken_core::disk::send_control(&store, &serde_json::json!({"cmd": "fast_evict"})).unwrap();
    assert_eq!(r["evicted_files"], 1, "{r}");
    assert_eq!(r["fast_unpack"]["cached_files"], 0, "{r}");

    // Disable live via set_option, then re-enable via auto (null).
    let r = kraken_core::disk::send_control(&store, &serde_json::json!({"cmd": "set_option", "name": "fast_unpack", "value": false})).unwrap();
    assert_eq!(r["fast_unpack"], false, "{r}");
    assert!(kraken_core::disk::send_control(&store, &serde_json::json!({"cmd": "fast_unpack", "ino": ino})).is_err());
    let r = kraken_core::disk::send_control(&store, &serde_json::json!({"cmd": "set_option", "name": "fast_unpack", "value": null})).unwrap();
    assert_eq!(r["fast_unpack"], true, "{r}");
    let r = kraken_core::disk::send_control(&store, &serde_json::json!({"cmd": "fast_unpack", "ino": ino})).unwrap();
    assert_eq!(r["fast_unpack"]["cached_files"], 1, "{r}");
    assert!(store.join("fast-cache").exists());

    // Shutdown cleans fast-cache completely and finishes promptly.
    let t0 = Instant::now();
    assert!(stop(&mut e).success());
    assert!(t0.elapsed() < Duration::from_secs(5), "shutdown took {:?}", t0.elapsed());
    assert!(!store.join("fast-cache").exists(), "fast-cache must be cleaned on shutdown");
}

#[test]
fn nfsserve_xdr_rejects_oversize_lengths() {
    use nfsserve::xdr::XDR;
    use std::io::Cursor;

    let mut bytes = Vec::<u8>::new();
    let err = bytes.deserialize(&mut Cursor::new(&u32::MAX.to_be_bytes())).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(bytes.is_empty());

    let over_bytes = ((32u32 << 20) + 4).to_be_bytes();
    let err = bytes.deserialize(&mut Cursor::new(&over_bytes)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

    let mut words = Vec::<u32>::new();
    let over_words = 8_388_609u32.to_be_bytes();
    let err = words.deserialize(&mut Cursor::new(&over_words)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(words.is_empty());
}
