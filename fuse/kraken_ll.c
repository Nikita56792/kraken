// Read-only macFUSE front-end over the Kraken engine on the libfuse3 LOW-LEVEL (inode-based) API.
// Same semantics as fuse/kraken_fuse.c (high-level API) but without the path→inode resolution that the
// high-level layer performs on every request; the kernel talks to us in inode numbers, which are the
// engine's own inode numbers (root = 1), so nothing is translated.
// Build: see fuse/build_ll.sh.  Mount:  kraken_ll <store> <mountpoint> [-o options] [-f] [-s] [-d]
// Recommended options (macFUSE): -o ro,noappledouble,local,volname=Kraken   (do NOT raise blocksize=)
#define FUSE_USE_VERSION 312
#define FUSE_DARWIN_ENABLE_EXTENSIONS 0   // plain POSIX structs (struct stat / statvfs, vanilla xattr signatures)
#define _DARWIN_C_SOURCE
#include <fuse3/fuse_lowlevel.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <mach/mach_time.h>
#include "kraken.h"

#define TIMEOUT 3600.0          // content is immutable: entries and attributes never expire in practice
#define NEG_TIMEOUT 60.0

static KrakenStore *store;
static int trace;

// ---- stats (KRAKEN_TRACE) ---------------------------------------------------------------------------
static _Atomic unsigned long n_lookup, n_getattr, n_opendir, n_readdir, n_readdirplus, n_read, n_open, n_xattr,
    n_access, n_forget, n_release, n_releasedir, n_readlink, n_statfs;
static _Atomic unsigned long long read_ns, lookup_ns, opendir_ns;
static _Atomic unsigned long hist[32];
static mach_timebase_info_data_t tb_info;
static pthread_once_t tb_once = PTHREAD_ONCE_INIT;
static void tb_init(void) { mach_timebase_info(&tb_info); }
static double mono_ns(void) {
  pthread_once(&tb_once, tb_init);
  return mach_absolute_time() * (double)tb_info.numer / tb_info.denom;
}

// ---- per-thread reusable reply buffer ---------------------------------------------------------------
// fuse_reply_buf() copies synchronously into /dev/fuse, so one buffer per worker thread is enough.
// This avoids the malloc/munmap + page-fault cost per read that the high-level layer pays.
struct tbuf { char *p; size_t cap; };
static char tbuf_empty_sentinel[1];
static pthread_key_t tbuf_key; static pthread_once_t tbuf_once = PTHREAD_ONCE_INIT;
static void tbuf_destroy(void *v) { struct tbuf *t = v; free(t->p); free(t); }
static void tbuf_init(void) { pthread_key_create(&tbuf_key, tbuf_destroy); }
static char *tbuf_get(size_t n) {
  if (n == 0) return tbuf_empty_sentinel;
  pthread_once(&tbuf_once, tbuf_init);
  struct tbuf *t = pthread_getspecific(tbuf_key);
  if (!t) { t = calloc(1, sizeof *t); if (!t) return NULL; pthread_setspecific(tbuf_key, t); }
  if (t->cap < n) {
    char *p = malloc(n);
    if (!p) return NULL;
    free(t->p);
    t->p = p;
    t->cap = n;
  }
  return t->p;
}

