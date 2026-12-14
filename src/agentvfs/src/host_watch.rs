//! inotify-backed dirty set for a host workspace directory.
//!
//! One inotify watch per directory below the root. The watcher thread turns
//! every event into a dirty vpath and bumps a generation counter; a harvest
//! takes the dirty set, lstats exactly those paths, and trusts the recorded
//! fingerprints for the rest. Any anomaly — a failed init, a watch that
//! cannot be added, a queue overflow — raises needs_full, which sends the
//! next harvest down the full-walk path.
//!
//! The contract an incremental scan relies on: every path it lstats is
//! lstat'd AFTER its parent directory's watch is in place, so any later
//! change produces an event and the generation moves. A harvest that sees
//! the generation move between its scan and its apply revalidates
//! everything, exactly as a full scan does.
//!
//! Opt-in (AGENTVFS_HARVEST_WATCH=1): a missed event would silently drop a
//! directory change, so the full walk stays the default.

use std::collections::{BTreeSet, HashMap};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::sync::{Arc, Mutex};

const MASK: u32 = libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_CLOSE_WRITE
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

#[derive(Default)]
struct Inner {
    dirty: BTreeSet<Vec<u8>>,
    generation: u64,
    needs_full: bool,
    by_wd: HashMap<i32, Vec<u8>>,
    by_vpath: HashMap<Vec<u8>, i32>,
}

impl Inner {
    fn note(&mut self, vpath: Vec<u8>) {
        self.dirty.insert(vpath);
        self.generation += 1;
    }
}

/// The watcher: an inotify fd, a wake fd, the shared state and the thread
/// that drains the kernel queue.
pub(crate) struct DirtyWatch {
    fd: RawFd,
    wake: RawFd,
    inner: Arc<Mutex<Inner>>,
    read_lock: Arc<Mutex<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DirtyWatch {
    /// Start watching the root. None when inotify is unavailable or the
    /// root itself cannot be watched: the caller then always takes the
    /// full-walk path.
    pub(crate) fn start(root: &Path) -> Option<Arc<DirtyWatch>> {
        // SAFETY: plain syscalls with checked return values; both fds are
        // owned by the returned value and closed in Drop.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let wake = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if wake < 0 {
            unsafe { libc::close(fd) };
            return None;
        }
        let inner = Arc::new(Mutex::new(Inner::default()));
        let read_lock = Arc::new(Mutex::new(()));
        let mut watch = DirtyWatch {
            fd,
            wake,
            inner: Arc::clone(&inner),
            read_lock: Arc::clone(&read_lock),
            thread: None,
        };
        if !watch.add_watch(b"/", root) {
            return None;
        }
        let thread = std::thread::Builder::new()
            .name("agentvfs-host-watch".to_string())
            .spawn(move || run(fd, wake, inner, read_lock))
            .ok()?;
        watch.thread = Some(thread);
        // The root is watched but nothing below it is: the first harvest
        // must walk everything, which is also what records the fingerprints
        // the incremental path later trusts.
        watch.request_full();
        Some(Arc::new(watch))
    }

    fn add_watch(&self, vpath: &[u8], host: &Path) -> bool {
        let Ok(c) = CString::new(host.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: a valid NUL-terminated path and a mask of inotify bits.
        let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), MASK) };
        let mut inner = self.inner.lock().expect("watch state");
        if wd < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENOENT) {
                // The directory is gone: the scan must see that.
                inner.note(vpath.to_vec());
            } else {
                inner.needs_full = true;
                inner.generation += 1;
            }
            return false;
        }
        // A re-add on the same inode returns the same wd.
        inner.by_wd.insert(wd, vpath.to_vec());
        inner.by_vpath.insert(vpath.to_vec(), wd);
        true
    }

    /// Whether the vpath already carries a watch.
    pub(crate) fn has_watch(&self, vpath: &[u8]) -> bool {
        self.inner
            .lock()
            .expect("watch state")
            .by_vpath
            .contains_key(vpath)
    }

    /// Watch the directory unless it already is. A failure is recorded in
    /// the state: a vanished directory becomes dirty, anything else raises
    /// needs_full.
    pub(crate) fn watch_dir(&self, vpath: &[u8], host: &Path) -> bool {
        if self.has_watch(vpath) {
            return true;
        }
        self.add_watch(vpath, host)
    }

    /// Drop the watches at and below the vpath (a directory the scan found
    /// gone).
    pub(crate) fn unwatch_prefix(&self, vpath: &[u8]) {
        let mut prefix = vpath.to_vec();
        prefix.push(b'/');
        let mut inner = self.inner.lock().expect("watch state");
        let victims: Vec<(Vec<u8>, i32)> = inner
            .by_vpath
            .iter()
            .filter(|(path, _)| path.as_slice() == vpath || path.starts_with(&prefix))
            .map(|(path, wd)| (path.clone(), *wd))
            .collect();
        for (path, wd) in victims {
            // SAFETY: wd came from inotify_add_watch on this fd.
            unsafe { libc::inotify_rm_watch(self.fd, wd) };
            inner.by_vpath.remove(&path);
            inner.by_wd.remove(&wd);
        }
    }

    /// Force the next harvest down the full-walk path.
    pub(crate) fn request_full(&self) {
        let mut inner = self.inner.lock().expect("watch state");
        inner.needs_full = true;
        inner.generation += 1;
    }

    /// Clear needs_full at the start of a full walk; a watch that cannot
    /// be added during the walk raises it again.
    pub(crate) fn clear_needs_full(&self) {
        self.inner.lock().expect("watch state").needs_full = false;
    }

    /// Drain the kernel queue, then take the dirty set with the generation
    /// it was taken at and the health flag.
    pub(crate) fn take_dirty(&self) -> (BTreeSet<Vec<u8>>, u64, bool) {
        self.drain();
        let mut inner = self.inner.lock().expect("watch state");
        let dirty = std::mem::take(&mut inner.dirty);
        (dirty, inner.generation, inner.needs_full)
    }

    /// Drain the kernel queue, then report the generation and health. A
    /// harvest compares this with the generation its scan started at.
    pub(crate) fn generation(&self) -> (u64, bool) {
        self.drain();
        let inner = self.inner.lock().expect("watch state");
        (inner.generation, inner.needs_full)
    }

    fn drain(&self) {
        let _reading = self.read_lock.lock().expect("watch read lock");
        let mut buf = [0u8; 64 * 1024];
        loop {
            // SAFETY: a stack buffer of buf.len() bytes, a non-blocking fd.
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            absorb(&self.inner, &buf[..n as usize]);
        }
    }
}

