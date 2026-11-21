| mode | stored MB | ratio (logical/stored) | Δ vs zstd-3 | enc MB/s/core | dec MB/s/core | mix |
|---|---|---|---|---|---|---|
| zstd-3 (store today) | 1301.7 | 2.002× | — | 460 | 1599 | raw 9.3%, zstd 90.7% |
| + BCJ/planes (pos-indep., no flags) | 1252.2 | 2.081× | -3.8% | 344 | 1575 | bcj 9.1%, planes2 1.6%, planes2+rot 0.3%, planes4 6.1%, planes4+rot 2.2%, raw 9.3%, zstd 71.5% |
| + BCJ/planes (file offset, needs flags) | 1251.7 | 2.081× | -3.8% | 345 | 1580 | bcj 0.0%, bcj+pos 9.1%, planes2 1.6%, planes2+rot 0.3%, planes4 6.1%, planes4+rot 2.2%, raw 9.3%, zstd 71.5% |
<!-- dicts from /Applications/Microsoft Excel.app: 551 KB: text:359×/28KB json:3911×/112KB xml:1232×/75KB bplist:9108×/112KB nib:302×/112KB js:407×/112KB -->
| + BCJ/planes + dicts (sniff, pos-indep.) | 1243.4 | 2.095× | -4.5% | 332 | 1556 | bcj 9.1%, dict 3.9%, planes2 1.5%, planes2+rot 0.2%, planes4 6.0%, planes4+rot 2.1%, raw 9.3%, zstd 68.0% |
| + BCJ/planes + dicts (ext hint, pos-indep.) | 1243.4 | 2.095× | -4.5% | 335 | 1584 | bcj 9.1%, dict 3.9%, planes2 1.5%, planes2+rot 0.2%, planes4 6.0%, planes4+rot 2.1%, raw 9.3%, zstd 68.0% |
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 7.51s
test bench_bundle ... bundle /Users/nikitasyzdykov/Desktop/what-to-do/Sport_research/node_modules: 7609 files, logical 605 MB, after dedup 590 MB, 13912 units
| mode | stored MB | ratio (logical/stored) | Δ vs zstd-3 | enc MB/s/core | dec MB/s/core | mix |
|---|---|---|---|---|---|---|
| zstd-3 (store today) | 223.9 | 2.703× | — | 475 | 1664 | raw 4.2%, zstd 95.8% |
| + BCJ/planes (pos-indep., no flags) | 214.1 | 2.826× | -4.4% | 347 | 1557 | bcj 28.5%, planes2 1.7%, planes2+rot 0.2%, planes4 1.8%, planes4+rot 1.5%, raw 4.2%, zstd 62.2% |
| + BCJ/planes (file offset, needs flags) | 213.8 | 2.831× | -4.5% | 348 | 1564 | bcj 0.2%, bcj+pos 28.3%, planes2 1.7%, planes2+rot 0.2%, planes4 1.8%, planes4+rot 1.5%, raw 4.2%, zstd 62.2% |
<!-- dicts from /Users/nikitasyzdykov/Desktop/Wr/search/node_modules: 336 KB: text:736×/112KB json:4238×/112KB js:6820×/112KB -->
| + BCJ/planes + dicts (sniff, pos-indep.) | 213.2 | 2.839× | -4.8% | 334 | 1548 | bcj 28.5%, dict 3.2%, planes2 1.7%, planes2+rot 0.2%, planes4 1.8%, planes4+rot 1.5%, raw 4.2%, zstd 59.1% |
| + BCJ/planes + dicts (ext hint, pos-indep.) | 213.2 | 2.839× | -4.8% | 337 | 1549 | bcj 28.5%, dict 3.2%, planes2 1.7%, planes2+rot 0.2%, planes4 1.8%, planes4+rot 1.5%, raw 4.2%, zstd 59.0% |
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 2.50s
test bench_bundle ... bundle /Applications/Xcode.app/Contents/Frameworks: 917 files, logical 142 MB, after dedup 139 MB, 2288 units
| mode | stored MB | ratio (logical/stored) | Δ vs zstd-3 | enc MB/s/core | dec MB/s/core | mix |
|---|---|---|---|---|---|---|
| zstd-3 (store today) | 48.3 | 2.943× | — | 547 | 1890 | raw 6.7%, zstd 93.3% |
| + BCJ/planes (pos-indep., no flags) | 44.4 | 3.198× | -8.0% | 401 | 1785 | bcj 28.4%, planes4 1.6%, planes4+rot 0.7%, raw 6.7%, zstd 62.5% |
| + BCJ/planes (file offset, needs flags) | 44.2 | 3.210× | -8.3% | 403 | 1792 | bcj 2.7%, bcj+pos 25.8%, planes4 1.6%, planes4+rot 0.7%, raw 6.7%, zstd 62.5% |
<!-- dicts from /Applications/Microsoft Excel.app: 551 KB: text:359×/28KB json:3911×/112KB xml:1232×/75KB bplist:9108×/112KB nib:302×/112KB js:407×/112KB -->
| + BCJ/planes + dicts (sniff, pos-indep.) | 43.3 | 3.283× | -10.3% | 399 | 1791 | bcj 28.4%, dict 2.9%, planes4 1.6%, planes4+rot 0.7%, raw 6.7%, zstd 59.7% |
| + BCJ/planes + dicts (ext hint, pos-indep.) | 43.3 | 3.283× | -10.3% | 404 | 1800 | bcj 28.4%, dict 2.9%, planes4 1.6%, planes4+rot 0.7%, raw 6.7%, zstd 59.7% |
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 2.09s
