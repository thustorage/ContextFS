//! Phase 25 block-hybrid: host-side state-merge harvest of an overlayfs
//! UPPER ext4 image into the CAS working tree (spec:
//! docs/superpowers/specs/2026-08-17-agentvfs-phase24-block-hybrid-design.md
//! §2/§4). Port of the S-a spike (scripts/spike/p24-harvest.py) with the
//! batched mechanics the spike recorded: one `debugfs -f cmdfile` per walk
//! wave, entries addressed by `<inode>` (space-named paths never round-trip
//! through a debugfs path parse), loud failure on anything unparsable — the
//! daemon never fabricates tree content (the DAX-lineage rule).
//!
//! The overlayfs end-state is a pure function of the upper's contents:
//!   merged = lower MINUS whiteouts MINUS opaque-shadowed subtrees PLUS upper.
//! Whiteouts are char 0:0 devices (the only char devices overlayfs itself
//! creates); opacity is trusted.overlay.opaque=y. So the harvest is a state
//! merge, not an op replay: renames and copy-ups need no detection. A REAL
//! guest mknod in a merged dir lands in the upper too and harvests as a
//! Device entry.
//!
//! Apply semantics mirror the fs-arm op templates exactly, so a checkpoint
//! in block mode commits the same root the equivalent FUSE op sequence
//! would (the Phase 25 parity test):
//!   - whiteout at P  == fs-arm `rm -rf P`: every merged descendant under P
//!     is hidden individually (tombstone when base/RAFS-visible, erase when
//!     delta-only), deepest-first, then P itself; `ensure_ancestors_in`
//!     keeps every tombstone chain-complete, mirroring unlink.
//!   - opaque dir D   == fs-arm mkdir-over-base: a Tree entry carrying
//!     XATTR_OPAQUE. D's shadowed lower children are hidden first (the
//!     accompanying whiteout did it on recreate-after-delete; a bare
//!     recreate is cleared here); the current upper children then upsert.
//!   - upserts        == mknod/mkdir/symlink/create entry shapes: same
//!     inode-id derivations (+ live-collision probing), same attrs block
//!     (mtime from the upper's ns-exact i_mtime/i_mtime_extra, non-trusted
//!     xattrs, inode id), same content chunking (`ingest_scratch_whole_file`
//!     past CHUNK_SIZE).
//!   - hardlink group == link_establish_group: regular members (nlink>1,
//!     one inode) share the BYTE-SORTED-FIRST member's derived id and carry
//!     XATTR_SHARED; every member's metadata is the shared inode's. The
//!     fs-arm parity battery creates the byte-sorted-first path first.
//!   - stale reconcile: block mode writes the CAS delta ONLY from harvests
//!     (the side-mounted control plane must not be guest-written — recorded
//!     constraint), so a non-Deleted delta entry absent from the current
//!     upper state is stale upper residue (upper-internal deletes leave no
//!     whiteout) and is erased. Erasing a base-shadowing delta entry would
//!     resurrect base content the guest deleted — impossible via overlayfs
//!     semantics — so it is a LOUD FAILURE, never a silent fix.
//!
//! Recorded limitations (all loud, never silent):
//!   - The upper's ROOT dir metadata is not harvested (CAS trees have no
//!     "/" entry — the fs arm cannot represent root attrs either).
//!   - Text xattr values containing '"' fail loudly (indistinguishable from
//!     debugfs's quoting; binary values print as hex and decode exactly).
//!   - Symlink targets containing '"' fail loudly (the quoting ambiguity in
//!     debugfs's `Fast link dest` print). Entry NAMES never round-trip
//!     through debugfs paths (all `<inode>`-addressed) — a name with '"'
//!     harvests fine here; the image builder's `sif` re-stamp pass is the
//!     one that must refuse it (recorded there).
//!   - trusted.overlay.redirect (a lower-dir rename — the 6.17.13-dax
//!     kernel's CONFIG_OVERLAY_FS_REDIRECT_DIR) is reconstructed as a CAS
//!     rename: the origin's merged subtree MOVES to the target (the fs
//!     arm's rename_dir shape — delta move + base-prefix anchor), the
//!     target's own upper children merge over it, and the kernel's whiteout
//!     at the origin name completes the move. An origin that does not
//!     resolve to a live dir fails the checkpoint loudly — never a silent
//!     drop of the origin's children.
//!   - The overlayfs workdir (/work) is internal scratch (whiteout-staging
//!     residue on a killed guest — S-a) and is never walked: the harvest
//!     roots at the upper dir only.

#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nydus_rafs::metadata::{RafsInode, RafsInodeWalkAction};

use crate::hash::{Hash, ZERO_HASH};
use crate::inode_table::InodeTable;
use crate::object_store::{ObjectStore, CHUNK_SIZE};
use crate::vfs;
use crate::working_tree::{Entry as WtEntry, EntryKind, WorkingTree};

const DEBUGFS: &str = "debugfs";

/// Cmdfile name disambiguator (tests run several harvests in one process).
static CMDFILE_SEQ: AtomicU64 = AtomicU64::new(0);

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("agentvfs harvest: {msg}"))
}

// ---------------------------------------------------------------------------
// debugfs driver (batched -f; loud on rc and on any output-shape violation)
// ---------------------------------------------------------------------------

/// Run one batched debugfs invocation; stdout is returned as BYTES (names
/// and xattr values are arbitrary byte strings — a lossy decode would
/// silently fabricate content). Any nonzero exit is a loud failure with
/// the output head attached.
fn run_debugfs(img: &Path, cmds: &[String], work: &Path) -> io::Result<Vec<u8>> {
    let seq = CMDFILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let cmdfile = work.join(format!("harvest-{}-{seq}.cmds", std::process::id()));
    {
        let mut body = String::new();
        for c in cmds {
            body.push_str(c);
            body.push('\n');
        }
        std::fs::write(&cmdfile, body)?;
    }
    let out = std::process::Command::new(DEBUGFS)
        .arg("-f")
        .arg(&cmdfile)
        .arg(img)
        .output()?;
    let _ = std::fs::remove_file(&cmdfile);
    if !out.status.success() {
        return Err(invalid(format!(
            "debugfs rc={:?}: {}{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    // -f mode echoes every command as `debugfs: <cmd>` on stdout (the -R
    // mode never showed this in the probes). No legitimate content line
    // starts with that prefix (ls lines are '/'-led; stat blocks are
    // 'Inode:'-led or indented; a fast-link DEST could contain it but never
    // leads its line).
    let filtered: Vec<u8> = out
        .stdout
        .split(|&b| b == b'\n')
        .filter(|line| !line.starts_with(b"debugfs: "))
        .collect::<Vec<&[u8]>>()
        .join(&b'\n');
    Ok(filtered)
}

fn strip_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn parse_num(s: &[u8], radix: u32) -> Option<u64> {
    let s = std::str::from_utf8(s).ok()?;
    if s.is_empty() || !s.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    u64::from_str_radix(s, radix).ok()
}

fn parse_hex(s: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(s).ok()?;
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(s, 16).ok()
}

/// One `ls -p -l` line: `/ino/mode/uid/gid/name/size/` (the name field may
/// hold spaces; only ino+name are consumed — `stat` is the metadata
/// authority). Returns None for the skippable rows (".", "..", and the
/// ino-0 empty-slot phantoms debugfs prints); Err on a malformed line.
fn parse_ls_line(line: &[u8]) -> io::Result<Option<(u64, Vec<u8>)>> {
    if !line.starts_with(b"/") {
        return Err(invalid(format!("ls line not '/'-led: {line:?}")));
    }
    let parts: Vec<&[u8]> = line.split(|&b| b == b'/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 5 {
        return Err(invalid(format!("unparsable ls line: {line:?}")));
    }
    let ino: u64 = parse_num(parts.first().copied().unwrap_or(b""), 10)
        .ok_or_else(|| invalid(format!("ls line inode unparsable: {line:?}")))?;
    // mode (octal) and uid/gid are shape-checked only; stat is authoritative.
    let shape_ok = parts
        .get(1)
        .and_then(|p| parse_num(p, 8))
        .is_some()
        && parts.get(2).and_then(|p| parse_num(p, 10)).is_some()
        && parts.get(3).and_then(|p| parse_num(p, 10)).is_some();
    if !shape_ok {
        return Err(invalid(format!("ls line mode/uid/gid unparsable: {line:?}")));
    }
    let name = parts.get(4).copied().unwrap_or(b"");
    if name == b"." || name == b".." || ino == 0 {
        return Ok(None);
    }
    Ok(Some((ino, name.to_vec())))
}

// ---------------------------------------------------------------------------
// stat block parsing
// ---------------------------------------------------------------------------

/// What kind of entry a stat block describes. Whiteouts never appear here:
/// they are peeled at the char-0:0 check into `Harvest::whiteouts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarvestKind {
    Regular,
    Directory,
    Symlink,
    /// Real guest mknod: (major, minor, is-block-device).
    Device(u32, u32, bool),
    Fifo,
    Socket,
}

impl HarvestKind {
    fn sfmt(self) -> u32 {
        match self {
            HarvestKind::Regular => libc::S_IFREG,
            HarvestKind::Directory => libc::S_IFDIR,
            HarvestKind::Symlink => libc::S_IFLNK,
            HarvestKind::Device(_, _, block) => {
                if block {
                    libc::S_IFBLK
                } else {
                    libc::S_IFCHR
                }
            }
            HarvestKind::Fifo => libc::S_IFIFO,
            HarvestKind::Socket => libc::S_IFSOCK,
        }
    }
}

/// One parsed stat block (the metadata authority for every entry). Shared
/// per INODE: hardlink members clone it (a shared inode is shared metadata).
#[derive(Clone, Debug)]
struct StatRec {
    ino: u64,
    kind: HarvestKind,
    /// Char 0:0 device — an overlayfs whiteout.
    whiteout: bool,
    /// "bad type" (zero mode, zero links): an UNALLOCATED inode named by a
    /// stale directory slot — ext4 keeps dead slots until the dir block is
    /// coalesced; the kernel's lookup reports them ENOENT. Not content, never
    /// harvested (counted in `Harvest::dead_slots`; the S-a phantoms were
    /// the ino-0 variant of the same shape).
    dead: bool,
    /// Permission bits from the octal Mode field (S_IFMT stripped).
    mode: u32,
    uid: u32,
    gid: u32,
    size: u64,
    nlink: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    /// ctime (ns-exact like mtime) + i_generation — the Phase 36 change key:
    /// every ext4 content OR metadata mutation bumps ctime (mtime alone can
    /// be rewound via utimens), and generation catches inode-number reuse
    /// after delete.
    ctime_sec: i64,
    ctime_nsec: u32,
    generation: u64,
    /// Non-trusted.* xattrs, byte-exact (binary values print as hex from
    /// debugfs and decode exactly). trusted.overlay.opaque=y lifts to
    /// `opaque`; trusted.overlay.redirect lifts to `redirect` (a lower-dir
    /// rename, reconstructed as a CAS rename in apply); anything else
    /// trusted is dropped (recorded), never applied.
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    opaque: bool,
    /// trusted.overlay.redirect value (dirs) — the rename origin, absolute
    /// or parent-relative (the kernel writes the bare old name for
    /// same-parent renames; verified on 6.17.13-dax).
    redirect: Option<Vec<u8>>,
    /// Fast symlink target when inline in the inode.
    linkdest: Option<Vec<u8>>,
    /// Dumped regular-file content / slow-symlink target (host path under
    /// the work dir), filled by the content wave.
    content: Option<PathBuf>,
    /// Phase 36: the baseline's content hash for an UNCHANGED file (the
    /// change key matched) — the dump is skipped; the apply reuses it.
    reused_hash: Option<crate::hash::Hash>,
}

/// Split a stat-wave output into blocks on `Inode:`-led boundaries; each
/// block self-identifies its inode, so request order is cross-checked, not
/// trusted.
fn split_stat_blocks(out: &[u8]) -> io::Result<Vec<Vec<&[u8]>>> {
    let mut blocks: Vec<Vec<&[u8]>> = Vec::new();
    for line in out.split(|&b| b == b'\n') {
        let line = strip_cr(line);
        if line.is_empty() {
            continue;
        }
        if line.starts_with(b"Inode: ") {
            blocks.push(vec![line]);
        } else if let Some(last) = blocks.last_mut() {
            last.push(line);
        } else {
            return Err(invalid(format!(
                "stat-wave output before first block: {line:?}"
            )));
        }
    }
    Ok(blocks)
}

/// Whitespace-token access with a loud out-of-range (the deny-indexing lint
/// shape; the loops' bounds make it unreachable in practice).
fn tok<'a>(toks: &[&'a str], i: usize) -> io::Result<&'a str> {
    toks.get(i)
        .copied()
        .ok_or_else(|| invalid(format!("missing token {i}")))
}

