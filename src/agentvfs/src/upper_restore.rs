//! Phase 28 block-hybrid: file-granular restore for the block arm — the
//! inverse harvest. Writes `path` as committed at an old root (read through
//! a pinned read-only CAS view, `AgentVfs::new_view`) into an OFFLINE upper
//! image, so a generation boundary can carry single-file restores without a
//! full rollback.
//!
//! COHERENCE CONTRACT: the upper image must be offline — never attached to
//! a VM whose page cache may hold the path's blocks (a paused-but-warm VM
//! would serve stale blocks on resume). Valid boundaries: pre-boot mints,
//! the fresh upper copy at the adapter's rollback/fork rebind, a powered-
//! off VM. An offline upper from a KILLED/paused VM may still carry
//! `needs_recovery`: debugfs does NOT replay jbd2, so the restore replays
//! the journal (e2fsck -fy) before its write pass — a later kernel mount
//! would otherwise replay the stale journal OVER the edits (rm/write
//! reallocating a journaled inode is exactly the clobber shape; the p30
//! lesson).
//!
//! Scope: regular files and symlinks (the agent-edit surface). A directory
//! target fails loudly (a dir restore is a subtree restore — unfunded).
//! Missing ancestors materialize as dirs with the view's attrs (copy-up of
//! the chain; a whiteouted ancestor re-materializes as an OPAQUE dir — the
//! recreate-over-delete shape the harvest already parses). A whiteout at
//! the path is removed (the file comes back); an existing file/symlink is
//! replaced. The batch rides one `debugfs -w -f` cmdfile (the harvest's
//! measured 46k cmd/s shape).

#![deny(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::ffi::CString;
use std::io;
use std::path::Path;

use fuse_backend_rs::api::filesystem::{Context, FileSystem, ZeroCopyWriter};

use crate::inode_table::ROOT_ID;
use crate::vfs::AgentVfs;

/// One restore's accounting.
#[derive(Clone, Debug, serde::Serialize)]
pub struct RestoreReport {
    pub path: String,
    pub kind: &'static str, // "file" | "symlink"
    pub bytes: u64,
    /// Ancestor dirs materialized under /upper.
    pub dirs_minted: u64,
    /// The path's whiteout was removed (a deleted file came back).
    pub whiteout_removed: bool,
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("agentvfs restore: {msg}"))
}

/// The minimal VecWriter (the builder's read loop shape).
#[derive(Default)]
struct VecWriter(Vec<u8>);

impl io::Write for VecWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ZeroCopyWriter for VecWriter {
    fn available_bytes(&self) -> usize {
        usize::MAX
    }
    fn write_from(
        &mut self,
        f: &mut dyn fuse_backend_rs::file_traits::FileReadWriteVolatile,
        count: usize,
        off: u64,
    ) -> io::Result<usize> {
        let start = self.0.len();
        self.0.resize(start + count, 0);
        // SAFETY: the FileVolatileSlice borrows the Vec tail for the
        // duration of the read only; read_exact_at_volatile fills it or
        // errors.
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                self.0.get_mut(start..start + count).unwrap_or(&mut []),
            )
        };
        f.read_exact_at_volatile(slice, off)?;
        Ok(count)
    }
}

/// The view-side metadata the restore re-stamps into the image.
struct Source {
    kind: &'static str,
    mode: u32, // permission bits only
    uid: u32,
    gid: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    content: Option<Vec<u8>>,  // regular file content
    linkdest: Option<Vec<u8>>, // symlink target
}

