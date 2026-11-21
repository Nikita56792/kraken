|---|---|---|---|---|---|---|---|---|
| fp16 ControlNet (SD1.5) | zstd-3 (old even-stride gate) | 268.4 | 1.060× | +2.3% | 2.29% | 1459 | 1984 | raw 28%, zstd 72% |
| fp16 ControlNet (SD1.5) | zstd-3 | 268.4 | 1.085× | — | 0.00% | 1199 | 1453 | zstd 100% |
| fp16 ControlNet (SD1.5) | zstd-3 + smart (auto-detect) | 268.4 | 1.177× | -7.8% | 0.00% | 583 | 3302 | planes2 91%, planes2+rot 9% |
| fp16 ControlNet (SD1.5) | zstd-3 + planes2 (hint) | 268.4 | 1.177× | -7.8% | 0.00% | 725 | 3275 | planes2 91%, planes2+rot 9% |
| fp16 Sortformer | zstd-3 (old even-stride gate) | 236.0 | 1.059× | +2.4% | 2.38% | 1455 | 2002 | raw 28%, zstd 72% |
| fp16 Sortformer | zstd-3 | 236.0 | 1.085× | — | 0.00% | 1229 | 1449 | zstd 100% |
| fp16 Sortformer | zstd-3 + smart (auto-detect) | 236.0 | 1.176× | -7.8% | 0.00% | 567 | 3213 | planes2 90%, planes2+rot 10%, planes4 0% |
| fp16 Sortformer | zstd-3 + planes2 (hint) | 236.0 | 1.176× | -7.8% | 0.00% | 717 | 3225 | planes2 90%, planes2+rot 10% |
| fp16 HTDemucs | zstd-3 (old even-stride gate) | 54.8 | 1.060× | +2.2% | 2.12% | 1429 | 1943 | raw 26%, zstd 74% |
| fp16 HTDemucs | zstd-3 | 54.8 | 1.083× | — | 0.00% | 1242 | 1451 | zstd 100% |
| fp16 HTDemucs | zstd-3 + smart (auto-detect) | 54.8 | 1.173× | -7.7% | 0.00% | 576 | 3223 | planes2 91%, planes2+rot 9% |
| fp16 HTDemucs | zstd-3 + planes2 (hint) | 54.8 | 1.173× | -7.7% | 0.00% | 739 | 3230 | planes2 91%, planes2+rot 9% |
| bf16 Qwen3-TTS | zstd-3 (old even-stride gate) | 268.4 | 1.229× | +6.3% | 5.95% | 823 | 1634 | raw 22%, zstd 78% |
| bf16 Qwen3-TTS | zstd-3 | 268.4 | 1.307× | — | 0.00% | 791 | 1276 | zstd 100% |
| bf16 Qwen3-TTS | zstd-3 + smart (auto-detect) | 268.4 | 1.536× | -14.9% | 0.00% | 387 | 1630 | planes2 2%, planes2+rot 98%, planes4 0% |
| bf16 Qwen3-TTS | zstd-3 + planes2 (hint) | 268.4 | 1.536× | -14.9% | 0.00% | 452 | 1629 | planes2 2%, planes2+rot 98% |
| fp32 BLIP-large | zstd-3 (old even-stride gate) | 268.4 | 1.051× | +3.1% | 3.00% | 1427 | 2272 | raw 37%, zstd 63% |
| fp32 BLIP-large | zstd-3 | 268.4 | 1.084× | — | 0.00% | 1077 | 1446 | zstd 100% |
| fp32 BLIP-large | zstd-3 + smart (auto-detect) | 268.4 | 1.207× | -10.3% | 0.00% | 426 | 2732 | planes4 8%, planes4+rot 92% |
| fp32 BLIP-large | zstd-3 + planes4 (hint) | 268.4 | 1.207× | -10.3% | 0.00% | 504 | 2730 | planes4 8%, planes4+rot 92% |
| u32 packed q8 Qwen3-TTS | zstd-3 (old even-stride gate) | 134.2 | 1.032× | +0.0% | 0.00% | 1100 | 1729 | raw 16%, zstd 84% |
| u32 packed q8 Qwen3-TTS | zstd-3 | 134.2 | 1.032× | — | 0.00% | 1222 | 1728 | raw 16%, zstd 84% |
| u32 packed q8 Qwen3-TTS | zstd-3 + smart (auto-detect) | 134.2 | 1.032× | +0.0% | 0.00% | 780 | 1729 | raw 16%, zstd 84% |
| u32 packed q8 Qwen3-TTS | zstd-3 + planes4 (hint) | 134.2 | 1.032× | +0.0% | 0.00% | 551 | 1731 | raw 16%, zstd 84% |
| Sortformer whole .safetensors | zstd-3 (old even-stride gate) | 236.1 | 1.060× | +2.4% | 2.38% | 1456 | 2002 | raw 28%, zstd 72% |
| Sortformer whole .safetensors | zstd-3 | 236.1 | 1.085× | — | 0.00% | 1232 | 1450 | zstd 100% |
| Sortformer whole .safetensors | zstd-3 + smart (auto-detect) | 236.1 | 1.177× | -7.8% | 0.00% | 570 | 3220 | planes2 90%, planes2+rot 10%, planes4 0%, zstd 0% |
| Sortformer whole .safetensors | zstd-3 + planes2 (hint) | 236.1 | 1.177× | -7.8% | 0.00% | 721 | 3222 | planes2 90%, planes2+rot 10%, zstd 0% |
| game archive (negative control) | zstd-3 (old even-stride gate) | 268.4 | 1.009× | +0.0% | 0.00% | 6522 | 37369 | raw 98%, zstd 2% |
| game archive (negative control) | zstd-3 | 268.4 | 1.009× | — | 0.00% | 7333 | 36825 | raw 98%, zstd 2% |
| game archive (negative control) | zstd-3 + smart (auto-detect) | 268.4 | 1.009× | +0.0% | 0.00% | 4483 | 36907 | raw 98%, zstd 2% |
| game archive (negative control) | zstd-3 + planes2 (hint) | 268.4 | 1.009× | +0.0% | 0.00% | 4419 | 37139 | raw 98%, zstd 2% |
| Word arm64 (negative control) | zstd-3 (old even-stride gate) | 52.7 | 2.323× | +0.3% | 0.26% | 402 | 1514 | raw 1%, zstd 99% |
| Word arm64 (negative control) | zstd-3 | 52.7 | 2.330× | — | 0.00% | 436 | 1514 | raw 1%, zstd 99% |
| Word arm64 (negative control) | zstd-3 + smart (auto-detect) | 52.7 | 2.591× | -10.1% | 0.49% | 351 | 1320 | bcj 72%, planes2 2%, planes4 2%, planes4+rot 2%, raw 1%, zstd 21% |
| Word arm64 (negative control) | zstd-3 + planes2 (hint) | 52.7 | 2.347× | -0.8% | 0.25% | 301 | 1488 | planes2 5%, planes2+rot 2%, raw 1%, zstd 93% |
| SYNTHETIC Gaussian fp16 σ≈0.02 | zstd-3 | 67.1 | 1.090× | — | 0.00% | 1183 | 1437 | zstd 100% |
| SYNTHETIC Gaussian fp16 σ≈0.02 | zstd-3 + smart (auto-detect) | 67.1 | 1.189× | -8.3% | 0.00% | 581 | 3348 | planes2 87%, planes2+rot 13% |
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 4.33s