/// Parse one ext4 timestamp line body ("<sec_hex>:<extra_hex> -- ..." — the
/// second field is i_*time_extra = ns << 2 | epoch) for the `tag` field.
fn parse_ext4_time(body: &[u8], tag: &str, ino: u64) -> io::Result<(i64, u32)> {
    let mut it = body.split(|&b| b == b':');
    let sec = it
        .next()
        .and_then(parse_hex)
        .ok_or_else(|| invalid(format!("{tag} seconds unparsable at inode {ino}")))?;
    let extra_tok = it
        .next()
        .and_then(|t| t.split(|&b| b == b' ').next())
        .ok_or_else(|| invalid(format!("{tag} extra unparsable at inode {ino}")))?;
    let extra = parse_hex(extra_tok)
        .ok_or_else(|| invalid(format!("{tag} extra unparsable at inode {ino}")))?;
    if extra & 3 != 0 {
        return Err(invalid(format!(
            "{tag} epoch bits set (>2038 date?) at inode {ino}"
        )));
    }
    Ok((sec as i64, (extra >> 2) as u32))
}

fn parse_stat_block(lines: &[&[u8]]) -> io::Result<StatRec> {
    let first = lines
        .first()
        .ok_or_else(|| invalid("empty stat block".to_string()))?;
    if !first.starts_with(b"Inode: ") {
        return Err(invalid(format!("stat block not 'Inode:'-led: {first:?}")));
    }
    // "Inode: 13   Type: regular    Mode:  04755   Flags: 0x80000"
    let hdr = String::from_utf8_lossy(first);
    let mut ino: Option<u64> = None;
    let mut typ: Option<String> = None;
    let mut mode: Option<u32> = None;
    {
        let toks: Vec<&str> = hdr.split_whitespace().collect();
        let mut i = 0;
        while i + 1 < toks.len() {
            match tok(&toks, i)? {
                "Inode:" => {
                    ino = Some(
                        tok(&toks, i + 1)?
                            .parse()
                            .map_err(|_| invalid(format!("stat inode unparsable: {hdr}")))?,
                    );
                    i += 2;
                }
                "Type:" => {
                    let t = tok(&toks, i + 1)?;
                    if (t == "character" || t == "block") && toks.get(i + 2) == Some(&"special") {
                        typ = Some(format!("{t} special"));
                        i += 3;
                    } else if t == "bad" && toks.get(i + 2) == Some(&"type") {
                        typ = Some("bad type".to_string());
                        i += 3;
                    } else {
                        typ = Some(t.to_string());
                        i += 2;
                    }
                }
                "Mode:" => {
                    mode = Some(
                        u32::from_str_radix(tok(&toks, i + 1)?, 8)
                            .map_err(|_| invalid(format!("stat mode unparsable: {hdr}")))?,
                    );
                    i += 2;
                }
                _ => i += 1,
            }
        }
    }
    let ino = ino.ok_or_else(|| invalid(format!("stat block without inode: {hdr}")))?;
    let typ = typ.ok_or_else(|| invalid(format!("stat block without type: {hdr}")))?;
    let mode = (mode.ok_or_else(|| invalid(format!("stat block without mode: {hdr}")))?) & 0o7777;

    // Dead slot: an UNALLOCATED inode named by a stale directory slot (ext4
    // keeps them until the dir block coalesces; kernel lookup reports
    // ENOENT). debugfs prints "bad type" + zeroed times (no mtime-extra
    // field, which the full parse would reject). Skip before the field
    // requirements — it is not content and must never reach the tree.
    if typ == "bad type" {
        return Ok(StatRec {
            ino,
            kind: HarvestKind::Fifo, // placeholder — never applied
            whiteout: false,
            dead: true,
            mode: 0,
            uid: 0,
            gid: 0,
            size: 0,
            nlink: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            ctime_sec: 0,
            ctime_nsec: 0,
            generation: 0,
            xattrs: Vec::new(),
            opaque: false,
            redirect: None,
            linkdest: None,
            content: None,
            reused_hash: None,
        });
    }

    let mut uid: Option<u64> = None;
    let mut gid: Option<u64> = None;
    let mut size: Option<u64> = None;
    let mut nlink: Option<u64> = None;
    let mut mtime: Option<(i64, u32)> = None;
    let mut ctime: Option<(i64, u32)> = None;
    let mut generation: Option<u64> = None;
    let mut dev: Option<(u32, u32)> = None;
    let mut xattrs = Vec::new();
    let mut opaque = false;
    let mut redirect: Option<Vec<u8>> = None;
    let mut linkdest = None;
    let mut in_xattrs = false;
    for line in lines.iter().skip(1) {
        let line = *line;
        if line == b"Extended attributes:" {
            in_xattrs = true;
            continue;
        }
        if in_xattrs && !line.starts_with(b"  ") {
            in_xattrs = false; // the block ends at the first flush-left line
        }
        if in_xattrs && line.starts_with(b"  ") {
            let (n, v) = parse_xattr_line(line)?;
            if n.as_slice() == b"trusted.overlay.opaque" {
                if v.as_slice() != b"y" {
                    return Err(invalid(format!(
                        "trusted.overlay.opaque value not 'y' at inode {ino}"
                    )));
                }
                opaque = true;
            } else if n.as_slice() == b"trusted.overlay.redirect" {
                // CONFIG_OVERLAY_FS_REDIRECT_DIR (the 6.17.13-dax kernel):
                // a renamed LOWER dir rides the upper as a redirect xattr
                // naming its origin (bare old name for same-parent renames,
                // verified on-kernel; absolute otherwise). Validated here;
                // resolved and reconstructed as a CAS rename in apply (the
                // fs arm's rename_dir shape). An unresolvable origin fails
                // loudly THERE, never a silent drop.
                if typ != "directory" {
                    return Err(invalid(format!(
                        "trusted.overlay.redirect on a non-directory at inode {ino}"
                    )));
                }
                if v.is_empty() || v.contains(&0) || redirect.is_some() {
                    return Err(invalid(format!(
                        "trusted.overlay.redirect malformed/duplicate at inode {ino}"
                    )));
                }
                redirect = Some(v);
            } else if !n.starts_with(b"trusted.") {
                xattrs.push((n, v));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix(b"User:") {
            // "User:  1000   Group:  1000   Project:     0   Size: 6"
            let text = String::from_utf8_lossy(rest);
            let toks: Vec<&str> = text.split_whitespace().collect();
            uid = Some(
                toks.first()
                    .and_then(|t| t.parse().ok())
                    .ok_or_else(|| invalid(format!("stat uid unparsable: {text}")))?,
            );
            let mut i = 1;
            while i + 1 < toks.len() {
                match tok(&toks, i)? {
                    "Group:" => {
                        gid = Some(
                            tok(&toks, i + 1)?
                                .parse()
                                .map_err(|_| invalid(format!("stat gid unparsable: {text}")))?,
                        );
                        i += 2;
                    }
                    "Size:" => {
                        size = Some(
                            tok(&toks, i + 1)?
                                .parse()
                                .map_err(|_| invalid(format!("stat size unparsable: {text}")))?,
                        );
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
        } else if let Some(rest) = line.strip_prefix(b"Links:") {
            let t = String::from_utf8_lossy(rest);
            nlink = Some(
                t.split_whitespace()
                    .next()
                    .and_then(|t| t.parse().ok())
                    .ok_or_else(|| invalid(format!("stat links unparsable: {t}")))?,
            );
        } else if let Some(body) = line.strip_prefix(b" mtime: 0x") {
            // " mtime: 0x3a7b8372:00000000 -- ..." — the second hex field is
            // ext4 i_mtime_extra = ns << 2 | epoch (S-a: a 123456789 ns pin
            // reads back 493827156 = 123456789 << 2).
            mtime = Some(parse_ext4_time(body, "mtime", ino)?);
        } else if let Some(body) = line.strip_prefix(b" ctime: 0x") {
            // Same sec:extra layout as mtime (i_ctime_extra).
            ctime = Some(parse_ext4_time(body, "ctime", ino)?);
        } else if let Some(body) = line.strip_prefix(b"Generation: ") {
            // "Generation: 690611501    Version: ..." — decimal i_generation
            // (the Phase 36 change key's inode-reuse leg).
            let t = String::from_utf8_lossy(body);
            let first = t.split_whitespace().next().unwrap_or("");
            generation = Some(
                first
                    .parse()
                    .map_err(|_| invalid(format!("generation unparsable: {line:?}")))?,
            );
        } else if line
            .windows(b"Device major/minor number:".len())
            .any(|w| w == b"Device major/minor number:")
        {
            // "(New-style) Device major/minor number: 01:03 (hex 01:03)" —
            // the first pair is decimal.
            let key_len = b"Device major/minor number:".len();
            let pos = line
                .windows(key_len)
                .position(|w| w == b"Device major/minor number:")
                .unwrap_or(0);
            let rest = line.get(pos + key_len..).unwrap_or(b"");
            let t = String::from_utf8_lossy(rest);
            let first_tok = t.split_whitespace().next().unwrap_or("");
            let mut it = first_tok.split(':');
            let pair = (
                it.next().and_then(|v| v.parse().ok()),
                it.next().and_then(|v| v.parse().ok()),
            );
            dev = Some(match pair {
                (Some(a), Some(b)) => (a, b),
                _ => return Err(invalid(format!("device numbers unparsable: {t}"))),
            });
        } else if let Some(rest) = line.strip_prefix(b"Fast link dest: \"") {
            let dest = rest
                .strip_suffix(b"\"")
                .ok_or_else(|| invalid(format!("fast link dest unterminated: {line:?}")))?;
            if dest.contains(&b'"') {
                return Err(invalid(format!(
                    "symlink target contains '\"' (unparseable safely) at inode {ino}"
                )));
            }
            linkdest = Some(dest.to_vec());
        }
    }
    let (mtime_sec, mtime_nsec) =
        mtime.ok_or_else(|| invalid(format!("no mtime in stat for inode {ino}")))?;
    let kind = match typ.as_str() {
        "regular" => HarvestKind::Regular,
        "directory" => HarvestKind::Directory,
        "symlink" => HarvestKind::Symlink,
        "character special" => {
            let (maj, min) = dev
                .ok_or_else(|| invalid(format!("char device without numbers, inode {ino}")))?;
            HarvestKind::Device(maj, min, false)
        }
        "block special" => {
            let (maj, min) = dev
                .ok_or_else(|| invalid(format!("block device without numbers, inode {ino}")))?;
            HarvestKind::Device(maj, min, true)
        }
        "fifo" | "FIFO" => HarvestKind::Fifo,
        "socket" | "SOCKET" => HarvestKind::Socket,
        other => return Err(invalid(format!("unknown stat type {other:?} at inode {ino}"))),
    };
    let whiteout = typ == "character special" && dev == Some((0, 0));
    let (ctime_sec, ctime_nsec) =
        ctime.ok_or_else(|| invalid(format!("no ctime in stat for inode {ino}")))?;
    let generation =
        generation.ok_or_else(|| invalid(format!("no generation in stat for inode {ino}")))?;
    Ok(StatRec {
        ino,
        kind,
        whiteout,
        dead: false,
        mode,
        uid: uid
            .ok_or_else(|| invalid(format!("no uid in stat for inode {ino}")))? as u32,
        gid: gid
            .ok_or_else(|| invalid(format!("no gid in stat for inode {ino}")))? as u32,
        size: size.ok_or_else(|| invalid(format!("no size in stat for inode {ino}")))?,
        nlink: nlink.ok_or_else(|| invalid(format!("no links in stat for inode {ino}")))?,
        mtime_sec,
        mtime_nsec,
        ctime_sec,
        ctime_nsec,
        generation,
        xattrs,
        opaque,
        redirect,
        linkdest,
        content: None,
        reused_hash: None,
    })
}

/// `  NAME (LEN) = "text"` or `  NAME (LEN) = xx xx ..` (hex for
/// non-printable values). Text values with an embedded '"' are
/// indistinguishable from debugfs's quoting — loud failure, never a guess.
fn parse_xattr_line(line: &[u8]) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let body = line
        .strip_prefix(b"  ")
        .ok_or_else(|| invalid(format!("xattr line not indented: {line:?}")))?;
    // Xattr names are namespace-restricted (no spaces, no '('), so the
    // FIRST " (" opens the length field; the value may itself hold " (".
    let open = body
        .windows(2)
        .position(|w| w == b" (")
        .ok_or_else(|| invalid(format!("xattr line without (LEN): {line:?}")))?;
    let name = body.get(..open).unwrap_or(b"");
    if name.is_empty() || name.contains(&b' ') {
        return Err(invalid(format!("xattr name unparsable: {line:?}")));
    }
    let rest = body.get(open + 2..).unwrap_or(b"");
    let close = rest
        .iter()
        .position(|&b| b == b')')
        .ok_or_else(|| invalid(format!("xattr LEN unterminated: {line:?}")))?;
    let len = parse_num(rest.get(..close).unwrap_or(b""), 10)
        .ok_or_else(|| invalid(format!("xattr LEN unparsable: {line:?}")))? as usize;
    let value_part = rest
        .get(close + 1..)
        .and_then(|b| b.strip_prefix(b" = "))
        .ok_or_else(|| invalid(format!("xattr value separator missing: {line:?}")))?;
    let value: Vec<u8> = if value_part.starts_with(b"\"") {
        let inner = value_part
            .strip_prefix(b"\"")
            .and_then(|b| b.strip_suffix(b"\""))
            .ok_or_else(|| invalid(format!("xattr text value unterminated: {line:?}")))?;
        if inner.contains(&b'"') {
            return Err(invalid(format!(
                "xattr text value contains '\"' (unparseable safely): {line:?}"
            )));
        }
        inner.to_vec()
    } else {
        // Hex-byte rendering of a non-printable value: "00 ff 01 ".
        let mut out = Vec::new();
        for tok in value_part.split(|&b| b == b' ') {
            if tok.is_empty() {
                continue;
            }
            let b = parse_hex(tok)
                .filter(|&v| v <= 0xff)
                .ok_or_else(|| invalid(format!("xattr hex value unparsable: {line:?}")))?;
            out.push(b as u8);
        }
        out
    };
    if value.len() != len {
        return Err(invalid(format!(
            "xattr value length {} != header {}: {line:?}",
            value.len(),
            len
        )));
    }
    Ok((name.to_vec(), value))
}

// ---------------------------------------------------------------------------
// The harvest product
// ---------------------------------------------------------------------------

/// One upper entry to upsert into the CAS working tree.
#[derive(Clone, Debug)]
pub struct HarvestEntry {
    /// Merged-view-absolute path ("/x/y"), from the upper-relative walk.
    pub path: Vec<u8>,
    /// Upper-image inode (harvest bookkeeping + hardlink grouping).
    pub ino: u64,
    pub kind: HarvestKind,
    /// Permission bits (S_IFMT is reconstructed from `kind`).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub nlink: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    /// Non-trusted.* xattrs, byte-exact.
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    /// trusted.overlay.opaque=y (dirs).
    pub opaque: bool,
    /// trusted.overlay.redirect value (dirs) — a lower-dir rename origin,
    /// absolute or parent-relative; reconstructed as a CAS rename by apply.
    pub redirect: Option<Vec<u8>>,
    /// Symlink target (inline or dumped).
    pub linkdest: Option<Vec<u8>>,
    /// Dumped regular-file content (a host file under the work dir).
    pub content: Option<PathBuf>,
    /// Phase 36: the baseline's content hash for an UNCHANGED regular file
    /// (its change key matched) — the dump is skipped; apply reuses it.
    pub reused_hash: Option<crate::hash::Hash>,
}

// ---------------------------------------------------------------------------
// Phase 36: incremental harvest baseline
// ---------------------------------------------------------------------------

/// The per-inode change key: (i_generation, nlink, size, mtime sec+ns, ctime
/// sec+ns). ctime-ns is load-bearing — every ext4 content OR metadata
/// mutation bumps it (mtime alone can be rewound via utimens); generation
/// catches inode-number reuse after a delete. A key match proves the inode
/// is byte-identical to the baseline's harvest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BaselineKey {
    generation: u64,
    nlink: u64,
    size: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    ctime_sec: i64,
    ctime_nsec: u32,
}

impl BaselineKey {
    fn of(r: &StatRec) -> Self {
        Self {
            generation: r.generation,
            nlink: r.nlink,
            size: r.size,
            mtime_sec: r.mtime_sec,
            mtime_nsec: r.mtime_nsec,
            ctime_sec: r.ctime_sec,
            ctime_nsec: r.ctime_nsec,
        }
    }
}

/// The previous harvest's per-inode change keys + content hashes. Valid
/// ONLY for the same live upper file — `harvest_checkpoint` consults it
/// only when the live upper's host (dev, ino) matches, so a rebound
/// (VM-restore) or forked upper always drops to a full harvest, and any
/// parse/apply failure drops it too (conservative, loud).
pub(crate) struct HarvestBaseline {
    pub upper_dev: u64,
    pub upper_ino: u64,
    fs_uuid: String,
    keys: std::collections::HashMap<u64, BaselineKey>,
    hashes: std::collections::HashMap<u64, crate::hash::Hash>,
}

/// What parse_upper hands back for the NEXT baseline: this harvest's
/// per-inode change keys (the caller pairs them with the apply's content
/// hashes — only a committed harvest becomes a baseline).
pub(crate) struct BaselineSeed {
    keys: std::collections::HashMap<u64, BaselineKey>,
    fs_uuid: String,
}

impl BaselineSeed {
    /// Pair the parse's keys with the apply's content hashes + the live
    /// upper's host identity into the next baseline.
    pub(crate) fn into_baseline(
        self,
        upper_dev: u64,
        upper_ino: u64,
        hashes: std::collections::BTreeMap<u64, crate::hash::Hash>,
    ) -> HarvestBaseline {
        HarvestBaseline {
            upper_dev,
            upper_ino,
            fs_uuid: self.fs_uuid,
            keys: self.keys,
            hashes: hashes.into_iter().collect(),
        }
    }
}

impl HarvestBaseline {
    /// The baseline's content hash for `rec` when its current key matches.
    fn reused_hash(&self, rec: &StatRec) -> Option<crate::hash::Hash> {
        let key = self.keys.get(&rec.ino)?;
        if *key != BaselineKey::of(rec) {
            return None;
        }
        self.hashes.get(&rec.ino).copied()
    }
}

/// The parsed upper state: a pure function of the upper image.
#[derive(Default, Debug)]
pub struct Harvest {
    /// Every entry under the upper dir (whiteouts excluded), in discovery
    /// order; `apply` re-sorts.
    pub upserts: Vec<HarvestEntry>,
    /// Merged-view paths to hide (char 0:0 whiteouts; each PATH hides its
    /// own merged namesake — hardlinked whiteouts are not deduped).
    pub whiteouts: Vec<Vec<u8>>,
    /// Subset of `upserts` dir paths carrying trusted.overlay.opaque=y.
    pub opaque: Vec<Vec<u8>>,
    /// Raw walked-entry count (whiteouts included), for the verb counters.
    pub entries_walked: u64,
    /// Dead directory slots skipped (stale names of unallocated inodes).
    pub dead_slots: u64,
    /// Phase 36: regular files whose content hash was reused from the
    /// baseline (unchanged per the change key — no dump, no re-hash).
    pub reused: u64,
    pub wall: Duration,
    /// Phase 36 split: the ls/stat walk vs the content dump (both inside
    /// `wall`); drives the incremental-harvest sizing.
    pub walk_ms: u64,
    pub dump_ms: u64,
    /// Finer probe split inside the walk (HARVEST_TIME probe only).
    pub ls_ms: u64,
    pub stat_ms: u64,
}

/// `stats -h` output's "Filesystem UUID: <uuid>" — the incremental
/// baseline's third identity leg (a re-mkfs'd image never collides).
fn parse_fs_uuid(out: &[u8]) -> io::Result<String> {
    for line in out.split(|&b| b == b'\n') {
        let line = strip_cr(line);
        if let Some(rest) = line.strip_prefix(b"Filesystem UUID:") {
            let u = String::from_utf8_lossy(rest).trim().to_string();
            if u.is_empty() {
                return Err(invalid("empty Filesystem UUID in stats output".to_string()));
            }
            return Ok(u);
        }
    }
    Err(invalid("no Filesystem UUID in stats -h output".to_string()))
}

/// Walk the upper image: per-frontier batched listing + stat waves, then a
/// batched content dump. `upper_dir` is the in-image path of the overlay
/// upper ("/upper" by adapter convention) — the ONLY path-addressed
/// command (a daemon-controlled constant, quoted); every entry is
/// `<inode>`-addressed from there on. Phase 36: with `baseline` (the
/// previous harvest's change keys + content hashes, host-identity-checked
/// by the caller), a regular file whose key matches skips its content dump
/// and reuses the hash — the dump wave becomes O(changed files). Returns
/// the harvest plus the per-inode keys seed for the NEXT baseline.
pub(crate) fn parse_upper(
    img: &Path,
    upper_dir: &str,
    work: &Path,
    baseline: Option<&HarvestBaseline>,
) -> io::Result<(Harvest, BaselineSeed)> {
    let t0 = Instant::now();
    std::fs::create_dir_all(work)?;
    let cdir = work.join("content");
    std::fs::create_dir_all(&cdir)?;
    if upper_dir.contains('"') {
        return Err(invalid(format!("upper dir not quotable: {upper_dir:?}")));
    }

    // Wave 0: the upper root, path-addressed once. Its metadata is recorded
    // but never upserted (CAS trees carry no "/" entry — the fs arm cannot
    // represent root attrs either).
    let out = run_debugfs(img, &[format!("stat \"{upper_dir}\"")], work)?;
    let blocks = split_stat_blocks(&out)?;
    if blocks.len() != 1 {
        return Err(invalid(format!(
            "upper-root stat wave produced {} blocks (want 1)",
            blocks.len()
        )));
    }
    let root = parse_stat_block(
        blocks
            .first()
            .ok_or_else(|| invalid("upper-root stat wave empty".to_string()))?,
    )?;
    if root.kind != HarvestKind::Directory {
        return Err(invalid(format!("upper dir {upper_dir:?} is not a directory")));
    }

    // The fs UUID — the incremental baseline's identity leg; a baseline
    // from another image (however it got the live path) must not consult.
    let fs_uuid = {
        let out = run_debugfs(img, &["stats -h".to_string()], work)?;
        parse_fs_uuid(&out)?
    };
    let baseline = baseline.filter(|b| b.fs_uuid == fs_uuid);

    // Frontier walk: `recs` holds one stat per discovered inode (hardlink
    // members share it); `placements` is every (ino, merged path) pair in
    // discovery order, whiteouts included.
    let mut recs: BTreeMap<u64, StatRec> = BTreeMap::new();
    let mut placements: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut dead_slots: u64 = 0;
    let mut frontier: Vec<(u64, Vec<u8>)> = vec![(root.ino, Vec::new())]; // (dir ino, rel)
    let mut ls_elapsed = Duration::ZERO;
    let mut stat_elapsed = Duration::ZERO;
    recs.insert(root.ino, root);

    while !frontier.is_empty() {
        // Wave L: list every frontier dir; each listing is followed by a
        // cheap fence stat so empty-dir listings (zero '/'-led lines) keep
        // block boundaries unambiguous.
        let mut cmds = Vec::new();
        for (ino, _rel) in &frontier {
            cmds.push(format!("ls -p -l <{ino}>"));
            cmds.push(format!("stat <{ino}>"));
        }
        let t_ls = Instant::now();
        let out = run_debugfs(img, &cmds, work)?;
        ls_elapsed += t_ls.elapsed();
        let lines: Vec<&[u8]> = out
            .split(|&b| b == b'\n')
            .map(strip_cr)
            .filter(|l| !l.is_empty())
            .collect();
        let mut pos = 0usize;
        let mut discovered: Vec<(u64, Vec<u8>)> = Vec::new();
        for (ino, rel) in &frontier {
            while let Some(line) = lines.get(pos) {
                if !line.starts_with(b"/") {
                    break;
                }
                if let Some((cino, name)) = parse_ls_line(line)? {
                    let mut crel = rel.clone();
                    crel.push(b'/');
                    crel.extend_from_slice(&name);
                    discovered.push((cino, crel));
                }
                pos += 1;
            }
            // Fence: one stat block whose first line names this dir's ino.
            let fence_first = lines
                .get(pos)
                .ok_or_else(|| invalid(format!("ls wave: missing fence stat for dir <{ino}>")))?;
            let want = format!("Inode: {ino} ");
            if !fence_first.starts_with(want.as_bytes()) {
                return Err(invalid(format!(
                    "ls wave: fence for dir <{ino}> led by {fence_first:?}"
                )));
            }
            pos += 1;
            while let Some(line) = lines.get(pos) {
                if line.starts_with(b"/") || line.starts_with(b"Inode: ") {
                    break;
                }
                pos += 1;
            }
        }
        if pos != lines.len() {
            return Err(invalid(format!(
                "ls wave: {} unparsed output lines",
                lines.len() - pos
            )));
        }

        // Wave S: stat every newly-seen inode.
        let stat_me: Vec<u64> = {
            let mut seen = BTreeSet::new();
            let mut v = Vec::new();
            for (cino, _) in &discovered {
                if !recs.contains_key(cino) && seen.insert(*cino) {
                    v.push(*cino);
                }
            }
            v
        };
        if !stat_me.is_empty() {
            let cmds: Vec<String> = stat_me.iter().map(|i| format!("stat <{i}>")).collect();
            let t_stat = Instant::now();
            let out = run_debugfs(img, &cmds, work)?;
            stat_elapsed += t_stat.elapsed();
            let blocks = split_stat_blocks(&out)?;
            if blocks.len() != stat_me.len() {
                return Err(invalid(format!(
                    "stat wave: {} blocks for {} requests",
                    blocks.len(),
                    stat_me.len()
                )));
            }
            for (want_ino, block) in stat_me.iter().zip(blocks.iter()) {
                let st = parse_stat_block(block)?;
                if st.ino != *want_ino {
                    return Err(invalid(format!(
                        "stat wave: block ino {} != requested {want_ino}",
                        st.ino
                    )));
                }
                recs.insert(*want_ino, st);
            }
        }
        // Place every discovered path; recurse into fresh dirs (a dir ino
        // placed twice means a directory loop — dir hardlinks cannot exist;
        // refuse loudly). Dead slots (unallocated inodes named by stale dir
        // entries) are skipped and counted — they are not content.
        let mut next_frontier: Vec<(u64, Vec<u8>)> = Vec::new();
        let placed_dirs: BTreeSet<u64> = placements
            .iter()
            .filter(|(i, _)| {
                recs.get(i).map(|r| r.kind == HarvestKind::Directory).unwrap_or(false)
            })
            .map(|(i, _)| *i)
            .collect();
        for (cino, crel) in discovered {
            let rec = recs
                .get(&cino)
                .ok_or_else(|| invalid(format!("ino {cino} never stat'd")))?;
            if rec.dead {
                dead_slots += 1;
                continue;
            }
            if rec.kind == HarvestKind::Directory {
                if placed_dirs.contains(&cino) {
                    return Err(invalid(format!(
                        "directory inode {cino} placed twice (fs loop?)"
                    )));
                }
                next_frontier.push((cino, crel.clone()));
            }
            placements.push((cino, crel));
        }
        frontier = next_frontier;
    }

    // Content wave: dump every regular file once per inode (plus
    // slow-symlink targets) — MINUS the baseline's unchanged files (Phase
    // 36: a key match proves the content; its hash is reused, no dump).
    // Verification: the flat output file must exist
    // with exactly the inode's i_size bytes — a per-command debugfs failure
    // that left a short or absent file fails loudly here even when the
    // batch's rc is 0 (debugfs -f does not propagate per-command errors).
    let walk_ms = t0.elapsed();
    let mut dump_elapsed = Duration::ZERO;
    let mut reused = 0u64;
    let dump_me: Vec<u64> = recs
        .values_mut()
        .filter(|r| !r.whiteout)
        .filter(|r| match r.kind {
            HarvestKind::Regular => true,
            HarvestKind::Symlink => r.linkdest.is_none(),
            _ => false,
        })
        .filter_map(|r| {
            if r.kind == HarvestKind::Regular {
                if let Some(h) = baseline.and_then(|b| b.reused_hash(r)) {
                    r.reused_hash = Some(h);
                    reused += 1;
                    return None; // unchanged: no dump
                }
            }
            Some(r.ino)
        })
        .collect();
    if !dump_me.is_empty() {
        let t_dump = Instant::now();
        let cmds: Vec<String> = dump_me
            .iter()
            .map(|i| format!("dump <{i}> {}", cdir.join(format!("{i}")).display()))
            .collect();
        let out = run_debugfs(img, &cmds, work)?;
        if !out.iter().all(|b| b.is_ascii_whitespace()) {
            return Err(invalid(format!(
                "dump wave produced output (a silent per-command failure?): {:?}",
                String::from_utf8_lossy(&out)
            )));
        }
        for ino in dump_me {
            let out = cdir.join(format!("{ino}"));
            let meta = std::fs::metadata(&out)
                .map_err(|e| invalid(format!("dumped content for ino {ino} missing: {e}")))?;
            let rec = recs
                .get_mut(&ino)
                .ok_or_else(|| invalid(format!("ino {ino} vanished mid-harvest")))?;
            if meta.len() != rec.size {
                return Err(invalid(format!(
                    "dumped content for ino {ino} is {} bytes (i_size {})",
                    meta.len(),
                    rec.size
                )));
            }
            if rec.kind == HarvestKind::Symlink && rec.linkdest.is_none() {
                // Slow symlink: the target lives in a data block — the dump
                // IS the target (the S-a spike's conversion step).
                rec.linkdest = Some(std::fs::read(&out).map_err(|e| {
                    invalid(format!("read dumped slow-link target ino {ino}: {e}"))
                })?);
            } else {
                rec.content = Some(out);
            }
        }
        dump_elapsed = t_dump.elapsed();
    }

    // Build the harvest product (+ the next baseline's key seed).
    let mut upserts = Vec::new();
    let mut whiteouts = Vec::new();
    let mut opaque = Vec::new();
    let mut seed_keys = std::collections::HashMap::new();
    for (ino, path) in &placements {
        let rec = recs
            .get(ino)
            .ok_or_else(|| invalid(format!("ino {ino} never stat'd")))?;
        if rec.whiteout {
            whiteouts.push(path.clone());
            continue;
        }
        if rec.opaque {
            opaque.push(path.clone());
        }
        seed_keys.insert(*ino, BaselineKey::of(rec));
        upserts.push(HarvestEntry {
            path: path.clone(),
            ino: *ino,
            kind: rec.kind,
            mode: rec.mode,
            uid: rec.uid,
            gid: rec.gid,
            size: rec.size,
            nlink: rec.nlink,
            mtime_sec: rec.mtime_sec,
            mtime_nsec: rec.mtime_nsec,
            xattrs: rec.xattrs.clone(),
            opaque: rec.opaque,
            redirect: rec.redirect.clone(),
            linkdest: rec.linkdest.clone(),
            content: rec.content.clone(),
            reused_hash: rec.reused_hash,
        });
    }
    Ok((
        Harvest {
            entries_walked: placements.len() as u64,
            dead_slots,
            reused,
            whiteouts,
            opaque,
            upserts,
            wall: t0.elapsed(),
            walk_ms: walk_ms.as_millis() as u64,
            dump_ms: dump_elapsed.as_millis() as u64,
            ls_ms: ls_elapsed.as_millis() as u64,
            stat_ms: stat_elapsed.as_millis() as u64,
        },
        BaselineSeed {
            keys: seed_keys,
            fs_uuid,
        },
    ))
}

// ---------------------------------------------------------------------------
// Apply: the state merge into the CAS working tree
// ---------------------------------------------------------------------------

/// Counters one harvest-apply produced (rides `CommitOutcome` to the
/// checkpoint verb's response).
#[derive(Clone, Copy, Debug, Default)]
pub struct HarvestStats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub specials: u64,
    pub whiteouts: u64,
    /// Individual base/delta paths hidden under whiteouted or opaque
    /// directories (the `rm -rf`-equivalent per-path hides), excluding the
    /// whiteout paths themselves.
    pub subtree_hides: u64,
    pub stale_erased: u64,
    /// Dead directory slots observed at parse (stale names of unallocated
    /// inodes) — never applied; accounted so a storm of them is visible.
    pub dead_slots: u64,
    /// Phase 36: regular files whose content hash was reused from the
    /// baseline (unchanged per the change key — no dump, no re-hash).
    pub reused: u64,
    pub bytes: u64,
    pub wall_ms: u64,
    /// Phase 34 tail-cost breakdown: the sparse copy of the live upper and
    /// the CAS state-merge apply (parse is `wall_ms`; the verb residual
    /// after all three is serialize+ref+finish).
    pub copy_ms: u64,
    pub apply_ms: u64,
}

/// Content hash for a harvested file, chunked exactly like the fs-arm
/// copy-up/ingest paths (whole-file blob up to CHUNK_SIZE, chunked
/// manifest past it).
fn hash_file_content(store: &ObjectStore, content: &Path, size: u64) -> io::Result<Hash> {
    let f = std::fs::File::open(content)?;
    if size <= CHUNK_SIZE as u64 {
        let mut data = vec![0u8; size as usize];
        std::os::unix::fs::FileExt::read_exact_at(&f, &mut data, 0)?;
        store.write_blob(&data).map_err(vfs::map_cas)
    } else {
        vfs::ingest_scratch_whole_file(store, &f, size)
    }
}

/// The full block-mode checkpoint merge: hide every whiteout subtree,
/// clear opaque-shadowed lower children, upsert every upper entry, then
/// reconcile stale harvest residue out of the delta. Runs with the
/// caller's control mutex held (the checkpoint's atomicity boundary),
/// against the paused-VM upper copy. Phase 36: `hashes_out` collects the
/// per-inode content hashes the merge commits (the next baseline's hash
/// half); `reused_hash` entries skip the read+re-hash entirely.
pub(crate) fn apply(
    harvest: &Harvest,
    ctx: &vfs::ScratchIngestCtx,
    wt: &WorkingTree,
    store: &ObjectStore,
    table: &InodeTable,
    hashes_out: &mut BTreeMap<u64, Hash>,
) -> io::Result<HarvestStats> {
    let t0 = Instant::now();
    let mut stats = HarvestStats {
        dead_slots: harvest.dead_slots,
        reused: harvest.reused,
        ..Default::default()
    };
    let depth = |e: &HarvestEntry| e.path.iter().filter(|&&b| b == b'/').count();

    // 0. Redirect dirs (lower-dir renames — CONFIG_OVERLAY_FS_REDIRECT_DIR):
    //    reconstruct each as the fs arm's rename_dir shape — the origin's
    //    merged subtree MOVES to the target (delta entries move; a base
    //    origin anchors agentvfs.base_prefix) — BEFORE the whiteout pass
    //    hides the origin name. Shallow-first so a rename chain (a→b then
    //    b→c in one harvest) resolves in order. An unresolvable origin
    //    fails loudly — never a silent drop of the origin's children.
    let mut redirect_prefixes: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut redirect_targets: Vec<Vec<u8>> = Vec::new();
    {
        let mut reds: Vec<&HarvestEntry> =
            harvest.upserts.iter().filter(|e| e.redirect.is_some()).collect();
        reds.sort_by(|a, b| (depth(a), &a.path).cmp(&(depth(b), &b.path)));
        for e in reds {
            let origin = resolve_redirect(&e.path, e.redirect.as_deref().expect("filtered"))?;
            let prefix = rename_subtree_in(ctx, wt, store, table, &origin, &e.path).map_err(|e2| {
                io::Error::new(
                    e2.kind(),
                    format!(
                        "redirect {:?} -> {:?}: {e2}",
                        String::from_utf8_lossy(&origin),
                        String::from_utf8_lossy(&e.path)
                    ),
                )
            })?;
            if let Some(p) = prefix {
                redirect_prefixes.insert(e.path.clone(), p);
            }
            redirect_targets.push(e.path.clone());
        }
    }

    // 1. Whiteouts: each names a merged path to hide; a dir's whiteout is
    //    the guest's `rm -rf` — hide every merged descendant individually
    //    (deepest-first), then the path itself.
    for w in &harvest.whiteouts {
        let subtree = collect_merged_subtree(ctx, wt, store, w)
            .map_err(|e| io::Error::new(e.kind(), format!("whiteout subtree {:?}: {e}", String::from_utf8_lossy(w))))?;
        for p in &subtree {
            hide_one(ctx, wt, store, table, p)
                .map_err(|e| io::Error::new(e.kind(), format!("hide {:?}: {e}", String::from_utf8_lossy(p))))?;
            stats.subtree_hides += 1;
        }
        hide_one(ctx, wt, store, table, w)
            .map_err(|e| io::Error::new(e.kind(), format!("hide {:?}: {e}", String::from_utf8_lossy(w))))?;
        stats.whiteouts += 1;
    }

    // 2. Opaque dirs with no accompanying whiteout (bare recreate over a
    //    lower dir): every lower-provided child under D is shadowed. Hide
    //    the merged subtree (not D itself); the current upper children
    //    re-land as upserts in step 3.
    let whiteout_set: BTreeSet<&[u8]> = harvest.whiteouts.iter().map(|p| p.as_slice()).collect();
    for d in &harvest.opaque {
        if whiteout_set.contains(d.as_slice()) {
            continue; // recreate-after-delete: the whiteout already cleared it
        }
        if redirect_targets.iter().any(|t| t.as_slice() == d.as_slice()) {
            continue; // a redirect target's content came from its origin
        }
        let subtree = collect_merged_subtree(ctx, wt, store, d)?;
        for p in &subtree {
            hide_one(ctx, wt, store, table, p)?;
            stats.subtree_hides += 1;
        }
    }

    // 3. Hardlink group pre-pass: the group id derives from the
    //    BYTE-SORTED-FIRST member's path regardless of depth ordering, and
    //    the content is hashed once per group (members share the inode).
    //    (ino -> (group id, content hash)).
    let mut group_ids: BTreeMap<u64, (Hash, Hash)> = BTreeMap::new();
    {
        let mut groups: BTreeMap<u64, Vec<&HarvestEntry>> = BTreeMap::new();
        for e in &harvest.upserts {
            if e.kind == HarvestKind::Regular && e.nlink > 1 {
                groups.entry(e.ino).or_default().push(e);
            }
        }
        for (ino, members) in &groups {
            let first = members
                .iter()
                .min_by(|a, b| a.path.cmp(&b.path))
                .ok_or_else(|| invalid(format!("empty hardlink group for ino {ino}")))?;
            // Phase 36: an unchanged group leader reuses the baseline hash —
            // no content re-read, no re-hash.
            let h = match first.reused_hash {
                Some(h) => h,
                None => {
                    let content = first
                        .content
                        .as_ref()
                        .ok_or_else(|| invalid(format!("no dumped content for {:?}", first.path)))?;
                    hash_file_content(store, content, first.size)?
                }
            };
            let id = vfs::collision_free_id_in(
                table,
                crate::attrs::derive_inode_id(&h, &first.path),
                &first.path,
                &|s| crate::attrs::derive_inode_id_salted(&h, &first.path, s),
            );
            group_ids.insert(*ino, (id, h));
            hashes_out.insert(*ino, h);
            stats.files += 1;
            stats.bytes += first.size;
        }
    }

    // 4. Upserts: dirs by ascending depth, then non-dirs (stable byte-path
    //    tiebreak).
    let mut ups: Vec<&HarvestEntry> = harvest.upserts.iter().collect();
    ups.sort_by(|a, b| (depth(a), &a.path).cmp(&(depth(b), &b.path)));
    let opaque_set: BTreeSet<&[u8]> = harvest.opaque.iter().map(|p| p.as_slice()).collect();
    for e in ups {
        upsert_one(
            e,
            opaque_set.contains(e.path.as_slice()),
            redirect_prefixes.get(&e.path).map(|p| p.as_slice()),
            ctx,
            wt,
            store,
            table,
            &group_ids,
            &mut stats,
            hashes_out,
        )
        .map_err(|e2| {
            io::Error::new(
                e2.kind(),
                format!("upsert {:?}: {e2}", String::from_utf8_lossy(&e.path)),
            )
        })?;
    }

    // 5. Reconcile: block mode writes the delta ONLY from harvests, so a
    //    non-Deleted delta entry absent from this harvest's upsert set is
    //    stale upper residue (upper-internal deletes leave no whiteout).
    //    Whiteout-covered paths are already hidden; a base-shadowing stale
    //    entry is an overlay-semantics impossibility — loud, never erased.
    //    Subtrees moved in by phase-0 redirects are this harvest's own
    //    product (not residue) and stay.
    let wanted: BTreeSet<&[u8]> = harvest.upserts.iter().map(|e| e.path.as_slice()).collect();
    let mut stale: Vec<Vec<u8>> = Vec::new();
    wt.for_each_delta(&mut |p, e| {
        if e.kind != EntryKind::Deleted && !wanted.contains(p) {
            let moved_in = redirect_targets.iter().any(|t| {
                p.len() > t.len() && p.starts_with(t.as_slice()) && p.get(t.len()) == Some(&b'/')
            });
            if !moved_in {
                stale.push(p.to_vec());
            }
        }
    });
    for p in stale {
        if wt.base_contains(&p) || vfs::rafs_ino_at_sb(&ctx.sb, &p).is_ok() {
            return Err(invalid(format!(
                "stale delta entry shadows live base content at {:?} — \
                 overlayfs semantics say the guest cannot delete it without \
                 a whiteout; refusing to fabricate a delete",
                String::from_utf8_lossy(&p)
            )));
        }
        wt.remove(&p);
        stats.stale_erased += 1;
    }

    stats.wall_ms = t0.elapsed().as_millis() as u64;
    Ok(stats)
}

/// `hide_path` ported off-`AgentVfs`: tombstone when base- or RAFS-visible,
/// erase when delta-only (WorkingTree::remove's own hygiene), then keep the
/// whiteout chain-complete (unlink's ensure_ancestors rule).
fn hide_one(
    ctx: &vfs::ScratchIngestCtx,
    wt: &WorkingTree,
    store: &ObjectStore,
    table: &InodeTable,
    path: &[u8],
) -> io::Result<()> {
    if let Some(e) = wt.lookup_raw(path) {
        if e.kind == EntryKind::Deleted {
            return Ok(()); // already hidden
        }
    }
    if wt.base_contains(path)
        || vfs::rafs_ino_at_sb(&ctx.sb, &rafs_side_of(wt, store, path)).is_ok()
    {
        wt.upsert(path, vfs::tombstone_entry());
        vfs::ensure_ancestors_in(ctx, wt, store, table, path)?;
    } else {
        wt.remove(path);
    }
    Ok(())
}

/// Every merged descendant path of `dir` (deepest-first on return), from
/// the CAS layer plus the RAFS base walk. Deleted CAS entries and their
/// subtrees are already hidden and are skipped.
fn collect_merged_subtree(
    ctx: &vfs::ScratchIngestCtx,
    wt: &WorkingTree,
    store: &ObjectStore,
    dir: &[u8],
) -> io::Result<Vec<Vec<u8>>> {
    let mut out: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut stack: Vec<Vec<u8>> = vec![dir.to_vec()];
    while let Some(d) = stack.pop() {
        // path -> is_dir (either layer's say-so)
        let mut kids: BTreeMap<Vec<u8>, bool> = BTreeMap::new();
        wt.for_each_child_including_deleted(&d, &mut |p, e| {
            if e.kind == EntryKind::Deleted {
                return; // already hidden; its CAS subtree is unreachable
            }
            kids.insert(p.to_vec(), e.kind == EntryKind::Tree);
        });
        // The RAFS children of the dir's base location (same walk shape as
        // AgentVfs::merged_children): type-check via get_inode first —
        // get_extended_inode on a non-dir inode errors. The base location
        // follows the deepest ancestor's base-prefix anchor (a whiteout
        // under a redirect-reconstructed dir must hide the ORIGIN side).
        if let Ok(ino) = vfs::rafs_ino_at_sb(&ctx.sb, &rafs_side_of(wt, store, &d)) {
            let plain = ctx.sb.get_inode(ino, false).map_err(vfs::map_rafs_err)?;
            if plain.is_dir() {
                let inode = ctx
                    .sb
                    .get_extended_inode(ino, false)
                    .map_err(vfs::map_rafs_err)?;
                let mut rafs_kids: Vec<(Vec<u8>, bool)> = Vec::new();
                let mut handler = |child: Option<std::sync::Arc<dyn RafsInode>>,
                                  name: std::ffi::OsString,
                                  _nid: u64,
                                  _offset: u64|
                 -> io::Result<RafsInodeWalkAction> {
                    let nb = name.as_os_str().as_bytes();
                    if nb != b"." && nb != b".." {
                        let is_dir = child
                            .as_ref()
                            .map(|i| i.get_attr().mode & libc::S_IFMT == libc::S_IFDIR)
                            .unwrap_or(false);
                        rafs_kids.push((nb.to_vec(), is_dir));
                    }
                    Ok(RafsInodeWalkAction::Continue)
                };
                inode.walk_children_inodes(0, &mut handler)?;
                for (name, is_dir) in rafs_kids {
                    let mut p = d.clone();
                    if p.as_slice() != b"/" {
                        p.push(b'/');
                    }
                    p.extend_from_slice(&name);
                    kids.entry(p)
                        .and_modify(|kd| *kd = *kd || is_dir)
                        .or_insert(is_dir);
                }
            }
        }
        for (k, is_dir) in kids {
            if out.insert(k.clone()) && is_dir {
                stack.push(k);
            }
        }
    }
    let mut out: Vec<Vec<u8>> = out.into_iter().collect();
    // Deepest-first: longer paths first (children are strictly longer than
    // their parents); byte order as tiebreak for determinism.
    out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| b.cmp(a)));
    Ok(out)
}