/// Read `path`'s full state from the pinned view. Regular files and
/// symlinks only — anything else (incl. dirs) is a loud refusal.
fn read_source(view: &AgentVfs, path: &[u8]) -> io::Result<Source> {
    if path.first() != Some(&b'/') || path.len() < 2 || path.contains(&0) {
        return Err(invalid(format!(
            "bad path {:?} (absolute, no NUL)",
            String::from_utf8_lossy(path)
        )));
    }
    let ctx = Context::default();
    let mut ino = ROOT_ID;
    for comp in path.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
        let c = CString::new(comp)
            .map_err(|_| invalid("path component with NUL".to_string()))?;
        let e = view.lookup(&ctx, ino, &c)?;
        ino = e.inode;
    }
    let attr = view.getattr(&ctx, ino, None)?.0;
    let ty = attr.st_mode & libc::S_IFMT;
    let xattrs = read_xattrs(view, &ctx, ino)?;
    let mut src = Source {
        kind: "",
        mode: attr.st_mode & 0o7777,
        uid: attr.st_uid,
        gid: attr.st_gid,
        mtime_sec: attr.st_mtime,
        mtime_nsec: attr.st_mtime_nsec as u32,
        xattrs,
        content: None,
        linkdest: None,
    };
    if ty == libc::S_IFREG {
        src.kind = "file";
        let (h, _, _) = view.open(&ctx, ino, libc::O_RDONLY as u32, 0)?;
        let h = h.ok_or_else(|| io::Error::other("file handle"))?;
        let mut out = Vec::new();
        loop {
            let mut w = VecWriter::default();
            let n = view.read(&ctx, ino, h, &mut w, 1 << 20, out.len() as u64, None, 0)?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(w.0.get(..n).unwrap_or(&[]));
            if n < (1 << 20) {
                break;
            }
        }
        view.release(&ctx, ino, 0, h, false, false, None)?;
        src.content = Some(out);
    } else if ty == libc::S_IFLNK {
        src.kind = "symlink";
        src.linkdest = Some(view.readlink(&ctx, ino)?);
    } else {
        return Err(invalid(format!(
            "{} is a {} — files and symlinks only (a dir restore is a \
             subtree restore, unfunded)",
            String::from_utf8_lossy(path),
            match ty {
                libc::S_IFDIR => "directory",
                libc::S_IFIFO => "fifo",
                libc::S_IFSOCK => "socket",
                libc::S_IFCHR => "char device",
                libc::S_IFBLK => "block device",
                _ => "special",
            }
        )));
    }
    view.forget(&ctx, ino, 1);
    Ok(src)
}

/// The view's guest-visible xattrs (the serve path already filters the
/// reserved agentvfs.* names). Any read failure is loud — a restore that
/// silently dropped an xattr would be a subtle wrong-content bug.
fn read_xattrs(
    view: &AgentVfs,
    ctx: &Context,
    ino: u64,
) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    use fuse_backend_rs::api::filesystem::{GetxattrReply, ListxattrReply};
    // Two-phase: size=0 yields the count; the sized re-query yields bytes.
    // Some backends answer names directly at size 0 — take them.
    let names = match view.listxattr(ctx, ino, 0)? {
        ListxattrReply::Count(0) => return Ok(Vec::new()),
        ListxattrReply::Count(n) => match view.listxattr(ctx, ino, n)? {
            ListxattrReply::Names(n) => n,
            ListxattrReply::Count(_) => {
                return Err(io::Error::other("listxattr sized query returned count"));
            }
        },
        ListxattrReply::Names(n) => n,
    };
    let mut out = Vec::new();
    for name in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let cname = CString::new(name)
            .map_err(|_| invalid("xattr name with NUL".to_string()))?;
        let size = match view.getxattr(ctx, ino, &cname, 0)? {
            GetxattrReply::Count(n) => n,
            GetxattrReply::Value(d) => d.len() as u32,
        };
        let data = match view.getxattr(ctx, ino, &cname, size)? {
            GetxattrReply::Value(d) => d,
            GetxattrReply::Count(_) => {
                return Err(io::Error::other("getxattr sized query returned count"));
            }
        };
        out.push((name.to_vec(), data));
    }
    Ok(out)
}

/// The upper-side state of one path: absent / whiteout / file / link / dir.
#[derive(PartialEq, Clone, Copy, Debug)]
enum UpperState {
    Absent,
    Whiteout,
    File,
    Link,
    Dir,
    Other,
}

/// `debugfs -R "stat <p>"` — one call per path (restore paths are few; the
/// batch cost is in the write pass). debugfs exits 0 on lookup errors, so
/// the state comes from the OUTPUT text.
fn upper_state(img: &Path, p: &str) -> io::Result<UpperState> {
    let out = std::process::Command::new("debugfs")
        .arg("-R")
        .arg(format!("stat \"{p}\""))
        .arg(img)
        .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    if text.contains("File not found") || err.contains("File not found") {
        return Ok(UpperState::Absent);
    }
    if !text.contains("Inode:") {
        return Err(invalid(format!(
            "stat {p:?} on {} unparsable: {text} {err}",
            img.display()
        )));
    }
    if text.contains("Type: character special") {
        // The whiteout check: char 0:0 (the harvest's own shape). debugfs
        // prints "(New-style) Device major/minor number: 00:00 (hex 00:00)".
        if text.contains("Device major/minor number: 00:00") {
            return Ok(UpperState::Whiteout);
        }
        return Ok(UpperState::Other);
    }
    Ok(if text.contains("Type: regular") {
        UpperState::File
    } else if text.contains("Type: symlink") {
        UpperState::Link
    } else if text.contains("Type: directory") {
        UpperState::Dir
    } else {
        UpperState::Other
    })
}

