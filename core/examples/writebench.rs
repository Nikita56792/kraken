//! Profiling helper: first 4 KiB write into many new files. `writebench <dir> <n>`
use kraken_core::meta::ROOT_INO;
use kraken_core::store::Store;
use std::time::Instant;
fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).expect("dir"));
    let n: u64 = std::env::args().nth(2).and_then(|v| v.parse().ok()).unwrap_or(20000);
    let _ = std::fs::remove_dir_all(&dir);
    let st = Store::create(&dir, kraken_core::profile::Profile::Max.settings()).unwrap();
    let (d, _) = st.mkdir(ROOT_INO, b"d", 0o755).unwrap();
    let inos: Vec<u64> = (0..n).map(|i| st.create_file(d, format!("f{i}").as_bytes(), 0o644, true).unwrap().0).collect();
    let t0 = Instant::now();
    for &ino in &inos { st.write_at(ino, 0, &[7u8; 4096]).unwrap(); }
    println!("first write 4 KiB {:.1} us", t0.elapsed().as_secs_f64() * 1e6 / n as f64);
    let t0 = Instant::now();
    for &ino in &inos { st.write_at(ino, 4096, &[7u8; 4096]).unwrap(); }
    println!("second write 4 KiB {:.1} us", t0.elapsed().as_secs_f64() * 1e6 / n as f64);
}
