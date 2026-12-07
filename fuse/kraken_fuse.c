// Read-only macFUSE front-end over the Kraken engine (prototype for measuring the bridge cost).
// Build: see fuse/build.sh.  Mount:  kraken_fuse <store> <mountpoint> [-o options]
// Recommended options (macFUSE): -o kernel_cache,iosize=8388608,noappledouble,local,volname=Kraken
#define FUSE_USE_VERSION 35
#define FUSE_DARWIN_ENABLE_EXTENSIONS 0   // plain POSIX structs (struct stat / statvfs / fuse_fill_dir_t)
#define _DARWIN_C_SOURCE
#include <fuse3/fuse.h>
#include <errno.h>
#include <limits.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/xattr.h>
#include "kraken.h"
#include <mach/mach_time.h>
static _Atomic unsigned long long read_ns;
static mach_timebase_info_data_t tb_info;
static pthread_once_t tb_once = PTHREAD_ONCE_INIT;
static void tb_init(void) { mach_timebase_info(&tb_info); }
static double mono_ns(void) {
  pthread_once(&tb_once, tb_init);
  return mach_absolute_time() * (double)tb_info.numer / tb_info.denom;
}

static struct timespec ns_to_timespec(int64_t ns) {
  int64_t sec = ns / 1000000000LL;
  int64_t rem = ns % 1000000000LL;
  if (rem < 0) {
    sec -= 1;
    rem += 1000000000LL;
  }
  return (struct timespec){ .tv_sec = (time_t)sec, .tv_nsec = (long)rem };
}

static KrakenStore *store;

static _Atomic unsigned long getattrs;
static int k_getattr(const char *path, struct stat *st, struct fuse_file_info *fi) {
  getattrs++;
  int64_t ino = fi ? (int64_t)fi->fh : kraken_lookup(store, path);
  if (ino < 0) return (int)ino;
  KrakenStat k;
  int rc = kraken_stat(store, (uint64_t)ino, &k);
  if (rc < 0) return rc;
  memset(st, 0, sizeof *st);
  st->st_ino = k.ino; st->st_size = (off_t)k.size; st->st_mode = k.mode; st->st_uid = k.uid; st->st_gid = k.gid;
  st->st_nlink = k.nlink; st->st_flags = k.flags & ~0x20u; st->st_blksize = 65536; st->st_blocks = (k.size + 511) / 512;
  st->st_mtimespec = ns_to_timespec(k.mtime_ns);
  st->st_ctimespec = ns_to_timespec(k.ctime_ns);
  st->st_birthtimespec = ns_to_timespec(k.btime_ns);
  st->st_atimespec = st->st_mtimespec;
  return 0;
}

