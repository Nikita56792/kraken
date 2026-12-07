import os, sys, json, subprocess
from pathlib import Path
EST = os.environ.get('KRAKEN_ESTIMATE_BIN') or str(Path(__file__).resolve().parents[2] / 'core/target/release/examples/estimate')
H = os.path.expanduser('~')
for top in sys.argv[1:]:
    print('==', top.replace(H, '~'), flush=True)
    try: kids = [os.path.join(top, n) for n in os.listdir(top)]
    except Exception as e: print('  ', e); continue
    rows = []
    for c in kids:
        if os.path.islink(c): continue
        try: b = int(subprocess.run(['du', '-sk', c], capture_output=True, text=True, timeout=600).stdout.split()[0]) * 1024
        except Exception: continue
        if b < 1e9: continue
        try:
            out = subprocess.run([EST, '--points', '128', c], capture_output=True, text=True, timeout=300).stdout.strip().splitlines()
            d = json.loads(out[-1])
        except Exception: continue
        r = d.get('ratio', 1) or 1
        rows.append((b, r, d.get('raw_share'), c))
    for b, r, raw, c in sorted(rows, key=lambda x: -(x[0] - x[0] / x[1])):
        print(f"  {b/1e9:7.2f} GB {r:5.2f}x save {(b-b/r)/1e9:6.2f} GB  raw {raw}  {c.replace(H, '~')}", flush=True)