/// Resolve a redirect xattr value to the merged-view-absolute origin path.
/// Kernel forms (6.17.13-dax, verified on the p27 residue): the bare old
/// name for a same-parent rename (parent-relative); an absolute path
/// otherwise. Parent-relative with '.'/'..' is normalized lexically.
fn resolve_redirect(target: &[u8], value: &[u8]) -> io::Result<Vec<u8>> {
    if value.starts_with(b"/") {
        return Ok(value.to_vec());
    }
    let mut stack: Vec<&[u8]> = target
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .collect();
    stack.pop(); // the target's own name — the value is parent-relative
    for comp in value.split(|&b| b == b'/') {
        match comp {
            b"" | b"." => {}
            b".." => {
                if stack.pop().is_none() {
                    return Err(invalid(format!(
                        "redirect {value:?} escapes the root at {target:?}"
                    )));
                }
            }
            c => stack.push(c),
        }
    }
    let mut out = b"/".to_vec();
    for (i, c) in stack.iter().enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(c);
    }
    Ok(out)
}

/// The base-side candidate path of `p`: the deepest ancestor (incl. itself)
/// delta Tree carrying a base-prefix anchor maps the remainder; identity
/// otherwise (mirrors rename_dir's rafs_side closure).
fn rafs_side_of(wt: &WorkingTree, store: &ObjectStore, p: &[u8]) -> Vec<u8> {
    let mut anc: Vec<u8> = p.to_vec();
    loop {
        if let Some(e) = wt.lookup_raw(&anc) {
            if e.kind == EntryKind::Tree {
                if let Some(h) = e.attrs {
                    if let Ok(block) = crate::attrs::read_attrs_block(store, &h) {
                        if let Some(bp) = vfs::attrs_base_prefix(&block) {
                            let mut out = bp;
                            if let Some(rest) = p.get(anc.len()..) {
                                out.extend_from_slice(rest); // leading '/' carried
                            }
                            return out;
                        }
                    }
                }
            }
        }
        if anc.len() <= 1 {
            break;
        }
        let cut = anc.iter().rposition(|&b| b == b'/').unwrap_or(0);
        anc.truncate(cut);
    }
    p.to_vec()
}

