//! C ABI over the read path, for filesystem front-ends (macFUSE prototype, FSKit later).
//! Every function is panic-safe and returns a negative errno on failure.

use crate::meta::Kind;
use crate::profile::Profile;
use crate::store::Store;
use std::ffi::{c_char, c_int, CStr};

pub struct KrakenStore(Store);

#[repr(C)]
pub struct KrakenStat {
    pub ino: u64,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub flags: u32,
    pub kind: u8, // 1 file, 2 dir, 3 symlink
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub btime_ns: i64,
}

fn errno_of(e: &anyhow::Error) -> c_int {
    if let Some(fe) = crate::store::FsError::of(e) {
        return fe.errno();
    }
    if let Some(io) = e.downcast_ref::<std::io::Error>() {
        if let Some(code) = io.raw_os_error() {
            return code;
        }
    }
    let s = format!("{e:#}");
    if s.contains("not found") || s.contains("no inode") { libc::ENOENT } else if s.contains("not a regular file") { libc::EISDIR } else { libc::EIO }
}

/// # Safety
/// `path` must be a NUL-terminated string. Returns NULL on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_open(path: *const c_char, profile: *const c_char, cache_mb: u64) -> *mut KrakenStore {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<Store> {
        let path = unsafe { CStr::from_ptr(path) }.to_str()?;
        let prof = if profile.is_null() { "balanced" } else { unsafe { CStr::from_ptr(profile) }.to_str()? };
        let mut s = Profile::parse(prof)?.settings();
        if cache_mb != u64::MAX {
            s.cache_bytes = cache_mb << 20;
        }
        let st = Store::open(std::path::Path::new(path), s)?;
        st.watch_memory_pressure();
        Ok(st)
    }));
    match r {
        Ok(Ok(st)) => Box::into_raw(Box::new(KrakenStore(st))),
        _ => std::ptr::null_mut(),
    }
}

/// # Safety
/// `st` must come from `kraken_open` and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_close(st: *mut KrakenStore) {
    if !st.is_null() {
        drop(unsafe { Box::from_raw(st) });
    }
}

/// Resolves an absolute path inside the store to an inode number (>0) or -errno.
/// # Safety
/// Pointers must be valid; `path` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_lookup(st: *const KrakenStore, path: *const c_char) -> i64 {
    let st = unsafe { &*st };
    let path = unsafe { CStr::from_ptr(path) }.to_string_lossy();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.0.lookup(&path))) {
        Ok(Ok(Some(ino))) => ino as i64,
        Ok(Ok(None)) => -(libc::ENOENT as i64),
        Ok(Err(e)) => -(errno_of(&e) as i64),
        Err(_) => -(libc::EIO as i64),
    }
}

/// One directory-entry lookup (dentry-cached): child inode (>0), -ENOENT, or -errno.
/// # Safety
/// `name` points to `name_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_lookup_child(st: *const KrakenStore, parent: u64, name: *const c_char, name_len: usize) -> i64 {
    let st = unsafe { &*st };
    let name = unsafe { std::slice::from_raw_parts(name as *const u8, name_len) };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.0.lookup_child(parent, name))) {
        Ok(Ok(Some(ino))) => ino as i64,
        Ok(Ok(None)) => -(libc::ENOENT as i64),
        Ok(Err(e)) => -(errno_of(&e) as i64),
        Err(_) => -(libc::EIO as i64),
    }
}

/// # Safety
/// Pointers must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_stat(st: *const KrakenStore, ino: u64, out: *mut KrakenStat) -> c_int {
    let st = unsafe { &*st };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.0.stat(ino))) {
        Ok(Ok(i)) => {
            unsafe {
                *out = KrakenStat {
                    ino, size: i.size, mode: i.mode, uid: i.uid, gid: i.gid, nlink: i.nlink, flags: i.flags,
                    kind: match i.kind { Kind::File => 1, Kind::Dir => 2, Kind::Symlink => 3 },
                    mtime_ns: i.mtime_ns, ctime_ns: i.ctime_ns, btime_ns: i.btime_ns,
                };
            }
            0
        }
        Ok(Err(e)) => -errno_of(&e),
        Err(_) => -libc::EIO,
    }
}