fn q(p: &str) -> String {
    format!("\"{p}\"")
}

/// Journal replay before any write pass (the module-docs contract): an
/// offline upper from a killed/paused VM carries `needs_recovery`; debugfs
/// edits the raw fs without replaying jbd2, so a later kernel mount would
/// replay the stale journal OVER the restore's edits. e2fsck -fy commits
/// the journal first; rc 0 (clean) and 1 (errors corrected — the replay
/// itself counts) are both success, anything louder is a failed restore.
fn replay_journal(img: &Path) -> io::Result<()> {
    let out = std::process::Command::new("e2fsck")
        .arg("-fy")
        .arg(img)
        .output()?;
    match out.status.code() {
        Some(0) | Some(1) => Ok(()),
        other => Err(invalid(format!(
            "e2fsck -fy {} rc={other:?}: {}{}",
            img.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))),
    }
}

/// An ancestor dir to materialize under /upper, with the view's attrs.
struct Anc {
    path: String,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
}

fn sif_cmds(p: &str, src: &Source) -> Vec<String> {
    // debugfs sif time fields do NOT parse bare epoch integers (they become
    // garbage) — i_mtime takes "@<sec>", and i_mtime_extra round-trips only
    // in hex (probe-verified 2026-08-17, debugfs 1.47).
    vec![
        format!("sif {} i_uid {}", q(p), src.uid),
        format!("sif {} i_gid {}", q(p), src.gid),
        format!("sif {} i_mtime @{}", q(p), src.mtime_sec),
        format!("sif {} i_mtime_extra 0x{:x}", q(p), src.mtime_nsec << 2),
    ]
    .into_iter()
    .chain(if src.kind == "file" {
        vec![format!("sif {} i_mode 0{:o}", q(p), libc::S_IFREG | src.mode)]
    } else {
        vec![]
    })
    .collect()
}

