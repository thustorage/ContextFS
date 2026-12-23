//! Shared-lower/private-upper RAM COW for Firecracker + virtio-fs.
//!
//! The Runtime owns CAS/template lifetime. A supervised memsnap process owns
//! fault handling, one private upper and a small shared state file per child.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;
use vmm_sys_util::sock_ctrl_msg::ScmSocket;

use crate::error::{CasError, Result};
use crate::hash::Hash;
use crate::memserve_fc::{recv_handshake, RegionMapping};
use crate::memsnap::PAGE_SIZE;
use crate::memsnap_fc::join_firecracker_layered;
use crate::pack_store::MemStore;
use crate::sandbox_runtime::sandbox_runtime_fc::unix_http_request;

pub const COW_LOWER_FD: RawFd = 10;
pub const COW_UPPER_FD: RawFd = 12;
pub const COW_STATE_FD: RawFd = 13;
const STATE_HEADER_BYTES: usize = 4096;
const FC_API_OFFSET: usize = 256;
const FC_API_MAX_BYTES: usize = STATE_HEADER_BYTES - FC_API_OFFSET - 4;
const STATE_MAGIC: u64 = 0x4156_434f_5730_3031;
const STATE_VERSION: u64 = 1;
const ADAPTIVE_WINDOW: u64 = 64 * 1024;
const CMD_REMAP: u8 = 2;
const CMD_WAKE: u8 = 3;
const EVT_MAPPED: u8 = 0x83;
const UFFD_EVENT_PAGEFAULT: u8 = 0x12;
const UFFDIO_COPY: u64 = 0xC028_AA03;
const UFFDIO_WAKE: u64 = 0x8010_AA02;

const H_MAGIC: usize = 0;
const H_VERSION: usize = 1;
const H_MEM_SIZE: usize = 2;
const H_BITMAP_WORDS: usize = 3;
const H_FREEZE_REQUEST: usize = 4;
const H_FROZEN: usize = 5;
const H_ACTIVE: usize = 6;
const H_COPY_UPS: usize = 7;
const H_RESUMED: usize = 8;

fn invalid(message: impl Into<String>) -> CasError {
    CasError::InvalidInput(format!("cow: {}", message.into()))
}

fn memfd(name: &CStr, len: u64) -> Result<File> {
    let fd = unsafe { libc::syscall(libc::SYS_memfd_create, name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let file = unsafe { File::from_raw_fd(fd as RawFd) };
    file.set_len(len)?;
    Ok(file)
}

fn dup_to(file: File, target: RawFd) -> Result<File> {
    let source = file.as_raw_fd();
    if source == target {
        return Ok(file);
    }
    let fd = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, target) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    drop(file);
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn read_exact_at(file: &File, offset: u64, len: u64) -> Result<Vec<u8>> {
    let len_usize = usize::try_from(len).map_err(|_| invalid("range too large"))?;
    let mut data = vec![0u8; len_usize];
    file.read_exact_at(&mut data, offset)?;
    Ok(data)
}

fn write_word(file: &File, index: usize, value: u64) -> Result<()> {
    file.write_all_at(&value.to_ne_bytes(), (index * 8) as u64)?;
    Ok(())
}

fn read_word(file: &File, index: usize) -> Result<u64> {
    let mut bytes = [0u8; 8];
    file.read_exact_at(&mut bytes, (index * 8) as u64)?;
    Ok(u64::from_ne_bytes(bytes))
}

pub fn cow_upper_fd_for(index: usize) -> RawFd {
    COW_UPPER_FD + (index * 2) as RawFd
}

pub fn cow_state_fd_for(index: usize) -> RawFd {
    COW_STATE_FD + (index * 2) as RawFd
}

fn write_fc_api(file: &File, path: &Path) -> Result<()> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() > FC_API_MAX_BYTES {
        return Err(invalid("FC API path is too long"));
    }
    let mut encoded = Vec::with_capacity(4 + FC_API_MAX_BYTES);
    encoded.extend_from_slice(&(bytes.len() as u32).to_ne_bytes());
    encoded.extend_from_slice(bytes);
    encoded.resize(4 + FC_API_MAX_BYTES, 0);
    file.write_all_at(&encoded, FC_API_OFFSET as u64)?;
    Ok(())
}

fn read_fc_api(file: &File) -> Result<PathBuf> {
    let mut encoded = vec![0u8; 4 + FC_API_MAX_BYTES];
    file.read_exact_at(&mut encoded, FC_API_OFFSET as u64)?;
    let len = u32::from_ne_bytes(encoded[..4].try_into().unwrap()) as usize;
    if len == 0 || len > FC_API_MAX_BYTES {
        return Err(invalid("COW FC API path is not initialized"));
    }
    Ok(PathBuf::from(std::ffi::OsString::from_vec(
        encoded[4..4 + len].to_vec(),
    )))
}

#[derive(Debug)]
pub struct CowTemplate {
    manifest: Hash,
    mem_size: u64,
    lower: File,
}

impl CowTemplate {
    pub fn build(store: &MemStore, parents: &[MemStore], manifest: &Hash) -> Result<Self> {
        let lower = memfd(c"cow-lower", 0)?;
        join_firecracker_layered(store, manifest, &lower, parents)?;
        let mem_size = lower.metadata()?.len();
        if mem_size == 0 || mem_size % PAGE_SIZE != 0 {
            return Err(invalid(format!("invalid lower size {mem_size}")));
        }
        Ok(Self {
            manifest: *manifest,
            mem_size,
            lower,
        })
    }

    pub fn manifest(&self) -> Hash {
        self.manifest
    }

    pub fn mem_size(&self) -> u64 {
        self.mem_size
    }

    pub fn lower(&self) -> &File {
        &self.lower
    }

    pub fn lower_path(&self) -> PathBuf {
        PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            self.lower.as_raw_fd()
        ))
    }
}

