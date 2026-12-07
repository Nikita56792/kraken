import os, json, subprocess, sys
from pathlib import Path
S = sys.argv[1]; H = os.path.expanduser('~')
EST = os.environ.get('KRAKEN_ESTIMATE_BIN') or str(Path(__file__).resolve().parents[2] / 'core/target/release/examples/estimate')
sizes = [(p, b) for p, b in json.load(open(f'{S}/sizes.json')) if b >= 300e6]
def verdict(p):
    n = os.path.basename(p); low = p.lower()
    if p.startswith('/Applications/') or p.startswith(H + '/Applications'):
        if os.path.exists(os.path.join(p, 'Contents/_MASReceipt')):
            return 'caution', 'App Store app: updates expect it in /Applications'
        info = os.path.join(p, 'Contents/Info.plist')
        try:
            bid = subprocess.run(['defaults', 'read', info, 'CFBundleIdentifier'], capture_output=True, text=True, timeout=5).stdout.strip()
        except Exception:
            bid = ''
        if bid.startswith('com.apple.') and not os.access(p, os.W_OK):
            return 'no', 'system app (read-only system volume)'
        for sub in ['Contents/Library/SystemExtensions', 'Contents/Library/LaunchServices', 'Contents/Library/Extensions']:
            if os.path.isdir(os.path.join(p, sub)):
                return 'caution', 'installs a system extension / privileged helper: re-approve or reinstall after moving'
        if not p.endswith('.app'):
            return 'yes', 'application folder (move the whole folder; KiCad/Unity/Autodesk already run from the disk)'
        return 'yes', 'application'
    if '/Library/Caches' in p or n in ('.cache', '.npm', '.gradle', '.m2', 'Caches', 'DerivedData'):
        return 'delete', 'cache: rebuilt on demand — clearing frees the full size'
    if '/Library/Containers/' in p or '/Library/Group Containers/' in p:
        return 'no', 'sandboxed app data (macOS manages the path)'
    if '/Library/Application Support/' in p or '/Library/Developer/' in p:
        return 'caution', 'app data: only with the app closed and a symlink back'
    if low.endswith(('.photoslibrary', '.musiclibrary', '.tvlibrary')) or n in ('Photos Library.photoslibrary', 'Music'):
        return 'no', 'Photos/Music library must stay on a local APFS volume'
    if low.endswith(('.pvm', '.utm', '.vmwarevm', '.vdi', '.qcow2')) or 'parallels' in low or 'virtual machines' in low:
        return 'caution', 'virtual machine: fine as an archive, slow if run from the disk'
    if p.startswith('/opt') or p.startswith('/usr/local') or n in ('.rustup', '.cargo', '.pyenv', '.nvm', 'miniconda3', 'anaconda3', '.conda'):
        return 'caution', 'toolchain / package manager: paths are hard-coded'
    if n.startswith('.'):
        return 'caution', 'hidden tool data'
    return 'yes', 'your files'
out = []
for p, b in sizes:
    try:
        r = subprocess.run([EST, '--points', str(max(96, min(320, int(b // 200e6)))), p], capture_output=True, text=True, timeout=240).stdout.strip().splitlines()
        e = json.loads(r[-1]) if r else {}
    except Exception as ex:
        e = {'error': str(ex)}
    v, why = verdict(p)
    ratio = e.get('ratio', 1.0) or 1.0
    out.append({'path': p, 'bytes': b, 'ratio': ratio, 'saving': int(b - b / ratio), 'raw_share': e.get('raw_share'), 'files': e.get('files'), 'verdict': v, 'why': why})
    print(f"{b/1e9:7.2f} GB  {ratio:5.2f}x  save {(b - b/ratio)/1e9:6.2f} GB  {v:8} {p}", flush=True)
json.dump(out, open(f'{S}/estimates.json', 'w'), ensure_ascii=False, indent=1)
