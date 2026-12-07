//! C ABI over the read path, for filesystem front-ends (macFUSE prototype, FSKit later).
//! Every function is panic-safe and returns a negative errno on failure.

use crate::meta::Kind;
use crate::profile::Profile;
use crate::store::Store;
use std::ffi::{c_char, c_int, CStr, OsStr};
use std::os::unix::ffi::OsStrExt;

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
    for cause in e.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if let Some(code) = io.raw_os_error() {
                return code;
            }
        }
    }
    let s = format!("{e:#}");
    if s.contains("not found") || s.contains("no inode") { libc::ENOENT } else if s.contains("not a regular file") { libc::EISDIR } else { libc::EIO }
}

/// # Safety
/// `path` must be a NUL-terminated string. Returns NULL on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_open(path: *const c_char, profile: *const c_char, cache_mb: u64) -> *mut KrakenStore {
    if path.is_null() {
        return std::ptr::null_mut();
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<*mut KrakenStore> {
        let path_bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
        let path = std::path::Path::new(OsStr::from_bytes(path_bytes));
        let prof = if profile.is_null() { "balanced" } else { unsafe { CStr::from_ptr(profile) }.to_str()? };
        let mut s = Profile::parse(prof)?.settings();
        if cache_mb != u64::MAX {
            s.cache_bytes = cache_mb.saturating_mul(1u64 << 20);
        }
        let st = Store::open(path, s)?;
        st.watch_memory_pressure();
        Ok(Box::into_raw(Box::new(KrakenStore(st))))
    }));
    match r {
        Ok(Ok(ptr)) => ptr,
        _ => std::ptr::null_mut(),
    }
}

/// # Safety
/// `st` must come from `kraken_open` and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_close(st: *mut KrakenStore) {
    if !st.is_null() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(unsafe { Box::from_raw(st) });
        }));
    }
}

/// Resolves an absolute path inside the store to an inode number (>0) or -errno.
/// # Safety
/// Pointers must be valid; `path` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_lookup(st: *const KrakenStore, path: *const c_char) -> i64 {
    if st.is_null() || path.is_null() {
        return -(libc::EINVAL as i64);
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let st = unsafe { &*st };
        let path = unsafe { CStr::from_ptr(path) }.to_string_lossy();
        match st.0.lookup(&path) {
            Ok(Some(ino)) => ino as i64,
            Ok(None) => -(libc::ENOENT as i64),
            Err(e) => -(errno_of(&e) as i64),
        }
    })) {
        Ok(rc) => rc,
        Err(_) => -(libc::EIO as i64),
    }
}

/// One directory-entry lookup (dentry-cached): child inode (>0), -ENOENT, or -errno.
/// # Safety
/// `name` points to `name_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_lookup_child(st: *const KrakenStore, parent: u64, name: *const c_char, name_len: usize) -> i64 {
    if st.is_null() || (name_len > 0 && name.is_null()) {
        return -(libc::EINVAL as i64);
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let st = unsafe { &*st };
        let name = if name_len == 0 { &[] } else { unsafe { std::slice::from_raw_parts(name as *const u8, name_len) } };
        match st.0.lookup_child(parent, name) {
            Ok(Some(ino)) => ino as i64,
            Ok(None) => -(libc::ENOENT as i64),
            Err(e) => -(errno_of(&e) as i64),
        }
    })) {
        Ok(rc) => rc,
        Err(_) => -(libc::EIO as i64),
    }
}

/// # Safety
/// Pointers must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_stat(st: *const KrakenStore, ino: u64, out: *mut KrakenStat) -> c_int {
    if st.is_null() || out.is_null() {
        return -libc::EINVAL;
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let st = unsafe { &*st };
        match st.0.stat(ino) {
            Ok(i) => {
                unsafe {
                    *out = KrakenStat {
                        ino, size: i.size, mode: i.mode, uid: i.uid, gid: i.gid, nlink: i.nlink, flags: i.flags,
                        kind: match i.kind { Kind::File => 1, Kind::Dir => 2, Kind::Symlink => 3 },
                        mtime_ns: i.mtime_ns, ctime_ns: i.ctime_ns, btime_ns: i.btime_ns,
                    };
                }
                0
            }
            Err(e) => -errno_of(&e),
        }
    })) {
        Ok(rc) => rc,
        Err(_) => -libc::EIO,
    }
}