// ---- parent map: child dir ino -> (parent ino, lookup refcount), filled by lookup/readdirplus, ------
// ---- evicted on forget, used for ".." ---------------------------------------------------------------
static struct { uint64_t *k, *v, *rc; size_t cap, n; pthread_rwlock_t lock; } pmap = { .lock = PTHREAD_RWLOCK_INITIALIZER };
static size_t pmap_slot(uint64_t key, size_t cap) { return (size_t)((key * 0x9E3779B97F4A7C15ull) >> 20) & (cap - 1); }
static void pmap_put(uint64_t child, uint64_t parent) {
  if (child == FUSE_ROOT_ID || child == 0) return;
  pthread_rwlock_wrlock(&pmap.lock);
  if ((pmap.n + 1) * 2 > pmap.cap) {
    size_t ncap = pmap.cap ? pmap.cap * 2 : 4096;
    uint64_t *nk = calloc(ncap, sizeof *nk), *nv = calloc(ncap, sizeof *nv), *nr = calloc(ncap, sizeof *nr);
    if (!nk || !nv || !nr) { free(nk); free(nv); free(nr); pthread_rwlock_unlock(&pmap.lock); return; }
    for (size_t i = 0; i < pmap.cap; i++) if (pmap.k[i]) {
      size_t s = pmap_slot(pmap.k[i], ncap); while (nk[s]) s = (s + 1) & (ncap - 1);
      nk[s] = pmap.k[i]; nv[s] = pmap.v[i]; nr[s] = pmap.rc[i];
    }
    free(pmap.k); free(pmap.v); free(pmap.rc); pmap.k = nk; pmap.v = nv; pmap.rc = nr; pmap.cap = ncap;
  }
  size_t s = pmap_slot(child, pmap.cap);
  while (pmap.k[s] && pmap.k[s] != child) s = (s + 1) & (pmap.cap - 1);
  if (!pmap.k[s]) { pmap.k[s] = child; pmap.rc[s] = 1; pmap.n++; }
  else { pmap.rc[s]++; }
  pmap.v[s] = parent;
  pthread_rwlock_unlock(&pmap.lock);
}
static void pmap_inc(uint64_t ino) {
  if (ino == FUSE_ROOT_ID || ino == 0) return;
  pthread_rwlock_wrlock(&pmap.lock);
  if (pmap.cap) {
    size_t s = pmap_slot(ino, pmap.cap);
    while (pmap.k[s]) {
      if (pmap.k[s] == ino) { pmap.rc[s]++; break; }
      s = (s + 1) & (pmap.cap - 1);
    }
  }
  pthread_rwlock_unlock(&pmap.lock);
}
static void pmap_forget(uint64_t child, uint64_t nlookup) {
  if (child == FUSE_ROOT_ID || child == 0) return;
  pthread_rwlock_wrlock(&pmap.lock);
  if (pmap.cap) {
    size_t mask = pmap.cap - 1;
    size_t s = pmap_slot(child, pmap.cap);
    while (pmap.k[s]) {
      if (pmap.k[s] == child) {
        if (pmap.rc[s] > nlookup) {
          pmap.rc[s] -= nlookup;
        } else {
          pmap.n--;
          size_t hole = s;
          size_t cur = (hole + 1) & mask;
          while (pmap.k[cur]) {
            size_t home = pmap_slot(pmap.k[cur], pmap.cap);
            if (((cur - home) & mask) >= ((cur - hole) & mask)) {
              pmap.k[hole] = pmap.k[cur];
              pmap.v[hole] = pmap.v[cur];
              pmap.rc[hole] = pmap.rc[cur];
              hole = cur;
            }
            cur = (cur + 1) & mask;
          }
          pmap.k[hole] = 0; pmap.v[hole] = 0; pmap.rc[hole] = 0;
        }
        break;
      }
      s = (s + 1) & mask;
    }
  }
  pthread_rwlock_unlock(&pmap.lock);
}
static void pmap_free(void) {
  pthread_rwlock_wrlock(&pmap.lock);
  free(pmap.k); free(pmap.v); free(pmap.rc);
  pmap.k = pmap.v = pmap.rc = NULL;
  pmap.cap = pmap.n = 0;
  pthread_rwlock_unlock(&pmap.lock);
}
static uint64_t pmap_get(uint64_t child) {
  if (child == FUSE_ROOT_ID) return FUSE_ROOT_ID;
  uint64_t r = child;   // unknown: fall back to self (cosmetic only, ".." d_ino)
  pthread_rwlock_rdlock(&pmap.lock);
  if (pmap.cap) { size_t s = pmap_slot(child, pmap.cap); while (pmap.k[s]) { if (pmap.k[s] == child) { r = pmap.v[s]; break; } s = (s + 1) & (pmap.cap - 1); } }
  pthread_rwlock_unlock(&pmap.lock);
  return r;
}

