//! Mounting and unmounting (see the module doc of kfs/mod.rs).

use super::adapter::KfsFs;
use super::Options;
use anyhow::{bail, Context};
use std::path::Path;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(not(feature = "macfuse"))]
const HELPER: &str = "/Library/Filesystems/krakenfs.fs/Contents/Resources/mount_krakenfs";

type Done = tokio::sync::oneshot::Sender<()>;

/// The first `/dev/krakenfsN` that opens read-write (a device in use answers EBUSY).
/// `nonblocking`: opened O_NONBLOCK (the session threads spin; fcntl cannot switch it later —
/// the kext's ioctl knows no FIONBIO).
#[cfg(not(feature = "macfuse"))]
fn open_device(nonblocking: bool) -> anyhow::Result<(std::fs::File, u32)> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut first_err: Option<(String, std::io::Error)> = None;
    for n in 0..64 {
        let path = format!("/dev/krakenfs{n}");
        match std::fs::OpenOptions::new().read(true).write(true).custom_flags(if nonblocking { libc::O_NONBLOCK } else { 0 }).open(&path) {
            Ok(f) => return Ok((f, n)),
            Err(e) => {
                if n == 0 && e.kind() == std::io::ErrorKind::NotFound {
                    bail!("{path} does not exist: the KrakenFS kernel extension is not loaded");
                }
                first_err.get_or_insert((path, e));
            }
        }
    }
    let (path, e) = first_err.unwrap();
    bail!("no free /dev/krakenfsN (0..63): {path}: {e}")
}

