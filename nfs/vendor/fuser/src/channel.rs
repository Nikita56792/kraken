use std::io;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::BorrowedFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;
use std::time::Instant;

use nix::errno::Errno;

use crate::dev_fuse::DevFuse;
use crate::passthrough::BackingId;
use crate::stats;

/// A raw communication channel to the FUSE kernel driver
#[derive(Debug, Clone)]
pub(crate) struct Channel(Arc<DevFuse>);

impl AsFd for Channel {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl Channel {
    /// Create a new communication channel to the kernel driver by mounting the
    /// given path. The kernel driver will delegate filesystem operations of
    /// the given path to the channel.
    pub(crate) fn new(device: Arc<DevFuse>) -> Self {
        Self(device)
    }

    /// Receives data up to the capacity of the given buffer (can block).
    fn receive(&self, buffer: &mut [u8]) -> nix::Result<usize> {
        nix::unistd::read(&self.0, buffer)
    }

    /// Receives data up to the capacity of the given buffer (can block),
    /// retrying on errors that are safe to retry (ENOENT, EINTR, EAGAIN).
    ///
    /// When `cancel` is `Some`, polls for readability with a 100 ms timeout before reading so
    /// a cancelled handshake exits promptly and closes the device descriptor.
    pub(crate) fn receive_retrying_cancel(
        &self,
        buffer: &mut [u8],
        cancel: Option<&AtomicBool>,
    ) -> nix::Result<usize> {
        #[cfg(target_os = "macos")]
        let mut kq: Option<OwnedFd> = None;
        #[cfg(target_os = "macos")]
        let mut kq_tried = false;
        let mut poll_wait = |timeout: Duration| -> bool {
            #[cfg(target_os = "macos")]
            {
                if !kq_tried {
                    kq_tried = true;
                    kq = kqueue_for(self.0.as_raw_fd(), true);
                }
                if let Some(ref kq) = kq {
                    kqueue_wait(kq, timeout)
                } else {
                    select_readable(self.0.as_raw_fd(), timeout)
                }
            }
            #[cfg(not(target_os = "macos"))]
            select_readable(self.0.as_raw_fd(), timeout)
        };
        loop {
            if let Some(c) = cancel {
                if c.load(SeqCst) {
                    return Err(Errno::ENODEV);
                }
                if !poll_wait(Duration::from_millis(100)) {
                    continue;
                }
                if c.load(SeqCst) {
                    return Err(Errno::ENODEV);
                }
            }
            match self.receive(buffer) {
                Ok(size) => return Ok(size),
                Err(Errno::ENOENT | Errno::EINTR) => continue,
                Err(Errno::EAGAIN) => {
                    if cancel.is_none() {
                        let _ = poll_wait(Duration::from_millis(100));
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Returns a sender object for this channel. The sender object can be
    /// used to send to the channel. Multiple sender objects can be used
    /// and they can safely be sent to other threads.
    pub(crate) fn sender(&self) -> ChannelSender {
        // Since write/writev syscalls are threadsafe, we can simply create
        // a sender by using the same file and use it in other threads.
        ChannelSender { dev: self.0.clone(), track: None }
    }

    /// kraken: a sender for the reply to one request (opcode counter slot, time it was read):
    /// sending the reply records its latency (stats.rs).
    pub(crate) fn sender_tracked(&self, slot: u8, t0: Instant) -> ChannelSender {
        ChannelSender { dev: self.0.clone(), track: Some(Track { slot, t0 }) }
    }

    /// Clone the FUSE device fd using FUSE_DEV_IOC_CLONE ioctl.
    ///
    /// This creates a new fd that can read FUSE requests independently,
    /// enabling true parallel request processing. The kernel distributes
    /// requests across all cloned fds.
    ///
    /// Requires Linux 4.5+. Returns an error on older kernels or non-Linux.
    #[cfg(target_os = "linux")]
    pub(crate) fn clone_fd(&self) -> io::Result<Channel> {
        use std::os::fd::AsRawFd;

        let new_dev = DevFuse::open()?;

        let mut source_fd = self.0.as_raw_fd() as u32;
        // SAFETY: fuse_dev_ioc_clone is a valid ioctl for /dev/fuse
        unsafe {
            crate::ll::ioctl::fuse_dev_ioc_clone(new_dev.as_raw_fd(), &mut source_fd)?;
        }

        Ok(Channel::new(Arc::new(new_dev)))
    }
}

/// kraken: which request a reply answers, for the counters.
#[derive(Clone, Copy, Debug)]
struct Track {
    slot: u8,
    t0: Instant,
}

#[derive(Clone, Debug)]
pub(crate) struct ChannelSender {
    dev: Arc<DevFuse>,
    track: Option<Track>,
}

impl ChannelSender {
    pub(crate) fn send(&self, bufs: &[io::IoSlice<'_>]) -> io::Result<()> {
        let rc = nix::sys::uio::writev(&self.dev, bufs);
        if let Some(t) = self.track {
            // fuse_out_header: len u32, error i32, unique u64.
            let error = bufs.first().and_then(|h| h.get(4..8)).map_or(0, |e| i32::from_ne_bytes(e.try_into().unwrap()));
            stats::replied(t.slot, t.t0.elapsed().as_nanos() as u64, error);
        }
        let rc = rc?;
        // writev is atomic, so do not need to check how many bytes are written.
        // libfuse does not do it either
        // https://github.com/libfuse/libfuse/blob/6278995cca991978abd25ebb2c20ebd3fc9e8a13/lib/fuse_lowlevel.c#L267
        debug_assert_eq!(bufs.iter().map(|b| b.len()).sum::<usize>(), rc);
        Ok(())
    }

    pub(crate) fn open_backing(&self, fd: BorrowedFd<'_>) -> std::io::Result<BackingId> {
        BackingId::create(&self.dev, fd)
    }

    pub(crate) unsafe fn wrap_backing(&self, id: u32) -> BackingId {
        unsafe { BackingId::wrap_raw(&self.dev, id) }
    }
}

/// kraken: how the session threads wait for requests (`Config::spin_us`, `Config::spin_threads`),
/// shared by them. On a non-blocking device (spinning on) at most `max_watchers` threads watch
/// the device at a time — spin after a reply, then wait in the kernel — and the others stand by
/// in user space, where the kernel never has to wake them per request: every thread waiting on
/// the device is woken (selwakeup) by each request the kext queues, which on this machine cost
/// more than the spin saved (ditto of /Applications/Utilities, 9 runs each: spinning off
/// 1.38 s; 2 threads both spinning on the device 1.36 s; 1 watcher + 1 standby 1.27 s). A standby steps in when every watcher has been busy with one request
/// for `STANDBY_AFTER` (a slow WRITE or a mutation waiting on the store must not hold up the
/// lookups queued behind it, the reason for several session threads).
#[derive(Debug)]
pub(crate) struct Watch {
    /// Spin budget after a reply; zero: never spin (blocking reads as upstream).
    pub(crate) spin: Duration,
    /// Session threads that watch the device at the same time (≥ 1).
    max_watchers: usize,
    /// Threads watching now (spinning, waiting in the kernel or reading).
    watching: AtomicUsize,
    /// Of those, the ones asleep in the kernel.
    idle: AtomicUsize,
    /// When `watching` last dropped to zero (ns since `base`).
    unwatched_since: AtomicU64,
    /// Standbys parked until the next burst (no timeout).
    parked: AtomicUsize,
    /// The session is over (ENODEV / DESTROY): standbys return ENODEV.
    ended: AtomicBool,
    base: Instant,
    lock: Mutex<()>,
    cv: Condvar,
    /// Serializes poll+read on blocking descriptors (`!nonblocking`) so a single readable wakeup
    /// cannot strand a sibling thread inside an uninterruptible blocking read(2) after `ended`.
    blocking_read_lock: Mutex<()>,
}

impl Watch {
    pub(crate) fn new(spin: Duration, max_watchers: usize) -> Self {
        Watch {
            spin,
            max_watchers: max_watchers.max(1),
            watching: AtomicUsize::new(0),
            idle: AtomicUsize::new(0),
            unwatched_since: AtomicU64::new(0),
            parked: AtomicUsize::new(0),
            ended: AtomicBool::new(false),
            base: Instant::now(),
            lock: Mutex::new(()),
            cv: Condvar::new(),
            blocking_read_lock: Mutex::new(()),
        }
    }

    fn now_ns(&self) -> u64 {
        self.base.elapsed().as_nanos() as u64
    }

    /// The session is over: every standby returns ENODEV.
    pub(crate) fn end(&self) {
        self.ended.store(true, SeqCst);
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
    }

    /// A watcher woke from an idle wait with a request (a burst starts): standbys parked without
    /// a timeout go back to watching the watchers.
    fn burst(&self) {
        if self.parked.load(SeqCst) > 0 {
            let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.cv.notify_all();
        }
    }
}

/// Spins that ended without a request, in a row, after which a thread stops spinning until a
/// request again follows its previous reply within the spin budget (sparse traffic: a request
/// every few ms must not cost a spin each).
const MISS_LIMIT: u32 = 4;
/// Pause between two non-blocking reads while spinning: 32 × ISB ≈ 0.3 µs on Apple M4 (a read
/// that finds nothing costs about as much), so the kext's queue mutex stays mostly free for the
/// thread inserting the next request.
const PAUSE: u32 = 32;
/// Longest wait in the kernel before reading again (unmount wakes waiters at once; this only
/// bounds a missed wake-up).
const WAIT_SLICE: Duration = Duration::from_secs(1);
/// A standby starts watching the device once every watcher has been busy this long.
const STANDBY_AFTER: Duration = Duration::from_micros(500);
/// How often a standby looks at the watchers while they work (bursts only; idle: parked).
const STANDBY_POLL: Duration = Duration::from_micros(500);

/// kraken: the reading side of one session thread. On a blocking device fd: read(2) as upstream.
/// On a non-blocking one (the daemon opened the device with O_NONBLOCK because spinning is on):
/// watch the device when no other thread does (`Watch`), else stand by; as a watcher, after a
/// reply read without sleeping for up to `spin` — in bursts the next request arrives within
/// microseconds — then wait in the kernel (kqueue EVFILT_READ; the device answers select(2), not
/// poll(2)) and read.
pub(crate) struct Receiver {
    ch: Channel,
    fd: i32,
    nonblocking: bool,
    w: Arc<Watch>,
    kq: Option<OwnedFd>,
    kq_failed: bool,
    misses: u32,
}

impl Receiver {
    pub(crate) fn new(ch: Channel, w: Arc<Watch>) -> Self {
        let fd = ch.0.as_raw_fd();
        // SAFETY: F_GETFL on our own open descriptor.
        let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        let nonblocking = fl >= 0 && fl & libc::O_NONBLOCK != 0;
        Receiver { ch, fd, nonblocking, w, kq: None, kq_failed: false, misses: 0 }
    }

    /// Reads the next request into `buf`: its size and the time it was read. `after_reply`: this
    /// thread just answered a request (spinning is only worth it then; never while idle).
    /// Errors as `Channel::receive_retrying` (ENODEV: the session ended).
    pub(crate) fn receive(&mut self, buf: &mut [u8], after_reply: bool) -> nix::Result<(usize, Instant)> {
        let t_free = after_reply.then(Instant::now);
        let r = self.receive_inner(buf, t_free);
        if let (Ok((_, t)), Some(t0)) = (&r, t_free) {
            stats::gap(t.duration_since(t0).as_nanos() as u64);
        }
        r
    }

    fn receive_inner(&mut self, buf: &mut [u8], mut t_free: Option<Instant>) -> nix::Result<(usize, Instant)> {
        if !self.nonblocking {
            let w = self.w.clone();
            loop {
                if w.ended.load(SeqCst) {
                    return Err(Errno::ENODEV);
                }
                let _g = w.blocking_read_lock.lock().unwrap_or_else(|e| e.into_inner());
                if w.ended.load(SeqCst) {
                    return Err(Errno::ENODEV);
                }
                if !self.poll_readable(Duration::from_millis(100)) {
                    continue;
                }
                if w.ended.load(SeqCst) {
                    return Err(Errno::ENODEV);
                }
                match self.ch.receive(buf) {
                    Ok(n) => {
                        stats::blocking_read();
                        return Ok((n, Instant::now()));
                    }
                    Err(Errno::ENOENT | Errno::EINTR | Errno::EAGAIN) => continue,
                    Err(e) => {
                        w.end();
                        return Err(e);
                    }
                }
            }
        }
        // Watch, or stand by until needed.
        let mut try_watch = true;
        loop {
            if self.w.ended.load(SeqCst) {
                return Err(Errno::ENODEV);
            }
            if try_watch {
                if self.w.watching.fetch_add(1, SeqCst) < self.w.max_watchers {
                    break;
                }
                self.w.watching.fetch_sub(1, SeqCst);
            }
            try_watch = self.standby();
            if try_watch && !self.w.ended.load(SeqCst) {
                stats::promotion();
            }
            t_free = None; // no spin right after standing by
        }
        let r = self.watch(buf, t_free);
        // No longer watching: a standby measures how long nobody has from now.
        self.w.unwatched_since.store(self.w.now_ns(), SeqCst);
        self.w.watching.fetch_sub(1, SeqCst);
        match &r {
            Ok((_, true, _)) => self.w.burst(),
            Ok(_) => {}
            // ENODEV (unmounted, daemon dead) or a fatal error: this thread's loop ends; standbys
            // end too instead of stepping in to read the same error.
            Err(_) => self.w.end(),
        }
        r.map(|(n, _, t)| (n, t))
    }

    /// Parks while enough threads watch the device: until woken, or for a while when the
    /// watchers are working (to step in if they stay busy). True: watch now (nobody has watched
    /// for `STANDBY_AFTER`, or a watcher slot is free) — or the session ended.
    fn standby(&self) -> bool {
        let w = &*self.w;
        let g = w.lock.lock().unwrap_or_else(|e| e.into_inner());
        if w.ended.load(SeqCst) {
            return true;
        }
        let watching = w.watching.load(SeqCst);
        if watching < w.max_watchers {
            if watching > 0 {
                return true;
            }
            let since = w.now_ns().saturating_sub(w.unwatched_since.load(SeqCst));
            let after = STANDBY_AFTER.as_nanos() as u64;
            if since >= after {
                return true;
            }
            let _ = w.cv.wait_timeout(g, Duration::from_nanos(after - since));
        } else {
            // Every watcher asleep in the kernel: nothing to do until a burst starts
            // (`Watch::burst`). `parked` is raised before `idle` is read and a waking watcher
            // lowers `idle` before it reads `parked` (all SeqCst): either we see it awake, or it
            // sees us parked and notifies under the lock we hold until the wait (no lost wake-up).
            w.parked.fetch_add(1, SeqCst);
            let all_idle = w.idle.load(SeqCst) >= watching;
            let _ = w.cv.wait_timeout(g, if all_idle { WAIT_SLICE } else { STANDBY_POLL });
            w.parked.fetch_sub(1, SeqCst);
        }
        false
    }

    /// As a watcher: spin after a reply, then wait in the kernel, until a request arrives:
    /// (size, read after an idle wait in the kernel, when read).
    fn watch(&mut self, buf: &mut [u8], t_free: Option<Instant>) -> nix::Result<(usize, bool, Instant)> {
        let spin = self.w.spin;
        let t_free = t_free.filter(|_| !spin.is_zero());
        if let Some(t0) = t_free.filter(|_| self.misses < MISS_LIMIT) {
            if let Some(r) = self.spin(buf, t0, spin) {
                return r.map(|(n, t)| (n, false, t));
            }
            // Budget used up: the last read found nothing, wait right away.
            return self.wait_and_read(buf, true, None);
        }
        self.wait_and_read(buf, false, t_free)
    }

    /// Non-blocking reads with short pauses until a request arrives or `spin` has passed (None).
    fn spin(&mut self, buf: &mut [u8], t0: Instant, spin: Duration) -> Option<nix::Result<(usize, Instant)>> {
        loop {
            if self.w.ended.load(SeqCst) {
                return Some(Err(Errno::ENODEV));
            }
            match nix::unistd::read(self.ch.as_fd(), buf) {
                Ok(n) => {
                    let t = Instant::now();
                    stats::spin_hit(t.duration_since(t0).as_nanos() as u64);
                    self.misses = 0;
                    return Some(Ok((n, t)));
                }
                Err(Errno::EAGAIN) => {}
                Err(Errno::ENOENT | Errno::EINTR) => continue,
                Err(e) => return Some(Err(e)),
            }
            let now = Instant::now();
            if now.duration_since(t0) >= spin {
                stats::spin_miss(now.duration_since(t0).as_nanos() as u64);
                self.misses += 1;
                return None;
            }
            for _ in 0..PAUSE {
                std::hint::spin_loop();
            }
        }
    }

    /// Reads (first waiting in the kernel when `wait_first`) until a request arrives: (size,
    /// after a wait in the kernel, when read). `t_start`: when this thread became free (its
    /// previous reply), to resume spinning once requests come close together again.
    fn wait_and_read(&mut self, buf: &mut [u8], mut wait_first: bool, t_start: Option<Instant>) -> nix::Result<(usize, bool, Instant)> {
        let mut woke = false;
        loop {
            if self.w.ended.load(SeqCst) {
                return Err(Errno::ENODEV);
            }
            if wait_first {
                wait_first = false;
                self.w.idle.fetch_add(1, SeqCst);
                self.wait();
                self.w.idle.fetch_sub(1, SeqCst);
                woke = true;
                if self.w.ended.load(SeqCst) {
                    return Err(Errno::ENODEV);
                }
            }
            match nix::unistd::read(self.ch.as_fd(), buf) {
                Ok(n) => {
                    let t = Instant::now();
                    stats::blocking_read();
                    if let Some(t0) = t_start {
                        if t.duration_since(t0) < self.w.spin {
                            self.misses = 0;
                        }
                    }
                    return Ok((n, woke, t));
                }
                Err(Errno::EAGAIN) => {
                    if woke {
                        stats::futile_wakeup();
                    }
                    wait_first = true;
                }
                Err(Errno::ENOENT | Errno::EINTR) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Polls the device for readability up to `timeout`. Returns true if ready (or fatal poll error).
    fn poll_readable(&mut self, timeout: Duration) -> bool {
        #[cfg(target_os = "macos")]
        {
            if self.kq.is_none() && !self.kq_failed {
                self.kq = kqueue_for(self.fd, true);
                self.kq_failed = self.kq.is_none();
            }
            match &self.kq {
                Some(kq) => kqueue_wait(kq, timeout),
                None => select_readable(self.fd, timeout),
            }
        }
        #[cfg(not(target_os = "macos"))]
        select_readable(self.fd, timeout)
    }

    /// Sleeps until the device is readable (or dead: a read then fails with ENODEV), at most
    /// `WAIT_SLICE`.
    fn wait(&mut self) {
        stats::wait();
        let _ = self.poll_readable(WAIT_SLICE);
    }
}

/// A kqueue watching `fd` for readability. A character device without its own kqueue filter
/// (the kext has d_select only) takes EVFILT_READ with NOTE_LOWAT 1 (xnu filt_specattach).
#[cfg(target_os = "macos")]
fn kqueue_for(fd: i32, warn: bool) -> Option<OwnedFd> {
    if fd < 0 {
        return None;
    }
    // SAFETY: plain syscalls on descriptors we own.
    unsafe {
        let kq = libc::kqueue();
        if kq < 0 {
            return None;
        }
        let kq = OwnedFd::from_raw_fd(kq);
        let ch = libc::kevent {
            ident: fd as libc::uintptr_t,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD,
            fflags: libc::NOTE_LOWAT,
            data: 1,
            udata: std::ptr::null_mut(),
        };
        let mut ev: libc::kevent = std::mem::zeroed();
        let ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        let r = libc::kevent(kq.as_raw_fd(), &ch, 1, &mut ev, 1, &ts);
        let (flags, data) = (ev.flags, ev.data);
        if r < 0 || (r == 1 && flags & libc::EV_ERROR != 0 && data != 0) {
            if warn {
                log::warn!("kqueue on the FUSE device failed ({}): waiting with select(2)", if r < 0 { io::Error::last_os_error().to_string() } else { format!("errno {data}") });
            }
            return None;
        }
        Some(kq)
    }
}

#[cfg(target_os = "macos")]
fn kqueue_wait(kq: &OwnedFd, timeout: Duration) -> bool {
    let ts = libc::timespec {
        tv_sec: timeout.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
        tv_nsec: timeout.subsec_nanos() as libc::c_long,
    };
    // SAFETY: an event buffer of one on our own kqueue; EINTR / timeout: read again.
    let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::kevent(kq.as_raw_fd(), std::ptr::null(), 0, &mut ev, 1, &ts) };
    if r > 0 {
        return true;
    }
    if r < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
        return true;
    }
    false
}

/// Wait for readability of `fd`, at most `timeout`.
/// On macOS, character devices return `POLLNVAL` from `poll(2)`, so use `select(2)` when
/// `fd < FD_SETSIZE` or `kqueue` otherwise (with a short sleep fallback if `kqueue` fails).
#[cfg(target_os = "macos")]
fn select_readable(fd: i32, timeout: Duration) -> bool {
    if fd < 0 {
        std::thread::sleep(Duration::from_micros(200));
        return true;
    }
    if (fd as usize) < (libc::FD_SETSIZE as usize) {
        // SAFETY: `fd` is in bounds for `fd_set` (`0 <= fd < FD_SETSIZE`).
        let r = unsafe {
            let mut rfds: libc::fd_set = std::mem::zeroed();
            libc::FD_ZERO(&mut rfds);
            libc::FD_SET(fd, &mut rfds);
            let mut tv = libc::timeval {
                tv_sec: timeout.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
                tv_usec: timeout.subsec_micros() as libc::suseconds_t,
            };
            libc::select(fd + 1, &mut rfds, std::ptr::null_mut(), std::ptr::null_mut(), &mut tv)
        };
        if r > 0 {
            return true;
        }
        if r < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return true;
        }
        return false;
    }
    if let Some(kq) = kqueue_for(fd, false) {
        kqueue_wait(&kq, timeout)
    } else {
        std::thread::sleep(timeout.min(Duration::from_millis(1)));
        true
    }
}

/// poll(2) for readability of `fd`, at most `timeout`.
#[cfg(not(target_os = "macos"))]
fn select_readable(fd: i32, timeout: Duration) -> bool {
    if fd < 0 {
        std::thread::sleep(Duration::from_micros(200));
        return true;
    }
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    // SAFETY: a single valid pollfd entry on our own descriptor.
    let r = unsafe { libc::poll(&mut pfd, 1, ms) };
    if r > 0 {
        return true;
    }
    if r < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
        return true;
    }
    false
}
