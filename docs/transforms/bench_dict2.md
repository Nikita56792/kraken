<!-- Word dicts (ext=false, max 112KB): 392 KB total, trained in 0.8s: text:147×/28KB json:1446×/112KB xml:279×/28KB bplist:8759×/112KB nib:141×/112KB -->
| Word.app ≤32K held-out half, sniff dict 112K | ALL | 22372 | 50.05 | 1.989× | 2.533× | -21.5% | 96% | 778 | 726 |
| Word.app ≤32K held-out half, sniff dict 112K | nib | 146 | 2.23 | 1.891× | 4.488× | -57.9% | 100% | 1091 | 1017 |
| Word.app ≤32K held-out half, sniff dict 112K | text | 123 | 0.57 | 3.321× | 7.493× | -55.7% | 93% | 1011 | 1391 |
| Word.app ≤32K held-out half, sniff dict 112K | xml | 262 | 1.97 | 4.208× | 7.760× | -45.8% | 99% | 1617 | 1902 |
<!-- Word dicts (ext=true, max 112KB): 392 KB total, trained in 0.8s: text:158×/28KB json:1438×/112KB xml:279×/28KB bplist:8759×/112KB nib:141×/112KB -->
| Word.app ≤32K held-out half, ext+sniff dict 112K | ALL | 22372 | 50.05 | 1.989× | 2.533× | -21.5% | 96% | 779 | 729 |
| Word.app ≤32K held-out half, ext+sniff dict 112K | nib | 146 | 2.23 | 1.891× | 4.488× | -57.9% | 100% | 975 | 908 |
| Word.app ≤32K held-out half, ext+sniff dict 112K | text | 129 | 0.60 | 3.365× | 7.257× | -53.6% | 93% | 1018 | 1485 |
| Word.app ≤32K held-out half, ext+sniff dict 112K | xml | 262 | 1.97 | 4.208× | 7.760× | -45.8% | 99% | 1589 | 1868 |
<!-- Word dicts (ext=false, max 32KB): 160 KB total, trained in 0.8s: text:147×/32KB json:1446×/32KB xml:279×/32KB bplist:8759×/32KB nib:141×/32KB -->
| Word.app ≤32K held-out half, sniff dict 32K | ALL | 22372 | 50.05 | 1.989× | 2.422× | -17.9% | 95% | 779 | 742 |
| Word.app ≤32K held-out half, sniff dict 32K | nib | 146 | 2.23 | 1.891× | 4.266× | -55.7% | 100% | 1023 | 1031 |
| Word.app ≤32K held-out half, sniff dict 32K | text | 123 | 0.57 | 3.321× | 7.575× | -56.2% | 93% | 1015 | 1523 |
| Word.app ≤32K held-out half, sniff dict 32K | xml | 262 | 1.97 | 4.208× | 8.366× | -49.7% | 99% | 1572 | 1900 |
| Excel.app ≤32K (dicts trained on Word) | ALL | 33800 | 86.34 | 2.074× | 2.525× | -17.9% | 91% | 836 | 797 |
| Excel.app ≤32K (dicts trained on Word) | nib | 302 | 4.45 | 1.850× | 4.584× | -59.7% | 100% | 1110 | 1115 |
| Excel.app ≤32K (dicts trained on Word) | text | 359 | 1.56 | 3.341× | 6.278× | -46.8% | 90% | 990 | 1390 |
| Excel.app ≤32K (dicts trained on Word) | xml | 1232 | 5.76 | 3.313× | 4.499× | -26.4% | 92% | 1266 | 1037 |
<!-- node_modules dicts (ext=false): 336 KB, 0.4s: text:375×/112KB json:2123×/112KB js:4099×/112KB -->
| node_modules ≤32K held-out half, sniff | ALL | 6620 | 17.53 | 2.832× | 3.963× | -28.5% | 90% | 656 | 670 |
| node_modules ≤32K held-out half, sniff | text | 361 | 1.19 | 2.555× | 4.387× | -41.8% | 98% | 808 | 775 |
| node_modules ≤32K held-out half, sniff | xml | 19 | 0.18 | 2.857× | 2.857× | +0.0% | 0% | 1096 | 1224 |
<!-- node_modules dicts (ext=true): 336 KB, 0.4s: text:475×/112KB json:2118×/112KB js:4014×/112KB -->
| node_modules ≤32K held-out half, ext+sniff | ALL | 6620 | 17.53 | 2.832× | 3.983× | -28.9% | 90% | 842 | 816 |
| node_modules ≤32K held-out half, ext+sniff | text | 482 | 1.73 | 2.564× | 3.957× | -35.2% | 98% | 869 | 771 |
| node_modules ≤32K held-out half, ext+sniff | xml | 7 | 0.01 | 2.012× | 2.012× | +0.0% | 0% | 473 | 556 |
| other project's node_modules (dicts from first) | ALL | 7258 | 18.96 | 2.831× | 3.300× | -14.2% | 91% | 757 | 638 |
| other project's node_modules (dicts from first) | nib | 1 | 0.00 | 1.562× | 1.562× | +0.0% | 0% | 446 | 546 |
| other project's node_modules (dicts from first) | text | 907 | 3.09 | 2.685× | 3.826× | -29.8% | 94% | 826 | 698 |
| other project's node_modules (dicts from first) | xml | 48 | 0.20 | 2.504× | 2.504× | +0.0% | 0% | 940 | 1044 |
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 7.34s