#[derive(Debug)]
pub struct CowChildExport {
    upper: File,
    state: File,
    mem_size: u64,
}

impl CowChildExport {
    pub fn open(coordinator_pid: u32, mem_size: u64) -> Result<Self> {
        Self::open_at(coordinator_pid, 0, mem_size)
    }

    pub fn open_at(coordinator_pid: u32, index: usize, mem_size: u64) -> Result<Self> {
        let upper = OpenOptions::new().read(true).write(true).open(format!(
            "/proc/{coordinator_pid}/fd/{}",
            cow_upper_fd_for(index)
        ))?;
        let state = OpenOptions::new().read(true).write(true).open(format!(
            "/proc/{coordinator_pid}/fd/{}",
            cow_state_fd_for(index)
        ))?;
        if upper.metadata()?.len() != mem_size {
            return Err(invalid("upper size mismatch"));
        }
        let export = Self {
            upper,
            state,
            mem_size,
        };
        if read_word(&export.state, H_MAGIC)? != STATE_MAGIC
            || read_word(&export.state, H_VERSION)? != STATE_VERSION
            || read_word(&export.state, H_MEM_SIZE)? != mem_size
        {
            return Err(invalid("coordinator state header mismatch"));
        }
        Ok(export)
    }

    pub fn upper(&self) -> &File {
        &self.upper
    }

    pub fn set_fc_api(&self, path: &Path) -> Result<()> {
        write_fc_api(&self.state, path)
    }

    pub fn mem_size(&self) -> u64 {
        self.mem_size
    }

    pub fn mark_resumed(&self) -> Result<()> {
        write_word(&self.state, H_RESUMED, 1)
    }

    pub fn mark_paused(&self) -> Result<()> {
        write_word(&self.state, H_RESUMED, 0)
    }