// ---- attribute conversion ----------------------------------------------------------------------------
static struct timespec ns_to_timespec(int64_t ns) {
  int64_t sec = ns / 1000000000LL;
  int64_t rem = ns % 1000000000LL;
  if (rem < 0) {
    sec -= 1;
    rem += 1000000000LL;
  }
  return (struct timespec){ .tv_sec = (time_t)sec, .tv_nsec = (long)rem };
}
static void to_stat(const KrakenStat *k, struct stat *st) {
  memset(st, 0, sizeof *st);
  st->st_ino = k->ino; st->st_size = (off_t)k->size; st->st_mode = k->mode; st->st_uid = k->uid; st->st_gid = k->gid;
  st->st_nlink = k->nlink; st->st_flags = k->flags & ~0x20u; st->st_blksize = 65536; st->st_blocks = (k->size + 511) / 512;
  st->st_mtimespec = ns_to_timespec(k->mtime_ns);
  st->st_ctimespec = ns_to_timespec(k->ctime_ns);
  st->st_birthtimespec = ns_to_timespec(k->btime_ns);
  st->st_atimespec = st->st_mtimespec;
}
static int fill_stat(uint64_t ino, struct stat *st) {
  KrakenStat k;
  int rc = kraken_stat(store, ino, &k);
  if (rc < 0) return rc;
  to_stat(&k, st);
  return 0;
}

// ---- inode ops ----------------------------------------------------------------------------------------
static void k_lookup(fuse_req_t req, fuse_ino_t parent, const char *name) {
  n_lookup++;
  double t0 = trace ? mono_ns() : 0;
  bool is_dot = (strcmp(name, ".") == 0 || strcmp(name, "..") == 0);
  int64_t ino;
  if (is_dot)
    ino = name[1] ? (int64_t)pmap_get(parent) : (int64_t)parent;
  else
    ino = kraken_lookup_child(store, parent, name, strlen(name));
  struct fuse_entry_param e = { .attr_timeout = TIMEOUT, .entry_timeout = TIMEOUT };
  if (ino == -ENOENT) { e.ino = 0; e.entry_timeout = NEG_TIMEOUT; fuse_reply_entry(req, &e); return; }   // negative entry
  if (ino < 0) { fuse_reply_err(req, (int)-ino); return; }
  int rc = fill_stat((uint64_t)ino, &e.attr);
  if (rc < 0) { fuse_reply_err(req, -rc); return; }
  e.ino = (fuse_ino_t)ino;
  if (S_ISDIR(e.attr.st_mode)) {
    if (is_dot)
      pmap_inc((uint64_t)ino);
    else if ((uint64_t)ino != parent)
      pmap_put((uint64_t)ino, parent);
  }
  if (trace) lookup_ns += (unsigned long long)(mono_ns() - t0);
  fuse_reply_entry(req, &e);
}
static void k_forget(fuse_req_t req, fuse_ino_t ino, uint64_t nlookup) {
  n_forget++;
  pmap_forget((uint64_t)ino, nlookup);
  fuse_reply_none(req);
}
static void k_getattr(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) {
  (void)fi; n_getattr++;
  struct stat st;
  int rc = fill_stat(ino, &st);
  if (rc < 0) fuse_reply_err(req, -rc); else fuse_reply_attr(req, &st, TIMEOUT);
}
static void k_readlink(fuse_req_t req, fuse_ino_t ino) {
  n_readlink++;
  char buf[4096];
  int64_t n = kraken_readlink(store, ino, (uint8_t *)buf, sizeof buf - 1);
  if (n < 0) { fuse_reply_err(req, (int)-n); return; }
  if ((size_t)n >= sizeof buf) { fuse_reply_err(req, ERANGE); return; }
  buf[n] = 0;
  fuse_reply_readlink(req, buf);
}
// Registered only with KRAKEN_ACCESS=1: on macFUSE an implemented access() costs one round trip per kernel
// permission check, whereas leaving it out makes the kernel take ENOSYS once and never ask again (same result: allow).
static void k_access(fuse_req_t req, fuse_ino_t ino, int mask) { (void)ino; (void)mask; n_access++; fuse_reply_err(req, 0); }

