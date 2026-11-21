// GPU vs CPU LZ4 block decompression on Apple Silicon (unified memory).
// Data is split into independent LZ4 blocks (raw block format), compressed on CPU, then
// decoded three ways: CPU (N threads, lz4), GPU "one thread per block", GPU "SIMD group per
// block" (lane 0..31 cooperate: literal copy in 32-byte strides; overlapping matches use the
// periodicity trick dst[o+i] = dst[o-off+(i mod off)] so lanes never depend on each other
// within one copy; simdgroup barriers make earlier writes visible).
// Build: clang -O2 -fobjc-arc -framework Metal -framework Foundation -I/opt/homebrew/include \
//        -L/opt/homebrew/lib -llz4 gpu_lz4.m -o gpu_lz4
// Usage: gpu_lz4 <file> <block_kb> [sample_mb] [cpu_threads]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <lz4.h>
#include <mach/mach_time.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <unistd.h>
#include <pthread.h>

static NSString *const kShader = @R"MSL(
#include <metal_stdlib>
using namespace metal;

struct Blk { uint srcOff; uint srcLen; uint dstOff; uint dstLen; };

// ---- naive: one thread decodes one whole block sequentially -------------------------------
kernel void lz4_thread(device const uchar* src [[buffer(0)]], device uchar* dst [[buffer(1)]],
                       device const Blk* blk [[buffer(2)]], device uint* status [[buffer(3)]],
                       uint id [[thread_position_in_grid]], uint n [[threads_per_grid]]) {
  if (id >= n) return;
  Blk b = blk[id];
  uint ip = b.srcOff, iend = b.srcOff + b.srcLen, op = b.dstOff, oend = b.dstOff + b.dstLen;
  while (ip < iend) {
    uint tok = src[ip++];
    uint lit = tok >> 4;
    if (lit == 15) { uint s; do { s = src[ip++]; lit += s; } while (s == 255); }
    for (uint i = 0; i < lit; i++) dst[op + i] = src[ip + i];
    ip += lit; op += lit;
    if (ip >= iend) break;
    uint off = src[ip] | (uint(src[ip + 1]) << 8); ip += 2;
    uint ml = (tok & 15) + 4;
    if ((tok & 15) == 15) { uint s; do { s = src[ip++]; ml += s; } while (s == 255); }
    if (off == 0 || off > op - b.dstOff || op + ml > oend) { status[id] = 1; return; }
    for (uint i = 0; i < ml; i++) dst[op + i] = dst[op - off + i];
    op += ml;
  }
  status[id] = (op == oend) ? 0 : 2;
}

// ---- cooperative: 32 lanes per block ------------------------------------------------------
kernel void lz4_simd(device const uchar* src [[buffer(0)]], device uchar* dst [[buffer(1)]],
                     device const Blk* blk [[buffer(2)]], device uint* status [[buffer(3)]],
                     uint gid [[threadgroup_position_in_grid]], uint lane [[thread_index_in_simdgroup]]) {
  Blk b = blk[gid];
  uint ip = b.srcOff, iend = b.srcOff + b.srcLen, op = b.dstOff, oend = b.dstOff + b.dstLen;
  while (ip < iend) {
    // every lane parses the same header bytes (uniform, same cache line) – no broadcast needed
    uint tok = src[ip++];
    uint lit = tok >> 4;
    if (lit == 15) { uint s; do { s = src[ip++]; lit += s; } while (s == 255); }
    for (uint i = lane; i < lit; i += 32) dst[op + i] = src[ip + i];
    ip += lit; op += lit;
    if (ip >= iend) break;
    uint off = src[ip] | (uint(src[ip + 1]) << 8); ip += 2;
    uint ml = (tok & 15) + 4;
    if ((tok & 15) == 15) { uint s; do { s = src[ip++]; ml += s; } while (s == 255); }
    if (off == 0 || off > op - b.dstOff || op + ml > oend) { if (lane == 0) status[gid] = 1; return; }
    simdgroup_barrier(mem_flags::mem_device);            // literals visible to all lanes
    if (off >= ml) { for (uint i = lane; i < ml; i += 32) dst[op + i] = dst[op - off + i]; }
    else           { for (uint i = lane; i < ml; i += 32) dst[op + i] = dst[op - off + (i % off)]; }
    simdgroup_barrier(mem_flags::mem_device);            // match visible before next sequence
    op += ml;
  }
  if (lane == 0) status[gid] = (op == oend) ? 0 : 2;
}
)MSL";

typedef struct { uint32_t srcOff, srcLen, dstOff, dstLen; } Blk;

