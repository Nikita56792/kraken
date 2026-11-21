|---|---|---|---|---|---|---|---|
| Word arm64 slice | zstd-3 | 52.7 | 2.330× | — | 420 | 1494 | raw 1%, zstd 99% |
| Word arm64 slice | zstd-3 + BCJ (probe, pos-indep.) | 52.7 | 2.590× | -10.1% | 358 | 1195 | bcj 72%, planes2 2%, planes4 4%, raw 1%, zstd 21% |
| Word arm64 slice | zstd-3 + BCJ (probe, file offset) | 52.7 | 2.599× | -10.4% | 360 | 1200 | bcj 0%, bcj+pos 72%, planes2 2%, planes4 4%, raw 1%, zstd 21% |
| Word universal (x86_64+arm64) | zstd-3 | 105.9 | 2.264× | — | 426 | 1465 | raw 1%, zstd 99% |
| Word universal (x86_64+arm64) | zstd-3 + BCJ (probe, pos-indep.) | 105.9 | 2.399× | -5.6% | 343 | 1289 | bcj 36%, planes2 2%, planes4 3%, raw 1%, zstd 58% |
| Word universal (x86_64+arm64) | zstd-3 + BCJ (probe, file offset) | 105.9 | 2.402× | -5.7% | 344 | 1296 | bcj+pos 36%, planes2 2%, planes4 3%, raw 1%, zstd 58% |
| Xcode Frameworks top-8 dylibs | zstd-3 | 92.6 | 3.442× | — | 542 | 1822 | raw 0%, zstd 100% |
| Xcode Frameworks top-8 dylibs | zstd-3 + BCJ (probe, pos-indep.) | 92.6 | 3.878× | -11.2% | 423 | 1497 | bcj 32%, planes4 3%, raw 0%, zstd 64% |
| Xcode Frameworks top-8 dylibs | zstd-3 + BCJ (probe, file offset) | 92.6 | 3.901× | -11.8% | 424 | 1504 | bcj 1%, bcj+pos 31%, planes4 3%, raw 0%, zstd 64% |
| UnityPlayer DWARF | zstd-3 | 780.9 | 3.004× | — | 491 | 1493 | raw 0%, zstd 100% |
| UnityPlayer DWARF | zstd-3 + BCJ (probe, pos-indep.) | 780.9 | 3.072× | -2.2% | 385 | 1509 | planes4 3%, raw 0%, zstd 96% |
| UnityPlayer DWARF | zstd-3 + BCJ (probe, file offset) | 780.9 | 3.072× | -2.2% | 386 | 1509 | planes4 3%, raw 0%, zstd 96% |
thread '<unnamed>' (680158) panicked at tests/transform.rs:307:17:
thread '<unnamed>' (680163) panicked at tests/transform.rs:307:17:
thread '<unnamed>' (680167) panicked at tests/transform.rs:307:17:
thread '<unnamed>' (680158) panicked at tests/transform.rs:307:17:
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 7 filtered out; finished in 2.67s
