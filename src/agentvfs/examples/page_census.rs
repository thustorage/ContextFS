//! page_census — measurement-only spike for the explore.md open item
//! "Guest page-cache elision from the RAM image" (census run 2026-08-17).
//!
//! What share of a real agent-state guest's RAM is reconstructible from the
//! paired fs content — i.e. what page-cache elision could still take beyond
//! what zero-page compression and the DAX window already remove.
//!
//!   page_census <rootfs-dir> <snap.mem> [sample-reciprocal]
//!
//! <rootfs-dir>: the host-side source tree the guest's root was packed from
//! (RAFS serves byte-identical content — the gates' content oracles prove
//! the pack == tree equivalence, so the tree IS the fs-side content set).
//! <snap.mem>:  a raw Firecracker Full-snapshot memory file.
//!
//! Method: hash every 4 KiB-aligned block of every regular file in the tree
//! (final partial block zero-padded — exactly what a guest page-cache page
//! holds past EOF), bucketed by top-level path. Then scan snap.mem page by
//! page: all-zero | matches a file block (bucketed) | other. The guest-page
//! cache holds file content at 4 KiB-aligned file offsets, so a clean
//! cached page matches its block hash exactly; dirty/anonymous/kernel
//! pages do not. Reconstructible is a LOWER bound (guest-written files,
//! e.g. .pyc copy-ups, live in the store but not the source tree).
//!
//! The DAX default mark set is /opt/miniconda3 + /usr: pages matching those
//! buckets are what the DAX window ALREADY keeps out of the RAM image; the
//! "left to take" number is the reconstructible remainder (/testbed +
//! other) plus whatever of the marked trees a non-DAX deployment carries.
//!
//! Per-class compressed-size estimates sample every Nth page (default 16)
//! through lz4-block and zstd-3 — the artifact format's recorded 4 KiB
//! units (Phase 20) — and scale back up.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const PAGE: usize = 4096;
const BUCKETS: [&str; 4] = ["opt/miniconda3", "usr", "testbed", "other"];

fn bucket_of(rel: &Path) -> usize {
    let s = rel.to_string_lossy();
    if s == "opt/miniconda3" || s.starts_with("opt/miniconda3/") {
        0
    } else if s == "usr" || s.starts_with("usr/") {
        1
    } else if s == "testbed" || s.starts_with("testbed/") {
        2
    } else {
        3
    }
}