    pub fn freeze(&self, timeout: Duration) -> Result<()> {
        write_word(&self.state, H_FREEZE_REQUEST, 1)?;
        let deadline = Instant::now() + timeout;
        loop {
            if read_word(&self.state, H_FROZEN)? == 1 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(invalid("coordinator freeze timed out"));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn unfreeze(&self, timeout: Duration) -> Result<()> {
        write_word(&self.state, H_FREEZE_REQUEST, 0)?;
        let deadline = Instant::now() + timeout;
        loop {
            if read_word(&self.state, H_FROZEN)? == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(invalid("coordinator unfreeze timed out"));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn dirty_log_json(&self) -> Result<Vec<u8>> {
        let words = read_word(&self.state, H_BITMAP_WORDS)?;
        let expected = (self.mem_size / PAGE_SIZE).div_ceil(64);
        if words != expected {
            return Err(invalid(format!("bitmap words {words} != {expected}")));
        }
        let mut bitmap_hex = String::with_capacity(words as usize * 16);
        for index in 0..words {
            let mut bytes = [0u8; 8];
            self.state
                .read_exact_at(&mut bytes, (STATE_HEADER_BYTES as u64) + index * 8)?;
            for byte in bytes {
                bitmap_hex.push_str(&format!("{byte:02x}"));
            }
        }
        serde_json::to_vec(&json!({
            "page_size": PAGE_SIZE,
            "slots": [{"slot_id": 0, "base_gpa": 0, "size": self.mem_size, "bitmap_hex": bitmap_hex}],
        }))
        .map_err(|error| invalid(format!("serialize dirty log: {error}")))
    }

    pub fn copy_ups(&self) -> Result<u64> {
        read_word(&self.state, H_COPY_UPS)
    }
}

struct Stream {
    conn: UnixStream,
    uffd: RawFd,
    regions: Vec<RegionMapping>,
}

impl Stream {
    fn accept(listener: &UnixListener) -> Result<Self> {
        let (conn, _) = listener.accept()?;
        conn.set_nonblocking(false)?;
        let (regions, uffd) = recv_handshake(&conn)?;
        Ok(Self {
            conn,
            uffd,
            regions,
        })
    }

    fn offset(&self, address: u64) -> Result<u64> {
        self.regions
            .iter()
            .find(|region| address >= region.base && address < region.base + region.size)
            .map(|region| region.offset + address - region.base)
            .ok_or_else(|| invalid(format!("fault address {address:#x} outside regions")))
    }
}

struct CowChild {
    lower: File,
    upper: File,
    _state: File,
    state_map: *mut u8,
    state_len: usize,
    mem_size: u64,
    index: usize,
    copied: BTreeMap<u64, u64>,
    chunk_pages: BTreeMap<u64, BTreeSet<u64>>,
    copy_ups: u64,
}

impl Drop for CowChild {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.state_map.cast(), self.state_len) };
    }
}

impl CowChild {
    fn new(lower: File, mem_size: u64, index: usize, fc_api: &Path) -> Result<Self> {
        let upper = dup_to(memfd(c"cow-upper", mem_size)?, cow_upper_fd_for(index))?;
        let bitmap_words = (mem_size / PAGE_SIZE).div_ceil(64);
        let state_len = STATE_HEADER_BYTES + bitmap_words as usize * 8;
        let state = dup_to(
            memfd(c"cow-state", state_len as u64)?,
            cow_state_fd_for(index),
        )?;
        let state_map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                state_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                state.as_raw_fd(),
                0,
            )
        };
        if state_map == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().into());
        }
        let child = Self {
            lower,
            upper,
            _state: state,
            state_map: state_map.cast(),
            state_len,
            mem_size,
            index,
            copied: BTreeMap::new(),
            chunk_pages: BTreeMap::new(),
            copy_ups: 0,
        };
        for (index, value) in [
            (H_MAGIC, STATE_MAGIC),
            (H_VERSION, STATE_VERSION),
            (H_MEM_SIZE, mem_size),
            (H_BITMAP_WORDS, bitmap_words),
        ] {
            child.set_word(index, value);
        }
        write_fc_api(&child._state, fc_api)?;
        Ok(child)
    }

    fn fc_api(&self) -> Result<PathBuf> {
        read_fc_api(&self._state)
    }

    fn reset(&mut self) -> Result<()> {
        self.copied.clear();
        self.chunk_pages.clear();
        self.copy_ups = 0;
        self.set_word(H_COPY_UPS, 0);
        self.set_word(H_ACTIVE, 0);
        self.set_word(H_FROZEN, 0);
        self.set_word(H_FREEZE_REQUEST, 0);
        self.set_word(H_RESUMED, 0);
        unsafe {
            libc::memset(
                self.state_map.add(STATE_HEADER_BYTES).cast(),
                0,
                self.state_len - STATE_HEADER_BYTES,
            );
        }
        let result = unsafe {
            libc::fallocate(
                self.upper.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                0,
                self.mem_size as libc::off_t,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn set_word(&self, index: usize, value: u64) {
        unsafe { (self.state_map.cast::<u64>().add(index)).write_volatile(value) };
    }

    fn word(&self, index: usize) -> u64 {
        unsafe { (self.state_map.cast::<u64>().add(index)).read_volatile() }
    }

    fn set_bitmap(&self, offset: u64, len: u64) {
        for page in offset / PAGE_SIZE..(offset + len) / PAGE_SIZE {
            unsafe {
                let word = self
                    .state_map
                    .add(STATE_HEADER_BYTES + (page / 64) as usize * 8)
                    .cast::<u64>();
                let old = word.read_volatile();
                word.write_volatile(old | (1u64 << (page % 64)));
            }
        }
    }

    fn seed_window(&mut self, fault_page: u64) {
        let chunk = fault_page - fault_page % ADAPTIVE_WINDOW;
        self.chunk_pages
            .entry(chunk)
            .or_default()
            .insert(fault_page);
    }

    fn prepare_copy(&mut self, fault_page: u64) -> Result<Option<(u64, u64)>> {
        if self
            .copied
            .iter()
            .any(|(offset, len)| *offset <= fault_page && fault_page < offset + len)
        {
            return Ok(None);
        }
        self.seed_window(fault_page);
        let chunk = fault_page - fault_page % ADAPTIVE_WINDOW;
        let (offset, len) = if self
            .chunk_pages
            .get(&chunk)
            .is_some_and(|pages| pages.len() == 1)
        {
            (fault_page, PAGE_SIZE)
        } else {
            (chunk, ADAPTIVE_WINDOW.min(self.mem_size - chunk))
        };
        let overlaps: Vec<(u64, u64)> = self
            .copied
            .iter()
            .filter(|(old, old_len)| **old < offset + len && offset < *old + *old_len)
            .map(|(old, old_len)| (*old, *old_len))
            .collect();
        let mut data = read_exact_at(&self.lower, offset, len)?;
        for (old, old_len) in &overlaps {
            let private = read_exact_at(&self.upper, *old, *old_len)?;
            let relative =
                usize::try_from(old - offset).map_err(|_| invalid("upper merge underflow"))?;
            data[relative..relative + *old_len as usize].copy_from_slice(&private);
        }
        self.upper.write_all_at(&data, offset)?;
        for (old, _) in &overlaps {
            self.copied.remove(old);
        }
        self.copied.insert(offset, len);
        self.copy_ups += 1;
        self.set_word(H_COPY_UPS, self.copy_ups);
        self.set_bitmap(offset, len);
        Ok(Some((offset, len)))
    }

    fn resolve_read(&self, stream: &Stream, address: u64) -> Result<()> {
        let offset = stream.offset(address)? - stream.offset(address)? % PAGE_SIZE;
        let data = read_exact_at(&self.lower, offset, PAGE_SIZE)?;
        let mut request = [0u8; 40];
        request[0..8].copy_from_slice(&address.to_ne_bytes());
        request[8..16].copy_from_slice(&(data.as_ptr() as u64).to_ne_bytes());
        request[16..24].copy_from_slice(&PAGE_SIZE.to_ne_bytes());
        request[24..32].copy_from_slice(&2u64.to_ne_bytes());
        let result = unsafe { libc::ioctl(stream.uffd, UFFDIO_COPY, request.as_mut_ptr()) };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EEXIST) {
            return Err(error.into());
        }
        let mut range = [0u8; 16];
        range[0..8].copy_from_slice(&address.to_ne_bytes());
        range[8..16].copy_from_slice(&PAGE_SIZE.to_ne_bytes());
        if unsafe { libc::ioctl(stream.uffd, UFFDIO_WAKE, range.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}

fn send_remap(stream: &mut Stream, upper: &File, offset: u64, len: u64) -> Result<()> {
    let mut message = [0u8; 17];
    message[0] = CMD_REMAP;
    message[1..9].copy_from_slice(&offset.to_ne_bytes());
    message[9..17].copy_from_slice(&len.to_ne_bytes());
    if stream
        .conn
        .send_with_fd(&message[..], upper.as_raw_fd())
        .map_err(|error| invalid(format!("REMAP send: {error}")))?
        != message.len()
    {
        return Err(invalid("short REMAP send"));
    }
    let mut response = [0u8; 17];
    stream.conn.read_exact(&mut response)?;
    if response[0] != EVT_MAPPED
        || u64::from_ne_bytes(response[1..9].try_into().unwrap()) != offset
        || u64::from_ne_bytes(response[9..17].try_into().unwrap()) != len
    {
        return Err(invalid("invalid MAPPED response"));
    }
    Ok(())
}

fn send_wake(stream: &mut Stream, offset: u64, len: u64) -> Result<()> {
    let mut message = [0u8; 17];
    message[0] = CMD_WAKE;
    message[1..9].copy_from_slice(&offset.to_ne_bytes());
    message[9..17].copy_from_slice(&len.to_ne_bytes());
    stream.conn.write_all(&message)?;
    Ok(())
}

fn publish(
    child: &mut CowChild,
    front: Option<&mut Stream>,
    backend: Option<&mut Stream>,
    offset: u64,
    len: u64,
) -> Result<()> {
    for stream in [front, backend].into_iter().flatten() {
        send_remap(stream, &child.upper, offset, len)?;
    }
    Ok(())
}

fn wake(
    front: Option<&mut Stream>,
    backend: Option<&mut Stream>,
    offset: u64,
    len: u64,
) -> Result<()> {
    for stream in [front, backend].into_iter().flatten() {
        send_wake(stream, offset, len)?;
    }
    Ok(())
}

fn fence_call(fc_api: &Path, state: &str, blocked: usize) -> Result<()> {
    let body = if state == "CowPause" {
        json!({"state": state, "blocked_vcpus": blocked}).to_string()
    } else {
        json!({"state": state}).to_string()
    };
    if std::env::var_os("AGENTVFS_COW_DEBUG").is_some() {
        eprintln!("cow fence begin state={state} blocked={blocked}");
    }
    let response = unix_http_request(fc_api, "PATCH", "/vm", Some(&body), 30_000)
        .map_err(|error| invalid(format!("fence request: {error}")))?;
    if std::env::var_os("AGENTVFS_COW_DEBUG").is_some() {
        eprintln!(
            "cow fence end state={state} blocked={blocked} status={}",
            response.status
        );
    }
    if response.status != 204 {
        return Err(invalid(format!(
            "fence HTTP {}: {}",
            response.status, response.body
        )));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum FaultRole {
    Front,
    Backend,
}

fn read_fault(stream: &Stream, role: FaultRole) -> Result<Option<(FaultRole, u64, u64)>> {
    let mut message = [0u8; 32];
    let read = unsafe { libc::read(stream.uffd, message.as_mut_ptr().cast(), message.len()) };
    if read < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(None);
        }
        return Err(error.into());
    }
    if read == 0 {
        return Ok(None);
    }
    if read as usize != message.len() || message[0] != UFFD_EVENT_PAGEFAULT {
        return Err(invalid("invalid UFFD event"));
    }
    let flags = u64::from_ne_bytes(message[8..16].try_into().unwrap());
    let address = u64::from_ne_bytes(message[16..24].try_into().unwrap());
    Ok(Some((role, address, flags)))
}

fn drain_faults(
    front: &mut Stream,
    mut backend: Option<&mut Stream>,
    first: (FaultRole, u64, u64),
) -> Result<Vec<(FaultRole, u64, u64)>> {
    let mut faults = vec![first];
    loop {
        let mut progressed = false;
        if let Some(fault) = read_fault(front, FaultRole::Front)? {
            faults.push(fault);
            progressed = true;
        }
        if let Some(stream) = backend.as_mut() {
            if let Some(fault) = read_fault(stream, FaultRole::Backend)? {
                faults.push(fault);
                progressed = true;
            }
        }
        if !progressed {
            return Ok(faults);
        }
    }
}

fn drain_additional_faults(
    front: &mut Stream,
    mut backend: Option<&mut Stream>,
) -> Result<Vec<(FaultRole, u64, u64)>> {
    let mut faults = Vec::new();
    loop {
        let mut progressed = false;
        if let Some(fault) = read_fault(front, FaultRole::Front)? {
            faults.push(fault);
            progressed = true;
        }
        if let Some(stream) = backend.as_mut() {
            if let Some(fault) = read_fault(stream, FaultRole::Backend)? {
                faults.push(fault);
                progressed = true;
            }
        }
        if !progressed {
            return Ok(faults);
        }
    }
}

fn publish_batch(
    child: &mut CowChild,
    front: &mut Stream,
    mut backend: Option<&mut Stream>,
    faults: Vec<(FaultRole, u64, u64)>,
    vcpus: usize,
) -> Result<()> {
    for (role, address, _) in &faults {
        let offset = match role {
            FaultRole::Front => front.offset(*address)?,
            FaultRole::Backend => backend
                .as_ref()
                .ok_or_else(|| invalid("backend fault before registration"))?
                .offset(*address)?,
        };
        child.seed_window(offset - offset % PAGE_SIZE);
    }
    let mut faults = faults;
    let mut blocked = vcpus.min(
        faults
            .iter()
            .filter(|(role, _, _)| matches!(role, FaultRole::Front))
            .count(),
    );
    let resumed = child.word(H_RESUMED) == 1;
    if std::env::var_os("AGENTVFS_COW_DEBUG").is_some() {
        eprintln!(
            "cow child {} batch faults={} resumed={} blocked={}",
            child.index,
            faults.len(),
            resumed,
            blocked
        );
    }
    let fc_api = if resumed { Some(child.fc_api()?) } else { None };
    child.set_word(H_ACTIVE, 1);
    if let Some(fc_api) = &fc_api {
        let mut attempts = 0;
        loop {
            match fence_call(fc_api, "CowPause", blocked) {
                Ok(()) => break,
                Err(_error) if attempts < 3 => {
                    attempts += 1;
                    let extra = drain_additional_faults(front, backend.as_deref_mut())?;
                    for (role, address, _) in &extra {
                        let offset = match role {
                            FaultRole::Front => front.offset(*address)?,
                            FaultRole::Backend => backend
                                .as_ref()
                                .ok_or_else(|| invalid("backend fault before registration"))?
                                .offset(*address)?,
                        };
                        child.seed_window(offset - offset % PAGE_SIZE);
                    }
                    faults.extend(extra);
                    blocked = vcpus.min(
                        faults
                            .iter()
                            .filter(|(role, _, _)| matches!(role, FaultRole::Front))
                            .count(),
                    );
                }
                Err(error) => return Err(error),
            }
        }
    }
    let result = (|| {
        for (role, address, flags) in faults {
            let stream = match role {
                FaultRole::Front => &mut *front,
                FaultRole::Backend => backend
                    .as_mut()
                    .ok_or_else(|| invalid("backend fault before registration"))?,
            };
            if flags & 1 == 0 {
                child.resolve_read(stream, address)?;
                continue;
            }
            let offset = stream.offset(address)? - stream.offset(address)? % PAGE_SIZE;
            if std::env::var_os("AGENTVFS_COW_DEBUG").is_some() {
                eprintln!("cow child {} fault role={role:?} address={address:#x} offset={offset:#x} flags={flags:#x}", child.index);
            }
            if let Some((offset, len)) = child.prepare_copy(offset)? {
                publish(child, Some(front), backend.as_deref_mut(), offset, len)?;
                wake(Some(front), backend.as_deref_mut(), offset, len)?;
            }
        }
        Ok(())
    })();
    if let Some(fc_api) = &fc_api {
        fence_call(fc_api, "CowResume", 0)?;
    }
    child.set_word(H_ACTIVE, 0);
    result
}

struct FamilyChild {
    child: CowChild,
    front_listener: UnixListener,
    backend_listener: UnixListener,
    front: Option<Stream>,
    backend: Option<Stream>,
}

#[derive(Clone, Copy)]
enum PollKind {
    FrontListener,
    BackendListener,
    FrontUffd,
    BackendUffd,
    FrontConnection,
    BackendConnection,
}

fn publish_early(
    child: &mut CowChild,
    front: &mut Stream,
    faults: Vec<(FaultRole, u64, u64)>,
) -> Result<()> {
    for (_, address, flags) in faults {
        if flags & 1 == 0 {
            child.resolve_read(front, address)?;
        } else {
            let offset = front.offset(address)? - front.offset(address)? % PAGE_SIZE;
            if let Some((offset, len)) = child.prepare_copy(offset)? {
                publish(child, Some(front), None, offset, len)?;
                wake(Some(front), None, offset, len)?;
            }
        }
    }
    Ok(())
}

/// Run one supervised adaptive COW family. Every pair has an independent
/// upper/state export, while all children read the same sealed lower memfd.
pub fn serve_cow_family(
    lower_fd: RawFd,
    mem_size: u64,
    fc_apis: &[&Path],
    vcpus: usize,
    pairs: &[(PathBuf, PathBuf)],
) -> Result<()> {
    if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) || vcpus == 0 {
        return Err(invalid("invalid mem_size or vcpu count"));
    }
    if pairs.is_empty() || pairs.len() != fc_apis.len() {
        return Err(invalid("COW family pair/FC API count mismatch"));
    }
    let lower = unsafe { File::from_raw_fd(lower_fd) };
    let mut children = Vec::with_capacity(pairs.len());
    for (index, ((front, backend), fc_api)) in pairs.iter().zip(fc_apis.iter()).enumerate() {
        let (front_listener, backend_listener) =
            crate::memserve_fc::bind_fc_listeners(front, backend)?;
        children.push(FamilyChild {
            child: CowChild::new(lower.try_clone()?, mem_size, index, fc_api)?,
            front_listener,
            backend_listener,
            front: None,
            backend: None,
        });
    }
    loop {
        let mut fds = Vec::new();
        let mut targets = Vec::new();
        for (index, child) in children.iter_mut().enumerate() {
            if child.child.word(H_FREEZE_REQUEST) == 0 && child.child.word(H_FROZEN) == 1 {
                child.child.set_word(H_FROZEN, 0);
            }
            let (front_fd, front_kind) = if let Some(front) = &child.front {
                (front.uffd, PollKind::FrontUffd)
            } else {
                (child.front_listener.as_raw_fd(), PollKind::FrontListener)
            };
            fds.push(libc::pollfd {
                fd: front_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            targets.push((index, front_kind));
            let (backend_fd, backend_kind) = if let Some(backend) = &child.backend {
                (backend.uffd, PollKind::BackendUffd)
            } else {
                (
                    child.backend_listener.as_raw_fd(),
                    PollKind::BackendListener,
                )
            };
            fds.push(libc::pollfd {
                fd: backend_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            targets.push((index, backend_kind));
            if let Some(front) = &child.front {
                fds.push(libc::pollfd {
                    fd: front.conn.as_raw_fd(),
                    events: 0,
                    revents: 0,
                });
                targets.push((index, PollKind::FrontConnection));
            }
            if let Some(backend) = &child.backend {
                fds.push(libc::pollfd {
                    fd: backend.conn.as_raw_fd(),
                    events: 0,
                    revents: 0,
                });
                targets.push((index, PollKind::BackendConnection));
            }
        }
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 10) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        for (position, (index, kind)) in targets.iter().enumerate() {
            let family = &mut children[*index];
            if matches!(
                kind,
                PollKind::FrontConnection | PollKind::BackendConnection
            ) {
                if fds[position].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    match kind {
                        PollKind::FrontConnection => family.front = None,
                        PollKind::BackendConnection => family.backend = None,
                        _ => unreachable!(),
                    }
                    if family.front.is_none() && family.backend.is_none() {
                        family.child.reset()?;
                    }
                }
                continue;
            }
            if fds[position].revents & libc::POLLIN == 0 {
                continue;
            }
            match kind {
                PollKind::FrontListener => {
                    family.front = Some(Stream::accept(&family.front_listener)?);
                }
                PollKind::BackendListener => {
                    let mut accepted = Stream::accept(&family.backend_listener)?;
                    for (offset, len) in family.child.copied.clone() {
                        send_remap(&mut accepted, &family.child.upper, offset, len)?;
                        send_wake(&mut accepted, offset, len)?;
                    }
                    family.backend = Some(accepted);
                }
                PollKind::FrontUffd => {
                    let first = read_fault(family.front.as_ref().unwrap(), FaultRole::Front)?;
                    if let Some(first) = first {
                        if family.backend.is_some() {
                            let faults = drain_faults(
                                family.front.as_mut().unwrap(),
                                family.backend.as_mut(),
                                first,
                            )?;
                            publish_batch(
                                &mut family.child,
                                family.front.as_mut().unwrap(),
                                family.backend.as_mut(),
                                faults,
                                vcpus,
                            )?;
                        } else {
                            publish_early(
                                &mut family.child,
                                family.front.as_mut().unwrap(),
                                vec![first],
                            )?;
                        }
                    }
                }
                PollKind::BackendUffd => {
                    let first = read_fault(family.backend.as_ref().unwrap(), FaultRole::Backend)?;
                    if let Some(first) = first {
                        let faults = drain_faults(
                            family.front.as_mut().unwrap(),
                            family.backend.as_mut(),
                            first,
                        )?;
                        publish_batch(
                            &mut family.child,
                            family.front.as_mut().unwrap(),
                            family.backend.as_mut(),
                            faults,
                            vcpus,
                        )?;
                    }
                }
                PollKind::FrontConnection | PollKind::BackendConnection => unreachable!(),
            }
        }
        for family in &mut children {
            if family.child.word(H_FREEZE_REQUEST) == 1
                && family.child.word(H_ACTIVE) == 0
                && ready == 0
            {
                family.child.set_word(H_FROZEN, 1);
            }
        }
    }
}

/// Run one supervised adaptive COW coordinator. The lower arrives inherited;
/// upper and state are created here at stable descriptors for Runtime export.
pub fn serve_cow(
    lower_fd: RawFd,
    mem_size: u64,
    fc_api: &Path,
    vcpus: usize,
    front_path: &Path,
    backend_path: &Path,
) -> Result<()> {
    serve_cow_family(
        lower_fd,
        mem_size,
        &[fc_api],
        vcpus,
        &[(front_path.to_path_buf(), backend_path.to_path_buf())],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_promotion_preserves_private_upper_and_bitmap() {
        let lower = memfd(c"test-cow-lower", 2 * ADAPTIVE_WINDOW).unwrap();
        let original = vec![0x5au8; ADAPTIVE_WINDOW as usize];
        lower.write_all_at(&original, 0).unwrap();
        let mut child =
            CowChild::new(lower, 2 * ADAPTIVE_WINDOW, 0, Path::new("/test/fc.sock")).unwrap();
        child
            .upper
            .write_all_at(&[0xa5u8; PAGE_SIZE as usize], 0)
            .unwrap();
        child.copied.insert(0, PAGE_SIZE);
        child.set_bitmap(0, PAGE_SIZE);
        child.seed_window(0);
        let (offset, len) = child.prepare_copy(PAGE_SIZE).unwrap().unwrap();
        assert_eq!((offset, len), (0, ADAPTIVE_WINDOW));
        let merged = read_exact_at(&child.upper, 0, 2 * PAGE_SIZE).unwrap();
        assert_eq!(&merged[..PAGE_SIZE as usize], &[0xa5u8; PAGE_SIZE as usize]);
        assert_eq!(
            &merged[PAGE_SIZE as usize..],
            &original[PAGE_SIZE as usize..2 * PAGE_SIZE as usize]
        );
        let export = CowChildExport {
            upper: child.upper.try_clone().unwrap(),
            state: child._state.try_clone().unwrap(),
            mem_size: 2 * ADAPTIVE_WINDOW,
        };
        let body = export.dirty_log_json().unwrap();
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains("ffff000000000000"));
    }
}
