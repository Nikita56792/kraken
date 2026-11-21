// Raw SSD throughput with page cache bypassed (F_NOCACHE), seq + random, 1..N threads.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>
#include <time.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec * 1e-9; }
static const char *path; static off_t fsize; static size_t io; static int rnd; static double dur;
typedef struct { int id; uint64_t bytes, ops; double lat_max; } targ_t;

static void *worker(void *a) {
  targ_t *t = a; int fd = open(path, O_RDONLY); fcntl(fd, F_NOCACHE, 1);
  uint8_t *buf; posix_memalign((void**)&buf, 16384, io);
  off_t pos = (fsize / 16) * t->id / 16384 * 16384;  // seq threads start at different offsets
  double end = now() + dur;
  while (now() < end) {
    off_t off = rnd ? ((off_t)arc4random_uniform((uint32_t)((fsize - io) / 16384)) * 16384) : pos;
    double t0 = now();
    ssize_t r = pread(fd, buf, io, off);
    double l = now() - t0; if (l > t->lat_max) t->lat_max = l;
    if (r <= 0) { pos = 0; continue; }
    t->bytes += r; t->ops++; pos += r; if (pos + (off_t)io > fsize) pos = 0;
  }
  free(buf); close(fd); return NULL;
}

static void bench(const char *label, size_t iosz, int random, int nt) {
  io = iosz; rnd = random; dur = 4.0;
  pthread_t th[64]; targ_t ta[64]; double t0 = now();
  for (int i = 0; i < nt; i++) { ta[i] = (targ_t){ i, 0, 0, 0 }; pthread_create(&th[i], NULL, worker, &ta[i]); }
  uint64_t b = 0, o = 0; double lm = 0;
  for (int i = 0; i < nt; i++) { pthread_join(th[i], NULL); b += ta[i].bytes; o += ta[i].ops; if (ta[i].lat_max > lm) lm = ta[i].lat_max; }
  double el = now() - t0;
  printf("%-22s thr=%-2d %9.0f MB/s %10.0f IOPS  avg %.3f ms  max %.2f ms\n", label, nt, b / 1048576.0 / el, o / el,
         el * nt / o * 1000, lm * 1000);
  fflush(stdout);
}

int main(int argc, char **argv) {
  path = argv[1]; size_t gb = argc > 2 ? atol(argv[2]) : 8;
  struct stat sb;
  if (stat(path, &sb) != 0 || (size_t)sb.st_size < (gb << 30)) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644); fcntl(fd, F_NOCACHE, 1);
    size_t chunk = 64 << 20; uint8_t *buf; posix_memalign((void**)&buf, 16384, chunk);
    double t0 = now();
    for (size_t i = 0; i < (gb << 30) / chunk; i++) { arc4random_buf(buf, chunk); write(fd, buf, chunk); }
    fsync(fd); fcntl(fd, F_FULLFSYNC); close(fd);
    printf("write %zu GB random (incl. RNG) %.0f MB/s\n", gb, (double)(gb << 30) / 1048576.0 / (now() - t0));
  }
  stat(path, &sb); fsize = sb.st_size;
  bench("seq 1MB", 1 << 20, 0, 1);
  bench("seq 8MB", 8 << 20, 0, 1);
  bench("par 1MB", 1 << 20, 0, 4);
  bench("par 1MB", 1 << 20, 0, 8);
  bench("par 1MB", 1 << 20, 0, 16);
  bench("rand 4K", 4096, 1, 1);
  bench("rand 16K", 16384, 1, 1);
  bench("rand 16K", 16384, 1, 16);
  bench("rand 64K", 65536, 1, 1);
  bench("rand 64K", 65536, 1, 16);
  return 0;
}