/// The harvest's port of AgentVfs::rename_dir's working-tree core (the
/// block arm keeps no FUSE nodes coherent — the RO control plane re-resolves
/// — so the node management is dropped): move the origin's delta subtree to
/// the target, re-materialize moved whiteouts where the (deepest-anchor-
/// mapped) base still has the namesake, and ensure the anchor Tree entry at
/// the target with the base-prefix mapping when the origin is base-backed.
/// Returns the anchored prefix when base-backed. Loud when the origin is
/// not a live dir (an unresolvable rename chain) — never a silent drop.
fn rename_subtree_in(
    ctx: &vfs::ScratchIngestCtx,
    wt: &WorkingTree,
    store: &ObjectStore,
    table: &InodeTable,
    from: &[u8],
    to: &[u8],
) -> io::Result<Option<Vec<u8>>> {
    let delta_live = matches!(wt.lookup_raw(from), Some(e) if e.kind == EntryKind::Tree);
    let from_base = rafs_side_of(wt, store, from);
    let base_dir = match vfs::rafs_ino_at_sb(&ctx.sb, &from_base) {
        Ok(ino) => ctx
            .sb
            .get_inode(ino, false)
            .map_err(vfs::map_rafs_err)?
            .is_dir(),
        Err(_) => false,
    };
    if !delta_live && !base_dir {
        return Err(invalid(format!(
            "redirect origin {:?} is not a live dir (unresolvable rename chain)",
            String::from_utf8_lossy(from)
        )));
    }
    let base_prefix = if base_dir { Some(from_base) } else { None };

    // Collect whiteouts + nested base-prefix anchors under `from` BEFORE the
    // move (rename_dir's hygiene: a moved whiteout matters only where the
    // base actually has the namesake; the WorkingTree's own rename hygiene
    // knows only the CAS base map, not the RAFS image).
    let mut whiteouts: Vec<Vec<u8>> = Vec::new();
    let mut prefixes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    wt.for_each_including_deleted(&mut |p, e| {
        let under = p.len() > from.len()
            && p.starts_with(from)
            && p.get(from.len()) == Some(&b'/');
        if e.kind == EntryKind::Deleted && under {
            whiteouts.push(p.to_vec());
        } else if e.kind == EntryKind::Tree && (under || p == from) {
            if let Some(h) = e.attrs {
                if let Ok(block) = crate::attrs::read_attrs_block(store, &h) {
                    if let Some(bp) = vfs::attrs_base_prefix(&block) {
                        prefixes.push((p.to_vec(), bp));
                    }
                }
            }
        }
    });
    if let Some(bp) = &base_prefix {
        prefixes.push((from.to_vec(), bp.clone()));
    }
    // Longest path first, so the deepest anchor wins.
    prefixes.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    let rafs_side = |p: &[u8]| -> Vec<u8> {
        for (q, bp) in &prefixes {
            let at_or_under = p == q.as_slice()
                || (p.len() > q.len() && p.starts_with(q.as_slice()) && p.get(q.len()) == Some(&b'/'));
            if at_or_under {
                let mut out = bp.clone();
                if let Some(rest) = p.get(q.len()..) {
                    out.extend_from_slice(rest);
                }
                return out;
            }
        }
        p.to_vec()
    };
    wt.rename_dir(from, to);
    for p in &whiteouts {
        let mut np = to.to_vec();
        if let Some(rest) = p.get(from.len()..) {
            np.extend_from_slice(rest); // leading '/' included
        }
        if vfs::rafs_ino_at_sb(&ctx.sb, &rafs_side(p)).is_ok() {
            wt.upsert(&np, vfs::tombstone_entry());
        }
    }

    // The anchor entry at `to`: rename onto an existing (kernel-emptied)
    // dir hides the target's own entry first (rename_dir's dst handling,
    // minus nodes); then a moved delta Tree gains the prefix when the
    // origin was ALSO base-backed (its own children keep resolving at the
    // origin's base location); a pure-base origin gets a fresh anchor built
    // from the base dir's attrs (rename_dir's image-built fallback), with
    // the inode id minted at `to` (its creation path).
    let target_live = matches!(wt.lookup_raw(to), Some(e) if e.kind != EntryKind::Deleted)
        || vfs::rafs_ino_at_sb(&ctx.sb, &rafs_side_of(wt, store, to)).is_ok();
    if target_live {
        hide_one(ctx, wt, store, table, to)?;
    }
    let moved = wt.lookup_raw(to).filter(|e| e.kind == EntryKind::Tree);
    match moved {
        Some(e) => {
            if let Some(bp) = &base_prefix {
                let mut block = e
                    .attrs
                    .map(|h| crate::attrs::read_attrs_block(store, &h))
                    .transpose()
                    .map_err(vfs::map_cas)?
                    .unwrap_or_else(vfs::empty_attrs);
                if vfs::attrs_base_prefix(&block).is_none() {
                    vfs::set_reserved(&mut block, vfs::XATTR_BASE_PREFIX, bp);
                    let attrs = vfs::write_attrs_opt_in(store, &block)?;
                    wt.upsert(to, WtEntry { attrs, ..e });
                }
            }
        }
        None => {
            let bp = base_prefix
                .as_ref()
                .ok_or_else(|| invalid("pure-base redirect origin without a prefix".to_string()))?;
            let ino = vfs::rafs_ino_at_sb(&ctx.sb, bp).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("anchor origin {:?}: {e}", String::from_utf8_lossy(bp)),
                )
            })?;
            let attr = ctx
                .sb
                .get_inode(ino, false)
                .map_err(vfs::map_rafs_err)?
                .get_attr();
            let mut block = vfs::empty_attrs();
            vfs::set_reserved(&mut block, vfs::XATTR_BASE_PREFIX, bp);
            block.inode_id = Some(vfs::collision_free_id_in(
                table,
                crate::attrs::derive_dir_inode_id(to),
                to,
                &|s| crate::attrs::derive_dir_inode_id_salted(to, s),
            ));
            let attrs = vfs::write_attrs_opt_in(store, &block)?;
            wt.upsert(
                to,
                WtEntry {
                    kind: EntryKind::Tree,
                    hash: ZERO_HASH,
                    mode: attr.mode,
                    uid: attr.uid,
                    gid: attr.gid,
                    attrs,
                },
            );
        }
    }
    vfs::ensure_ancestors_in(ctx, wt, store, table, to)?;
    Ok(base_prefix)
}

