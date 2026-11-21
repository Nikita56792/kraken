| mode | stored MB | ratio (logical/stored) | Δ vs zstd-3 | enc MB/s/core | dec MB/s/core | mix |
|---|---|---|---|---|---|---|
| zstd-3 (store today) | 1301.7 | 2.002× | — | 459 | 1595 | raw 9.3%, zstd 90.7% |
| + BCJ/planes (pos-indep., no flags) | 1252.2 | 2.081× | -3.8% | 344 | 1574 | bcj 9.1%, planes2 1.6%, planes2+rot 0.3%, planes4 6.1%, planes4+rot 2.2%, raw 9.3%, zstd 71.5% |
| + BCJ/planes (file offset, needs flags) | 1251.7 | 2.081× | -3.8% | 342 | 1568 | bcj 0.0%, bcj+pos 9.1%, planes2 1.6%, planes2+rot 0.3%, planes4 6.1%, planes4+rot 2.2%, raw 9.3%, zstd 71.5% |
| + BCJ/planes + dicts (sniff, pos-indep.) | 1243.4 | 2.095× | -4.5% | 332 | 1575 | bcj 9.1%, dict 3.9%, planes2 1.5%, planes2+rot 0.2%, planes4 6.0%, planes4+rot 2.1%, raw 9.3%, zstd 68.0% |
| + BCJ/planes + dicts (ext hint, pos-indep.) | 1243.4 | 2.095× | -4.5% | 331 | 1568 | bcj 9.1%, dict 3.9%, planes2 1.5%, planes2+rot 0.2%, planes4 6.0%, planes4+rot 2.1%, raw 9.3%, zstd 68.0% |
|---|---|---|---|---|---|---|---|---|
| fp16 ControlNet (SD1.5) | zstd-3 | 268.4 | 1.085× | — | 0.00% | 1221 | 1443 | zstd 100% |
| fp16 ControlNet (SD1.5) | zstd-3 + smart (auto-detect) | 268.4 | 1.177× | -7.8% | 0.00% | 581 | 3296 | planes2 91%, planes2+rot 9% |
| fp16 Sortformer | zstd-3 | 236.0 | 1.085× | — | 0.00% | 1239 | 1450 | zstd 100% |
| fp16 Sortformer | zstd-3 + smart (auto-detect) | 236.0 | 1.176× | -7.8% | 0.00% | 570 | 3222 | planes2 91%, planes2+rot 9%, planes4 0% |
| fp16 HTDemucs | zstd-3 | 54.8 | 1.083× | — | 0.00% | 1249 | 1451 | zstd 100% |
| fp16 HTDemucs | zstd-3 + smart (auto-detect) | 54.8 | 1.173× | -7.7% | 0.00% | 580 | 3229 | planes2 91%, planes2+rot 9% |
| bf16 Qwen3-TTS | zstd-3 | 268.4 | 1.307× | — | 0.00% | 793 | 1277 | zstd 100% |
| bf16 Qwen3-TTS | zstd-3 + smart (auto-detect) | 268.4 | 1.538× | -15.0% | 0.00% | 388 | 1652 | planes2 2%, planes2+rot 98%, planes4 0% |
| fp32 BLIP-large | zstd-3 | 268.4 | 1.084× | — | 0.00% | 1090 | 1448 | zstd 100% |
| fp32 BLIP-large | zstd-3 + smart (auto-detect) | 268.4 | 1.207× | -10.3% | 0.00% | 427 | 2738 | planes4 9%, planes4+rot 91% |
| u32 packed q8 Qwen3-TTS | zstd-3 | 134.2 | 1.032× | — | 0.00% | 1229 | 1726 | raw 16%, zstd 84% |
| u32 packed q8 Qwen3-TTS | zstd-3 + smart (auto-detect) | 134.2 | 1.032× | +0.0% | 0.00% | 774 | 1728 | raw 16%, zstd 84% |
| Sortformer whole .safetensors | zstd-3 | 236.1 | 1.085× | — | 0.00% | 1235 | 1450 | zstd 100% |
| Sortformer whole .safetensors | zstd-3 + smart (auto-detect) | 236.1 | 1.177× | -7.8% | 0.00% | 570 | 3220 | planes2 91%, planes2+rot 9%, planes4 0%, zstd 0% |
| game archive (negative control) | zstd-3 | 268.4 | 1.009× | — | 0.00% | 7345 | 36106 | raw 98%, zstd 2% |
| game archive (negative control) | zstd-3 + smart (auto-detect) | 268.4 | 1.009× | +0.0% | 0.00% | 4513 | 36933 | raw 98%, zstd 2% |
| Word arm64 (negative control) | zstd-3 | 52.7 | 2.330× | — | 0.00% | 436 | 1517 | raw 1%, zstd 99% |
| Word arm64 (negative control) | zstd-3 + smart (auto-detect) | 52.7 | 2.612× | -10.8% | 0.01% | 351 | 1326 | bcj 72%, planes2 2%, planes2+rot 0%, planes4 0%, planes4+rot 3%, raw 1%, zstd 22% |
| SYNTHETIC Gaussian fp16 σ≈0.02 | zstd-3 | 67.1 | 1.090× | — | 0.00% | 1158 | 1426 | zstd 100% |
| SYNTHETIC Gaussian fp16 σ≈0.02 | zstd-3 + smart (auto-detect) | 67.1 | 1.189× | -8.3% | 0.00% | 594 | 3389 | planes2 92%, planes2+rot 8% |
test bench_transform_kernels ... kernels on 50 MB: bcj64 inverse 6172 MB/s, probe 3320 MB/s (582 code chunks), planes split2 13930 MB/s, join2 56258 MB/s, join4 56013 MB/s
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 12.03s