impl Drop for DirtyWatch {
    fn drop(&mut self) {
        let one: u64 = 1;
        // SAFETY: eventfd wants an 8-byte counter; the fd is owned here.
        unsafe { libc::write(self.wake, (&one as *const u64).cast(), 8) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        unsafe {
            libc::close(self.fd);
            libc::close(self.wake);
        }
    }
}

fn run(fd: RawFd, wake: RawFd, inner: Arc<Mutex<Inner>>, read_lock: Arc<Mutex<()>>) {
    let mut fds = [
        libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let mut buf = [0u8; 64 * 1024];
    loop {
        // SAFETY: two valid pollfds and no timeout.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[1].revents != 0 {
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let _reading = read_lock.lock().expect("watch read lock");
            loop {
                // SAFETY: a stack buffer of buf.len() bytes, a non-blocking fd.
                let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
                absorb(&inner, &buf[..n as usize]);
            }
        }
    }
}

/// Fold one read's worth of inotify events into the state.
fn absorb(inner: &Arc<Mutex<Inner>>, mut bytes: &[u8]) {
    let header = std::mem::size_of::<libc::inotify_event>();
    let mut state = inner.lock().expect("watch state");
    while bytes.len() >= header {
        // SAFETY: at least header bytes are readable and inotify_event is a
        // plain repr(C) struct; the kernel buffer is only read through this
        // unaligned copy.
        let event =
            unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const libc::inotify_event) };
        let total = header + event.len as usize;
        if bytes.len() < total {
            break;
        }
        let name = &bytes[header..total];
        bytes = &bytes[total..];
        if event.mask & libc::IN_Q_OVERFLOW != 0 {
            state.needs_full = true;
            state.generation += 1;
            continue;
        }
        if event.mask & libc::IN_IGNORED != 0 {
            // The kernel dropped the watch (the directory is gone, or it
            // was moved away): the path must be scanned.
            if let Some(vpath) = state.by_wd.remove(&event.wd) {
                state.by_vpath.remove(&vpath);
                state.note(vpath);
            }
            continue;
        }
        let Some(dir) = state.by_wd.get(&event.wd).cloned() else {
            continue;
        };
        if event.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
            state.note(dir.clone());
        }
        let name = name.split(|byte| *byte == 0).next().unwrap_or(&[]);
        if !name.is_empty() {
            let mut vpath = dir;
            if vpath != b"/" {
                vpath.push(b'/');
            }
            vpath.extend_from_slice(name);
            state.note(vpath);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_become_dirty_vpaths_and_move_the_generation() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("sub")).expect("subdir");
        let watch = DirtyWatch::start(dir.path()).expect("inotify");
        watch.watch_dir(b"/sub", &dir.path().join("sub"));
        watch.clear_needs_full();
        let (dirty, generation, needs_full) = watch.take_dirty();
        assert!(dirty.is_empty(), "nothing happened yet: {dirty:?}");
        assert!(!needs_full);

        std::fs::write(dir.path().join("sub/file"), b"x").expect("write");
        std::fs::write(dir.path().join("top"), b"y").expect("write");
        // The kernel queues asynchronously; the drain in take_dirty has to
        // see both writes, so retry briefly rather than racing it.
        let mut seen = BTreeSet::new();
        for _ in 0..200 {
            let (dirty, next, _) = watch.take_dirty();
            seen.extend(dirty);
            assert!(next > generation, "the generation moved");
            if seen.contains(&b"/sub/file".to_vec()) && seen.contains(&b"/top".to_vec()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(seen.contains(&b"/sub/file".to_vec()), "{seen:?}");
        assert!(seen.contains(&b"/top".to_vec()), "{seen:?}");
    }

    #[test]
    fn a_vanished_directory_is_dirty_and_its_watch_is_dropped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).expect("subdir");
        let watch = DirtyWatch::start(dir.path()).expect("inotify");
        assert!(watch.watch_dir(b"/sub", &sub));
        assert!(watch.has_watch(b"/sub"));
        watch.clear_needs_full();

        std::fs::remove_dir(&sub).expect("remove");
        let mut seen = BTreeSet::new();
        for _ in 0..200 {
            seen.extend(watch.take_dirty().0);
            if seen.contains(&b"/sub".to_vec()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(seen.contains(&b"/sub".to_vec()), "{seen:?}");
        assert!(!watch.has_watch(b"/sub"), "the kernel dropped the watch");
    }

    #[test]
    fn a_watch_on_a_missing_directory_marks_it_dirty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let watch = DirtyWatch::start(dir.path()).expect("inotify");
        watch.clear_needs_full();
        assert!(!watch.watch_dir(b"/gone", &dir.path().join("gone")));
        let (dirty, _, needs_full) = watch.take_dirty();
        assert!(dirty.contains(&b"/gone".to_vec()));
        assert!(
            !needs_full,
            "ENOENT is a vanished directory, not an anomaly"
        );
    }
}
