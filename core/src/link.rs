//! `kraken link` — a link that programs and scripts follow as the original: a symbolic link to
//! the item's absolute path. It is what Finder ▸ Services ▸ "Kraken: Create Link" makes (next
//! to the item, then moved wherever it is needed), and the kind of link `kraken move` leaves.
//!
//! Why a symbolic link: open/exec/stat/chdir follow it in the kernel, so programs, scripts,
//! compilers and the shell see the original (a Finder alias is a data file that only Finder and
//! Cocoa resolve). Its target is absolute, so moving the link or copying it as a link (Finder,
//! `mv`, `cp -R`, `rsync -a`) never breaks it. What a symbolic link cannot do (docs/USAGE.md):
//! it breaks when the original is renamed or moved; `rm -rf LINK/` (with the slash) deletes the
//! original's contents — `rm LINK` or the Trash remove only the link; programs that save by
//! writing a new file and renaming it over the old one replace the link with a separate copy;
//! a script that finds its own files through `$0` without resolving links looks next to the
//! link. `ditto LINK` and `cp LINK` copy the original's contents.
//!
//! Target: the chosen item's absolute path with its folder resolved (`..`, symlinked folders),
//! the name kept as chosen. An item that is itself an absolute symlink (a link made here, or by
//! `kraken move`) is followed to what it points at, so a link made from a link does not break
//! when the first one is moved; relative symlinks ("current -> v2") stay as chosen.
//!
//! Naming: next to the chosen item, "<name> link", keeping a real extension at the end
//! ("report link.pdf", "Foo link.app") so that Finder, LaunchServices and tools that look at the
//! extension treat the link as the same kind of item; " link 2", " link 3", … when taken; the
//! stem is shortened to fit 255 bytes. In another folder (`--in`), the original name ("Foo.app",
//! then "Foo 2.app", …). A name is claimed by symlink(2) itself (EEXIST → next), so concurrent
//! runs never overwrite anything.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

/// Folder extensions that make a folder a package (Finder shows it as one item): the link keeps
/// the extension. A plain folder named "v1.2" or "photos.old" keeps its whole name instead.
const BUNDLE_EXTS: &[&str] = &[
    "app", "appex", "bundle", "framework", "plugin", "kext", "xpc", "prefpane", "qlgenerator", "mdimporter", "saver",
    "component", "vst", "vst3", "clap", "aaxplugin", "docset", "playground", "xcodeproj", "xcworkspace", "xcassets",
    "xcarchive", "photoslibrary", "musiclibrary", "tvlibrary", "rtfd", "pages", "numbers", "key", "logicx", "band",
    "fcpbundle", "imovielibrary", "sparsebundle", "pkg", "mpkg", "scptd", "workflow", "action", "dsym", "lproj",
    "wdgt", "plugins", "blend1", "unitypackage",
];

#[derive(Debug, Clone, Serialize)]
pub struct Made {
    pub target: PathBuf,
    pub link: PathBuf,
}

/// `name` split into (stem, extension) when the extension is worth keeping at the end: 1–12 ASCII
/// letters/digits with at least one letter (not "1.2.3", not ".bashrc"); for a folder only a
/// package extension.
fn split_ext(name: &str, is_dir: bool) -> (&str, Option<&str>) {
    let Some(dot) = name.rfind('.') else { return (name, None) };
    if dot == 0 {
        return (name, None);
    }
    let (stem, ext) = (&name[..dot], &name[dot + 1..]);
    let word = !ext.is_empty() && ext.len() <= 12 && ext.chars().all(|c| c.is_ascii_alphanumeric()) && ext.chars().any(|c| c.is_ascii_alphabetic());
    if !word || stem.ends_with('.') || (is_dir && !BUNDLE_EXTS.iter().any(|b| b.eq_ignore_ascii_case(ext))) {
        return (name, None);
    }
    (stem, Some(ext))
}

/// Longest file name (bytes) on APFS and the Kraken volume.
const NAME_MAX: usize = 255;