/// Calls `cb(ctx, name, name_len, child_ino)` for every entry; returns 0 or -errno.
/// # Safety
/// Pointers must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_readdir(
    st: *const KrakenStore, ino: u64, ctx: *mut libc::c_void,
    cb: unsafe extern "C" fn(*mut libc::c_void, *const c_char, usize, u64) -> c_int,
) -> c_int {
    let st = unsafe { &*st };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.0.read_dir(ino))) {
        Ok(Ok(list)) => {
            for (name, child) in list {
                if unsafe { cb(ctx, name.as_ptr() as *const c_char, name.len(), child) } != 0 {
                    break;
                }
            }
            0
        }
        Ok(Err(e)) => -errno_of(&e),
        Err(_) => -libc::EIO,
    }
}

/// Positional read; returns bytes read (>=0) or -errno.
/// # Safety
/// `buf` must have room for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_read(st: *const KrakenStore, ino: u64, offset: u64, buf: *mut u8, len: usize) -> i64 {
    let st = unsafe { &*st };
    let out = unsafe { std::slice::from_raw_parts_mut(buf, len) };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.0.read_at(ino, offset, out))) {
        Ok(Ok(n)) => n as i64,
        Ok(Err(e)) => -(errno_of(&e) as i64),
        Err(_) => -(libc::EIO as i64),
    }
}

/// Symlink target into `buf` (not NUL-terminated); returns length or -errno.
/// # Safety
/// `buf` must have room for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_readlink(st: *const KrakenStore, ino: u64, buf: *mut u8, len: usize) -> i64 {
    let st = unsafe { &*st };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.0.readlink(ino))) {
        Ok(Ok(t)) => {
            let n = t.len().min(len);
            unsafe { std::ptr::copy_nonoverlapping(t.as_ptr(), buf, n) };
            n as i64
        }
        Ok(Err(e)) => -(errno_of(&e) as i64),
        Err(_) => -(libc::EIO as i64),
    }
}

/// Xattr value (`name` NUL-terminated) into `buf`; returns value length (even if `len` is 0,
/// for size queries), -ENOATTR if absent, or -errno. With `name == NULL` returns the
/// NUL-separated name list instead (listxattr semantics).
/// # Safety
/// Pointers must be valid; `buf` may be NULL only when `len == 0`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_xattr(st: *const KrakenStore, ino: u64, name: *const c_char, buf: *mut u8, len: usize) -> i64 {
    let st = unsafe { &*st };
    let list = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.0.xattrs(ino))) {
        Ok(Ok(l)) => l,
        Ok(Err(e)) => return -(errno_of(&e) as i64),
        Err(_) => return -(libc::EIO as i64),
    };
    let value: Vec<u8> = if name.is_null() {
        list.iter().flat_map(|(k, _)| k.as_bytes().iter().copied().chain(std::iter::once(0u8))).collect()
    } else {
        let want = unsafe { CStr::from_ptr(name) }.to_string_lossy();
        match list.into_iter().find(|(k, _)| *k == want) {
            Some((_, v)) => v,
            None => return -(libc::ENOATTR as i64),
        }
    };
    if len > 0 {
        let n = value.len().min(len);
        unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), buf, n) };
    }
    value.len() as i64
}

/// Logical bytes, bytes on disk (segments + metadata), file count. Returns 0 or -errno.
/// # Safety
/// Pointers must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_statfs(st: *const KrakenStore, logical: *mut u64, on_disk: *mut u64, files: *mut u64) -> c_int {
    let st = unsafe { &*st };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| st.0.stats_fast())) {
        Ok(Ok(s)) => {
            unsafe {
                *logical = s.logical_bytes;
                *on_disk = s.segment_bytes + s.metadata_bytes;
                *files = s.files;
            }
            0
        }
        Ok(Err(e)) => -errno_of(&e),
        Err(_) => -libc::EIO,
    }
}
