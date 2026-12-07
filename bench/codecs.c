// Codec benchmark: block-based compress/decompress, 1 thread and N threads.
// Models how a block/extent-based compressed FS reads data.
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>
#include <time.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <compression.h>
#include <lz4.h>
#include <lz4hc.h>
#include <zstd.h>
#include <libdeflate.h>

typedef enum { C_LZ4, C_LZ4HC, C_ZSTD, C_APPLE, C_DEFLATE } kind_t;
typedef struct { const char *name; kind_t kind; int level; compression_algorithm alg; } codec_t;

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec * 1e-9; }

static uint8_t *src; static size_t srclen; static size_t bs; static size_t nblocks;
static uint8_t **cbuf; static size_t *clen; static uint8_t *israw;
static codec_t *cur;

static size_t do_compress(const uint8_t *in, size_t n, uint8_t *out, size_t cap, void *st) {
  switch (cur->kind) {
    case C_LZ4: return LZ4_compress_fast((const char*)in, (char*)out, (int)n, (int)cap, cur->level);
    case C_LZ4HC: return LZ4_compress_HC((const char*)in, (char*)out, (int)n, (int)cap, cur->level);
    case C_ZSTD: { size_t r = ZSTD_compressCCtx((ZSTD_CCtx*)st, out, cap, in, n, cur->level); return ZSTD_isError(r) ? 0 : r; }
    case C_APPLE: return compression_encode_buffer(out, cap, in, n, st, cur->alg);
    case C_DEFLATE: return libdeflate_deflate_compress((struct libdeflate_compressor*)st, in, n, out, cap);
  }
  return 0;
}
static size_t do_decompress(const uint8_t *in, size_t n, uint8_t *out, size_t cap, void *st) {
  switch (cur->kind) {
    case C_LZ4: case C_LZ4HC: return LZ4_decompress_safe((const char*)in, (char*)out, (int)n, (int)cap);
    case C_ZSTD: { size_t r = ZSTD_decompressDCtx((ZSTD_DCtx*)st, out, cap, in, n); return ZSTD_isError(r) ? 0 : r; }
    case C_APPLE: return compression_decode_buffer(out, cap, in, n, st, cur->alg);
    case C_DEFLATE: { size_t got; return libdeflate_deflate_decompress((struct libdeflate_decompressor*)st, in, n, out, cap, &got) ? 0 : got; }
  }
  return 0;
}

typedef struct { int tid, nt; double cpu; } targ_t;
static double thread_cpu(void) { struct timespec t; clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t); return t.tv_sec + t.tv_nsec * 1e-9; }

static void *comp_worker(void *a) {
  targ_t *t = a; void *st = NULL;
  if (cur->kind == C_ZSTD) st = ZSTD_createCCtx();
  if (cur->kind == C_APPLE) st = malloc(compression_encode_scratch_buffer_size(cur->alg));
  if (cur->kind == C_DEFLATE) st = libdeflate_alloc_compressor(cur->level);
  size_t cap = bs + bs / 8 + 4096; uint8_t *tmp = malloc(cap);
  double c0 = thread_cpu();
  for (size_t b = 0; b < nblocks; b++) {
    if ((int)(b % t->nt) != t->tid) continue;
    size_t off = b * bs, n = (off + bs > srclen) ? srclen - off : bs;
    size_t r = do_compress(src + off, n, tmp, cap, st);
    if (r == 0 || r >= n - n / 32) { israw[b] = 1; clen[b] = n; cbuf[b] = NULL; }  // store raw if <3% gain
    else { israw[b] = 0; clen[b] = r; cbuf[b] = malloc(r); memcpy(cbuf[b], tmp, r); }
  }
  t->cpu = thread_cpu() - c0;
  free(tmp);
  if (cur->kind == C_ZSTD) ZSTD_freeCCtx(st); else if (cur->kind == C_DEFLATE) libdeflate_free_compressor(st); else free(st);
  return NULL;
}
static void *decomp_worker(void *a) {
  targ_t *t = a; void *st = NULL;
  if (cur->kind == C_ZSTD) st = ZSTD_createDCtx();
  if (cur->kind == C_APPLE) st = malloc(compression_decode_scratch_buffer_size(cur->alg));
  if (cur->kind == C_DEFLATE) st = libdeflate_alloc_decompressor();
  uint8_t *out = malloc(bs);
  double c0 = thread_cpu();
  for (size_t b = 0; b < nblocks; b++) {
    if ((int)(b % t->nt) != t->tid) continue;
    size_t off = b * bs, n = (off + bs > srclen) ? srclen - off : bs;
    if (israw[b]) { memcpy(out, src + off, n); continue; }
    size_t r = do_decompress(cbuf[b], clen[b], out, n, st);
    if (r != n) { fprintf(stderr, "decode fail %s block %zu (%zu != %zu)\n", cur->name, b, r, n); exit(1); }
  }
  t->cpu = thread_cpu() - c0;
  free(out);
  if (cur->kind == C_ZSTD) ZSTD_freeDCtx(st); else if (cur->kind == C_DEFLATE) libdeflate_free_decompressor(st); else free(st);
  return NULL;
}
static double run(void *(*fn)(void*), int nt, double *cpu) {
  pthread_t th[64]; targ_t ta[64]; double t0 = now();
  for (int i = 0; i < nt; i++) { ta[i] = (targ_t){ i, nt, 0 }; pthread_create(&th[i], NULL, fn, &ta[i]); }
  *cpu = 0; for (int i = 0; i < nt; i++) { pthread_join(th[i], NULL); *cpu += ta[i].cpu; }
  return now() - t0;
}