/// The `n`-th candidate name (n ≥ 1) for a link to an item called `name`: next to it
/// ("<stem> link[ n].<ext>") or, `elsewhere`, under its own name ("<stem>[ n].<ext>"). The stem
/// is cut (at a character boundary) so that the whole name fits in 255 bytes.
pub fn link_name(name: &str, is_dir: bool, elsewhere: bool, n: u32) -> String {
    let (stem, ext) = split_ext(name, is_dir);
    let mut tail = String::new();
    if !elsewhere {
        tail.push_str(" link");
    }
    if n > 1 {
        tail.push_str(&format!(" {n}"));
    }
    if let Some(e) = ext {
        tail.push('.');
        tail.push_str(e);
    }
    let room = NAME_MAX.saturating_sub(tail.len());
    let mut cut = stem.len().min(room);
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{tail}", &stem[..cut])
}

/// `p` absolute, with its folder resolved (symlinks, `..`) and its last component kept.
fn normalize(p: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(p).with_context(|| format!("{}", p.display()))?;
    // Collapse trailing `.` or `..` components cleanly: they always refer to a directory,
    // never a symlink leaf, so canonicalizing resolves them without breaking symlink leaves.
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => Ok(parent.canonicalize().with_context(|| format!("{}", parent.display()))?.join(name)),
        _ if abs == Path::new("/") => Ok(abs),
        _ => abs.canonicalize().with_context(|| format!("{}", p.display())),
    }
}

fn is_volume_root(p: &Path) -> bool {
    if p == Path::new("/") {
        return true;
    }
    matches!(p.parent(), Some(parent) if parent == Path::new("/Volumes") || parent == Path::new("/private/Volumes"))
}

/// What a link to `chosen` (normalized) points at: an absolute symlink is followed to its target
/// (again and again while that is an absolute symlink); a relative or dangling one is kept.
fn follow(chosen: &Path) -> Result<PathBuf> {
    let mut cur = chosen.to_path_buf();
    let mut visited = std::collections::HashSet::new();
    for _ in 0..40 {
        if !visited.insert(cur.clone()) {
            bail!("{}: too many levels of symbolic links", chosen.display());
        }
        let md = match std::fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(_) if cur != chosen => return Ok(cur),
            Err(e) => return Err(e).with_context(|| format!("{}", cur.display())),
        };
        if !md.file_type().is_symlink() {
            return Ok(cur);
        }
        let to = std::fs::read_link(&cur)?;
        if !to.is_absolute() || std::fs::symlink_metadata(&to).is_err() {
            return Ok(cur);
        }
        match normalize(&to) {
            Ok(next) => cur = next,
            Err(_) => return Ok(cur),
        }
    }
    bail!("{}: too many levels of symbolic links", chosen.display())
}

/// Makes one link for the chosen item `path` (which must exist; a dangling symlink counts):
/// next to it as "<its name> link…", or in `dir` under the original's name. What the link points
/// at: see the module doc.
pub fn create(path: &Path, dir: Option<&Path>) -> Result<Made> {
    std::fs::symlink_metadata(path).with_context(|| format!("{}", path.display()))?;
    let chosen = normalize(path)?;
    if is_volume_root(&chosen) {
        bail!("{}: cannot link to a volume root", chosen.display());
    }
    let target = follow(&chosen)?;
    if is_volume_root(&target) {
        bail!("{}: cannot link to a volume root", chosen.display());
    }
    let base = if dir.is_some() { &target } else { &chosen };
    let Some(name) = base.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        bail!("{}: cannot link to a volume root", chosen.display());
    };
    let is_dir = std::fs::metadata(&target).map(|m| m.is_dir()).unwrap_or(false);
    let folder = match dir {
        Some(d) => {
            let d = d.canonicalize().with_context(|| format!("{}", d.display()))?;
            if !std::fs::metadata(&d).map(|m| m.is_dir()).unwrap_or(false) {
                bail!("{}: not a folder", d.display());
            }
            d
        }
        None => chosen.parent().context("no parent folder")?.to_path_buf(),
    };
    for n in 1..=999 {
        let link = folder.join(link_name(&name, is_dir, dir.is_some(), n));
        if link == chosen || link == target {
            continue;
        }
        match std::os::unix::fs::symlink(&target, &link) {
            Ok(()) => return Ok(Made { target, link }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("create {}", link.display())),
        }
    }
    bail!("{}: no free name for a link in {}", name, folder.display())
}