// ---- files ----------------------------------------------------------------------------------------------
static void k_open(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) {
  n_open++;
  if ((fi->flags & O_ACCMODE) != O_RDONLY) { fuse_reply_err(req, EROFS); return; }
  fi->fh = ino;
  fi->keep_cache = 1;   // immutable content: never purge the UBC pages on open
  fuse_reply_open(req, fi);
}
static void k_read(fuse_req_t req, fuse_ino_t ino, size_t size, off_t off, struct fuse_file_info *fi) {
  (void)fi;
  if (off < 0) { fuse_reply_err(req, EINVAL); return; }
  { int b = 0; size_t x = size; while (x > 1) { x >>= 1; b++; } hist[b < 31 ? b : 31]++; n_read++; }
  char *buf = tbuf_get(size);
  if (!buf) { fuse_reply_err(req, ENOMEM); return; }
  double t0 = trace ? mono_ns() : 0;
  int64_t n = kraken_read(store, ino, (uint64_t)off, (uint8_t *)buf, size);
  if (trace) read_ns += (unsigned long long)(mono_ns() - t0);
  if (n < 0) fuse_reply_err(req, (int)-n); else fuse_reply_buf(req, buf, (size_t)n);
}
static void k_release(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) { (void)ino; (void)fi; n_release++; fuse_reply_err(req, 0); }

// ---- directories ---------------------------------------------------------------------------------------
// opendir materialises the listing once (names, child inos, attrs); readdir/readdirplus serve it by index.
// Index 0 is ".", 1 is ".."; the offset handed to the kernel is "index of the next entry" (never 0).
struct dent { char *name; uint64_t ino; struct stat st; };
struct dirl { size_t n, cap; struct dent *e; };
static int dirl_add(struct dirl *d, const char *name, size_t len, uint64_t ino) {
  if (d->n == d->cap) {
    size_t ncap = d->cap ? d->cap * 2 : 64;
    struct dent *ne = realloc(d->e, ncap * sizeof *ne);
    if (!ne) return -ENOMEM;
    d->e = ne; d->cap = ncap;
  }
  struct dent *e = &d->e[d->n];
  e->name = malloc(len + 1);
  if (!e->name) return -ENOMEM;
  memcpy(e->name, name, len); e->name[len] = 0;
  e->ino = ino;
  if (fill_stat(ino, &e->st) < 0) { memset(&e->st, 0, sizeof e->st); e->st.st_ino = ino; }
  d->n++;
  return 0;
}
static int collect_cb(void *ctx, const char *name, size_t len, uint64_t ino) { return dirl_add(ctx, name, len, ino); }
static void dirl_free(struct dirl *d) {
  if (!d) return;
  for (size_t i = 0; i < d->n; i++) free(d->e[i].name);
  free(d->e); free(d);
}
static void k_opendir(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) {
  n_opendir++;
  double t0 = trace ? mono_ns() : 0;
  struct dirl *d = calloc(1, sizeof *d);
  if (!d) { fuse_reply_err(req, ENOMEM); return; }
  int rc = dirl_add(d, ".", 1, ino);
  if (rc == 0) rc = dirl_add(d, "..", 2, pmap_get(ino));
  if (rc == 0) rc = kraken_readdir(store, ino, d, collect_cb);
  if (rc < 0) { dirl_free(d); fuse_reply_err(req, -rc); return; }
  fi->fh = (uint64_t)(uintptr_t)d;
  if (trace) opendir_ns += (unsigned long long)(mono_ns() - t0);
  fuse_reply_open(req, fi);
}
static void k_readdir(fuse_req_t req, fuse_ino_t ino, size_t size, off_t off, struct fuse_file_info *fi) {
  (void)ino; n_readdir++;
  struct dirl *d = (struct dirl *)(uintptr_t)fi->fh;
  char *buf = tbuf_get(size);
  if (!d || !buf) { fuse_reply_err(req, d ? ENOMEM : EBADF); return; }
  size_t pos = 0;
  for (size_t i = off < 0 ? 0 : (size_t)off; i < d->n; i++) {
    size_t n = fuse_add_direntry(req, buf + pos, size - pos, d->e[i].name, &d->e[i].st, (off_t)(i + 1));
    if (n > size - pos) break;
    pos += n;
  }
  fuse_reply_buf(req, buf, pos);
}
static void k_readdirplus(fuse_req_t req, fuse_ino_t ino, size_t size, off_t off, struct fuse_file_info *fi) {
  n_readdirplus++;
  struct dirl *d = (struct dirl *)(uintptr_t)fi->fh;
  char *buf = tbuf_get(size);
  if (!d || !buf) { fuse_reply_err(req, d ? ENOMEM : EBADF); return; }
  size_t pos = 0;
  for (size_t i = off < 0 ? 0 : (size_t)off; i < d->n; i++) {
    struct fuse_entry_param e = { .attr = d->e[i].st, .attr_timeout = TIMEOUT, .entry_timeout = TIMEOUT };
    e.ino = i < 2 ? 0 : d->e[i].ino;   // "." and "..": attrs only, no dentry / lookup count (libfuse convention)
    size_t n = fuse_add_direntry_plus(req, buf + pos, size - pos, d->e[i].name, &e, (off_t)(i + 1));
    if (n > size - pos) break;
    if (i >= 2 && S_ISDIR(d->e[i].st.st_mode) && d->e[i].ino != (uint64_t)ino) {
      pmap_put(d->e[i].ino, (uint64_t)ino);
    }
    pos += n;
  }
  fuse_reply_buf(req, buf, pos);
}
static void k_releasedir(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) {
  (void)ino; n_releasedir++;
  dirl_free((struct dirl *)(uintptr_t)fi->fh);
  fuse_reply_err(req, 0);
}

