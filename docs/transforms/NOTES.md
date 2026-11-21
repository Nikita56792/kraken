# Content-aware transforms — working notes (checkpoint)

## Phase 0 (done 20:41)
- core/src/transform.rs: bcj64_at/encode/decode (xz arm64 filter, bijection), bcj64_probe -> CodeProbe{phase,density,signatures}
  (signature words ret/retab/mov x29,sp/stp|ldp x29,x30 fix false phase picks), planes_split/join, entropy, planes_entropy.
- core/src/codec.rs: Codec::{ZstdDict(id), Bcj64{phase,page,level}, Planes{stride,level}}; tags 3, 0x10|phase, 0x20/0x21;
  flags() = BCJ page (only when file_offset given); compress_smart(codec,data,file_offset,Hint); dict module (registry, <store>/dicts/<id>.zdict, train_tree).
- lib.rs: `pub mod transform;` added.
- scratch crate: scratchpad/ct/kx (path-includes codec.rs+transform.rs), examples/calib.rs. Corpus in scratchpad/ct/corpus.

## Calibration results (zstd-3, CDC 16/64/256K, per-chunk, raw fallback 3%)
BCJ (signature probe, position-independent vs exact offset):
- word_arm64 52.7MB: plain 2.330x -> PI+probe 2.556x (-8.8% bytes), exact-pos 2.565x
- word_fat 105.9MB: 2.265x -> 2.366x (-4.3%)
- IDEKit 37.5MB: 3.493x -> 3.903x (-10.5%), exact-pos 3.919x
- IDEFoundation 29.8MB: 3.333x -> 3.753x (-11.2%), exact 3.765x
- DevToolsCore 6.7MB: 3.177x -> 3.638x (-12.7%)
- Unity DWARF 781MB: probe applies to 0 chunks (forced BCJ would cost +1.7%) -> neutral, correct
- fp16 htdemucs: 0 chunks
Planes (single frame over split buffer!): fp16 +0.4% only; fp32 blip planes4 +2.4%; bf16 qwen3tts +5%; U32 quantized 0.
  -> single-frame mixes plane stats; switched to one zstd frame per plane (codec.rs planes_compress). Need re-measure.
Failing at checkpoint: codec tests dictionaries + smart_roundtrip_adversarial (investigating).

## Phase 1 fixes (21:0x)
- BUG (pre-existing, codec.rs): sampled_entropy step = len/16384 is EVEN for chunks >= 32K -> on fp16/fp32 samples a single
  byte position (random low mantissa, ~8 bits) -> compress() stores tensor chunks RAW. Fixed: step | 1.
- zstd crate gotchas: Compressor::set_compression_level DROPS a prepared dictionary; compress_to_buffer(Vec) overwrites from 0
  (use &mut out[w..]); Decompressor<'static> needs 'static DDict -> dictionaries leaked into registry.
