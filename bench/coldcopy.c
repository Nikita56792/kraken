// Copies a tree writing with F_NOCACHE so the copy is NOT in the kernel page cache
// (a fair "cold" baseline without `sudo purge`). Regular files, dirs, symlinks only.
#define _DARWIN_C_SOURCE
#include <ftw.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
typedef struct { char *path; mode_t mode; } dirmode_t;
static const char *src, *dst; static size_t srclen; static char *buf;
static dirmode_t *dirs; static size_t ndirs, capdirs;
static void record_dir(const char *path, mode_t mode) {
  if ((mode & 0700) == 0700) return;
  if (ndirs == capdirs) {
    size_t ncap = capdirs ? capdirs * 2 : 64;
    dirmode_t *nd = realloc(dirs, ncap * sizeof *nd);
    if (!nd) return;
    dirs = nd; capdirs = ncap;
  }
  char *copy = strdup(path);
  if (!copy) return;
  dirs[ndirs].path = copy;
  dirs[ndirs].mode = mode;
  ndirs++;
}
static int cb(const char *p, const struct stat *st, int type, struct FTW *f) {
  char out[4096]; snprintf(out, sizeof out, "%s%s", dst, p + srclen);
  if (type == FTW_D) {
    mode_t mode = st->st_mode & 07777;
    (void)mkdir(out, mode | 0700);
    record_dir(out, mode);
    (void)f;
    return 0;
  }
  if (type == FTW_SL) { char t[4096]; ssize_t n = readlink(p, t, sizeof t - 1); if (n >= 0) { t[n] = 0; symlink(t, out); } return 0; }
  if (type != FTW_F) return 0;
  int in = open(p, O_RDONLY), o = open(out, O_WRONLY | O_CREAT | O_TRUNC, st->st_mode & 07777);
  if (in < 0 || o < 0) { perror(p); if (in >= 0) close(in); if (o >= 0) close(o); return 0; }
  fcntl(o, F_NOCACHE, 1); ssize_t n;
  while ((n = read(in, buf, 8 << 20)) > 0) write(o, buf, n);
  close(in); close(o); return 0;
}
int main(int argc, char **argv) {
  if (argc < 3) { fprintf(stderr, "usage: %s src dst\n", argv[0]); return 1; }
  src = argv[1]; dst = argv[2]; srclen = strlen(src); buf = malloc(8 << 20);
  mkdir(dst, 0755);
  int rc = nftw(src, cb, 64, FTW_PHYS);
  /* Restore read-only/restricted directory modes bottom-up after copying. */
  for (size_t i = ndirs; i-- > 0; ) {
    chmod(dirs[i].path, dirs[i].mode);
    free(dirs[i].path);
  }
  free(dirs);
  return rc;
}