// ---- xattr / statfs -----------------------------------------------------------------------------------
static void xattr_reply(fuse_req_t req, fuse_ino_t ino, const char *name, size_t size) {
  n_xattr++;
  if (size == 0) {
    int64_t n = kraken_xattr(store, ino, name, NULL, 0);
    if (n < 0) fuse_reply_err(req, (int)-n); else fuse_reply_xattr(req, (size_t)n);
    return;
  }
  char *buf = tbuf_get(size);
  if (!buf) { fuse_reply_err(req, ENOMEM); return; }
  int64_t n = kraken_xattr(store, ino, name, (uint8_t *)buf, size);
  if (n < 0) fuse_reply_err(req, (int)-n);
  else if ((size_t)n > size) fuse_reply_err(req, ERANGE);
  else fuse_reply_buf(req, buf, (size_t)n);
}
// With FUSE_DARWIN_ENABLE_EXTENSIONS=0 macFUSE's fuse_lowlevel.h declares the vanilla signatures
// (the Darwin variant adds `uint32_t position` for resource forks; not needed here).
static void k_getxattr(fuse_req_t req, fuse_ino_t ino, const char *name, size_t size) { xattr_reply(req, ino, name, size); }
static void k_listxattr(fuse_req_t req, fuse_ino_t ino, size_t size) { xattr_reply(req, ino, NULL, size); }
// kraken_statfs() walks the whole inode and chunk tables (~2 ms for 50k inodes) and macOS libc opendir()
// calls fstatfs() for every directory it opens, so the totals are computed once: the volume is immutable.
static struct { pthread_mutex_t lock; int state; uint64_t logical, on_disk, files; } sfc = { PTHREAD_MUTEX_INITIALIZER, 0, 0, 0, 0 };
static int cached_statfs(uint64_t *logical, uint64_t *on_disk, uint64_t *files) {
  if (getenv("KRAKEN_STATFS_LIVE")) return kraken_statfs(store, logical, on_disk, files);
  pthread_mutex_lock(&sfc.lock);
  if (sfc.state == 0) {
    uint64_t l = 0, d = 0, f = 0;
    int rc = kraken_statfs(store, &l, &d, &f);
    if (rc < 0) {
      pthread_mutex_unlock(&sfc.lock);
      return rc;
    }
    sfc.logical = l;
    sfc.on_disk = d;
    sfc.files = f;
    sfc.state = 1;
  }
  *logical = sfc.logical; *on_disk = sfc.on_disk; *files = sfc.files;
  pthread_mutex_unlock(&sfc.lock);
  return 0;
}
static void k_statfs(fuse_req_t req, fuse_ino_t ino) {
  (void)ino; n_statfs++;
  uint64_t logical, on_disk, files;
  int rc = cached_statfs(&logical, &on_disk, &files);
  if (rc < 0) { fuse_reply_err(req, -rc); return; }
  struct statvfs sv; memset(&sv, 0, sizeof sv);
  sv.f_bsize = sv.f_frsize = 4096;
  sv.f_blocks = logical / 4096 + 1; sv.f_bfree = sv.f_bavail = 0;
  sv.f_files = files + 1; sv.f_ffree = 0; sv.f_namemax = 255;
  fuse_reply_statfs(req, &sv);
}

