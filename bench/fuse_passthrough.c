// Minimal writable passthrough over an APFS directory: measures the macFUSE-kext ceiling for
// small-file and large-file I/O (no engine, no compression). Usage: passthrough <backing> <mnt> [fuse opts]
#define FUSE_USE_VERSION 35
#define FUSE_DARWIN_ENABLE_EXTENSIONS 0
#define _DARWIN_C_SOURCE
#include <fuse3/fuse.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/time.h>
#include <sys/xattr.h>
#include <unistd.h>

static char root[PATH_MAX];
static void full(char *out, const char *p) { snprintf(out, PATH_MAX, "%s%s", root, p); }
#define P(v) char v[PATH_MAX]; full(v, path)

static int x_getattr(const char *path, struct stat *st, struct fuse_file_info *fi) {
  if (fi) return fstat((int)fi->fh, st) ? -errno : 0;
  P(f); return lstat(f, st) ? -errno : 0;
}
static int x_access(const char *path, int mask) { P(f); return access(f, mask) ? -errno : 0; }
static int x_readlink(const char *path, char *buf, size_t n) { P(f); ssize_t r = readlink(f, buf, n - 1); if (r < 0) return -errno; buf[r] = 0; return 0; }
static int x_readdir(const char *path, void *buf, fuse_fill_dir_t fill, off_t off, struct fuse_file_info *fi, enum fuse_readdir_flags fl) {
  (void)off; (void)fi; (void)fl; P(f);
  DIR *d = opendir(f); if (!d) return -errno;
  struct dirent *e;
  while ((e = readdir(d))) { struct stat st = { .st_ino = e->d_ino, .st_mode = (mode_t)(DTTOIF(e->d_type)) }; if (fill(buf, e->d_name, &st, 0, 0)) break; }
  closedir(d); return 0;
}
static int x_mkdir(const char *path, mode_t m) { P(f); return mkdir(f, m) ? -errno : 0; }
static int x_unlink(const char *path) { P(f); return unlink(f) ? -errno : 0; }
static int x_rmdir(const char *path) { P(f); return rmdir(f) ? -errno : 0; }
static int x_symlink(const char *to, const char *path) { P(f); return symlink(to, f) ? -errno : 0; }
static int x_rename(const char *from, const char *to, unsigned int flags) { (void)flags; char a[PATH_MAX], b[PATH_MAX]; full(a, from); full(b, to); return rename(a, b) ? -errno : 0; }
static int x_link(const char *from, const char *to) { char a[PATH_MAX], b[PATH_MAX]; full(a, from); full(b, to); return link(a, b) ? -errno : 0; }
static int x_chmod(const char *path, mode_t m, struct fuse_file_info *fi) { if (fi) return fchmod((int)fi->fh, m) ? -errno : 0; P(f); return lchmod(f, m) ? -errno : 0; }
static int x_chown(const char *path, uid_t u, gid_t g, struct fuse_file_info *fi) { (void)fi; P(f); return lchown(f, u, g) ? -errno : 0; }
static int x_truncate(const char *path, off_t sz, struct fuse_file_info *fi) { if (fi) return ftruncate((int)fi->fh, sz) ? -errno : 0; P(f); return truncate(f, sz) ? -errno : 0; }
static int x_utimens(const char *path, const struct timespec tv[2], struct fuse_file_info *fi) { (void)fi; P(f); return utimensat(AT_FDCWD, f, tv, AT_SYMLINK_NOFOLLOW) ? -errno : 0; }
static int x_create(const char *path, mode_t m, struct fuse_file_info *fi) { P(f); int fd = open(f, fi->flags | O_CREAT, m); if (fd < 0) return -errno; fi->fh = (uint64_t)fd; return 0; }
static int x_open(const char *path, struct fuse_file_info *fi) { P(f); int fd = open(f, fi->flags); if (fd < 0) return -errno; fi->fh = (uint64_t)fd; fi->keep_cache = 1; return 0; }
static int x_read(const char *path, char *buf, size_t n, off_t off, struct fuse_file_info *fi) { (void)path; ssize_t r = pread((int)fi->fh, buf, n, off); return r < 0 ? -errno : (int)r; }
static int x_write(const char *path, const char *buf, size_t n, off_t off, struct fuse_file_info *fi) { (void)path; ssize_t r = pwrite((int)fi->fh, buf, n, off); return r < 0 ? -errno : (int)r; }
static int x_statfs(const char *path, struct statvfs *s) { (void)path; return statvfs(root, s) ? -errno : 0; }
static int x_release(const char *path, struct fuse_file_info *fi) { (void)path; close((int)fi->fh); return 0; }
static int x_fsync(const char *path, int ds, struct fuse_file_info *fi) { (void)path; (void)ds; return fsync((int)fi->fh) ? -errno : 0; }
static int x_setxattr(const char *path, const char *n, const char *v, size_t sz, int fl) { P(f); return setxattr(f, n, v, sz, 0, fl | XATTR_NOFOLLOW) ? -errno : 0; }
static int x_getxattr(const char *path, const char *n, char *v, size_t sz) { P(f); ssize_t r = getxattr(f, n, v, sz, 0, XATTR_NOFOLLOW); return r < 0 ? -errno : (int)r; }
static int x_listxattr(const char *path, char *l, size_t sz) { P(f); ssize_t r = listxattr(f, l, sz, XATTR_NOFOLLOW); return r < 0 ? -errno : (int)r; }
static int x_removexattr(const char *path, const char *n) { P(f); return removexattr(f, n, XATTR_NOFOLLOW) ? -errno : 0; }
static void *x_init(struct fuse_conn_info *conn, struct fuse_config *cfg) {
  (void)conn; cfg->use_ino = 1; cfg->entry_timeout = 60; cfg->attr_timeout = 60; cfg->negative_timeout = 5; cfg->kernel_cache = 1; return NULL;
}

static const struct fuse_operations ops = {
  .init = x_init, .getattr = x_getattr, .access = x_access, .readlink = x_readlink, .readdir = x_readdir,
  .mkdir = x_mkdir, .unlink = x_unlink, .rmdir = x_rmdir, .symlink = x_symlink, .rename = x_rename, .link = x_link,
  .chmod = x_chmod, .chown = x_chown, .truncate = x_truncate, .utimens = x_utimens, .create = x_create, .open = x_open,
  .read = x_read, .write = x_write, .statfs = x_statfs, .release = x_release, .fsync = x_fsync,
  .setxattr = x_setxattr, .getxattr = x_getxattr, .listxattr = x_listxattr, .removexattr = x_removexattr,
};

int main(int argc, char **argv) {
  if (argc < 3) { fprintf(stderr, "usage: %s <backing> <mnt> [opts]\n", argv[0]); return 2; }
  if (!realpath(argv[1], root)) { perror("backing"); return 1; }
  argv[1] = argv[0];
  return fuse_main(argc - 1, argv + 1, &ops, NULL);
}