fn ea_cmds(p: &str, src: &Source) -> io::Result<Vec<String>> {
    let mut v = Vec::new();
    for (n, val) in &src.xattrs {
        let name = String::from_utf8_lossy(n);
        let printable = val
            .iter()
            .all(|&b| (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\');
        let value = if printable {
            format!("\"{}\"", String::from_utf8_lossy(val))
        } else {
            let mut s = String::new();
            for b in val {
                s.push_str(&format!("\\x{b:02x}"));
            }
            s
        };
        if name.contains('"') {
            return Err(invalid(format!("xattr name with '\"' at {p}")));
        }
        v.push(format!("ea_set {} {name} {value}", q(p)));
    }
    Ok(v)
}

/// Restore `path` as committed at the view's root into the offline upper
/// image `upper_img` (which carries the overlay's /upper). See the module
/// docs for the coherence contract and scope.
pub(crate) fn restore_path(
    view: &AgentVfs,
    path: &[u8],
    upper_img: &Path,
) -> io::Result<RestoreReport> {
    let src = read_source(view, path)?;
    let p = String::from_utf8_lossy(path).to_string();
    if p.contains('"') {
        return Err(invalid(format!("path with '\"' cannot restore: {p:?}")));
    }
    let upath = format!("/upper{p}");
    let work = upper_img
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join(".restore-work");
    std::fs::create_dir_all(&work)?;

    // The offline upper may carry an un-replayed journal (killed VM):
    // commit it BEFORE any read/write of the image (see replay_journal).
    replay_journal(upper_img)?;

    // Current upper state at the path + the ancestor chain.
    let state = upper_state(upper_img, &upath)?;
    if state == UpperState::Dir || state == UpperState::Other {
        return Err(invalid(format!(
            "{p} is a {state:?} in the upper — refusing to replace it"
        )));
    }
    let whiteout_removed = state == UpperState::Whiteout;

    // Ancestors: materialize missing ones from the view's attrs; a
    // whiteouted ancestor comes back as an OPAQUE dir (the recreate-over-
    // delete shape — the lower namesake must NOT merge back in).
    let mut cmds: Vec<String> = Vec::new();
    let mut dirs_minted = 0u64;
    let comps: Vec<&[u8]> = path.split(|&b| b == b'/').filter(|c| !c.is_empty()).collect();
    // Ancestor view attrs, walked once from the root.
    let ctx = Context::default();
    let mut ino = ROOT_ID;
    let mut anc: Vec<Anc> = Vec::new();
    let mut ap = String::from("/upper");
    for comp in comps.iter().take(comps.len().saturating_sub(1)) {
        let c = CString::new(*comp).map_err(|_| invalid("ancestor NUL".to_string()))?;
        let e = view.lookup(&ctx, ino, &c)?;
        ino = e.inode;
        ap.push('/');
        ap.push_str(&String::from_utf8_lossy(comp));
        anc.push(Anc {
            path: ap.clone(),
            mode: e.attr.st_mode & 0o7777,
            uid: e.attr.st_uid,
            gid: e.attr.st_gid,
            mtime_sec: e.attr.st_mtime,
            mtime_nsec: e.attr.st_mtime_nsec as u32,
        });
    }
    for a in &anc {
        let ap = &a.path;
        match upper_state(upper_img, ap)? {
            s @ (UpperState::Absent | UpperState::Whiteout) => {
                if s == UpperState::Whiteout {
                    cmds.push(format!("rm {}", q(ap))); // clear the whiteout first
                }
                cmds.push(format!("mkdir {}", q(ap)));
                cmds.push(format!("sif {} i_mode 0{:o}", q(ap), libc::S_IFDIR | a.mode));
                cmds.push(format!("sif {} i_uid {}", q(ap), a.uid));
                cmds.push(format!("sif {} i_gid {}", q(ap), a.gid));
                // "@<sec>" + hex extra — sif's bare-integer parse is garbage
                cmds.push(format!("sif {} i_mtime @{}", q(ap), a.mtime_sec));
                cmds.push(format!("sif {} i_mtime_extra 0x{:x}", q(ap), a.mtime_nsec << 2));
                dirs_minted += 1;
            }
            UpperState::Dir => {}
            _ => return Err(invalid(format!("ancestor {ap} is a non-dir in the upper"))),
        }
    }

    // The path itself: remove whatever is there (whiteout/file/link), then
    // recreate + re-stamp + xattrs.
    if state != UpperState::Absent {
        cmds.push(format!("rm {}", q(&upath)));
    }
    match src.kind {
        "file" => {
            let content = src
                .content
                .as_ref()
                .ok_or_else(|| invalid("file without content".to_string()))?;
            let host = work.join("content");
            std::fs::write(&host, content)?;
            cmds.push(format!("write {} {}", host.display(), q(&upath)));
        }
        "symlink" => {
            let target = src
                .linkdest
                .as_ref()
                .ok_or_else(|| invalid("symlink without target".to_string()))?;
            let t = String::from_utf8_lossy(target).to_string();
            // debugfs `symlink <path> <target>` (probe-verified 2026-08-17:
            // `ln -s` is NOT accepted; symlink takes quoted args like the
            // rest).
            if t.contains('"') {
                return Err(invalid(format!("symlink target with '\"' at {p}")));
            }
            cmds.push(format!("symlink {} {}", q(&upath), q(&t)));
        }
        other => return Err(invalid(format!("unexpected kind {other}"))),
    }
    cmds.extend(sif_cmds(&upath, &src));
    cmds.extend(ea_cmds(&upath, &src)?);

    let cmdfile = work.join("restore.cmds");
    std::fs::write(&cmdfile, cmds.join("\n") + "\n")?;
    let out = std::process::Command::new("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&cmdfile)
        .arg(upper_img)
        .output()?;
    // debugfs reports command-level errors (Usage, lookup misses) on
    // stdout/stderr WITHOUT failing the exit code — a restore that silently
    // skipped an op is a wrong-content bug. Loud on any of them.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let allow = |l: &str| {
        l.is_empty()
            || l.starts_with("debugfs:")
            || l.starts_with("Allocated inode:")
            || l.starts_with("debugfs 1.")
    };
    let noisy = stdout.lines().any(|l| !allow(l)) || stderr.lines().any(|l| !allow(l));
    if !out.status.success() || noisy {
        return Err(invalid(format!(
            "debugfs restore pass rc={:?}: {stdout}{stderr}",
            out.status.code()
        )));
    }
    let _ = std::fs::remove_dir_all(&work);
    Ok(RestoreReport {
        path: p,
        kind: src.kind,
        bytes: src.content.as_ref().map(|c| c.len() as u64).unwrap_or(0),
        dirs_minted,
        whiteout_removed,
    })
}