/// kfs: device + setuid helper, session on our fd.
pub fn mount_kfs(fs: KfsFs, opts: &Options, done: Done) -> anyhow::Result<JoinHandle<std::io::Result<()>>> {
    #[cfg(feature = "macfuse")]
    {
        let _ = (fs, opts, done);
        bail!("this binary was built with --features macfuse (macFUSE ≥ 4 wire format); the kfs kext speaks osxfuse 3.x: use a default build for --frontend kfs");
    }
    #[cfg(not(feature = "macfuse"))]
    {
        use std::os::fd::{AsRawFd, OwnedFd};
        let spin = spin_config();
        let (dev, n) = open_device(spin.0 > 0)?;
        let helper = std::env::var_os("KRAKENFS_MOUNT_HELPER").unwrap_or_else(|| HELPER.into());
        let options = opts.mount_options().join(",");
        eprintln!("kraken-nfs: kfs: /dev/krakenfs{n}: {} -o {options} {}", Path::new(&helper).display(), opts.mountpoint.display());
        let raw = dev.as_raw_fd();
        let mut cmd = std::process::Command::new(&helper);
        cmd.arg("-o").arg(&options).arg(&opts.mountpoint).env("KRAKENFS_COMMFD", "3").stdin(std::process::Stdio::null());
        unsafe {
            use std::os::unix::process::CommandExt;
            // The device as fd 3 of the helper, inherited across exec (dup2 clears FD_CLOEXEC;
            // a descriptor that already is 3 needs it cleared by hand). Async-signal-safe calls only.
            cmd.pre_exec(move || {
                let r = if raw == 3 { libc::fcntl(3, libc::F_SETFD, 0) } else { libc::dup2(raw, 3) };
                if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
            });
        }
        // Spawned before the session starts reading (the fd stays ours: no reuse race); spawn()
        // returns once the helper has exec'd, not when it is done.
        let mut child = cmd.spawn().with_context(|| format!("cannot run {}", Path::new(&helper).display()))?;
        let fd = OwnedFd::from(dev);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_session = cancel.clone();
        let (hs_tx, hs_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let session = std::thread::Builder::new().name("kraken-kfs-session".into()).spawn(move || {
            let mut config = fuser::Config::default();
            // Several session threads: a WRITE or a metadata change handled on one of them never
            // holds up the others (lookups, reads of other files).
            config.n_threads = Some(session_threads());
            (config.spin_us, config.spin_threads) = spin;
            config.acl = fuser::SessionACL::All; // the kext enforces access (default_permissions)
            let r = match fuser::Session::from_fd_cancellable(fs, fd, fuser::SessionACL::All, config, cancel_session) {
                Ok(s) => {
                    let _ = hs_tx.send(Ok(()));
                    s.run()
                }
                Err(e) => {
                    let _ = hs_tx.send(Err(e.to_string()));
                    Err(e)
                }
            };
            let _ = done.send(());
            r
        })?;
        // The helper's verdict, then the handshake (served concurrently by the session thread).
        let t0 = Instant::now();
        let mut hs_ok = false;
        let abort_session = |session: JoinHandle<std::io::Result<()>>, timeout: Duration| {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = unmount(&opts.mountpoint);
            join_bounded(session, timeout);
        };
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if t0.elapsed() > Duration::from_secs(opts.daemon_timeout as u64 + 30) {
                let _ = child.kill();
                let _ = child.wait();
                abort_session(session, Duration::from_secs(2));
                bail!("{} did not finish within {} s", Path::new(&helper).display(), opts.daemon_timeout + 30);
            }
            match hs_rx.try_recv() {
                Ok(Ok(())) => hs_ok = true,
                Ok(Err(e)) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    abort_session(session, Duration::from_secs(2));
                    bail!("FUSE handshake on /dev/krakenfs{n} failed: {e}");
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) if !hs_ok => {
                    let _ = child.kill();
                    let _ = child.wait();
                    abort_session(session, Duration::from_secs(2));
                    bail!("FUSE session thread exited before handshake on /dev/krakenfs{n}");
                }
                Err(_) => {}
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if !status.success() {
            abort_session(session, Duration::from_secs(2));
            bail!("{} -o {options} {} failed ({status})", Path::new(&helper).display(), opts.mountpoint.display());
        }
        if hs_ok {
            return Ok(session);
        }
        match hs_rx.recv_timeout(Duration::from_secs(opts.daemon_timeout as u64)) {
            Ok(Ok(())) => Ok(session),
            // Mounted by the helper but not served: take the dead mount away again.
            Ok(Err(e)) => {
                abort_session(session, Duration::from_secs(2));
                bail!("FUSE handshake on /dev/krakenfs{n} failed: {e}")
            }
            Err(_) => {
                abort_session(session, Duration::from_secs(2));
                bail!("mounted, but the kernel sent no FUSE INIT within {} s", opts.daemon_timeout)
            }
        }
    }
}

#[cfg(not(feature = "macfuse"))]
fn join_bounded(h: JoinHandle<std::io::Result<()>>, timeout: Duration) {
    let t0 = Instant::now();
    while !h.is_finished() && t0.elapsed() < timeout {
        std::thread::sleep(Duration::from_millis(10));
    }
    if h.is_finished() {
        let _ = h.join();
    }
}

/// macfuse: fuser's libfuse mount (mount + handshake), session in a thread.
pub fn mount_macfuse(fs: KfsFs, opts: &Options, done: Done) -> anyhow::Result<JoinHandle<std::io::Result<()>>> {
    #[cfg(not(feature = "macfuse"))]
    {
        let _ = (fs, opts, done);
        bail!("--frontend macfuse needs a build with --features macfuse (links macFUSE's libfuse)");
    }
    #[cfg(feature = "macfuse")]
    {
        let mut config = fuser::Config::default();
            // Several session threads: a WRITE or a metadata change handled on one of them never
            // holds up the others (lookups, reads of other files).
            config.n_threads = Some(session_threads());
        config.mount_options = opts
            .mount_options()
            .into_iter()
            .map(|o| match o.as_str() {
                "default_permissions" => fuser::MountOption::DefaultPermissions,
                "fsname=kraken" => fuser::MountOption::FSName("kraken".into()),
                _ => fuser::MountOption::CUSTOM(o),
            })
            .collect();
        let session = fuser::Session::new(fs, &opts.mountpoint, &config).with_context(|| format!("macFUSE mount at {}", opts.mountpoint.display()))?;
        Ok(std::thread::Builder::new().name("kraken-kfs-session".into()).spawn(move || {
            let r = session.run();
            let _ = done.send(());
            r
        })?)
    }
}

/// unmount(2): retried for 1.5 s while busy (files still open), then forced. Not mounted = done.
pub fn unmount(mountpoint: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(mountpoint.as_os_str().as_bytes())?;
    let t0 = Instant::now();
    loop {
        if unsafe { libc::unmount(c.as_ptr(), 0) } == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINVAL | libc::ENOENT) => return Ok(()), // not (any more) a mount point
            Some(libc::EBUSY) if t0.elapsed() < Duration::from_millis(1500) => std::thread::sleep(Duration::from_millis(100)),
            Some(libc::EBUSY) => {
                eprintln!("kraken-nfs: kfs: {} still busy after 1.5 s: forcing the unmount", mountpoint.display());
                if unsafe { libc::unmount(c.as_ptr(), libc::MNT_FORCE) } == 0 {
                    return Ok(());
                }
                return Err(std::io::Error::last_os_error());
            }
            _ => return Err(e),
        }
    }
}

/// Session threads reading /dev/krakenfs (`KRAKENFS_SESSION_THREADS`, default 4, with 1 active
/// spinner and 3 standby threads ready for concurrent cold metadata reads).
fn session_threads() -> usize {
    std::env::var("KRAKENFS_SESSION_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(4).clamp(1, 16)
}

/// Spinning after a reply (fuser channel.rs `Receiver` / `Watch`): a session thread keeps reading
/// the (then non-blocking) device for up to `KRAKENFS_SPIN_US` µs before it sleeps in the kernel
/// (0 = off: blocking reads exactly as before); `KRAKENFS_SPIN_THREADS` threads watch the device
/// at once (0 = all), the others stand by. 50 µs covers ~97 % of the gaps between the requests of
/// a ditto (reply → next request: 90 % < 32 µs) and ended in a miss ~1 in 80 requests; 20 µs
/// missed 10× as often and was slower than off. Idle, nothing spins (a spin follows a reply only,
/// and stops after 4 misses in a row until requests come close together again).
fn spin_config() -> (u32, usize) {
    let us = std::env::var("KRAKENFS_SPIN_US").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(DEFAULT_SPIN_US).min(10_000);
    let threads = std::env::var("KRAKENFS_SPIN_THREADS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(DEFAULT_SPIN_THREADS).min(16);
    (us, threads)
}

const DEFAULT_SPIN_US: u32 = 50;
const DEFAULT_SPIN_THREADS: usize = 1;
