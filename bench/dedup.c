// Per-file dedup analysis (paths on stdin): whole-file / fixed / FastCDC; unique chunks compressed inline.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <lz4.h>
#include <zstd.h>
#define XXH_INLINE_ALL
#include <xxhash.h>
static uint64_t gear[256];
typedef struct { XXH128_hash_t h; uint8_t used; } slot_t;
static size_t cdc_next(const uint8_t *p, size_t n, size_t avg) {
  size_t mn = avg / 4, mx = avg * 4; if (n <= mn) return n; if (n > mx) n = mx;
  int bits = __builtin_ctzl(avg);
  uint64_t maskS = ((1ULL << (bits + 1)) - 1) << (63 - bits - 1), maskL = ((1ULL << (bits - 1)) - 1) << (63 - bits + 1);
  uint64_t fp = 0; size_t i = mn, mid = avg < n ? avg : n;
  for (; i < mid; i++) { fp = (fp << 1) + gear[p[i]]; if (!(fp & maskS)) return i + 1; }
  for (; i < n; i++)   { fp = (fp << 1) + gear[p[i]]; if (!(fp & maskL)) return i + 1; }
  return n;
}
int main(int argc, char **argv) {
  const char *mode = argv[1]; size_t avg = (size_t)atol(argv[2]) << 10;
  uint64_t s = 0x9E3779B97F4A7C15ULL; for (int i = 0; i < 256; i++) { s ^= s << 13; s ^= s >> 7; s ^= s << 17; gear[i] = s; }
  size_t tsz = 1 << 24; slot_t *tab = calloc(tsz, sizeof *tab);
  uint64_t total = 0, ubytes = 0, nch = 0, nu = 0, lzt = 0, zst = 0, nfiles = 0, small = 0, smallbytes = 0;
  size_t bufcap = 64 << 20; uint8_t *buf = malloc(bufcap); char *tmp = malloc(LZ4_COMPRESSBOUND(1 << 20) + 64);
  ZSTD_CCtx *cc = ZSTD_createCCtx(); char line[4096];
  while (fgets(line, sizeof line, stdin)) {
    line[strcspn(line, "\n")] = 0;
    int fd = open(line, O_RDONLY); struct stat sb;
    if (fd < 0) continue; if (fstat(fd, &sb) || !S_ISREG(sb.st_mode) || sb.st_size == 0) { close(fd); continue; }
    if ((size_t)sb.st_size > bufcap) { bufcap = sb.st_size; buf = realloc(buf, bufcap); }
    ssize_t got = 0, r; while (got < sb.st_size && (r = read(fd, buf + got, (sb.st_size - got) > (1 << 30) ? (1 << 30) : (sb.st_size - got))) > 0) got += r;
    close(fd); nfiles++; if (got < 4096) { small++; smallbytes += got; }
    size_t pos = 0;
    while (pos < (size_t)got) {
      size_t len = !strcmp(mode, "file") ? got - pos : !strcmp(mode, "cdc") ? cdc_next(buf + pos, got - pos, avg) : ((size_t)got - pos < avg ? got - pos : avg);
      XXH128_hash_t h = XXH3_128bits(buf + pos, len); size_t i = h.low64 & (tsz - 1); int dup = 0;
      size_t probes = 0;
      while (tab[i].used) {
        if (tab[i].h.low64 == h.low64 && tab[i].h.high64 == h.high64) { dup = 1; break; }
        if (++probes >= tsz) { fprintf(stderr, "dedup: hash table full (%zu slots)\n", tsz); return 1; }
        i = (i + 1) & (tsz - 1);
      }
      if (!dup) {
        tab[i].used = 1; tab[i].h = h; nu++; ubytes += len;
        if (!getenv("NOCOMP") && len <= (1 << 20)) {
          int c = LZ4_compress_default((const char*)buf + pos, tmp, (int)len, LZ4_COMPRESSBOUND(1 << 20)); lzt += (c > 0 && (size_t)c < len - len / 32) ? (size_t)c : len;
          size_t z = ZSTD_compressCCtx(cc, tmp, LZ4_COMPRESSBOUND(1 << 20), buf + pos, len, 3); zst += (!ZSTD_isError(z) && z < len - len / 32) ? z : len;
        } else { lzt += len; zst += len; }
      }
      total += len; nch++; pos += len;
    }
  }
  printf("%-5s avg=%3zuK files=%llu (<4K: %llu, %.1fMB) total=%.2fGB chunks=%llu uniq=%llu dedup=%.3fx | +lz4 %.3fx | +zstd3 %.3fx\n",
         mode, avg >> 10, nfiles, small, smallbytes / 1048576.0, total / 1e9, nch, nu,
         ubytes ? (double)total / ubytes : 0.0,
         lzt ? (double)total / lzt : 0.0,
         zst ? (double)total / zst : 0.0);
}