/// Mint one WorkingTree entry from a harvested upper entry, on the fs-arm
/// op templates (mknod/mkdir/symlink/create entry shapes, chunked content
/// past CHUNK_SIZE, link-group id sharing).
#[allow(clippy::too_many_arguments)] // the apply threads every merge input
fn upsert_one(
    e: &HarvestEntry,
    opaque: bool,
    base_prefix: Option<&[u8]>,
    ctx: &vfs::ScratchIngestCtx,
    wt: &WorkingTree,
    store: &ObjectStore,
    table: &InodeTable,
    group_ids: &BTreeMap<u64, (Hash, Hash)>,
    stats: &mut HarvestStats,
    hashes_out: &mut BTreeMap<u64, Hash>,
) -> io::Result<()> {
    let path = &e.path;
    let sfmt = e.kind.sfmt();
    let mut block = vfs::empty_attrs();
    for (n, v) in &e.xattrs {
        block.xattrs.push((n.clone(), v.clone()));
    }
    vfs::set_attrs_mtime(&mut block, e.mtime_sec, e.mtime_nsec);
    if opaque {
        vfs::set_reserved(&mut block, vfs::XATTR_OPAQUE, b"");
    }
    // A redirect target re-anchors its origin's base prefix (phase 0's
    // anchor; this block is rebuilt wholesale here). A previously anchored
    // dir KEEPS its prefix across later upserts — a bare chmod on a renamed
    // dir must not orphan its base side.
    let carried_prefix = match base_prefix {
        Some(p) => Some(p.to_vec()),
        None if e.kind == HarvestKind::Directory => wt
            .lookup_raw(path)
            .filter(|e0| e0.kind == EntryKind::Tree)
            .and_then(|e0| e0.attrs)
            .and_then(|h| crate::attrs::read_attrs_block(store, &h).ok())
            .and_then(|b| vfs::attrs_base_prefix(&b)),
        None => None,
    };
    if let Some(p) = &carried_prefix {
        vfs::set_reserved(&mut block, vfs::XATTR_BASE_PREFIX, p);
    }

    let is_group_member = e.kind == HarvestKind::Regular && e.nlink > 1;
    let (kind, hash) = match e.kind {
        HarvestKind::Regular => {
            if let Some((_, h)) = group_ids.get(&e.ino) {
                // Group member: the pre-pass wrote the content once.
                (EntryKind::Blob, *h)
            } else {
                // Phase 36: an unchanged file reuses the baseline hash — no
                // content re-read, no re-hash.
                let h = match e.reused_hash {
                    Some(h) => h,
                    None => {
                        let content = e
                            .content
                            .as_ref()
                            .ok_or_else(|| invalid(format!("no dumped content for {:?}", e.path)))?;
                        hash_file_content(store, content, e.size)?
                    }
                };
                hashes_out.insert(e.ino, h);
                stats.files += 1;
                stats.bytes += e.size;
                (EntryKind::Blob, h)
            }
        }
        HarvestKind::Directory => {
            stats.dirs += 1;
            (EntryKind::Tree, ZERO_HASH)
        }
        HarvestKind::Symlink => {
            let target = e
                .linkdest
                .as_ref()
                .ok_or_else(|| invalid(format!("no link target for {:?}", e.path)))?;
            let h = store.write_blob(target).map_err(vfs::map_cas)?;
            stats.symlinks += 1;
            (EntryKind::Symlink, h)
        }
        HarvestKind::Device(maj, min, _) => {
            block.device = Some((maj, min));
            stats.specials += 1;
            (EntryKind::Device, ZERO_HASH)
        }
        HarvestKind::Fifo => {
            stats.specials += 1;
            (EntryKind::Fifo, ZERO_HASH)
        }
        HarvestKind::Socket => {
            stats.specials += 1;
            (EntryKind::Socket, ZERO_HASH)
        }
    };

    // Identity: the fs-arm derivations per kind, with live-collision
    // probing; hardlink members share the pre-pass-minted group id.
    //
    // REUSE-FIRST RULE: a path with a live same-kind delta/base entry keeps
    // its existing inode id (create-over-occupant semantics — a guest edit
    // must not change st_ino across checkpoints). Only Deleted-or-absent
    // paths mint fresh. Deviation from a literal FUSE-op replay (recorded
    // in the Phase 24 spec, §6 cell 1 amendment): fresh mints derive from
    // the FINAL harvested content, while the fs arm's create/copy-up mint
    // from the empty blob / copy-up-time content — guest-invisible within a
    // lineage (ids persist through committed trees and forks), so the Phase
    // 26 oracle compares roots with inode ids normalized.
    let existing_id = match wt.lookup_raw(path) {
        Some(e0) if e0.kind != EntryKind::Deleted && e0.kind == kind => {
            crate::attrs::read_inode_id(store, &e0).map_err(vfs::map_cas)?
        }
        _ => None,
    };
    let id = if let Some(id) = existing_id {
        id
    } else if is_group_member {
        group_ids
            .get(&e.ino)
            .map(|(id, _)| *id)
            .ok_or_else(|| invalid(format!("no group id minted for ino {}", e.ino)))?
    } else {
        match kind {
            EntryKind::Tree => vfs::collision_free_id_in(
                table,
                crate::attrs::derive_dir_inode_id(path),
                path,
                &|s| crate::attrs::derive_dir_inode_id_salted(path, s),
            ),
            EntryKind::Blob | EntryKind::Symlink => vfs::collision_free_id_in(
                table,
                crate::attrs::derive_inode_id(&hash, path),
                path,
                &|s| crate::attrs::derive_inode_id_salted(&hash, path, s),
            ),
            _ => vfs::collision_free_id_in(
                table,
                crate::attrs::derive_special_inode_id(sfmt, path),
                path,
                &|s| crate::attrs::derive_special_inode_id_salted(sfmt, path, s),
            ),
        }
    };
    block.inode_id = Some(id);
    if is_group_member {
        vfs::set_reserved(&mut block, crate::attrs::XATTR_SHARED, b"");
    }
    let attrs = vfs::write_attrs_opt_in(store, &block)?;
    wt.upsert(
        path,
        WtEntry {
            kind,
            hash,
            mode: sfmt | e.mode,
            uid: e.uid,
            gid: e.gid,
            attrs,
        },
    );
    // Mirrors unlink/create: every entry (and, via step 1, every
    // tombstone) stays reachable from the root at commit time.
    vfs::ensure_ancestors_in(ctx, wt, store, table, path)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests: parse-level harvest fidelity on fixture uppers (mke2fs -d staging +
// debugfs -w fixups — the only unprivileged way to plant whiteouts/xattrs).
// Apply-level and cross-arm parity live in tests/block.rs (public API).
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn have_tools() -> bool {
        ["debugfs", "mke2fs"].iter().all(|t| {
            Command::new(t)
                .arg("-V")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
    }

    /// An ext4 image: staging dir via `mke2fs -d`, then a debugfs -w
    /// cmdfile (whiteouts/xattrs/ns pins). Staging root = image root.
    fn mkimage(staging: &Path, dbg: &[String]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tmp");
        let img = tmp.path().join("u.img");
        std::fs::File::create(&img)
            .expect("create img")
            .set_len(64 << 20)
            .expect("set_len");
        let out = Command::new("mke2fs")
            .args(["-q", "-t", "ext4", "-F", "-d"])
            .arg(staging)
            .arg(&img)
            .output()
            .expect("run mke2fs");
        assert!(
            out.status.success(),
            "mke2fs: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if !dbg.is_empty() {
            let cf = tmp.path().join("fix.cmds");
            std::fs::write(&cf, dbg.join("\n") + "\n").expect("write cmdfile");
            let out = Command::new("debugfs")
                .arg("-w")
                .arg("-f")
                .arg(&cf)
                .arg(&img)
                .output()
                .expect("run debugfs");
            assert!(
                out.status.success(),
                "debugfs fix: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        (tmp, img)
    }

    fn pin_mtime_ns(path: &Path, sec: i64, nsec: i64) {
        let times = [
            libc::timespec { tv_sec: sec, tv_nsec: nsec },
            libc::timespec { tv_sec: sec, tv_nsec: nsec },
        ];
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).expect("cstring");
        unsafe {
            libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
        }
    }

    /// The full parse battery: file (mode/uid/gid pins, ns mtime, text +
    /// binary xattrs), nested dirs, symlink, hardlink pair, fifo, spaced
    /// name, whiteout, opaque dir.
    #[test]
    fn parse_battery_fidelity() {
        if !have_tools() {
            eprintln!("skip: no debugfs/mke2fs");
            return;
        }
        let stmp = tempfile::tempdir().expect("tmp");
        let s = stmp.path();
        std::fs::create_dir_all(s.join("upper/dir/sub")).expect("mkdirs");
        std::fs::write(s.join("upper/file.txt"), b"file content\n").expect("write");
        std::fs::write(s.join("upper/dir/sub/nested.txt"), b"nested\n").expect("write");
        std::fs::write(s.join("upper/hl-a"), b"shared\n").expect("write");
        std::fs::hard_link(s.join("upper/hl-a"), s.join("upper/hl-b")).expect("hardlink");
        std::os::unix::fs::symlink("file.txt", s.join("upper/link")).expect("symlink");
        std::fs::write(s.join("upper/spaced name.txt"), b"spaces\n").expect("write");
        let fifo = std::ffi::CString::new(s.join("upper/fifo0").as_os_str().as_encoded_bytes())
            .expect("cstring");
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0, "mkfifo");
        pin_mtime_ns(&s.join("upper/file.txt"), 1700000000, 123456789);
        pin_mtime_ns(&s.join("upper/link"), 1700000011, 987654321);

        let (_tmp, img) = mkimage(
            s,
            &[
                // mke2fs -d drops ns mtimes — restore the pins exactly.
                "sif /upper/file.txt i_mtime_extra 493827156".to_string(), // 123456789 << 2
                "sif /upper/link i_mtime_extra 3950617284".to_string(),   // 987654321 << 2
                "sif /upper/file.txt i_mode 0100640".to_string(),
                "sif /upper/file.txt i_uid 1234".to_string(),
                "sif /upper/file.txt i_gid 5678".to_string(),
                "ea_set /upper/file.txt user.text \"hello\"".to_string(),
                "ea_set /upper/file.txt user.bin \\x00\\xff\\x01".to_string(),
                // The whiteout: char 0:0, bare-name form after cd.
                "cd /upper".to_string(),
                "mknod gone.txt c 0 0".to_string(),
                "cd /".to_string(),
                "ea_set /upper/dir trusted.overlay.opaque \"y\"".to_string(),
            ],
        );
        let work = tempfile::tempdir().expect("work");
        let (h, _seed) = parse_upper(&img, "/upper", work.path(), None).expect("parse_upper");

        let by_path: BTreeMap<&[u8], &HarvestEntry> = h
            .upserts
            .iter()
            .map(|e| (e.path.as_slice(), e))
            .collect();
        assert_eq!(h.whiteouts, vec![b"/gone.txt".to_vec()]);
        assert_eq!(h.opaque, vec![b"/dir".to_vec()]);
        let f = by_path.get(b"/file.txt".as_slice()).expect("file.txt");
        assert_eq!(f.kind, HarvestKind::Regular);
        assert_eq!(f.mode, 0o640);
        assert_eq!((f.uid, f.gid), (1234, 5678));
        assert_eq!((f.mtime_sec, f.mtime_nsec), (1700000000, 123456789));
        let xset: BTreeSet<_> = f.xattrs.iter().cloned().collect();
        let want: BTreeSet<_> = vec![
            (b"user.bin".to_vec(), vec![0x00, 0xff, 0x01]),
            (b"user.text".to_vec(), b"hello".to_vec()),
        ]
        .into_iter()
        .collect();
        assert_eq!(xset, want);
        let content = std::fs::read(f.content.as_ref().expect("content file")).expect("read");
        assert_eq!(content, b"file content\n");
        let (a, b) = (
            by_path.get(b"/hl-a".as_slice()).expect("hl-a"),
            by_path.get(b"/hl-b".as_slice()).expect("hl-b"),
        );
        assert_eq!(a.ino, b.ino);
        assert_eq!(a.nlink, 2);
        let l = by_path.get(b"/link".as_slice()).expect("link");
        assert_eq!(l.kind, HarvestKind::Symlink);
        assert_eq!(l.linkdest.as_deref(), Some(b"file.txt".as_slice()));
        assert_eq!((l.mtime_sec, l.mtime_nsec), (1700000011, 987654321));
        assert_eq!(
            by_path.get(b"/fifo0".as_slice()).expect("fifo0").kind,
            HarvestKind::Fifo
        );
        assert!(by_path.contains_key(b"/spaced name.txt".as_slice()));
        assert!(by_path.contains_key(b"/dir/sub".as_slice()));
        assert!(by_path.contains_key(b"/dir/sub/nested.txt".as_slice()));
    }

    /// CONFIG_OVERLAY_FS_REDIRECT_DIR (the 6.17.13-dax kernel) admits
    /// lower-dir renames, which plant trusted.overlay.redirect in the upper
    /// (the bare old name for a same-parent rename — the on-kernel form,
    /// verified on the p27 residue). The parse captures it for apply's
    /// CAS-rename reconstruction.
    #[test]
    fn parse_redirect_xattr_captured() {
        if !have_tools() {
            eprintln!("skip: no debugfs/mke2fs");
            return;
        }
        let stmp = tempfile::tempdir().expect("tmp");
        let s = stmp.path();
        std::fs::create_dir_all(s.join("upper/renamed")).expect("mkdirs");
        std::fs::write(s.join("upper/renamed/child.txt"), b"kept\n").expect("write");
        let (_tmp, img) = mkimage(
            s,
            &["ea_set /upper/renamed trusted.overlay.redirect \"orig\"".to_string()],
        );
        let work = tempfile::tempdir().expect("work");
        let (h, _seed) = parse_upper(&img, "/upper", work.path(), None).expect("parse_upper");
        let e = h.upserts.first().expect("one upsert");
        assert_eq!(e.path, b"/renamed".to_vec());
        assert_eq!(e.redirect.as_deref(), Some(b"orig".as_slice()));
        assert_eq!(h.upserts.len(), 2); // the dir + its child
    }

    /// A malformed redirect (empty value) is a loud parse failure, never a
    /// guess.
    #[test]
    fn parse_redirect_xattr_malformed_fails() {
        if !have_tools() {
            eprintln!("skip: no debugfs/mke2fs");
            return;
        }
        let stmp = tempfile::tempdir().expect("tmp");
        let s = stmp.path();
        std::fs::create_dir_all(s.join("upper/renamed")).expect("mkdirs");
        let (_tmp, img) = mkimage(
            s,
            &["ea_set /upper/renamed trusted.overlay.redirect \"\"".to_string()],
        );
        let work = tempfile::tempdir().expect("work");
        let r = parse_upper(&img, "/upper", work.path(), None).map(|(h, _)| h);
        assert!(r.is_err(), "an empty redirect must fail loudly");
        // debugfs prints a zero-length value with no ` = ` separator — the
        // failure fires at the xattr-line parse (loud either way).
        let msg = format!("{}", r.err().expect("checked is_err"));
        assert!(msg.contains("separator missing"), "unexpected error: {msg}");
    }

    /// Redirect value resolution: the kernel's same-parent bare-name form,
    /// the absolute form, and lexical '.'/'..' normalization.
    #[test]
    fn resolve_redirect_forms() {
        assert_eq!(
            resolve_redirect(b"/etc/alternatives.rdp", b"alternatives").expect("bare name"),
            b"/etc/alternatives".to_vec()
        );
        assert_eq!(
            resolve_redirect(b"/a/b/c", b"/x/y").expect("absolute"),
            b"/x/y".to_vec()
        );
        assert_eq!(
            resolve_redirect(b"/a/b/c", b"../d").expect("dotdot"),
            b"/a/d".to_vec()
        );
        assert!(resolve_redirect(b"/a", b"../../x").is_err(), "root escape");
    }

    /// A slow symlink (target > 60 bytes, block-stored) harvests its target
    /// through the dump conversion (the gate24 run-3 pytest-dev find).
    #[test]
    fn parse_slow_symlink() {
        if !have_tools() {
            eprintln!("skip: no debugfs/mke2fs");
            return;
        }
        let stmp = tempfile::tempdir().expect("tmp");
        let s = stmp.path();
        std::fs::create_dir_all(s.join("upper")).expect("mkdir");
        let long_target = "/opt/miniconda3/envs/testbed/lib/python3.11/site-packages/some/very/deep/target.py";
        assert!(long_target.len() > 60);
        std::os::unix::fs::symlink(long_target, s.join("upper/slow-link")).expect("symlink");
        let (_tmp, img) = mkimage(s, &[]);
        let work = tempfile::tempdir().expect("work");
        let (h, _seed) = parse_upper(&img, "/upper", work.path(), None).expect("parse_upper");
        let e = h.upserts.first().expect("one upsert");
        assert_eq!(e.kind, HarvestKind::Symlink);
        assert_eq!(
            e.linkdest.as_deref().map(|v| &v[..]),
            Some(long_target.as_bytes()),
            "slow-symlink target via the dump conversion"
        );
    }

    /// Production layout: the image holds /upper and /work; the workdir's
    /// residue (S-a's killed-guest whiteout staging) is never walked.
    #[test]
    fn parse_workdir_never_walked() {
        if !have_tools() {
            eprintln!("skip: no debugfs/mke2fs");
            return;
        }
        let stmp = tempfile::tempdir().expect("tmp");
        let s = stmp.path();
        std::fs::create_dir_all(s.join("upper")).expect("mkdir upper");
        std::fs::create_dir_all(s.join("work/work")).expect("mkdir work");
        std::fs::write(s.join("upper/a.txt"), b"a\n").expect("write");
        std::fs::write(s.join("work/work/residue"), b"r\n").expect("write");
        let (_tmp, img) = mkimage(s, &[]);
        let work = tempfile::tempdir().expect("work");
        let (h, _seed) = parse_upper(&img, "/upper", work.path(), None).expect("parse_upper");
        assert_eq!(h.upserts.len(), 1);
        assert_eq!(
            h.upserts.first().expect("one upsert").path,
            b"/a.txt".to_vec()
        );
    }

    /// A dead directory slot (a stale name pointing at an unallocated
    /// inode — the ext4 churn shape that gate24's run-2 c2 hit) is skipped,
    /// counted, and never reaches the tree. Fixture: `clri` frees the inode
    /// WITHOUT clearing the dir slot — exactly the shape.
    #[test]
    fn parse_dead_slot_skipped() {
        if !have_tools() {
            eprintln!("skip: no debugfs/mke2fs");
            return;
        }
        let stmp = tempfile::tempdir().expect("tmp");
        let s = stmp.path();
        std::fs::create_dir_all(s.join("upper/d")).expect("mkdir");
        std::fs::write(s.join("upper/d/live.txt"), b"live\n").expect("write");
        std::fs::write(s.join("upper/d/dead.txt"), b"dead\n").expect("write");
        // free dead.txt's inode without clearing its slot (clri), then kill
        // the slot's link (rm) — order matters: rm the NAME but keep the
        // slot's stale content shape by clearing the inode first.
        let (_tmp, img) = mkimage(s, &[]);
        // find dead.txt's ino, then clri it (the slot still names it)
        let out = Command::new("debugfs")
            .arg("-R")
            .arg("stat /upper/d/dead.txt")
            .arg(&img)
            .output()
            .expect("stat");
        let text = String::from_utf8_lossy(&out.stdout);
        let ino: u64 = text
            .split_whitespace()
            .nth(1)
            .and_then(|t| t.parse().ok())
            .expect("dead.txt ino");
        let out = Command::new("debugfs")
            .arg("-w")
            .arg("-R")
            .arg(format!("clri <{ino}>"))
            .arg(&img)
            .output()
            .expect("clri");
        assert!(
            out.status.success(),
            "clri: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let work = tempfile::tempdir().expect("work");
        let (h, _seed) = parse_upper(&img, "/upper", work.path(), None).expect("parse_upper");
        assert_eq!(h.dead_slots, 1, "one dead slot skipped: {h:?}");
        let names: Vec<&[u8]> = h.upserts.iter().map(|e| e.path.as_slice()).collect();
        assert!(names.contains(&b"/d".as_slice()));
        assert!(names.contains(&b"/d/live.txt".as_slice()));
        assert!(
            !names.contains(&b"/d/dead.txt".as_slice()),
            "the dead slot must not be harvested: {names:?}"
        );
    }

    /// Loud failure, never fabrication: a garbage image and a missing upper
    /// dir both error.
    #[test]
    fn parse_loud_failures() {
        if !have_tools() {
            eprintln!("skip: no debugfs/mke2fs");
            return;
        }
        let tmp = tempfile::tempdir().expect("tmp");
        let junk = tmp.path().join("junk.img");
        std::fs::write(&junk, b"not an ext4 image at all").expect("write junk");
        let work = tmp.path().join("w1");
        assert!(parse_upper(&junk, "/upper", &work, None).map(|(h, _)| h).is_err());

        let stmp = tempfile::tempdir().expect("tmp");
        std::fs::create_dir_all(stmp.path().join("other")).expect("mkdir");
        let (_t2, img) = mkimage(stmp.path(), &[]);
        let work2 = tmp.path().join("w2");
        let e = parse_upper(&img, "/upper", &work2, None).map(|(h, _)| h).expect_err("missing upper must fail");
        assert!(format!("{e}").contains("agentvfs harvest"), "error: {e}");
    }

    /// Phase 36 measurement probe (not a gate): HARVEST_TIME_IMG=<upper.img>
    /// runs the real harvest on a captured upper and prints the walk/dump
    /// split. `cargo test -p agentvfs harvest_time_probe -- --nocapture`.
    #[test]
    fn harvest_time_probe() {
        let Ok(img) = std::env::var("HARVEST_TIME_IMG") else {
            eprintln!("skip: HARVEST_TIME_IMG unset");
            return;
        };
        let work = tempfile::tempdir().expect("work");
        let (h, _seed) = parse_upper(std::path::Path::new(&img), "/upper", work.path(), None)
            .expect("parse_upper");
        let files = h
            .upserts
            .iter()
            .filter(|e| e.kind == HarvestKind::Regular)
            .count();
        let bytes: u64 = h
            .upserts
            .iter()
            .filter(|e| e.kind == HarvestKind::Regular)
            .map(|e| e.size)
            .sum();
        eprintln!(
            "HARVEST_TIME entries={} files={} bytes={} walk_ms={} (ls={} stat={}) dump_ms={} wall_ms={}",
            h.entries_walked,
            files,
            bytes,
            h.walk_ms,
            h.ls_ms,
            h.stat_ms,
            h.dump_ms,
            h.wall.as_millis()
        );
    }
}