// ---- session ----------------------------------------------------------------------------------------------
static void k_init(void *userdata, struct fuse_conn_info *conn) {
  (void)userdata;
  if (getenv("KRAKEN_MAXREAD")) conn->max_read = (unsigned)strtoul(getenv("KRAKEN_MAXREAD"), NULL, 10);
  bool rdp   = fuse_set_feature_flag(conn, FUSE_CAP_READDIRPLUS);
  bool rdpa  = rdp && !getenv("KRAKEN_READDIRPLUS_ALWAYS") && fuse_set_feature_flag(conn, FUSE_CAP_READDIRPLUS_AUTO);
  bool async = fuse_set_feature_flag(conn, FUSE_CAP_ASYNC_READ);
  bool pdir  = fuse_set_feature_flag(conn, FUSE_CAP_PARALLEL_DIROPS);
  bool csym  = !getenv("KRAKEN_NO_CACHE_SYMLINKS") && fuse_set_feature_flag(conn, FUSE_CAP_CACHE_SYMLINKS);   // targets are immutable
  if (trace)
    fprintf(stderr, "conn: proto=%u.%u max_read=%u max_readahead=%u max_write=%u max_background=%u\n"
                    "      capable=%#x want=%#x capable_ext=%#llx want_ext=%#llx capable_darwin=%#llx want_darwin=%#llx\n"
                    "      readdirplus=%s readdirplus_auto=%s async_read=%s parallel_dirops=%s cache_symlinks=%s\n",
            conn->proto_major, conn->proto_minor, conn->max_read, conn->max_readahead, conn->max_write, conn->max_background,
            conn->capable, conn->want, (unsigned long long)conn->capable_ext, (unsigned long long)conn->want_ext,
            (unsigned long long)conn->capable_darwin, (unsigned long long)conn->want_darwin,
            rdp ? "yes" : "NOT OFFERED", rdpa ? "yes" : "no", async ? "yes" : "no", pdir ? "yes" : "no", csym ? "yes" : "no");
}
static void k_destroy(void *userdata) {
  (void)userdata;
  if (!trace) return;
  fprintf(stderr, "lookup=%lu forget=%lu getattr=%lu access=%lu readlink=%lu opendir=%lu readdir=%lu readdirplus=%lu releasedir=%lu "
                  "open=%lu release=%lu xattr=%lu statfs=%lu read=%lu (%.1f us/req inside kraken_read)\n",
          (unsigned long)n_lookup, (unsigned long)n_forget, (unsigned long)n_getattr, (unsigned long)n_access, (unsigned long)n_readlink,
          (unsigned long)n_opendir, (unsigned long)n_readdir, (unsigned long)n_readdirplus, (unsigned long)n_releasedir,
          (unsigned long)n_open, (unsigned long)n_release, (unsigned long)n_xattr, (unsigned long)n_statfs,
          (unsigned long)n_read, n_read ? read_ns / 1e3 / n_read : 0.0);
  fprintf(stderr, "engine time: lookup %.1f us/req, opendir(+stat of every entry) %.1f us/req\n",
          n_lookup ? lookup_ns / 1e3 / n_lookup : 0.0, n_opendir ? opendir_ns / 1e3 / n_opendir : 0.0);
  for (int b = 0; b < 32; b++) if (hist[b]) fprintf(stderr, "  read size 2^%d..: %lu\n", b, (unsigned long)hist[b]);
}

static struct fuse_lowlevel_ops ops = {
  .init = k_init, .destroy = k_destroy,
  .lookup = k_lookup, .forget = k_forget, .getattr = k_getattr, .readlink = k_readlink,
  .open = k_open, .read = k_read, .release = k_release,
  .opendir = k_opendir, .readdir = k_readdir, .readdirplus = k_readdirplus, .releasedir = k_releasedir,
  .getxattr = k_getxattr, .listxattr = k_listxattr, .statfs = k_statfs,
};

// The high-level-only options (they are libfuse's fuse.c config, not mount options) are dropped so the
// same "-o" string can be used with both binaries; kernel_cache is implemented here via keep_cache=1.
static void strip_hl_opts(char *o) {
  char *out = o, *save = NULL;
  for (char *tok = strtok_r(o, ",", &save); tok; tok = strtok_r(NULL, ",", &save)) {
    if (!strcmp(tok, "kernel_cache") || !strcmp(tok, "auto_cache") || !strcmp(tok, "noauto_cache") || !strcmp(tok, "use_ino")) continue;
    size_t l = strlen(tok);
    if (out != o) *out++ = ',';
    memmove(out, tok, l); out += l;
  }
  *out = 0;
}

