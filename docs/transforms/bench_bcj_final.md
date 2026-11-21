|---|---|---|---|---|---|---|---|---|
| Word arm64 slice | zstd-3 | 52.7 | 2.330× | — | 0.00% | 415 | 1496 | raw 1%, zstd 99% |
| Word arm64 slice | zstd-3 + BCJ (probe, pos-indep.) | 52.7 | 2.612× | -10.8% | 0.01% | 352 | 1332 | bcj 72%, planes2 2%, planes2+rot 0%, planes4 0%, planes4+rot 3%, raw 1%, zstd 22% |
| Word arm64 slice | zstd-3 + BCJ (probe, file offset) | 52.7 | 2.620× | -11.1% | 0.01% | 352 | 1335 | bcj 0%, bcj+pos 72%, planes2 2%, planes2+rot 0%, planes4 0%, planes4+rot 3%, raw 1%, zstd 22% |
| Word universal (x86_64+arm64) | zstd-3 | 105.9 | 2.264× | — | 0.00% | 420 | 1455 | raw 1%, zstd 99% |
| Word universal (x86_64+arm64) | zstd-3 + BCJ (probe, pos-indep.) | 105.9 | 2.410× | -6.0% | 0.01% | 328 | 1363 | bcj 36%, planes2 1%, planes2+rot 0%, planes4 1%, planes4+rot 3%, raw 1%, zstd 59% |
| Word universal (x86_64+arm64) | zstd-3 + BCJ (probe, file offset) | 105.9 | 2.414× | -6.2% | 0.01% | 328 | 1362 | bcj+pos 36%, planes2 1%, planes2+rot 0%, planes4 1%, planes4+rot 3%, raw 1%, zstd 59% |
| Xcode Frameworks top-8 dylibs | zstd-3 | 92.6 | 3.442× | — | 0.00% | 524 | 1777 | raw 0%, zstd 100% |
| Xcode Frameworks top-8 dylibs | zstd-3 + BCJ (probe, pos-indep.) | 92.6 | 3.911× | -12.0% | 0.03% | 404 | 1669 | bcj 32%, planes4 2%, planes4+rot 1%, raw 0%, zstd 65% |
| Xcode Frameworks top-8 dylibs | zstd-3 + BCJ (probe, file offset) | 92.6 | 3.935× | -12.5% | 0.03% | 404 | 1678 | bcj 1%, bcj+pos 31%, planes4 2%, planes4+rot 1%, raw 0%, zstd 65% |
| UnityPlayer DWARF | zstd-3 | 780.9 | 3.004× | — | 0.00% | 491 | 1502 | raw 0%, zstd 100% |
| UnityPlayer DWARF | zstd-3 + BCJ (probe, pos-indep.) | 780.9 | 3.081× | -2.5% | 0.00% | 369 | 1493 | planes4 2%, planes4+rot 1%, raw 0%, zstd 96% |
| UnityPlayer DWARF | zstd-3 + BCJ (probe, file offset) | 780.9 | 3.081× | -2.5% | 0.00% | 369 | 1494 | planes4 2%, planes4+rot 1%, raw 0%, zstd 96% |
| UnityPlayer DWARF | zstd-3 + BCJ forced on all chunks | 780.9 | 2.952× | +1.8% | 1.73% | 397 | 1176 | bcj 100%, raw 0% |