int main(int argc, char **argv) {
  if (argc < 3) { fprintf(stderr, "usage: %s file blocksize_kb [max_mb] [codec-filter]\n", argv[0]); return 1; }
  int fd = open(argv[1], O_RDONLY);
  if (fd < 0) { perror(argv[1]); return 1; }
  struct stat sb;
  if (fstat(fd, &sb) != 0 || sb.st_size <= 0) {
    fprintf(stderr, "codecs: empty or unreadable file: %s\n", argv[1]);
    close(fd);
    return 1;
  }
  size_t maxb = argc > 3 ? (size_t)atol(argv[3]) << 20 : (size_t)sb.st_size;
  srclen = sb.st_size < (off_t)maxb ? (size_t)sb.st_size : maxb;
  if (srclen == 0) {
    fprintf(stderr, "codecs: sample size is 0\n");
    close(fd);
    return 1;
  }
  // sample evenly spaced 8MB slices across the file so the subset is representative
  src = malloc(srclen);
  if (!src) { perror("malloc"); close(fd); return 1; }
  size_t slice = 8 << 20, nsl = srclen / slice;
  if (nsl == 0) {
    ssize_t got = pread(fd, src, srclen, 0);
    if (got <= 0) {
      fprintf(stderr, "codecs: short read on %s\n", argv[1]);
      free(src); close(fd);
      return 1;
    }
    srclen = (size_t)got;
  } else {
    size_t stride = (size_t)sb.st_size / nsl;
    for (size_t i = 0; i < nsl; i++) pread(fd, src + i * slice, slice, (off_t)(i * stride));
    srclen = nsl * slice;
  }
  bs = (size_t)atol(argv[2]) << 10;
  if (bs == 0) {
    fprintf(stderr, "codecs: blocksize_kb must be > 0\n");
    free(src); close(fd);
    return 1;
  }
  nblocks = (srclen + bs - 1) / bs;
  cbuf = calloc(nblocks, sizeof *cbuf); clen = calloc(nblocks, sizeof *clen); israw = calloc(nblocks, 1);
  codec_t codecs[] = {
    {"lz4",          C_LZ4, 1},
    {"lz4hc-9",      C_LZ4HC, 9},
    {"zstd--3",      C_ZSTD, -3},
    {"zstd-1",       C_ZSTD, 1},
    {"zstd-3",       C_ZSTD, 3},
    {"zstd-9",       C_ZSTD, 9},
    {"zstd-19",      C_ZSTD, 19},
    {"apple-lz4",    C_APPLE, 0, COMPRESSION_LZ4_RAW},
    {"apple-lzbitmap", C_APPLE, 0, COMPRESSION_LZBITMAP},
    {"apple-lzfse",  C_APPLE, 0, COMPRESSION_LZFSE},
    {"apple-zlib",   C_APPLE, 0, COMPRESSION_ZLIB},
    {"libdeflate-6", C_DEFLATE, 6},
  };
  const char *filter = argc > 4 ? argv[4] : NULL;
  printf("file=%s sample=%zuMB block=%zuKB\n", argv[1], srclen >> 20, bs >> 10);
  printf("%-15s %6s %10s %12s %12s %12s\n", "codec", "ratio", "C MB/s/core", "D MB/s 1T", "D MB/s 12T", "D MB/s 16T");
  for (size_t c = 0; c < sizeof codecs / sizeof *codecs; c++) {
    cur = &codecs[c];
    if (filter && !strstr(filter, cur->name)) continue;
    double cpu; run(comp_worker, 16, &cpu);
    size_t tot = 0; for (size_t b = 0; b < nblocks; b++) tot += clen[b];
    double ratio = tot ? (double)srclen / tot : 0.0;
    double cmbps = cpu > 0.0 ? (srclen / 1048576.0) / cpu : 0.0;
    double d1c, d1 = run(decomp_worker, 1, &d1c);
    double d12c, d12 = run(decomp_worker, 12, &d12c);
    double d16c, d16 = run(decomp_worker, 16, &d16c);
    printf("%-15s %6.3f %10.0f %12.0f %12.0f %12.0f\n", cur->name, ratio, cmbps,
           d1 > 0.0 ? srclen / 1048576.0 / d1 : 0.0,
           d12 > 0.0 ? srclen / 1048576.0 / d12 : 0.0,
           d16 > 0.0 ? srclen / 1048576.0 / d16 : 0.0);
    fflush(stdout);
    for (size_t b = 0; b < nblocks; b++) { free(cbuf[b]); cbuf[b] = NULL; }
  }
  return 0;
}
