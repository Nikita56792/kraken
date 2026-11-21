import os, subprocess, json, glob, sys
from concurrent.futures import ThreadPoolExecutor
H = os.path.expanduser('~')
skip = {os.path.join(H, 'Kraken Disk'), os.path.join(H, 'Library'), os.path.join(H, 'Library/Kraken')}
def kids(p):
    try: return [os.path.join(p, n) for n in os.listdir(p)]
    except Exception: return []
cands = []
for root in ['/Applications', H + '/Applications', H + '/Applications (Parallels)', '/Users/Shared', '/Library/Application Support', '/Library/Developer', '/opt', '/usr/local']:
    cands += kids(root)
cands += [p for p in kids(H) if p not in skip]
for sub in ['Desktop', 'Documents', 'Downloads', 'Movies', 'Music', 'Pictures', 'Projects', 'AndroidStudioProjects', 'PycharmProjects', 'Parallels', 'Virtual Machines.localized']:
    cands += kids(os.path.join(H, sub))
for sub in ['Library/Application Support', 'Library/Developer', 'Library/Caches', 'Library/Containers', 'Library/Group Containers', 'Library/Android', 'Library/Unity', 'Library/Python', 'Library/pnpm']:
    cands += kids(os.path.join(H, sub))
cands = sorted(set(c for c in cands if not os.path.islink(c)))
def du(p):
    try:
        out = subprocess.run(['du', '-sk', p], capture_output=True, text=True, timeout=600).stdout.split()
        return p, int(out[0]) * 1024 if out else 0
    except Exception:
        return p, -1
with ThreadPoolExecutor(8) as ex:
    res = list(ex.map(du, cands))
# drop entries that are inside another listed entry (keep the finer ones) only for home top-level containers we expanded
expanded = {os.path.join(H, s) for s in ['Desktop', 'Documents', 'Downloads', 'Movies', 'Music', 'Pictures', 'Projects', 'AndroidStudioProjects', 'PycharmProjects', 'Parallels', 'Virtual Machines.localized']}
res = [(p, b) for p, b in res if p not in expanded]
json.dump(sorted(res, key=lambda x: -x[1]), open(sys.argv[1], 'w'))
print(len(res), 'entries; >= 300 MB:', sum(1 for _, b in res if b >= 300e6), '; total', round(sum(b for _, b in res if b > 0) / 1e9, 1), 'GB')
