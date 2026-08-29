//! p72 A1 host-side probe: does FOPEN_NOFLUSH from a fuse-backend-rs
//! server actually suppress the guest's close-time FLUSH? Mounts a
//! one-file RO filesystem over /dev/fuse in the nydusd serving shape
//! (Vfs + Server, sync_io), then opens/reads/closes the file N times
//! in-process and prints how many FLUSH requests the kernel sent.
//!
//!   cargo run -p agentvfs --example noflush_probe -- <mountpoint>
//!   AGENTVFS_NOFLUSH_RO=1 cargo run -p agentvfs --example noflush_probe -- <mountpoint>
//!
//! Expected when the mechanism engages: flushed == 0 with the knob armed,
//! flushed == iters without it.

use std::ffi::CStr;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use fuse_backend_rs::abi::fuse_abi::{stat64, OpenOptions};
use fuse_backend_rs::api::filesystem::{
    Context, Entry, FileSystem, FsOptions, ZeroCopyWriter,
};
use fuse_backend_rs::api::{server::Server, BackendFileSystem, Vfs, VfsOptions};
use fuse_backend_rs::transport::{FuseChannel, FuseSession};

impl BackendFileSystem for ProbeFs {
    fn mount(&self) -> io::Result<(Entry, u64)> {
        Ok((
            Entry {
                inode: 1,
                generation: 1,
                attr: file_attr(1),
                attr_flags: 0,
                attr_timeout: Duration::from_secs(1),
                entry_timeout: Duration::from_secs(1),
            },
            FILE_INO,
        ))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

const ITERS: u32 = 1000;
const FILE_INO: u64 = 2;
static OPENS: AtomicU64 = AtomicU64::new(0);
static FLUSHES: AtomicU64 = AtomicU64::new(0);
static DIR_OPENS: AtomicU64 = AtomicU64::new(0);

fn file_attr(ino: u64) -> stat64 {
    let mut st: stat64 = unsafe { std::mem::zeroed() };
    st.st_ino = ino;
    st.st_nlink = 1;
    if ino == 1 {
        st.st_mode = libc::S_IFDIR | 0o755;
    } else {
        st.st_mode = libc::S_IFREG | 0o444;
        st.st_size = 1;
    }
    st
}

struct ProbeFs {
    noflush: bool,
}

impl FileSystem for ProbeFs {
    type Inode = u64;
    type Handle = u64;

    fn init(&self, _capable: FsOptions) -> io::Result<FsOptions> {
        Ok(FsOptions::ASYNC_READ)
    }

    fn lookup(&self, _ctx: &Context, parent: u64, name: &CStr) -> io::Result<Entry> {
        if parent != 1 || name.to_bytes() != b"f" {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        Ok(Entry {
            inode: FILE_INO,
            generation: 1,
            attr: file_attr(FILE_INO),
            attr_flags: 0,
            attr_timeout: Duration::from_secs(1),
            entry_timeout: Duration::from_secs(1),
        })
    }

    fn getattr(
        &self,
        _ctx: &Context,
        inode: u64,
        _handle: Option<u64>,
    ) -> io::Result<(stat64, Duration)> {
        if inode != 1 && inode != FILE_INO {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        Ok((file_attr(inode), Duration::from_secs(1)))
    }

    fn open(
        &self,
        _ctx: &Context,
        inode: u64,
        flags: u32,
        _fuse_flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions, Option<u32>)> {
        if inode != FILE_INO {
            return Err(io::Error::from_raw_os_error(libc::EISDIR));
        }
        if flags as i32 & libc::O_ACCMODE != libc::O_RDONLY {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        OPENS.fetch_add(1, Ordering::Relaxed);
        let opts = if self.noflush {
            OpenOptions::NOFLUSH
        } else {
            OpenOptions::empty()
        };
        Ok((Some(1), opts, None))
    }

    fn read(
        &self,
        _ctx: &Context,
        _inode: u64,
        _handle: u64,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        _flags: u32,
    ) -> io::Result<usize> {
        if offset > 0 || size == 0 {
            return Ok(0);
        }
        w.write_all(b"x")?;
        Ok(1)
    }

    fn flush(&self, _ctx: &Context, _inode: u64, _handle: u64, _lock_owner: u64) -> io::Result<()> {
        FLUSHES.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn release(
        &self,
        _ctx: &Context,
        _inode: u64,
        _flags: u32,
        _handle: u64,
        _flush: bool,
        _flock_release: bool,
        _lock_owner: Option<u64>,
    ) -> io::Result<()> {
        Ok(())
    }

    fn opendir(
        &self,
        _ctx: &Context,
        _inode: u64,
        _flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions)> {
        DIR_OPENS.fetch_add(1, Ordering::Relaxed);
        Ok((Some(1), OpenOptions::empty()))
    }

    fn readdir(
        &self,
        _ctx: &Context,
        _inode: u64,
        _handle: u64,
        _size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(fuse_backend_rs::api::filesystem::DirEntry) -> io::Result<usize>,
    ) -> io::Result<()> {
        let entries: [(u64, u32, &[u8]); 3] = [
            (1, libc::DT_DIR as u32, b"."),
            (1, libc::DT_DIR as u32, b".."),
            (FILE_INO, libc::DT_REG as u32, b"f"),
        ];
        for (idx, (ino, ty, name)) in entries.iter().enumerate().skip(offset as usize) {
            let r = add_entry(fuse_backend_rs::api::filesystem::DirEntry {
                ino: *ino,
                offset: (idx + 1) as u64,
                type_: *ty,
                name,
            })?;
            if r == 0 {
                break;
            }
        }
        Ok(())
    }

    fn releasedir(&self, _ctx: &Context, _inode: u64, _flags: u32, _handle: u64) -> io::Result<()> {
        Ok(())
    }
}

fn main() {
    let mnt = std::env::args().nth(1).expect("usage: noflush_probe <mountpoint>");
    let noflush = std::env::var("AGENTVFS_NOFLUSH_RO").as_deref() == Ok("1");
    let noopendir = std::env::var("AGENTVFS_NOOPENDIR").as_deref() == Ok("1");

    let vfs = Vfs::new(VfsOptions {
        no_open: false,
        no_opendir: noopendir,
        ..Default::default()
    });
    vfs.mount(Box::new(ProbeFs { noflush }), "/").unwrap();
    let server = Arc::new(Server::new(Arc::new(vfs)));

    let mut session = FuseSession::new(Path::new(&mnt), "noflush_probe", "", false).unwrap();
    session.set_allow_other(false);
    session.mount().unwrap();
    let mut ch = session.new_channel().unwrap();
    let srv = server.clone();
    let worker = std::thread::spawn(move || loop {
        match ch.get_request() {
            Ok(Some((reader, writer))) => {
                if srv.handle_message(reader, writer.into(), None, None).is_err() {
                    break;
                }
            }
            _ => break,
        }
    });

    // Let the mount settle, then the workload: open+read+close x ITERS.
    std::thread::sleep(Duration::from_millis(300));
    let f = Path::new(&mnt).join("f");
    let mut ok = 0u32;
    for _ in 0..ITERS {
        match std::fs::read(&f) {
            Ok(b) if b == b"x" => ok += 1,
            other => {
                eprintln!("workload read failed: {other:?}");
                break;
            }
        }
    }

    println!(
        "noflush={} opens={} reads_ok={} flushed={}",
        noflush,
        OPENS.load(Ordering::Relaxed),
        ok,
        FLUSHES.load(Ordering::Relaxed)
    );

    // Phase 2: no_opendir probe — 100 listdir calls; the kernel sends one
    // OPENDIR per listdir unless the negotiation suppressed it.
    let mut ls_ok = 0u32;
    for _ in 0..100 {
        match std::fs::read_dir(&mnt) {
            Ok(rd) => {
                if rd.count() == 1 {
                    ls_ok += 1; // "." and ".." filtered by the VFS; only "f"
                }
            }
            Err(e) => {
                eprintln!("read_dir failed: {e}");
                break;
            }
        }
    }
    println!(
        "noopendir={} listdir_ok={} kernel_opendirs={}",
        noopendir,
        ls_ok,
        DIR_OPENS.load(Ordering::Relaxed)
    );
    let _ = session.umount();
    let _ = worker.join();
}
