|---|---|---|---|---|---|---|---|---|
| Word arm64 slice | zstd-3 | 52.7 | 2.330× | — | 0.00% | 407 | 1472 | raw 1%, zstd 99% |
| Word arm64 slice | zstd-3 + BCJ (probe, pos-indep.) | 52.7 | 2.591× | -10.1% | 0.49% | 351 | 1320 | bcj 72%, planes2 2%, planes4 2%, planes4+rot 2%, raw 1%, zstd 21% |
| Word arm64 slice | zstd-3 + BCJ (probe, file offset) | 52.7 | 2.600× | -10.4% | 0.49% | 352 | 1324 | bcj 0%, bcj+pos 72%, planes2 2%, planes4 2%, planes4+rot 2%, raw 1%, zstd 21% |
| Word universal (x86_64+arm64) | zstd-3 | 105.9 | 2.264× | — | 0.00% | 420 | 1451 | raw 1%, zstd 99% |
| Word universal (x86_64+arm64) | zstd-3 + BCJ (probe, pos-indep.) | 105.9 | 2.400× | -5.6% | 0.28% | 329 | 1356 | bcj 36%, planes2 2%, planes4 1%, planes4+rot 2%, raw 1%, zstd 58% |
| Word universal (x86_64+arm64) | zstd-3 + BCJ (probe, file offset) | 105.9 | 2.403× | -5.8% | 0.28% | 328 | 1355 | bcj+pos 36%, planes2 2%, planes4 1%, planes4+rot 2%, raw 1%, zstd 58% |
| Xcode Frameworks top-8 dylibs | zstd-3 | 92.6 | 3.442× | — | 0.00% | 527 | 1775 | raw 0%, zstd 100% |
| Xcode Frameworks top-8 dylibs | zstd-3 + BCJ (probe, pos-indep.) | 92.6 | 3.876× | -11.2% | 0.61% | 408 | 1676 | bcj 32%, planes4 1%, planes4+rot 2%, raw 0%, zstd 64% |
| Xcode Frameworks top-8 dylibs | zstd-3 + BCJ (probe, file offset) | 92.6 | 3.899× | -11.7% | 0.61% | 410 | 1686 | bcj 1%, bcj+pos 31%, planes4 1%, planes4+rot 2%, raw 0%, zstd 64% |
| UnityPlayer DWARF | zstd-3 | 780.9 | 3.004× | — | 0.00% | 491 | 1496 | raw 0%, zstd 100% |
| UnityPlayer DWARF | zstd-3 + BCJ (probe, pos-indep.) | 780.9 | 3.074× | -2.3% | 0.02% | 372 | 1492 | planes4 2%, planes4+rot 1%, raw 0%, zstd 96% |
| UnityPlayer DWARF | zstd-3 + BCJ (probe, file offset) | 780.9 | 3.074× | -2.3% | 0.02% | 372 | 1491 | planes4 2%, planes4+rot 1%, raw 0%, zstd 96% |
| UnityPlayer DWARF | zstd-3 + BCJ forced on all chunks | 780.9 | 2.952× | +1.8% | 1.73% | 398 | 1175 | bcj 100%, raw 0% |
test bench_transform_kernels ... kernels on 50 MB: bcj64 inverse 6128 MB/s, probe 3870 MB/s (582 code chunks), planes split2 14525 MB/s, join2 55865 MB/s, join4 56240 MB/s
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 3.30s