static double now(void) { static mach_timebase_info_data_t tb; if (!tb.denom) mach_timebase_info(&tb); return mach_absolute_time() * (double)tb.numer / tb.denom * 1e-9; }

typedef struct { const uint8_t *src; uint8_t *dst; const Blk *blk; size_t n; int tid, nt; int bad; } CpuArg;
static void *cpu_worker(void *a) {
  CpuArg *c = a;
  for (size_t i = c->tid; i < c->n; i += c->nt) {
    int r = LZ4_decompress_safe((const char *)c->src + c->blk[i].srcOff, (char *)c->dst + c->blk[i].dstOff, c->blk[i].srcLen, c->blk[i].dstLen);
    if (r != (int)c->blk[i].dstLen) c->bad++;
  }
  return NULL;
}
static double cpu_decode(const uint8_t *src, uint8_t *dst, const Blk *blk, size_t n, int nt, int *bad) {
  pthread_t th[64]; CpuArg a[64]; double t0 = now(); *bad = 0;
  for (int i = 0; i < nt; i++) { a[i] = (CpuArg){src, dst, blk, n, i, nt, 0}; pthread_create(&th[i], NULL, cpu_worker, &a[i]); }
  for (int i = 0; i < nt; i++) { pthread_join(th[i], NULL); *bad += a[i].bad; }
  return now() - t0;
}

