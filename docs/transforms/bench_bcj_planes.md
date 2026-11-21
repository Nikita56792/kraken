|---|---|---|---|---|---|---|---|---|
| Word arm64 slice | zstd-3 | 52.7 | 2.330× | — | 0.00% | 343 | 1174 | raw 1%, zstd 99% |
| Word arm64 slice | zstd-3 + BCJ (probe, pos-indep.) | 52.7 | 2.590× | -10.1% | 0.49% | 364 | 1323 | bcj 72%, planes2 2%, planes4 4%, raw 1%, zstd 21% |
| Word arm64 slice | zstd-3 + BCJ (probe, file offset) | 52.7 | 2.599× | -10.4% | 0.49% | 364 | 1326 | bcj 0%, bcj+pos 72%, planes2 2%, planes4 4%, raw 1%, zstd 21% |
| Word universal (x86_64+arm64) | zstd-3 | 105.9 | 2.264× | — | 0.00% | 417 | 1450 | raw 1%, zstd 99% |
| Word universal (x86_64+arm64) | zstd-3 + BCJ (probe, pos-indep.) | 105.9 | 2.399× | -5.6% | 0.28% | 339 | 1353 | bcj 36%, planes2 2%, planes4 3%, raw 1%, zstd 58% |
| Word universal (x86_64+arm64) | zstd-3 + BCJ (probe, file offset) | 105.9 | 2.402× | -5.7% | 0.28% | 341 | 1364 | bcj+pos 36%, planes2 2%, planes4 3%, raw 1%, zstd 58% |
| Xcode Frameworks top-8 dylibs | zstd-3 | 92.6 | 3.442× | — | 0.00% | 527 | 1789 | raw 0%, zstd 100% |
| Xcode Frameworks top-8 dylibs | zstd-3 + BCJ (probe, pos-indep.) | 92.6 | 3.878× | -11.2% | 0.55% | 422 | 1668 | bcj 32%, planes4 3%, raw 0%, zstd 64% |
| Xcode Frameworks top-8 dylibs | zstd-3 + BCJ (probe, file offset) | 92.6 | 3.901× | -11.8% | 0.55% | 423 | 1674 | bcj 1%, bcj+pos 31%, planes4 3%, raw 0%, zstd 64% |
| UnityPlayer DWARF | zstd-3 | 780.9 | 3.004× | — | 0.00% | 492 | 1500 | raw 0%, zstd 100% |
| UnityPlayer DWARF | zstd-3 + BCJ (probe, pos-indep.) | 780.9 | 3.072× | -2.2% | 0.02% | 378 | 1499 | planes4 3%, raw 0%, zstd 96% |
| UnityPlayer DWARF | zstd-3 + BCJ (probe, file offset) | 780.9 | 3.072× | -2.2% | 0.02% | 379 | 1501 | planes4 3%, raw 0%, zstd 96% |
| UnityPlayer DWARF | zstd-3 + BCJ forced on all chunks | 780.9 | 2.952× | +1.8% | 1.73% | 399 | 1179 | bcj 100%, raw 0% |
|---|---|---|---|---|---|---|---|---|
| fp16 ControlNet (SD1.5) | zstd-3 (old even-stride gate) | 268.4 | 1.060× | +2.3% | 2.29% | 1461 | 1983 | raw 28%, zstd 72% |
| fp16 ControlNet (SD1.5) | zstd-3 | 268.4 | 1.085× | — | 0.00% | 1248 | 1455 | zstd 100% |
| fp16 ControlNet (SD1.5) | zstd-3 + smart (auto-detect) | 268.4 | 1.177× | -7.8% | 0.00% | 773 | 3306 | planes2 100% |
| fp16 ControlNet (SD1.5) | zstd-3 + planes2 (hint) | 268.4 | 1.177× | -7.8% | 0.00% | 1074 | 3320 | planes2 100% |
| fp16 Sortformer | zstd-3 (old even-stride gate) | 236.0 | 1.059× | +2.4% | 2.38% | 1438 | 1995 | raw 28%, zstd 72% |
| fp16 Sortformer | zstd-3 | 236.0 | 1.085× | — | 0.00% | 1234 | 1451 | zstd 100% |
| fp16 Sortformer | zstd-3 + smart (auto-detect) | 236.0 | 1.176× | -7.8% | 0.00% | 757 | 3232 | planes2 100%, planes4 0% |
| fp16 Sortformer | zstd-3 + planes2 (hint) | 236.0 | 1.176× | -7.8% | 0.00% | 1054 | 3237 | planes2 100% |
| fp16 HTDemucs | zstd-3 (old even-stride gate) | 54.8 | 1.060× | +2.2% | 2.12% | 1434 | 1944 | raw 26%, zstd 74% |
| fp16 HTDemucs | zstd-3 | 54.8 | 1.083× | — | 0.00% | 1204 | 1444 | zstd 100% |
| fp16 HTDemucs | zstd-3 + smart (auto-detect) | 54.8 | 1.173× | -7.7% | 0.00% | 775 | 3251 | planes2 100% |
| fp16 HTDemucs | zstd-3 + planes2 (hint) | 54.8 | 1.173× | -7.7% | 0.00% | 1078 | 3243 | planes2 100% |
| bf16 Qwen3-TTS | zstd-3 (old even-stride gate) | 268.4 | 1.229× | +6.3% | 5.95% | 824 | 1636 | raw 22%, zstd 78% |
| bf16 Qwen3-TTS | zstd-3 | 268.4 | 1.307× | — | 0.00% | 789 | 1274 | zstd 100% |
| bf16 Qwen3-TTS | zstd-3 + smart (auto-detect) | 268.4 | 1.459× | -10.4% | 0.00% | 326 | 1839 | planes2 100%, planes4 0% |
| bf16 Qwen3-TTS | zstd-3 + planes2 (hint) | 268.4 | 1.459× | -10.4% | 0.00% | 371 | 1840 | planes2 100% |
| fp32 BLIP-large | zstd-3 (old even-stride gate) | 268.4 | 1.051× | +3.1% | 3.00% | 1425 | 2271 | raw 37%, zstd 63% |
| fp32 BLIP-large | zstd-3 | 268.4 | 1.084× | — | 0.00% | 1084 | 1449 | zstd 100% |
| fp32 BLIP-large | zstd-3 + smart (auto-detect) | 268.4 | 1.183× | -8.4% | 0.00% | 462 | 3315 | planes4 100% |
| fp32 BLIP-large | zstd-3 + planes4 (hint) | 268.4 | 1.183× | -8.4% | 0.00% | 557 | 3308 | planes4 100% |
| u32 packed q8 Qwen3-TTS | zstd-3 (old even-stride gate) | 134.2 | 1.032× | +0.0% | 0.00% | 1096 | 1728 | raw 16%, zstd 84% |
| u32 packed q8 Qwen3-TTS | zstd-3 | 134.2 | 1.032× | — | 0.00% | 1224 | 1730 | raw 16%, zstd 84% |
| u32 packed q8 Qwen3-TTS | zstd-3 + smart (auto-detect) | 134.2 | 1.032× | +0.0% | 0.00% | 780 | 1729 | raw 16%, zstd 84% |
| u32 packed q8 Qwen3-TTS | zstd-3 + planes4 (hint) | 134.2 | 1.032× | +0.0% | 0.00% | 740 | 1717 | raw 16%, zstd 84% |
| Sortformer whole .safetensors | zstd-3 (old even-stride gate) | 236.1 | 1.060× | +2.4% | 2.38% | 1427 | 1886 | raw 28%, zstd 72% |
| Sortformer whole .safetensors | zstd-3 | 236.1 | 1.085× | — | 0.00% | 1232 | 1449 | zstd 100% |
| Sortformer whole .safetensors | zstd-3 + smart (auto-detect) | 236.1 | 1.177× | -7.8% | 0.00% | 760 | 3229 | planes2 100%, planes4 0%, zstd 0% |
| Sortformer whole .safetensors | zstd-3 + planes2 (hint) | 236.1 | 1.177× | -7.8% | 0.00% | 1050 | 3237 | planes2 100%, zstd 0% |
| game archive (negative control) | zstd-3 (old even-stride gate) | 268.4 | 1.009× | +0.0% | 0.00% | 6591 | 37348 | raw 98%, zstd 2% |
| game archive (negative control) | zstd-3 | 268.4 | 1.009× | — | 0.00% | 7228 | 36438 | raw 98%, zstd 2% |
| game archive (negative control) | zstd-3 + smart (auto-detect) | 268.4 | 1.009× | +0.0% | 0.00% | 4329 | 36376 | raw 98%, zstd 2% |
| game archive (negative control) | zstd-3 + planes2 (hint) | 268.4 | 1.009× | +0.0% | 0.00% | 4592 | 37099 | raw 98%, zstd 2% |
| Word arm64 (negative control) | zstd-3 (old even-stride gate) | 52.7 | 2.323× | +0.3% | 0.26% | 402 | 1519 | raw 1%, zstd 99% |
| Word arm64 (negative control) | zstd-3 | 52.7 | 2.330× | — | 0.00% | 435 | 1516 | raw 1%, zstd 99% |
| Word arm64 (negative control) | zstd-3 + smart (auto-detect) | 52.7 | 2.590× | -10.1% | 0.49% | 364 | 1324 | bcj 72%, planes2 2%, planes4 4%, raw 1%, zstd 21% |
| Word arm64 (negative control) | zstd-3 + planes2 (hint) | 52.7 | 2.343× | -0.6% | 0.24% | 345 | 1492 | planes2 6%, raw 1%, zstd 93% |
| SYNTHETIC Gaussian fp16 σ≈0.02 | zstd-3 | 67.1 | 1.090× | — | 0.00% | 1153 | 1416 | zstd 100% |
| SYNTHETIC Gaussian fp16 σ≈0.02 | zstd-3 + smart (auto-detect) | 67.1 | 1.189× | -8.3% | 0.00% | 767 | 3359 | planes2 100% |
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 7.59s
