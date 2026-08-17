//! store_materialize — p24 S-c spike: write the merged committed view
//! (RAFS base + CAS layer) to a staging dir through the crate's own read
//! path (the daemon's serve path minus the kernel transport — what the
//! Phase 25 async image builder will ride). No mount, no privileges.
//!
//!   store_materialize <config.json> <bootstrap.rafs> <dest-dir>
//!
//! Prints: MATERIALIZE_OK files=N dirs=N symlinks=N bytes=B wall_ms=T

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use agentvfs::inode_table::ROOT_ID;
use agentvfs::vfs::{AgentVfs, AgentVfsConfigDoc};
use fuse_backend_rs::api::filesystem::{
    Context, DirEntry, FileSystem, ZeroCopyWriter,
};
use nydus_api::ConfigV2;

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
        // SAFETY: the FileVolatileSlice borrows the Vec tail for the duration
        // of the read only; read_exact_at_volatile fills it or errors.
        let slice = unsafe {
            fuse_backend_rs::file_buf::FileVolatileSlice::from_mut_slice(
                &mut self.0[start..start + count],
            )
        };
        f.read_exact_at_volatile(slice, off)?;
        Ok(count)
    }
}

fn ctx() -> Context {
    Context::default()
}

fn cstr(s: &[u8]) -> CString {
    CString::new(s).unwrap()
}

struct Stats {
    files: u64,
    dirs: u64,
    symlinks: u64,
    bytes: u64,
}

fn set_mtime(path: &Path, sec: i64, nsec: i64) {
    let times = [
        libc::timespec { tv_sec: sec, tv_nsec: nsec },
        libc::timespec { tv_sec: sec, tv_nsec: nsec },
    ];
    let c = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
    }
}

fn walk(fs: &AgentVfs, ino: u64, dest: &Path, st: &mut Stats) -> io::Result<()> {
    let c = ctx();
    let (h, _) = fs.opendir(&c, ino, 0)?;
    let h = h.expect("dir handle");
    let mut entries = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut batch = Vec::new();
        fs.readdir(&c, ino, h, 0, offset, &mut |de: DirEntry| {
            batch.push((de.name.to_vec(), de.ino, de.type_));
            Ok(1)
        })?;
        if batch.is_empty() {
            break;
        }
        offset += batch.len() as u64;
        entries.extend(batch);
    }
    fs.releasedir(&c, ino, 0, h)?;
    entries.sort();

    for (name, _child_ino, ty) in entries {
        if name == b"." || name == b".." {
            continue;
        }
        let child_dest = dest.join(String::from_utf8_lossy(&name).as_ref());
        let e = fs.lookup(&c, ino, &cstr(&name))?;
        let ty = ty as i32;
        if ty == libc::DT_DIR as i32 {
                std::fs::create_dir(&child_dest)?;
                let mode = (e.attr.st_mode & 0o7777) as u32;
                std::fs::set_permissions(
                    &child_dest,
                    std::os::unix::fs::PermissionsExt::from_mode(mode),
                )?;
                st.dirs += 1;
                walk(fs, e.inode, &child_dest, st)?;
        } else if ty == libc::DT_LNK as i32 {
                let target = fs.readlink(&c, e.inode)?;
                // SAFETY: readlink returns the raw target bytes; OsString on
                // Unix is exactly a byte string.
                std::os::unix::fs::symlink(
                    PathBuf::from(unsafe {
                        std::ffi::OsString::from_encoded_bytes_unchecked(target)
                    }),
                    &child_dest,
                )?;
                set_mtime(&child_dest, e.attr.st_mtime, e.attr.st_mtime_nsec);
                st.symlinks += 1;
        } else if ty == libc::DT_REG as i32 {
                let (h, _, _) = fs.open(&c, e.inode, libc::O_RDONLY as u32, 0)?;
                let h = h.expect("file handle");
                let mut out = Vec::new();
                loop {
                    let mut w = VecWriter::default();
                    let n = fs.read(&c, e.inode, h, &mut w, 1 << 20, out.len() as u64, None, 0)?;
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&w.0[..n]);
                    if n < (1 << 20) {
                        break;
                    }
                }
                fs.release(&c, e.inode, 0, h, false, false, None)?;
                std::fs::write(&child_dest, &out)?;
                let mode = (e.attr.st_mode & 0o7777) as u32;
                std::fs::set_permissions(
                    &child_dest,
                    std::os::unix::fs::PermissionsExt::from_mode(mode),
                )?;
                set_mtime(&child_dest, e.attr.st_mtime, e.attr.st_mtime_nsec);
                st.bytes += out.len() as u64;
                st.files += 1;
        } else {
            eprintln!("skipping non-file entry {} (type {})", child_dest.display(), ty);
        }
        if e.inode != ROOT_ID {
            fs.forget(&c, e.inode, 1);
        }
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: store_materialize <config.json> <bootstrap> <dest-dir>");
        std::process::exit(2);
    }
    let json = std::fs::read_to_string(&args[1]).expect("read config");
    let doc: AgentVfsConfigDoc = serde_json::from_str(&json).expect("agentvfs doc parse");
    let cfg: ConfigV2 = serde_json::from_str(&json).expect("ConfigV2 parse");
    let bootstrap = PathBuf::from(&args[2]);
    let dest = PathBuf::from(&args[3]);
    std::fs::create_dir_all(&dest).expect("mkdir dest");

    let t0 = Instant::now();
    let fs = AgentVfs::new(&doc.agentvfs, Arc::new(cfg), &bootstrap).expect("AgentVfs::new");
    let mut st = Stats { files: 0, dirs: 0, symlinks: 0, bytes: 0 };
    walk(&fs, ROOT_ID, &dest, &mut st).expect("walk");
    println!(
        "MATERIALIZE_OK files={} dirs={} symlinks={} bytes={} wall_ms={}",
        st.files,
        st.dirs,
        st.symlinks,
        st.bytes,
        t0.elapsed().as_millis()
    );
}
