// C ABI of the Kraken engine read path (implemented in core/src/ffi.rs).
#pragma once
#include <stdint.h>
#include <stddef.h>
typedef struct KrakenStore KrakenStore;
typedef struct {
  uint64_t ino, size; uint32_t mode, uid, gid, nlink, flags; uint8_t kind; int64_t mtime_ns, ctime_ns, btime_ns;
} KrakenStat;
KrakenStore *kraken_open(const char *path, const char *profile, uint64_t cache_mb);
void kraken_close(KrakenStore *);
int64_t kraken_lookup(const KrakenStore *, const char *path);
int64_t kraken_lookup_child(const KrakenStore *, uint64_t parent, const char *name, size_t name_len);
int kraken_stat(const KrakenStore *, uint64_t ino, KrakenStat *out);
int kraken_readdir(const KrakenStore *, uint64_t ino, void *ctx, int (*cb)(void *, const char *, size_t, uint64_t));
int64_t kraken_read(const KrakenStore *, uint64_t ino, uint64_t offset, uint8_t *buf, size_t len);
int64_t kraken_readlink(const KrakenStore *, uint64_t ino, uint8_t *buf, size_t len);
int64_t kraken_xattr(const KrakenStore *, uint64_t ino, const char *name, uint8_t *buf, size_t len);
int kraken_statfs(const KrakenStore *, uint64_t *logical, uint64_t *on_disk, uint64_t *files);