int main(int argc, char **argv) {
  @autoreleasepool {
    if (argc < 3) { fprintf(stderr, "usage: %s file block_kb [sample_mb] [cpu_threads]\n", argv[0]); return 1; }
    size_t bs = (size_t)atol(argv[2]) << 10;
    size_t sample = (argc > 3 ? (size_t)atol(argv[3]) : 1024) << 20;
    int cpuThreads = argc > 4 ? atoi(argv[4]) : 16;

    int fd = open(argv[1], O_RDONLY); struct stat sb; fstat(fd, &sb);
    size_t total = (size_t)sb.st_size < sample ? (size_t)sb.st_size : sample;
    uint8_t *orig = malloc(total);
    size_t slice = 8 << 20, nsl = total / slice, stride = sb.st_size / (nsl ? nsl : 1);
    for (size_t i = 0; i < nsl; i++) pread(fd, orig + i * slice, slice, i * stride);
    total = nsl * slice; close(fd);

    size_t nblk = (total + bs - 1) / bs;
    Blk *blk = calloc(nblk, sizeof *blk);
    uint8_t *comp = malloc(total + nblk * (size_t)LZ4_compressBound((int)bs) + 4096);
    size_t coff = 0; double t0 = now();
    for (size_t i = 0; i < nblk; i++) {
      size_t off = i * bs, n = off + bs > total ? total - off : bs;
      int r = LZ4_compress_default((const char *)orig + off, (char *)comp + coff, (int)n, LZ4_compressBound((int)n)); if (r <= 0) { fprintf(stderr, "compress failed\n"); return 1; }
      blk[i] = (Blk){(uint32_t)coff, (uint32_t)r, (uint32_t)off, (uint32_t)n};
      coff += r;
    }
    printf("file=%s sample=%zuMB block=%zuKB blocks=%zu ratio=%.3f (1-thread compress %.0f MB/s)\n",
           argv[1], total >> 20, bs >> 10, nblk, (double)total / coff, total / 1048576.0 / (now() - t0));

    // ---- CPU baseline (into plain memory and into a Metal shared buffer: identical on UMA) ----
    uint8_t *cpuOut = malloc(total); int bad;
    for (int rep = 0; rep < 2; rep++) { double t = cpu_decode(comp, cpuOut, blk, nblk, cpuThreads, &bad); if (rep) { size_t m = 0; while (m < total && cpuOut[m] == orig[m]) m++; printf("CPU %2d threads:              %8.0f MB/s  (%s, bad=%d, first diff at %zu)\n", cpuThreads, total / 1048576.0 / t, m == total ? "ok" : "MISMATCH", bad, m); } }
    { double t = cpu_decode(comp, cpuOut, blk, nblk, 1, &bad); printf("CPU  1 thread:               %8.0f MB/s\n", total / 1048576.0 / t); }

    // ---- GPU ----
    id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
    NSError *err = nil;
    MTLCompileOptions *co = [MTLCompileOptions new];
    id<MTLLibrary> lib = [dev newLibraryWithSource:kShader options:co error:&err];
    if (!lib) { fprintf(stderr, "shader: %s\n", err.localizedDescription.UTF8String); return 1; }
    id<MTLBuffer> bSrc = [dev newBufferWithBytes:comp length:coff options:MTLResourceStorageModeShared];
    id<MTLBuffer> bDst = [dev newBufferWithLength:total options:MTLResourceStorageModeShared];
    id<MTLBuffer> bBlk = [dev newBufferWithBytes:blk length:nblk * sizeof(Blk) options:MTLResourceStorageModeShared];
    id<MTLBuffer> bSt = [dev newBufferWithLength:nblk * 4 options:MTLResourceStorageModeShared];
    id<MTLCommandQueue> q = [dev newCommandQueue];
    printf("GPU: %s, %lu bytes shared buffers\n", dev.name.UTF8String, (unsigned long)(coff + total));

    const char *names[] = {"lz4_thread", "lz4_simd"};
    for (int k = 0; k < 2; k++) {
      id<MTLFunction> fn = [lib newFunctionWithName:[NSString stringWithUTF8String:names[k]]];
      id<MTLComputePipelineState> ps = [dev newComputePipelineStateWithFunction:fn error:&err];
      if (!ps) { fprintf(stderr, "pipeline: %s\n", err.localizedDescription.UTF8String); return 1; }
      for (int rep = 0; rep < 3; rep++) {
        memset(bDst.contents, 0, total); memset(bSt.contents, 0xff, nblk * 4);
        double w0 = now();
        id<MTLCommandBuffer> cb = [q commandBuffer];
        id<MTLComputeCommandEncoder> enc = [cb computeCommandEncoder];
        [enc setComputePipelineState:ps];
        [enc setBuffer:bSrc offset:0 atIndex:0]; [enc setBuffer:bDst offset:0 atIndex:1];
        [enc setBuffer:bBlk offset:0 atIndex:2]; [enc setBuffer:bSt offset:0 atIndex:3];
        if (k == 0) {
          NSUInteger tg = ps.maxTotalThreadsPerThreadgroup < 256 ? ps.maxTotalThreadsPerThreadgroup : 256;
          [enc dispatchThreads:MTLSizeMake(nblk, 1, 1) threadsPerThreadgroup:MTLSizeMake(tg, 1, 1)];
        } else {
          [enc dispatchThreadgroups:MTLSizeMake(nblk, 1, 1) threadsPerThreadgroup:MTLSizeMake(32, 1, 1)];
        }
        [enc endEncoding]; [cb commit]; [cb waitUntilCompleted];
        double wall = now() - w0, gpu = cb.GPUEndTime - cb.GPUStartTime;
        int badBlocks = 0; const uint32_t *st = bSt.contents; for (size_t i = 0; i < nblk; i++) badBlocks += st[i] != 0;
        int ok = badBlocks == 0 && memcmp(bDst.contents, orig, total) == 0;
        if (rep == 2) printf("GPU %-11s kernel %6.1f ms = %7.0f MB/s | wall incl. submit+wait %6.1f ms = %7.0f MB/s  (%s%s)\n", names[k],
               gpu * 1e3, total / 1048576.0 / gpu, wall * 1e3, total / 1048576.0 / wall, ok ? "ok" : "MISMATCH", badBlocks ? ", bad blocks" : "");
      }
    }
    // Latency of an (almost) empty dispatch: the fixed cost every small read would pay.
    {
      id<MTLFunction> fn = [lib newFunctionWithName:@"lz4_simd"];
      id<MTLComputePipelineState> ps = [dev newComputePipelineStateWithFunction:fn error:&err];
      double best = 1e9;
      for (int rep = 0; rep < 20; rep++) {
        double w0 = now();
        id<MTLCommandBuffer> cb = [q commandBuffer];
        id<MTLComputeCommandEncoder> enc = [cb computeCommandEncoder];
        [enc setComputePipelineState:ps];
        [enc setBuffer:bSrc offset:0 atIndex:0]; [enc setBuffer:bDst offset:0 atIndex:1];
        [enc setBuffer:bBlk offset:0 atIndex:2]; [enc setBuffer:bSt offset:0 atIndex:3];
        [enc dispatchThreadgroups:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(32, 1, 1)];
        [enc endEncoding]; [cb commit]; [cb waitUntilCompleted];
        double w = now() - w0; if (w < best) best = w;
      }
      printf("GPU single-block dispatch round trip (best of 20): %.0f us  — vs CPU decode of one %zuKB block: ~%.0f us\n", best * 1e6, bs >> 10, (double)bs / 1048576.0 / 5000.0 * 1e6);
    }
  }
  return 0;
}