fn walk(dir: &Path, base: &Path, files: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display())) {
        let e = e.unwrap();
        let p = e.path();
        let ft = e.file_type().unwrap();
        if ft.is_symlink() {
            continue;
        } else if ft.is_dir() {
            walk(&p, base, files);
        } else if ft.is_file() {
            files.push(p.strip_prefix(base).unwrap().to_path_buf());
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: page_census <rootfs-dir> <snap.mem> [sample-reciprocal]");
        std::process::exit(2);
    }
    let rootfs = PathBuf::from(&args[1]);
    let mem = PathBuf::from(&args[2]);
    let sample: u64 = args.get(3).map(|s| s.parse().unwrap()).unwrap_or(16);

    // ---- pass 1: the fs-side content set --------------------------------
    let mut files = Vec::new();
    walk(&rootfs, &rootfs, &mut files);
    let mut sets: [HashSet<[u8; 32]>; 4] = Default::default();
    let mut file_bytes = [0u64; 4];
    let mut file_cnt = [0u64; 4];
    let mut buf = vec![0u8; 1 << 20];
    for rel in &files {
        let b = bucket_of(rel);
        let mut f = fs::File::open(rootfs.join(rel))
            .unwrap_or_else(|e| panic!("open {}: {e}", rel.display()));
        let mut off = 0u64;
        let size = f.metadata().unwrap().len();
        file_bytes[b] += size;
        file_cnt[b] += 1;
        while off < size {
            let want = buf.len().min((size - off) as usize);
            // read_exact: a mid-file short read would shift every later
            // block off its 4 KiB file-offset alignment
            f.read_exact(&mut buf[..want]).unwrap();
            let n = want;
            let mut boff = 0usize;
            while boff < n {
                let end = (boff + PAGE).min(n);
                let mut blk = &buf[boff..end];
                off += (end - boff) as u64;
                boff = end;
                let tail;
                if blk.len() < PAGE {
                    // final partial block: the guest's cached page is
                    // zero-padded past EOF — hash it that way
                    let mut t = [0u8; PAGE];
                    t[..blk.len()].copy_from_slice(blk);
                    tail = t;
                    blk = &tail;
                }
                sets[b].insert(*blake3::hash(blk).as_bytes());
            }
        }
    }
    let total_fs: u64 = file_bytes.iter().sum();
    eprintln!(
        "rootfs: {} files, {:.1} MiB | blocks: conda={} usr={} testbed={} other={}",
        files.len(),
        total_fs as f64 / 1048576.0,
        sets[0].len(), sets[1].len(), sets[2].len(), sets[3].len()
    );

    // ---- pass 2: the RAM image ------------------------------------------
    let mem_len = fs::metadata(&mem).unwrap().len();
    assert!(mem_len as usize % PAGE == 0, "snap.mem not page-multiple");
    let total_pages = mem_len / PAGE as u64;
    let mut f = fs::File::open(&mem).unwrap();

    let mut pages = [0u64; 5]; // 0..4 = buckets, 4 = other; zero tracked separately
    let mut zero = 0u64;
    let mut distinct: HashSet<[u8; 32]> = HashSet::new();
    let mut dup = [0u64; 5];
    let mut zero_dup = 0u64;
    let mut multi = 0u64; // matched pages whose block lives in >1 bucket
    let mut sampled = [0u64; 5];
    let mut lz4_bytes = [0u64; 5];
    let mut zstd_bytes = [0u64; 5];
    let mut z_lz4 = (0u64, 0u64, 0u64); // zero-class: sampled, lz4, zstd
    let mut page = [0u8; PAGE];
    let mut idx = 0u64;
    let mut big = vec![0u8; 16 << 20];
    loop {
        let n = f.read(&mut big).unwrap();
        if n == 0 {
            break;
        }
        assert!(n % PAGE == 0);
        for chunk in big[..n].chunks_exact(PAGE) {
            page.copy_from_slice(chunk);
            idx += 1;
            let do_sample = idx % sample == 0;
            if page.iter().all(|&x| x == 0) {
                zero += 1;
                if zero > 1 {
                    zero_dup += 1;
                }
                if do_sample {
                    z_lz4.0 += 1;
                    z_lz4.1 += lz4::block::compress(&page, None, false).unwrap().len() as u64;
                    z_lz4.2 += zstd::bulk::compress(&page, 3).unwrap().len() as u64;
                }
                continue;
            }
            let h = *blake3::hash(&page).as_bytes();
            let is_dup = !distinct.insert(h);
            let mut cls = 4usize;
            let mut hits = 0u64;
            for (b, set) in sets.iter().enumerate() {
                if set.contains(&h) {
                    hits += 1;
                    if cls == 4 {
                        cls = b;
                    }
                }
            }
            if hits > 1 {
                multi += 1;
            }
            pages[cls] += 1;
            if is_dup {
                dup[cls] += 1;
            }
            if do_sample {
                sampled[cls] += 1;
                lz4_bytes[cls] += lz4::block::compress(&page, None, false).unwrap().len() as u64;
                zstd_bytes[cls] += zstd::bulk::compress(&page, 3).unwrap().len() as u64;
            }
        }
    }
    assert_eq!(idx, total_pages);

    // ---- report -----------------------------------------------------------
    let mib = |p: u64| p as f64 * PAGE as f64 / 1048576.0;
    println!("snap.mem: {:.1} MiB, {} pages (sampled 1/{} for the compression estimates)",
             mib(total_pages), total_pages, sample);
    println!();
    println!("{:<16} {:>10} {:>10} {:>7} {:>9} {:>10} {:>10}",
             "class", "pages", "MiB", "% total", "dup %", "lz4 MiB~", "zstd MiB~");
    let zrow = |name: &str, p: u64, d: u64, s: u64, l: u64, z: u64| {
        let sc = |v: u64| if s > 0 { v as f64 * sample as f64 / 1048576.0 } else { 0.0 };
        println!("{:<16} {:>10} {:>10.1} {:>6.1}% {:>8.1}% {:>10.1} {:>10.1}",
                 name, p, mib(p), 100.0 * p as f64 / total_pages as f64,
                 if p > 0 { 100.0 * d as f64 / p as f64 } else { 0.0 },
                 sc(l), sc(z));
    };
    zrow("zero", zero, zero_dup, z_lz4.0, z_lz4.1, z_lz4.2);
    let mut recon = 0u64;
    let mut recon_outside_dax = 0u64;
    for (b, name) in BUCKETS.iter().enumerate() {
        let label = if b == 3 { "fs:other" } else { name };
        zrow(label, pages[b], dup[b], sampled[b], lz4_bytes[b], zstd_bytes[b]);
        recon += pages[b];
        if b >= 2 {
            recon_outside_dax += pages[b];
        }
    }
    zrow("unmatched", pages[4], dup[4], sampled[4], lz4_bytes[4], zstd_bytes[4]);
    println!();
    println!("fs-reconstructible total:            {:>8.1} MiB ({:.1}% of RAM)",
             mib(recon), 100.0 * recon as f64 / total_pages as f64);
    println!("  ... under DAX marks (conda+/usr):  {:>8.1} MiB — the DAX window already elides these",
             mib(recon - recon_outside_dax));
    println!("  ... outside DAX marks (left to take): {:>5.1} MiB", mib(recon_outside_dax));
    println!("zero pages:                          {:>8.1} MiB ({:.1}%)", mib(zero),
             100.0 * zero as f64 / total_pages as f64);
    println!("unmatched (anon/kernel/dirty):       {:>8.1} MiB ({:.1}%)", mib(pages[4]),
             100.0 * pages[4] as f64 / total_pages as f64);
    println!("multi-bucket matches (attribution ambiguity): {multi}");
}