struct fill { void *buf; fuse_fill_dir_t filler; };
static int add_entry(void *ctx, const char *name, size_t len, uint64_t ino) {
  struct fill *f = ctx; char n[1024];
  if (len >= sizeof n) return 0;
  memcpy(n, name, len); n[len] = 0;
  KrakenStat k; struct stat st = { .st_ino = ino };
  if (kraken_stat(store, ino, &k) == 0) st.st_mode = k.mode;   // gives readdir a d_type: no stat per entry for find/du/walk
  return f->filler(f->buf, n, &st, 0, 0);
}
static int k_readdir(const char *path, void *buf, fuse_fill_dir_t filler, off_t off, struct fuse_file_info *fi, enum fuse_readdir_flags flags) {
  (void)off; (void)flags;
  int64_t ino = fi ? (int64_t)fi->fh : kraken_lookup(store, path);
  if (ino < 0) return (int)ino;
  filler(buf, ".", NULL, 0, 0); filler(buf, "..", NULL, 0, 0);
  struct fill f = { buf, filler };
  int rc = kraken_readdir(store, (uint64_t)ino, &f, add_entry);
  return rc < 0 ? rc : 0;
}
static int k_opendir(const char *path, struct fuse_file_info *fi) {
  int64_t ino = kraken_lookup(store, path);
  if (ino < 0) return (int)ino;
  fi->fh = (uint64_t)ino;
  return 0;
}
static int k_open(const char *path, struct fuse_file_info *fi) {
  if ((fi->flags & O_ACCMODE) != O_RDONLY) return -EROFS;
  int64_t ino = kraken_lookup(store, path);
  if (ino < 0) return (int)ino;
  fi->fh = (uint64_t)ino;
  fi->keep_cache = 1;   // content is immutable on this read-only volume: let the kernel cache it
  return 0;
}
static _Atomic unsigned long hist[32], reads;
static int k_read(const char *path, char *buf, size_t size, off_t off, struct fuse_file_info *fi) {
  (void)path;
  if (off < 0) return -EINVAL;
  { int b = 0; size_t x = size; while (x > 1) { x >>= 1; b++; } hist[b < 31 ? b : 31]++; reads++; }
  double t0 = mono_ns();
  int64_t n = kraken_read(store, fi->fh, (uint64_t)off, (uint8_t *)buf, size);
  read_ns += (unsigned long long)(mono_ns() - t0);
  if (getenv("KRAKEN_TRACE_IO")) {
    if (n >= 4)
      fprintf(stderr, "read ino=%llu off=%lld size=%zu -> %lld  first=%02x%02x%02x%02x\n",
              (unsigned long long)fi->fh, (long long)off, size, (long long)n,
              (unsigned char)buf[0], (unsigned char)buf[1], (unsigned char)buf[2], (unsigned char)buf[3]);
    else
      fprintf(stderr, "read ino=%llu off=%lld size=%zu -> %lld\n",
              (unsigned long long)fi->fh, (long long)off, size, (long long)n);
  }
  if (n < 0) return (int)n;
  return n > INT_MAX ? INT_MAX : (int)n;
}
static int k_readlink(const char *path, char *buf, size_t size) {
  if (size == 0) return -EINVAL;
  int64_t ino = kraken_lookup(store, path);
  if (ino < 0) return (int)ino;
  int64_t n = kraken_readlink(store, (uint64_t)ino, (uint8_t *)buf, size - 1);
  if (n < 0) return (int)n;
  if ((size_t)n >= size) return -ERANGE;
  buf[n] = 0;
  return 0;
}
static int k_getxattr(const char *path, const char *name, char *value, size_t size) {

  int64_t ino = kraken_lookup(store, path);
  if (ino < 0) return (int)ino;
  int64_t n = kraken_xattr(store, (uint64_t)ino, name, (uint8_t *)value, size);
  if (n < 0) return (int)n;
  if (size && (size_t)n > size) return -ERANGE;
  return (int)n;
}
static int k_listxattr(const char *path, char *list, size_t size) {
  int64_t ino = kraken_lookup(store, path);
  if (ino < 0) return (int)ino;
  int64_t n = kraken_xattr(store, (uint64_t)ino, NULL, (uint8_t *)list, size);
  if (n < 0) return (int)n;
  if (size && (size_t)n > size) return -ERANGE;
  return (int)n;
}
static int k_statfs(const char *path, struct statvfs *sv) {
  (void)path;
  uint64_t logical, on_disk, files;
  if (kraken_statfs(store, &logical, &on_disk, &files) < 0) return -EIO;
  memset(sv, 0, sizeof *sv);
  sv->f_bsize = sv->f_frsize = 4096;
  sv->f_blocks = logical / 4096 + 1; sv->f_bfree = sv->f_bavail = 0;
  sv->f_files = files + 1; sv->f_ffree = 0; sv->f_namemax = 255;
  return 0;
}
static void k_destroy(void *p) {
  (void)p;
  if (!getenv("KRAKEN_TRACE")) return;
  fprintf(stderr, "read requests: %lu, getattr calls: %lu, time inside daemon read(): %.1f us/req\n", (unsigned long)reads, (unsigned long)getattrs, reads ? read_ns / 1e3 / reads : 0.0);
  for (int b = 0; b < 32; b++) if (hist[b]) fprintf(stderr, "  size 2^%d..: %lu\n", b, (unsigned long)hist[b]);
}
static void *k_init(struct fuse_conn_info *conn, struct fuse_config *cfg) {
  if (getenv("KRAKEN_MAXREAD")) conn->max_read = (unsigned)strtoul(getenv("KRAKEN_MAXREAD"), NULL, 10);
  if (getenv("KRAKEN_TRACE")) fprintf(stderr, "conn: max_read=%u max_readahead=%u max_write=%u caps=%#x want=%#x\n", conn->max_read, conn->max_readahead, conn->max_write, conn->capable, conn->want);
  cfg->kernel_cache = 1;          // read-only + immutable content ⇒ UBC may keep pages forever
  cfg->entry_timeout = 3600; cfg->attr_timeout = 3600; cfg->negative_timeout = 60;
  cfg->use_ino = 1;
  return NULL;
}

static const struct fuse_operations ops = {
  .getattr = k_getattr, .readdir = k_readdir, .opendir = k_opendir, .open = k_open, .read = k_read,
  .readlink = k_readlink, .getxattr = k_getxattr, .listxattr = k_listxattr, .statfs = k_statfs, .init = k_init, .destroy = k_destroy,
};

int main(int argc, char **argv) {
  if (argc < 3) { fprintf(stderr, "usage: %s <store> <mountpoint> [fuse options]\n", argv[0]); return 2; }
  const char *profile = getenv("KRAKEN_PROFILE");
  const char *cache = getenv("KRAKEN_CACHE_MB");
  store = kraken_open(argv[1], profile ? profile : "balanced", cache ? strtoull(cache, NULL, 10) : UINT64_MAX);
  if (!store) { fprintf(stderr, "cannot open store %s\n", argv[1]); return 1; }
  // argv for fuse: program + mountpoint + remaining options
  char **fargv = calloc((size_t)argc, sizeof *fargv);
  if (!fargv) { fprintf(stderr, "out of memory\n"); kraken_close(store); return 1; }
  int fargc = 0;
  fargv[fargc++] = argv[0]; fargv[fargc++] = argv[2];
  for (int i = 3; i < argc; i++) fargv[fargc++] = argv[i];
  int rc = fuse_main(fargc, fargv, &ops, NULL);
  free(fargv);
  kraken_close(store);
  return rc;
}