int main(int argc, char **argv) {
  if (argc < 3 || argv[1][0] == '-' || argv[2][0] == '-') { fprintf(stderr, "usage: %s <store> <mountpoint> [-o opts] [-f] [-s] [-d]\n", argv[0]); return 2; }
  trace = getenv("KRAKEN_TRACE") != NULL;
  if (getenv("KRAKEN_ACCESS")) ops.access = k_access;   // see k_access
  const char *profile = getenv("KRAKEN_PROFILE");
  const char *cache = getenv("KRAKEN_CACHE_MB");
  store = kraken_open(argv[1], profile ? profile : "balanced", cache ? strtoull(cache, NULL, 10) : UINT64_MAX);
  if (!store) { fprintf(stderr, "cannot open store %s\n", argv[1]); return 1; }

  struct fuse_args args = FUSE_ARGS_INIT(0, NULL);
  struct fuse_cmdline_opts opts;
  memset(&opts, 0, sizeof opts);
  int exit_code = 1;

  if (fuse_opt_add_arg(&args, argv[0]) != 0) goto out_args;
  for (int i = 3; i < argc; i++) {
    char *a = argv[i];
    if (!strcmp(a, "-o") && i + 1 < argc) {
      char *o = strdup(argv[++i]);
      if (!o) { fprintf(stderr, "out of memory\n"); goto out_args; }
      strip_hl_opts(o);
      int err = 0;
      if (*o) { err = fuse_opt_add_arg(&args, "-o") || fuse_opt_add_arg(&args, o); }
      free(o);
      if (err) goto out_args;
    } else if (!strncmp(a, "-o", 2)) {
      char *o = strdup(a + 2);
      if (!o) { fprintf(stderr, "out of memory\n"); goto out_args; }
      strip_hl_opts(o);
      int err = 0;
      if (*o) { err = fuse_opt_add_arg(&args, "-o") || fuse_opt_add_arg(&args, o); }
      free(o);
      if (err) goto out_args;
    } else {
      if (fuse_opt_add_arg(&args, a) != 0) goto out_args;
    }
  }
  if (fuse_opt_add_arg(&args, argv[2]) != 0) goto out_args;
  if (fuse_parse_cmdline(&args, &opts) != 0) { exit_code = 2; goto out_args; }
  if (opts.show_help) { fuse_cmdline_help(); fuse_lowlevel_help(); exit_code = 0; goto out_args; }
  if (opts.show_version) { fuse_lowlevel_version(); exit_code = 0; goto out_args; }
  if (!opts.mountpoint) { fprintf(stderr, "no mountpoint\n"); exit_code = 2; goto out_args; }

  int rc = 1;
  struct fuse_session *se = fuse_session_new(&args, &ops, sizeof ops, NULL);
  if (!se) goto out_args;
  if (fuse_set_signal_handlers(se) != 0) goto out_se;
  if (fuse_session_mount(se, opts.mountpoint) != 0) goto out_sig;
  // Always foreground: the engine is opened (and may own threads/locks) before this point, so forking is unsafe.
  if (opts.singlethread) rc = fuse_session_loop(se);
  else {
    struct fuse_loop_config *cfg = fuse_loop_cfg_create();
    if (!cfg) { fprintf(stderr, "out of memory\n"); rc = 1; }
    else {
      fuse_loop_cfg_set_clone_fd(cfg, opts.clone_fd);
      fuse_loop_cfg_set_idle_threads(cfg, opts.max_idle_threads);
      if (opts.max_threads) fuse_loop_cfg_set_max_threads(cfg, opts.max_threads);
      rc = fuse_session_loop_mt(se, cfg);
      fuse_loop_cfg_destroy(cfg);
    }
  }
  exit_code = rc ? 1 : 0;
  fuse_session_unmount(se);
out_sig:
  fuse_remove_signal_handlers(se);
out_se:
  fuse_session_destroy(se);
out_args:
  free(opts.mountpoint);
  fuse_opt_free_args(&args);
  pmap_free();
  kraken_close(store);
  return exit_code;
}
