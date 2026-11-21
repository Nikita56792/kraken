//! Space map: per-folder logical size and attributed store bytes; small files grouped.

use kraken_core::meta::ROOT_INO;
use kraken_core::profile::Profile;
use kraken_core::store::{SealConfig, Store};
use std::time::Duration;

fn settings() -> kraken_core::profile::Settings {
    let mut s = Profile::Balanced.settings();
    s.cache_bytes = 16 << 20;
    s.threads = 2;
    s
}

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect()
}

#[test]
fn folders_add_up_and_share_deduplicated_chunks() {
    let root = std::env::temp_dir().join(format!("kraken-usage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let st = Store::create(&root, settings()).unwrap();
    let (a, _) = st.mkdir(ROOT_INO, b"App.app", 0o755).unwrap();
    let (b, _) = st.mkdir(ROOT_INO, b"Copy", 0o755).unwrap();
    let (res, _) = st.mkdir(a, b"Resources", 0o755).unwrap();
    // a large incompressible file (listed on its own) and 200 small compressible ones
    let big = noise(70 << 20, 7);
    let (f, _) = st.create_file(a, b"engine.bin", 0o644, true).unwrap();
    st.write_at(f, 0, &big).unwrap();
    for k in 0..200u64 {
        let (s, _) = st.create_file(res, format!("s{k}.txt").as_bytes(), 0o644, true).unwrap();
        st.write_at(s, 0, &b"small text file content ".repeat(400)).unwrap();
    }
    st.create_file(res, b"._s1.txt", 0o644, true).unwrap();
    // an identical copy of the large file elsewhere: its chunks are shared
    let (g, _) = st.create_file(b, b"engine-copy.bin", 0o644, true).unwrap();
    st.write_at(g, 0, &big).unwrap();
    st.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }).unwrap();

    let map = st.usage_map().unwrap();
    let whole = map.get(ROOT_INO);
    let (ua, ub) = (map.get(a), map.get(b));
    assert_eq!(whole.logical, ua.logical + ub.logical);
    assert_eq!(whole.files, 201 + 1, "AppleDouble companions are not files");
    assert_eq!(whole.dirs, 3);
    // the shared 70 MiB is split between the two copies: together about one copy's records
    let seg = st.stats().unwrap().segment_bytes;
    assert!(whole.stored <= seg + (1 << 20) && whole.stored + (4 << 20) >= seg, "{} vs segments {seg}", whole.stored);
    let diff = ua.stored as i64 - map.get(res).stored as i64 - ub.stored as i64;
    assert!(diff.abs() < 1 << 20, "each copy of the shared file carries half: {} vs {}", ua.stored, ub.stored);
    assert!(map.get(res).logical > 0 && map.get(res).logical / map.get(res).stored.max(1) >= 5, "small text files compress");

    // the tree lists folders and the large file, the small files as one entry
    let t = map.tree(&st, ROOT_INO, "", "/", 3, 30).unwrap();
    assert_eq!(t.children.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["App.app", "Copy"]);
    let app = &t.children[0];
    let kinds: Vec<(&str, &str)> = app.children.iter().map(|c| (c.kind, c.name.as_str())).collect();
    assert_eq!(kinds, vec![("file", "engine.bin"), ("dir", "Resources")]);
    let res_node = &app.children[1];
    assert_eq!(res_node.children.len(), 1);
    assert_eq!((res_node.children[0].kind, res_node.children[0].files), ("files", 200));
    assert_eq!(res_node.children[0].logical, res_node.logical);
    drop(st);
    std::fs::remove_dir_all(&root).unwrap();
}
