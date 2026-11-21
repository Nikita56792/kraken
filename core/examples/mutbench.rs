//! Cost of namespace mutations in the store itself (no front-end): what a create, write,
//! setattr, rename, unlink costs per call. `cargo run --release --example mutbench -- <dir>`
use kraken_core::meta::ROOT_INO;
use kraken_core::store::{SetAttr, Store};
use std::time::Instant;

fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).expect("dir"));
    let _ = std::fs::remove_dir_all(&dir);
    let st = Store::create(&dir, kraken_core::profile::Profile::Max.settings()).unwrap();
    let n = 2000u64;
    let t = |name: &str, f: &mut dyn FnMut(u64)| {
        let t0 = Instant::now();
        for i in 0..n {
            f(i);
        }
        println!("{name:24} {:7.1} us   [{}]", t0.elapsed().as_secs_f64() * 1e6 / n as f64, kraken_core::store::mutprof_report());
    };
    let (d, _) = st.mkdir(ROOT_INO, b"d", 0o755).unwrap();
    let mut inos = vec![];
    t("create_file", &mut |i| inos.push(st.create_file(d, format!("f{i}").as_bytes(), 0o644, true).unwrap().0));
    t("write_at 4 KiB", &mut |i| { st.write_at(inos[i as usize], 0, &[7u8; 4096]).unwrap(); });
    t("setattr mtime", &mut |i| { st.setattr(inos[i as usize], SetAttr { mtime_ns: Some(1), ..Default::default() }).unwrap(); });
    t("set_xattr", &mut |i| st.set_xattr(inos[i as usize], "user.k", b"v").unwrap());
    t("rename", &mut |i| st.rename(d, format!("f{i}").as_bytes(), d, format!("g{i}").as_bytes()).unwrap());
    t("mkdir", &mut |i| { st.mkdir(d, format!("m{i}").as_bytes(), 0o755).unwrap(); });
    t("unlink", &mut |i| st.unlink(d, format!("g{i}").as_bytes()).unwrap());
    t("lookup_child", &mut |i| { st.lookup_child(d, format!("m{i}").as_bytes()).unwrap(); });
    drop(st);
    let _ = std::fs::remove_dir_all(&dir);
}