/// Calls `cb(ctx, name, name_len, child_ino)` for every entry; returns 0, the first non-zero
/// return value from `cb`, or -errno.
/// # Safety
/// Pointers must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_readdir(
    st: *const KrakenStore, ino: u64, ctx: *mut libc::c_void,
    cb: unsafe extern "C" fn(*mut libc::c_void, *const c_char, usize, u64) -> c_int,
) -> c_int {
    if st.is_null() {
        return -libc::EINVAL;
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let st = unsafe { &*st };
        match st.0.read_dir(ino) {
            Ok(list) => {
                for (name, child) in list {
                    let rc = unsafe { cb(ctx, name.as_ptr() as *const c_char, name.len(), child) };
                    if rc != 0 {
                        return rc;
                    }
                }
                0
            }
            Err(e) => -errno_of(&e),
        }
    })) {
        Ok(rc) => rc,
        Err(_) => -libc::EIO,
    }
}

/// Positional read; returns bytes read (>=0) or -errno.
/// # Safety
/// `buf` must have room for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_read(st: *const KrakenStore, ino: u64, offset: u64, buf: *mut u8, len: usize) -> i64 {
    if st.is_null() || (len > 0 && buf.is_null()) {
        return -(libc::EINVAL as i64);
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let st = unsafe { &*st };
        let capped = len.min(i64::MAX as usize);
        let out = if capped == 0 { &mut [] } else { unsafe { std::slice::from_raw_parts_mut(buf, capped) } };
        match st.0.read_at(ino, offset, out) {
            Ok(n) => n.min(i64::MAX as usize) as i64,
            Err(e) => -(errno_of(&e) as i64),
        }
    })) {
        Ok(rc) => rc,
        Err(_) => -(libc::EIO as i64),
    }
}

/// Symlink target into `buf` (not NUL-terminated); returns length (>=0), -ERANGE if `len > 0` and
/// the target exceeds `len`, or -errno. With `len == 0` returns the full target length without copying.
/// # Safety
/// `buf` must have room for `len` bytes (`buf` may be NULL when `len == 0`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_readlink(st: *const KrakenStore, ino: u64, buf: *mut u8, len: usize) -> i64 {
    if st.is_null() || (len > 0 && buf.is_null()) {
        return -(libc::EINVAL as i64);
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let st = unsafe { &*st };
        match st.0.readlink(ino) {
            Ok(t) => {
                if len == 0 {
                    return t.len().min(i64::MAX as usize) as i64;
                }
                if t.len() > len {
                    return -(libc::ERANGE as i64);
                }
                if !t.is_empty() {
                    unsafe { std::ptr::copy_nonoverlapping(t.as_ptr(), buf, t.len()) };
                }
                t.len().min(i64::MAX as usize) as i64
            }
            Err(e) => -(errno_of(&e) as i64),
        }
    })) {
        Ok(rc) => rc,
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
    if st.is_null() || (len > 0 && buf.is_null()) {
        return -(libc::EINVAL as i64);
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let st = unsafe { &*st };
        let value: Vec<u8> = if name.is_null() {
            match st.0.xattrs(ino) {
                Ok(list) => list.iter().flat_map(|(k, _)| k.as_bytes().iter().copied().chain(std::iter::once(0u8))).collect(),
                Err(e) => return -(errno_of(&e) as i64),
            }
        } else {
            let want = unsafe { CStr::from_ptr(name) }.to_string_lossy();
            match st.0.get_xattr(ino, &want) {
                Ok(Some(v)) => v,
                Ok(None) => return -(libc::ENOATTR as i64),
                Err(e) => return -(errno_of(&e) as i64),
            }
        };
        if len > 0 {
            let n = value.len().min(len);
            if n > 0 {
                unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), buf, n) };
            }
        }
        value.len().min(i64::MAX as usize) as i64
    })) {
        Ok(rc) => rc,
        Err(_) => -(libc::EIO as i64),
    }
}

/// Logical bytes, bytes on disk (segments + parity + hot + metadata), file count. Returns 0 or -errno.
/// # Safety
/// Pointers must be valid (output pointers may be NULL if that field is not needed).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kraken_statfs(st: *const KrakenStore, logical: *mut u64, on_disk: *mut u64, files: *mut u64) -> c_int {
    if st.is_null() {
        return -libc::EINVAL;
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let st = unsafe { &*st };
        match st.0.stats_fast() {
            Ok(s) => {
                unsafe {
                    if !logical.is_null() {
                        *logical = s.logical_bytes;
                    }
                    if !on_disk.is_null() {
                        *on_disk = s.segment_bytes + s.parity_bytes + s.hot_disk_bytes + s.metadata_bytes;
                    }
                    if !files.is_null() {
                        *files = s.files;
                    }
                }
                0
            }
            Err(e) => -errno_of(&e),
        }
    })) {
        Ok(rc) => rc,
        Err(_) => -libc::EIO,
    }
}
