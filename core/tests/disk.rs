//! Kraken Disk: config, LaunchAgent plist, status JSON contract. Nothing here loads a launchd job
//! or mounts anything.

use kraken_core::disk::{self, DiskConfig, DiskPaths, DiskProfile, MaintenanceState, ServerStatus, SpaceStats, SupervisorState};
use kraken_core::profile::Profile;
use kraken_core::store::{SealConfig, Store};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tmp(tag: &str) -> Tmp {
    let root = std::env::temp_dir().join(format!("kraken-disk-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    Tmp(root)
}

fn config_in(root: &Path, profile: &str) -> DiskConfig {
    DiskConfig {
        store: root.join("store").to_string_lossy().into_owned(),
        mountpoint: root.join("Test Disk").to_string_lossy().into_owned(),
        name: "Test Disk".into(),
        port: 11199,
        profile: profile.into(),
        frontend: "auto".into(),
        jpeg_xl: false,
        fast_unpack: None,
        kext_features: vec![],
    }
}

/// A label no real agent uses; the tests never bootstrap it.
const LABEL: &str = "com.kraken.disktest-never-loaded";

#[test]
fn config_roundtrip_defaults_and_validation() {
    let t = tmp("cfg");
    let path = t.0.join("cfg/disk.toml");
    let c = config_in(&t.0, "auto");
    c.save(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# Kraken Disk"), "{text}");
    assert_eq!(DiskConfig::load(&path).unwrap(), c);

    // Only the profile line changes.
    let c2 = disk::set_profile_in_config(&path, DiskProfile::Eco).unwrap();
    assert_eq!(c2, DiskConfig { profile: "eco".into(), ..c.clone() });
    assert_eq!(DiskConfig::load(&path).unwrap(), c2);

    // Defaults: store under ~/Library/Kraken, mountpoint ~/Kraken Disk, port 11111, profile auto.
    let d = DiskConfig::defaults().unwrap();
    let home = kraken_core::service::home_dir().unwrap();
    assert_eq!(d.store_path().unwrap(), home.join("Library/Kraken/Disk"));
    assert_eq!(d.mountpoint_path().unwrap(), home.join("Kraken Disk"));
    assert_eq!((d.name.as_str(), d.port, d.profile.as_str()), ("Kraken Disk", 11111, "auto"));
    assert_eq!(DiskPaths::default_config().unwrap(), home.join("Library/Application Support/Kraken/disk.toml"));

    // ~/ paths and omitted port/profile.
    let p = DiskConfig::parse("store = \"~/S\"\nmountpoint = \"~/M\"\nname = \"M\"\n").unwrap();
    assert_eq!((p.store_path().unwrap(), p.port, p.disk_profile()), (home.join("S"), 11111, DiskProfile::Auto));

    let bad = |edit: &dyn Fn(&mut DiskConfig)| {
        let mut b = c.clone();
        edit(&mut b);
        b.validate().is_err() && b.save(&t.0.join("bad.toml")).is_err()
    };
    assert!(bad(&|b| b.profile = "turbo".into()));
    assert!(bad(&|b| b.port = 80));
    assert!(bad(&|b| b.name = "a/b".into()));
    assert!(bad(&|b| b.name = " ".into()));
    assert!(bad(&|b| b.store = "relative/store".into()));
    assert!(bad(&|b| b.store = t.0.join("Test Disk/inner").to_string_lossy().into_owned()));
    assert!(DiskConfig::parse("store = \"/a\"\nmountpoint = \"/b\"\nname = \"x\"\ncolour = \"red\"\n").is_err(), "unknown keys are rejected");

    let paths = DiskPaths::new(&path).unwrap();
    assert_eq!(paths.state, t.0.join("cfg/disk-state.json"));
    assert_eq!(paths.lock, t.0.join("cfg/disk.lock"));
    assert_eq!(paths.log, t.0.join("cfg/disk.log"));
    assert_eq!(paths.agent_bin_dir("x.y"), t.0.join("cfg/bin/x.y"));
}

/// `kraken disk set-option kext-<feature> on|off`: the built-in kext features are on without an
/// entry; "off" records "no-<feature>" (table order), "on" removes it; an empty list is not
/// written (older versions reject unknown keys); unknown names and values are refused.
#[test]
fn kext_features_are_built_in_and_switched_off_per_disk() {
    let t = tmp("kextfeat");
    let path = t.0.join("cfg/disk.toml");
    config_in(&t.0, "auto").save(&path).unwrap();
    let paths = DiskPaths::new(&path).unwrap();
    let all: Vec<String> = ["async-writes", "neg-cache", "attr-identity", "clone", "renamex", "attr-reply", "complete-dirs"].iter().map(|s| s.to_string()).collect();
    assert_eq!(disk::effective_kext_features(&[]), all, "built in");
    assert!(!fs::read_to_string(&path).unwrap().lines().any(|l| l.starts_with("kext_features")));
    let r = disk::set_option(&paths, "kext-neg-cache", "on").unwrap();
    assert!(r.contains("on -> on") && r.contains("next mounted"), "{r}");
    assert!(DiskConfig::load(&path).unwrap().kext_features.is_empty(), "a built-in feature needs no entry");
    disk::set_option(&paths, "kext-attr-identity", "off").unwrap();
    let r = disk::set_option(&paths, "kext-async-writes", "off").unwrap();
    assert!(r.contains("on -> off"), "{r}");
    let c = DiskConfig::load(&path).unwrap();
    assert_eq!(c.kext_features, vec!["no-async-writes".to_string(), "no-attr-identity".to_string()]);
    assert_eq!(disk::effective_kext_features(&c.kext_features), vec!["neg-cache".to_string(), "clone".to_string(), "renamex".to_string(), "attr-reply".to_string(), "complete-dirs".to_string()]);
    assert!(disk::set_option(&paths, "kext-turbo", "on").is_err());
    assert!(disk::set_option(&paths, "kext-neg-cache", "maybe").is_err());
    disk::set_option(&paths, "kext-async-writes", "on").unwrap();
    disk::set_option(&paths, "kext-attr-identity", "on").unwrap();
    let c = DiskConfig::load(&path).unwrap();
    assert!(c.kext_features.is_empty());
    assert!(!fs::read_to_string(&path).unwrap().lines().any(|l| l.starts_with("kext_features")), "an empty list is not written");
    assert_eq!(c, config_in(&t.0, "auto"));
    // Entries written by the 28 Sep opt-in daemon name built-in features: harmless.
    assert_eq!(disk::effective_kext_features(&["async-writes".into(), "neg-cache".into()]), all);
    assert_eq!(disk::effective_kext_features(&["future-thing".into()]).last().map(String::as_str), Some("future-thing"), "unknown kept for the daemon to report");
}

#[test]
fn profiles_parse_and_map_to_a_base() {
    for (s, base) in [("auto", Profile::Balanced), ("max", Profile::Max), ("balanced", Profile::Balanced), ("eco", Profile::Eco)] {
        let p = DiskProfile::parse(s).unwrap();
        assert_eq!(p.as_str(), s);
        assert_eq!(p.base(), base);
        assert_eq!(disk::profile_name(base), if s == "auto" { "balanced" } else { s });
    }
    assert!(DiskProfile::parse("fast").is_err());
    assert_eq!(disk::mount_spec("Kraken Disk"), "127.0.0.1:/Kraken Disk");
    let o = disk::mount_options(11190);
    for want in ["vers=3", "tcp", "port=11190", "mountport=11190", "locallocks", "soft", "noatime", "rsize=1048576", "wsize=1048576", "readahead=64", "rdirplus"] {
        assert!(o.split(',').any(|x| x == want), "{want} missing from {o}");
    }
}

#[test]
fn launch_agent_plist_lints_and_has_the_contract() {
    let t = tmp("plist");
    let label = "com.kraken.disktest-plist";
    let program = t.0.join("bin & co/kraken");
    let config = t.0.join("cfg <x>/disk.toml");
    let log = t.0.join("disk.log");
    let body = disk::render_plist(label, &program, &config, &log);
    let file = t.0.join(format!("{label}.plist"));
    fs::write(&file, &body).unwrap();
    let lint = Command::new("/usr/bin/plutil").arg("-lint").arg(&file).output().unwrap();
    assert!(lint.status.success(), "{}", String::from_utf8_lossy(&lint.stdout));
    let json = Command::new("/usr/bin/plutil").args(["-convert", "json", "-o", "-"]).arg(&file).output().unwrap();
    assert!(json.status.success());
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v["Label"], label);
    let args: Vec<String> = v["ProgramArguments"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect();
    assert_eq!(args, vec![program.to_string_lossy().into_owned(), "--config".into(), config.to_string_lossy().into_owned(), "disk".into(), "serve".into()]);
    assert_eq!(v["RunAtLoad"], true);
    assert_eq!(v["KeepAlive"]["SuccessfulExit"], false);
    assert_eq!(v["ProcessType"], "Interactive");
    assert!(v["ExitTimeOut"].as_i64().unwrap() >= 60);
    assert_eq!(v["StandardErrorPath"], log.to_string_lossy().as_ref());
    fs::remove_file(&file).unwrap();
    assert!(disk::plist_path(label).unwrap().ends_with(format!("Library/LaunchAgents/{label}.plist")));
    assert!(disk::plist_path("bad label").is_err());
}

/// A store with one sealed compressible file and one hot file.
fn populated_store(root: &Path) -> (u64, u64) {
    let mut s = Profile::Balanced.settings();
    s.cache_bytes = 16 << 20;
    s.threads = 2;
    let st = Store::create(root, s).unwrap();
    let text: Vec<u8> = (0..300_000).map(|i| b"kraken disk status contract 0123456789\n"[i % 39]).collect();
    let (a, _) = st.create_file(kraken_core::meta::ROOT_INO, b"a.txt", 0o644, false).unwrap();
    st.write_at(a, 0, &text).unwrap();
    st.seal_pass(&SealConfig { seal_after: std::time::Duration::ZERO, ..Default::default() }).unwrap();
    let (b, _) = st.create_file(kraken_core::meta::ROOT_INO, b"b.bin", 0o644, false).unwrap();
    st.write_at(b, 0, &[7u8; 5000]).unwrap();
    (2, 305_000)
}

const STATUS_FIELDS: &[&str] = &[
    "mounted", "mountpoint", "name", "profile", "logical_bytes", "on_disk_bytes", "saved_bytes", "ratio", "files", "hot_bytes",
    "reclaimable_bytes", "last_scrub", "last_scrub_result", "health", "server_pid", "server_running", "active_profile", "restart_pending",
    "realtime", "ingest_backlog_files", "ingest_backlog_bytes", "recompressed_saved_bytes", "sealing", "compacting", "recompressing",
    "frontend", "frontend_config", "frontend_fallback",
];

fn keys(v: &serde_json::Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

#[test]
fn status_json_shape_without_a_server() {
    let t = tmp("status");
    let cfg_path = t.0.join("cfg/disk.toml");
    let paths = DiskPaths::new(&cfg_path).unwrap();

    // Not set up yet.
    let st = disk::status(&paths, LABEL).unwrap();
    assert!(!st.configured && !st.mounted && !st.agent_loaded && !st.installed);

    let (files, logical) = populated_store(&t.0.join("store"));
    config_in(&t.0, "eco").save(&cfg_path).unwrap();
    let st = disk::status(&paths, LABEL).unwrap();
    assert!(st.configured);
    assert_eq!(st.source, "store");
    assert!(!st.mounted && !st.server_running && st.server_pid.is_none() && st.supervisor_pid.is_none());
    assert_eq!((st.space.files, st.space.logical_bytes), (files, logical));
    assert_eq!(st.space.hot_files, 1);
    assert_eq!(st.space.hot_bytes, 5000);
    // No seal pass was ever recorded: the hot file is pending, nothing is judged plain.
    assert_eq!((st.space.pending_files, st.space.pending_bytes, st.space.plain_files, st.space.plain_bytes), (1, 5000, 0, 0));
    assert_eq!(st.space.on_disk_bytes, st.space.segment_bytes + st.space.parity_bytes + st.space.hot_disk_bytes + st.space.metadata_bytes);
    assert_eq!(st.health, "OK");
    assert_eq!((st.profile.as_str(), st.name.as_str(), st.port), ("eco", "Test Disk", 11199));
    assert!(st.last_scrub.is_none());
    // No server: the not-yet-ingested hot file is the backlog the server takes at once on start.
    assert!(st.realtime && !st.restart_pending);
    assert_eq!((st.ingest_backlog_files, st.ingest_backlog_bytes, st.recompressed_saved_bytes), (1, 5000, 0));

    let v = serde_json::to_value(&st).unwrap();
    let k = keys(&v);
    for f in STATUS_FIELDS {
        assert!(k.contains(*f), "disk status --json lacks {f}: {k:?}");
    }
    // Every SpaceStats field is a top-level status field (flattened, same names).
    let space = keys(&serde_json::to_value(SpaceStats::default()).unwrap());
    assert!(space.is_subset(&k), "{:?}", space.difference(&k).collect::<Vec<_>>());

    // Maintenance state feeds last_scrub / health.
    let m = MaintenanceState { last_scrub_ts: Some(1_800_000_000), last_scrub: Some("2027-01-15T08:00:00Z".into()), last_scrub_result: Some("errors: 1 problem(s)".into()), health: "errors".into(), recompressed_saved_bytes: 12345, ..Default::default() };
    m.save(&t.0.join("store")).unwrap();
    let st = disk::status(&paths, LABEL).unwrap();
    assert_eq!((st.health.as_str(), st.last_scrub_ts, st.last_scrub_result.as_deref()), ("errors", Some(1_800_000_000), Some("errors: 1 problem(s)")));
    assert_eq!(st.recompressed_saved_bytes, 12345);

    // A supervisor state file from a version that deferred restarts still parses; a stale
    // restart_pending of a dead supervisor is not reported (profiles apply live now).
    let legacy = r#"{"pid": 999999, "server_profile": "balanced", "restart_pending": "eco", "restart_deferred_since": 1800000000, "mounted": false}"#;
    fs::write(&paths.state, legacy).unwrap();
    assert_eq!(SupervisorState::load(&paths.state).restart_pending.as_deref(), Some("eco"));
    assert!(!disk::status(&paths, LABEL).unwrap().restart_pending);
    fs::remove_file(&paths.state).unwrap();

    // A status file whose writer is gone is not trusted over the store itself.
    let dead = ServerStatus { pid: 999_999, state: "running".into(), active_profile: "eco".into(), space: SpaceStats { files: 77, ..Default::default() }, ..Default::default() };
    dead.write(&t.0.join("store")).unwrap();
    let st = disk::status(&paths, LABEL).unwrap();
    assert_eq!((st.source.as_str(), st.space.files), ("store", files));

    // Missing store.
    fs::remove_dir_all(t.0.join("store")).unwrap();
    let st = disk::status(&paths, LABEL).unwrap();
    assert_eq!(st.health, "errors");
    assert!(st.error.unwrap().contains("no store"));
}

#[test]
fn stats_json_and_disk_status_json_share_field_names() {
    let t = tmp("cli");
    let (files, logical) = populated_store(&t.0.join("store"));
    let cfg_path = t.0.join("cfg/disk.toml");
    config_in(&t.0, "balanced").save(&cfg_path).unwrap();
    let kraken = env!("CARGO_BIN_EXE_kraken");
    let run = |args: &[&str]| -> serde_json::Value {
        let out = Command::new(kraken).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stdout)))
    };
    let stats = run(&["stats", t.0.join("store").to_str().unwrap(), "--json"]);
    let status = run(&["--config", cfg_path.to_str().unwrap(), "disk", "status", "--json", "--label", LABEL]);
    assert_eq!(keys(&stats), keys(&serde_json::to_value(SpaceStats::default()).unwrap()));
    let (sk, dk) = (keys(&stats), keys(&status));
    assert!(sk.is_subset(&dk), "missing in disk status: {:?}", sk.difference(&dk).collect::<Vec<_>>());
    for f in ["files", "logical_bytes", "hot_bytes", "hot_files", "segment_bytes", "unique_chunks"] {
        assert_eq!(stats[f], status[f], "{f}");
    }
    assert_eq!((stats["files"].as_u64().unwrap(), stats["logical_bytes"].as_u64().unwrap()), (files, logical));
    assert_eq!(status["configured"], true);
    assert_eq!(status["mounted"], false);
    assert_eq!(status["profile"], "balanced");

    // Profile changes without a running disk only touch the config.
    let out = Command::new(kraken).args(["--config", cfg_path.to_str().unwrap(), "disk", "set-profile", "auto"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("next start"));
    assert_eq!(DiskConfig::load(&cfg_path).unwrap().profile, "auto");
    let out = Command::new(kraken).args(["--config", cfg_path.to_str().unwrap(), "disk", "set-profile", "turbo"]).output().unwrap();
    assert!(!out.status.success());

    // setup/start report their stage on stdout as `progress: <stage>` lines.
    let missing = t.0.join("nope/disk.toml");
    let out = Command::new(kraken).args(["--config", missing.to_str().unwrap(), "disk", "start", "--label", LABEL, "--wait", "1"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).lines().next().is_some_and(|l| l == "progress: checking configuration"), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn server_status_file_roundtrip_is_flat() {
    let t = tmp("srv");
    let s = ServerStatus {
        pid: 42,
        state: "running".into(),
        profile: "auto".into(),
        active_profile: "eco".into(),
        base_profile: "eco".into(),
        realtime: true,
        ingest_backlog_files: 2,
        ingest_backlog_bytes: 7 << 20,
        recompressed_saved_bytes: 99,
        space: SpaceStats { files: 3, logical_bytes: 1000, on_disk_bytes: 400, saved_bytes: 600, ratio: 2.5, ..Default::default() },
        maintenance: MaintenanceState { health: "repairing".into(), recompressed_saved_bytes: 99, ..Default::default() },
        ..Default::default()
    };
    s.write(&t.0).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&fs::read(t.0.join("status.json")).unwrap()).unwrap();
    assert_eq!(v["logical_bytes"], 1000);
    assert_eq!(v["ratio"], 2.5);
    assert_eq!(v["maintenance"]["health"], "repairing");
    assert_eq!((v["realtime"].as_bool(), v["restart_needed"].as_bool(), v["ingest_backlog_bytes"].as_u64(), v["recompressed_saved_bytes"].as_u64()), (Some(true), Some(false), Some(7 << 20), Some(99)));
    // A status file of a server before the real-time engine (no backlog fields) still loads.
    let old: ServerStatus = serde_json::from_str(r#"{"pid": 7, "state": "running", "restart_needed": true, "pending_files": 3}"#).unwrap();
    assert!(!old.realtime && old.restart_needed && old.ingest_backlog_files == 0 && old.space.pending_files == 3);
    let back = ServerStatus::load(&t.0).unwrap();
    assert_eq!((back.pid, back.space.clone(), back.maintenance.health()), (42, s.space.clone(), "repairing"));
    assert!(!back.server_alive(), "pid 42 is not a kraken-nfs");
    assert_eq!(MaintenanceState::default().health(), "OK");
}

#[test]
fn maintenance_log_is_json_lines_and_rotates() {
    let t = tmp("log");
    let log = t.0.join("maintenance.log");
    for i in 0..12 {
        disk::log_event_to(&log, 600, "scrub_done", serde_json::json!({"i": i, "ok": true})).unwrap();
    }
    let rotated = t.0.join("maintenance.log.1");
    assert!(rotated.exists(), "log was not rotated");
    for f in [&log, &rotated] {
        for line in fs::read_to_string(f).unwrap().lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["event"], "scrub_done");
            assert!(v["ts"].as_str().unwrap().ends_with('Z') && v["t"].as_i64().unwrap() > 1_700_000_000 && v["pid"].as_u64().is_some());
        }
    }
    let last: serde_json::Value = serde_json::from_str(fs::read_to_string(&log).unwrap().lines().last().unwrap()).unwrap();
    assert_eq!(last["i"], 11);
    disk::log_event(&t.0, "start", serde_json::json!({})).unwrap();
}

#[test]
fn mount_table_and_process_probes() {
    let root = disk::mount_at(Path::new("/")).expect("/ is mounted");
    assert_eq!(root.fstype, "apfs");
    let t = tmp("mnt");
    assert!(disk::mount_at(&t.0).is_none());
    assert!(!disk::nfs_mounted_at(&t.0));
    // /tmp is a symlink to /private/tmp: the parent is resolved, the leaf is not touched.
    assert_eq!(disk::resolve_mountpoint(Path::new("/tmp/x-kraken-none")), PathBuf::from("/private/tmp/x-kraken-none"));
    assert!(disk::pid_alive(std::process::id()));
    assert!(!disk::pid_alive(0));
    let me = disk::process_path(std::process::id()).unwrap();
    assert!(disk::is_process_named(std::process::id(), me.file_name().unwrap().to_str().unwrap()));
    assert!(!disk::is_process_named(std::process::id(), "kraken-nfs"));
    let out = disk::output_with_timeout(Command::new("/bin/sleep").arg("5"), std::time::Duration::from_millis(200));
    assert!(out.unwrap_err().to_string().contains("timed out"));
    // Not a mount point: nothing to report.
    assert!(disk::open_files_on(&t.0).unwrap().is_empty());
    // libproc scan (no file system access): a file this process holds open on the data volume is
    // not reported for itself, but a child's open file and working directory are.
    let data = disk::mount_at(Path::new("/System/Volumes/Data")).expect("data volume");
    let held = t.0.join("held.txt");
    fs::write(&held, b"x").unwrap();
    let mut child = Command::new("/bin/sleep").arg("30").current_dir(&t.0).stdin(fs::File::open(&held).unwrap()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let open = disk::open_files_on(&data.on).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let tag = format!("[{}]", child.id());
    let real = fs::canonicalize(&t.0).unwrap();
    assert!(open.iter().any(|l| l.contains(&tag) && l.ends_with("held.txt")), "child's open file not found: {:?}", open.iter().filter(|l| l.contains(&tag)).collect::<Vec<_>>());
    assert!(open.iter().any(|l| l.contains(&tag) && l.contains(" cwd: ") && l.ends_with(real.to_str().unwrap())), "child's cwd not found");
    assert!(!open.iter().any(|l| l.contains(&format!("[{}]", std::process::id()))));
    // Development layout: core/target/<profile>/kraken → nfs/target/<profile>/kraken-nfs.
    let exe = Path::new(env!("CARGO_BIN_EXE_kraken"));
    let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../nfs/target").join(exe.parent().unwrap().file_name().unwrap()).join("kraken-nfs");
    if dev.is_file() && std::env::var_os("KRAKEN_NFS_BIN").is_none() {
        assert_eq!(fs::canonicalize(disk::locate_nfs_bin(exe).unwrap()).unwrap(), fs::canonicalize(dev).unwrap());
    }
}

#[test]
fn setup_rename_keeps_the_mountpoint_of_an_existing_disk() {
    let home = kraken_core::service::home_dir().unwrap();
    let opts = |name: Option<&str>, mnt: Option<&str>| disk::SetupOptions { name: name.map(Into::into), mountpoint: mnt.map(PathBuf::from), ..Default::default() };
    let first = disk::merge_setup(None, &opts(Some("Alpha Disk"), None)).unwrap();
    assert_eq!(first.mountpoint_path().unwrap(), home.join("Alpha Disk"));
    let renamed = disk::merge_setup(Some(&first), &opts(Some("Beta Disk"), None)).unwrap();
    assert_eq!((renamed.name.as_str(), renamed.mountpoint_path().unwrap()), ("Beta Disk", home.join("Alpha Disk")), "links into the disk keep working");
    assert_eq!(renamed.store, first.store, "a rename keeps the store");
    let custom = disk::merge_setup(Some(&first), &opts(None, Some("/private/tmp/kraken-custom-mnt"))).unwrap();
    let kept = disk::merge_setup(Some(&custom), &opts(Some("Gamma Disk"), None)).unwrap();
    assert_eq!((kept.name.as_str(), kept.mountpoint_path().unwrap()), ("Gamma Disk", PathBuf::from("/private/tmp/kraken-custom-mnt")));
}

#[test]
fn appledouble_entries_are_not_counted_as_user_files() {
    let t = tmp("appledouble");
    let mut s = Profile::Balanced.settings();
    s.cache_bytes = 16 << 20;
    s.threads = 2;
    let st = Store::create(&t.0.join("store"), s).unwrap();
    let root = kraken_core::meta::ROOT_INO;
    let (a, _) = st.create_file(root, b"a.txt", 0o644, false).unwrap();
    st.write_at(a, 0, b"hello").unwrap();
    let (ad, _) = st.create_file(root, b"._a.txt", 0o644, false).unwrap();
    st.write_at(ad, 0, &[0u8; 4096]).unwrap();
    let (d, _) = st.mkdir(root, b"._not_appledouble_dir", 0o755).unwrap();
    st.create_file(d, b"._b", 0o644, false).unwrap();
    let x = st.stats().unwrap();
    assert_eq!((x.files, x.appledouble_files), (3, 2));
    let space = SpaceStats::from(&x);
    assert_eq!((space.files, space.appledouble_files), (1, 2));
    assert_eq!(space.logical_bytes, 5 + 4096, "their bytes still count as stored data");
}

/// Real-time sealing never declines a whole file: incompressible data is ingested too (per-chunk
/// Raw), deduplicated, and after a pass nothing is pending or "kept as is" — also after reopen.
#[test]
fn realtime_seal_leaves_nothing_pending_or_plain() {
    let t = tmp("split");
    let root_path = t.0.join("store");
    let settings = || {
        let mut s = Profile::Balanced.settings();
        s.cache_bytes = 16 << 20;
        s.threads = 2;
        s
    };
    let st = Store::create(&root_path, settings()).unwrap();
    let root = kraken_core::meta::ROOT_INO;
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let noise: Vec<u8> = (0..300_000).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
    let text: Vec<u8> = (0..300_000).map(|i| b"compressible split text 0123456789\n"[i % 35]).collect();
    let (a, _) = st.create_file(root, b"noise.bin", 0o644, false).unwrap();
    st.write_at(a, 0, &noise).unwrap();
    let (b, _) = st.create_file(root, b"text.txt", 0o644, false).unwrap();
    st.write_at(b, 0, &text).unwrap();
    let before = SpaceStats::of_store(&st).unwrap();
    assert_eq!((before.pending_files, before.pending_bytes, before.plain_files), (2, 600_000, 0), "nothing ingested yet");
    assert_eq!(st.ingest_backlog(), (2, 600_000));
    let now = SealConfig { seal_after: std::time::Duration::ZERO, ..SealConfig::realtime() };
    let r = st.seal_pass(&now).unwrap();
    assert_eq!((r.sealed, r.declined), (2, 0), "{r:?}");
    let space = SpaceStats::of_store(&st).unwrap();
    assert_eq!((space.hot_files, space.pending_files, space.plain_files, space.plain_bytes), (0, 0, 0, 0));
    assert_eq!(st.ingest_backlog(), (0, 0));
    // Noise costs about its size (Raw), the text almost nothing; a second copy of the noise is free.
    assert!(space.segment_bytes < 300_000 + 60_000, "{space:?}");
    let (c, _) = st.create_file(root, b"noise-copy.bin", 0o644, false).unwrap();
    st.write_at(c, 0, &noise).unwrap();
    assert_eq!(st.ingest_backlog(), (1, 300_000));
    st.seal_pass(&now).unwrap();
    let dedup = SpaceStats::of_store(&st).unwrap();
    assert!(dedup.segment_bytes < space.segment_bytes + 20_000, "{dedup:?} vs {space:?}");
    // Rewriting part of a sealed file is ingested the same way (overlay ranges only).
    st.write_at(a, 0, &text[..1000]).unwrap();
    assert!(st.ingest_backlog().0 >= 1);
    st.seal_pass(&now).unwrap();
    drop(st);

    let st = Store::open(&root_path, settings()).unwrap();
    let reopened = SpaceStats::of_store(&st).unwrap();
    assert_eq!((reopened.pending_files, reopened.pending_bytes, reopened.plain_files, reopened.cow_files), (0, 0, 0, 0), "{reopened:?}");
    assert_eq!(st.ingest_backlog(), (0, 0));
    let mut buf = vec![0u8; 2000];
    st.read_at(a, 0, &mut buf).unwrap();
    assert_eq!((&buf[..1000], &buf[1000..]), (&text[..1000], &noise[1000..2000]));
}

#[test]
fn frontend_config_old_and_new_files_and_kext_detection() {
    use disk::{Frontend, KextCheck};
    let t = tmp("frontend");
    let path = t.0.join("disk.toml");
    // A config written before front-ends existed: auto.
    let old = "store = \"/a/store\"\nmountpoint = \"/b/mnt\"\nname = \"Old\"\nport = 11111\nprofile = \"eco\"\n";
    let c = DiskConfig::parse(old).unwrap();
    assert_eq!((c.frontend.as_str(), c.disk_frontend()), ("auto", Frontend::Auto));
    // Saved while auto: no frontend key, so versions without front-ends still read it.
    c.save(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(!text.lines().any(|l| l.starts_with("frontend")), "{text}");
    assert_eq!(DiskConfig::load(&path).unwrap(), c);
    for f in ["kext", "nfs"] {
        let n = DiskConfig { frontend: f.into(), ..c.clone() };
        n.save(&path).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains(&format!("frontend = \"{f}\"")));
        assert_eq!(DiskConfig::load(&path).unwrap(), n);
        assert_eq!(Frontend::parse(f).unwrap().as_str(), f);
    }
    assert!(DiskConfig::parse(&format!("{old}frontend = \"fuse\"\n")).is_err());
    assert!(DiskConfig { frontend: "fuse".into(), ..c.clone() }.save(&path).is_err());

    // Kext detection: device node + executable mount helper.
    let (dev, helper) = (t.0.join("krakenfs0"), t.0.join("mount_krakenfs"));
    assert!(matches!(disk::kext_check_at(&dev, &helper), KextCheck::NotLoaded(_)));
    fs::write(&dev, b"").unwrap();
    assert!(matches!(disk::kext_check_at(&dev, &helper), KextCheck::Unusable(_)));
    fs::write(&helper, b"#!/bin/sh\nexit 1\n").unwrap();
    assert!(matches!(disk::kext_check_at(&dev, &helper), KextCheck::Unusable(_)), "not executable");
    fs::set_permissions(&helper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert_eq!(disk::kext_check_at(&dev, &helper), KextCheck::Ready);

    // Resolution: auto without a kext is plain NFS; asking for the kext without one is a fallback.
    let absent = KextCheck::NotLoaded("x".into());
    let broken = KextCheck::Unusable("no helper".into());
    assert_eq!(Frontend::Auto.resolve_with(&KextCheck::Ready), (Frontend::Kext, None));
    assert_eq!(Frontend::Auto.resolve_with(&absent), (Frontend::Nfs, None));
    assert_eq!(Frontend::Auto.resolve_with(&broken), (Frontend::Nfs, Some("no helper".into())));
    assert!(Frontend::Kext.resolve_with(&absent).1.unwrap().contains("requested but unavailable"));
    assert_eq!(Frontend::Nfs.resolve_with(&KextCheck::Ready), (Frontend::Nfs, None));
    // This Mac has no krakenfs kext loaded (until the user installs it and reboots).
    if !Path::new(disk::KFS_DEVICE).exists() && std::env::var_os("KRAKEN_KFS_DEVICE").is_none() {
        assert_eq!(Frontend::Auto.resolve(), (Frontend::Nfs, None));
    }
    assert!(!disk::disk_mounted_at(&t.0) && disk::serving_frontend(&t.0).is_none() && !disk::kfs_mounted_at(&t.0));

    // `set-frontend` on a disk that is not running only edits the config.
    let cfg_path = t.0.join("cfg/disk.toml");
    config_in(&t.0, "auto").save(&cfg_path).unwrap();
    let kraken = env!("CARGO_BIN_EXE_kraken");
    let out = Command::new(kraken).args(["--config", cfg_path.to_str().unwrap(), "disk", "set-frontend", "nfs", "--label", LABEL]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("auto -> nfs (disk not running"), "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(DiskConfig::load(&cfg_path).unwrap().frontend, "nfs");
    let out = Command::new(kraken).args(["--config", cfg_path.to_str().unwrap(), "disk", "set-frontend", "fuse", "--label", LABEL]).output().unwrap();
    assert!(!out.status.success());
    let st = disk::status(&DiskPaths::new(&cfg_path).unwrap(), LABEL).unwrap();
    assert_eq!((st.frontend, st.frontend_config.as_str(), st.frontend_fallback), (None, "nfs", None));
}

/// The real supervisor (`kraken disk serve`, run directly — no launchd job) with a fake kext: a
/// device node that exists and a mount helper that fails. The kext front-end is tried
/// `KEXT_ATTEMPTS` times, then the disk falls back to NFS and mounts; status says so. A
/// kraken-nfs without the kext front-end (it ignores `--frontend` and serves NFS) is detected at
/// once. Test config in a temp dir, port 11221, nothing touches the user's disk.
#[test]
fn a_failing_kext_front_end_falls_back_to_nfs_and_the_disk_mounts() {
    let exe = Path::new(env!("CARGO_BIN_EXE_kraken"));
    let nfs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../nfs/target").join(exe.parent().unwrap().file_name().unwrap()).join("kraken-nfs");
    if !nfs.is_file() {
        eprintln!("skipped: build nfs/ first ({} missing)", nfs.display());
        return;
    }
    let t = tmp("kextfallback");
    let store = t.0.join("store");
    drop(Store::create(&store, disk::light_settings()).unwrap());
    let cfg_path = t.0.join("cfg/disk.toml");
    let cfg = DiskConfig { mountpoint: t.0.join("Kext Test Disk").to_string_lossy().into_owned(), name: "Kext Test Disk".into(), port: 11221, ..config_in(&t.0, "balanced") };
    cfg.save(&cfg_path).unwrap();
    let paths = DiskPaths::new(&cfg_path).unwrap();
    let mnt = cfg.mountpoint_path().unwrap();
    let (dev, helper, wrapper) = (t.0.join("krakenfs0"), t.0.join("mount_krakenfs"), t.0.join("kraken-nfs-wrapper"));
    fs::write(&dev, b"").unwrap();
    fs::write(&helper, "#!/bin/sh\necho \"mount_krakenfs: fake failure ($*)\" >&2\nexit 71\n").unwrap();
    // What a kraken-nfs with the kext front-end does when its mount helper fails: exit.
    fs::write(&wrapper, "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = kfs ] && exec \"$KRAKENFS_MOUNT_HELPER\" \"$@\"; done\nexec \"$REAL_KRAKEN_NFS\" \"$@\"\n").unwrap();
    for f in [&helper, &wrapper] {
        fs::set_permissions(f, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    const TEST_LABEL: &str = "com.kraken.test.frontend-never-loaded";
    let status = || -> serde_json::Value {
        let out = Command::new(exe).args(["--config", cfg_path.to_str().unwrap(), "disk", "status", "--json", "--label", TEST_LABEL]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let wait = |what: &str, secs: u64, f: &dyn Fn() -> bool| {
        let t0 = std::time::Instant::now();
        while !f() {
            assert!(t0.elapsed() < std::time::Duration::from_secs(secs), "timed out waiting for {what}; log:\n{}", fs::read_to_string(&paths.log).unwrap_or_default());
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    };

    for (phase, server) in [("failing helper", &wrapper), ("server without kext front-end", &nfs)] {
        let log = fs::OpenOptions::new().create(true).append(true).open(&paths.log).unwrap();
        let mut sup = Command::new(exe)
            .args(["--config", cfg_path.to_str().unwrap(), "disk", "serve"])
            .env("KRAKEN_NFS_BIN", server)
            .env("REAL_KRAKEN_NFS", &nfs)
            .env("KRAKEN_KFS_DEVICE", &dev)
            .env("KRAKENFS_MOUNT_HELPER", &helper)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        wait("the NFS mount", 120, &|| disk::nfs_mounted_at(&mnt) && SupervisorState::load(&paths.state).mounted);
        let st = status();
        assert_eq!((st["mounted"].as_bool(), st["frontend"].as_str(), st["frontend_config"].as_str()), (Some(true), Some("nfs"), Some("auto")), "{phase}: {st:#}");
        let why = st["frontend_fallback"].as_str().unwrap_or_default().to_string();
        let sv = SupervisorState::load(&paths.state);
        assert_eq!((sv.frontend.as_deref(), sv.frontend_fallback.as_deref()), (Some("nfs"), Some(why.as_str())));
        let text = fs::read_to_string(&paths.log).unwrap();
        if server == &wrapper {
            assert!(why.contains("kext front-end failed 3 time(s)") && why.contains("exited before mounting"), "{why}");
            assert_eq!(text.matches("fake failure").count(), disk::KEXT_ATTEMPTS as usize, "{text}");
            assert!(text.contains("--frontend kfs --mountpoint") && text.contains("--volname Kext Test Disk"), "server arguments: {text}");
        } else {
            // This build's kraken-nfs has no kext front-end; one that has fails on the fake helper.
            assert!(why.contains("has no kext front-end (it serves NFS on port 11221)") || why.contains("kext front-end failed"), "{why}");
        }
        assert!(text.contains("serving over NFS for this session"));
        unsafe { libc::kill(sup.id() as i32, libc::SIGTERM) };
        let t0 = std::time::Instant::now();
        let code = loop {
            if let Some(s) = sup.try_wait().unwrap() {
                break s;
            }
            assert!(t0.elapsed() < std::time::Duration::from_secs(150), "supervisor did not stop");
            std::thread::sleep(std::time::Duration::from_millis(200));
        };
        assert!(code.success(), "{phase}: {code}");
        assert!(disk::mount_at(&mnt).is_none(), "{phase}: still mounted");
        let st = status();
        assert_eq!((st["mounted"].as_bool(), st["frontend"].as_str()), (Some(false), None));
        let events = fs::read_to_string(store.join(disk::MAINT_LOG_FILE)).unwrap();
        assert!(events.contains("\"event\":\"frontend_fallback\""), "{events}");
        fs::remove_file(&paths.log).unwrap();
    }
}

/// At login the kext may be loaded a moment after the supervisor starts: it waits for the device
/// node instead of falling back to NFS at the first look.
#[test]
fn supervisor_waits_for_a_late_kext() {
    let dir = std::env::temp_dir().join(format!("kraken-waitkext-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dev = dir.join("krakenfs0");
    let late = dev.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        std::fs::write(&late, b"").unwrap();
    });
    let mut said = vec![];
    let t0 = std::time::Instant::now();
    assert!(kraken_core::disk::wait_for_device(&dev, std::time::Duration::from_secs(10), &mut |m| said.push(m)));
    let waited = t0.elapsed();
    t.join().unwrap();
    assert!(waited >= std::time::Duration::from_millis(350) && waited < std::time::Duration::from_secs(5), "{waited:?}");
    assert!(said.iter().any(|m| m.contains("waiting up to")) && said.iter().any(|m| m.contains("ready after")), "{said:?}");
    // never loaded: gives up after the limit and says so
    let mut said = vec![];
    assert!(!kraken_core::disk::wait_for_device(&dir.join("never"), std::time::Duration::from_millis(300), &mut |m| said.push(m)));
    assert!(said.iter().any(|m| m.contains("still not loaded")));
    std::fs::remove_dir_all(&dir).unwrap();
}