- Planes = one zstd frame per plane, decoded frame-by-frame (find_frame_compressed_size). Fast stride 2/4 split/join.
- Entropy prefilter uses Miller-Madow bias correction; planes probe only for len >= 4096 (or Hint::Tensor >= 256).
- Unit tests: 10 pass in scratch crate kx; core `cargo build --release` OK.
Next: core/tests/transform.rs (round-trip + #[ignore] benches), run benches, dictionaries.

## Phase 2 results (21:1x) — tables in ct/bench_bcj_planes.md
- core/tests/transform.rs: 4 round-trip tests pass (adversarial, bijection, corrupt payloads, dict store dir) + #[ignore] benches.
- BCJ inverse: scalar 2.9 GB/s -> branchless 3.9 -> NEON 6.2 GB/s (bcj64_neon, tested vs reference).
- BCJ (zstd-3, per chunk): Word arm64 2.330x->2.590x (-10.1% stored), fat 2.264->2.399 (-5.6%), Xcode 8 dylibs 3.442->3.878 (-11.2%);
  file-offset variant only -0.3..-0.6% more. Unity DWARF: probe never applies BCJ; forced BCJ would be +1.8%. Decode 1789->1668 MB/s.
- Planes (one zstd frame per plane): fp16 1.085->1.177x (-7.8%), bf16 1.307->1.459 (-10.4%), fp32 1.084->1.183 (-8.4%), u32 q8 0.
  DECODE 2.2x FASTER (1450 -> 3300 MB/s) because mantissa plane is raw blocks. Old even-stride gate stored 22-37% tensor chunks raw.
  Planes4 also fires on 3% of DWARF/Mach-O (int tables) -> DWARF -2.2% total.
- Next: try rotl(1) before split for bf16/fp32 (exponent aligned to a byte); dictionaries bench.

## Phase 2b (21:3x) — rotation. Tables: ct/bench_planes2.md
- Planes codec now Planes{stride,phase,rot,level}, tag 0x40|stride4<<5|phase<<3|rot. rot chosen by min plane entropy on 4K
  sample at phase = (argmin-entropy plane + 1) % stride, verified by 4K trial vs rot0 and vs plain.
- bf16 Qwen3-TTS: 1.307 -> 1.536x (-14.9%), dec 1276 -> 1630 MB/s. fp32 BLIP: 1.084 -> 1.207x (-10.3%), dec 1446 -> 2732.
  fp16 (3 models + synthetic): -7.7..-8.3%, dec 1450 -> 3200+. u32 q8 / game archive: 0, regret 0. Encode tensors ~400-580 MB/s/core (auto).
- 20 lib tests + 4 integration tests pass.
Next: re-run bench_bcj (final code), bench_dictionaries (Word.app, Excel cross, node_modules Wr/search + Sport_research).

## Phase 2c (21:4x)
- BCJ regret on code chunks = 0 (verified). The 0.5% regret was planes4 mispredicting on mixed Mach-O chunks from the first-4K
  sample. planes_sample() = 3 stride-aligned 1368-byte pieces (start/mid/end) -> regret <= 0.03%.
- FINAL smart (auto) vs zstd-3: Word arm64 -10.8% (2.330->2.612x), Word fat -6.0%, Xcode dylibs -12.0% (3.442->3.911x),
  Unity DWARF -2.5% (planes4 on int tables), fp16 -7.8%, bf16 -15.0%, fp32 -10.3%, q8 0, game archive 0.

## Phase 3/4 (22:0x) — dictionaries + bundles + final. Tables: bench_dict2.md, bench_bundle.md, bench_bcj_final.md
- dict::train shrinks target (/4) until trainer fills >= half (112K request on 279 xml files gave 4KB dict -> -9% vs -46%).
- Dicts ≤32K files, held-out half: Word.app -21.5% (bplist -21%, nib -58%, json -20%, xml -46%, text -56%);
  Excel with Word dicts -17.9%; node_modules -28.5% (json -48%, js -20%); other project nm with first's dicts -14.2%.
  Dict decode speed == plain. Ext hint adds ~nothing over sniffing.
- Whole trees (store semantics: inline<=4K, CDC, BLAKE3 dedup): Word.app 2.002x -> 2.081x (-3.8%) -> 2.095x with Excel dicts (-4.5%),
  dec 1599->1575; Sport_research node_modules 2.703 -> 2.839x (-4.8%, 28.5% of bytes are arm64 native code);
  Xcode Frameworks 2.943 -> 3.283x (-10.3%). Encode -25% (460 -> 340 MB/s/core).
- Final: BCJ phase always from probe; offset only gives page (flags). Planes full-chunk miss -> plain zstd (not raw).
- Thread-local CCtx tried: no gain, reverted. Thread-local DCtx kept (dict decode needs it; zstd plain via it too).
- Tests: 20 lib, 4 transform integration, 3 engine pass; 0 warnings.

## DONE (22:1x)
- dict::train_tree is write-once (skip existing <id>.zdict; tmp + fsync + hard_link + dir fsync). Test covers it.
- Final tables: bench_final.md (planes + Word bundle + kernels), bench_bcj_final.md, bench_dict2.md, bench_bundle.md (nm, Xcode).
- All tests green: 20 lib, 4 transform, 3 engine; 0 build warnings. Report delivered to coordinator.
