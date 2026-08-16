//! Spec conformance tests 1 (v1 byte-exactness) and 2 (v1 read compat).
//! Requires: C++ oracle built (`cmake --build build --target cas-digest`)
//! and corpus generated (tests/fixtures/gen_corpus.sh). Paths overridable
//! via env CAS_DIGEST_CPP.
//!
//! Phase 23 audit (spec 2026-08-16 §5): gen_corpus.sh was audited for
//! files larger than 1 MiB (the chunking threshold — the only content the
//! v4 manifest identity changes names). It generates NONE: every corpus
//! file is a one-line text file or empty (c07_10k is 10000 empty files),
//! so no corpus case exercises the chunked-identity path and the C++
//! oracle stays v3-default, unchanged. The chunked identity is pinned on
//! the Rust side by tests/v4_store.rs and tests/pack_conformance.rs
//! instead; if a > 1 MiB corpus case is ever added, the C++ `cas-digest`
//! must learn the v4 manifest identity in lockstep and the corpus digest
//! be re-pinned per mode.

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

// `cargo test` sets cwd to the package dir (src/agentvfs), so resolve the
// workspace-relative defaults against CARGO_MANIFEST_DIR (same pattern as
// rafs_smoke.rs). Both still overridable via env (CAS_DIGEST_CPP) and the
// corpus generator path is derived the same way.
fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.ancestors().nth(2).unwrap_or_else(|| manifest.parent().unwrap()).to_path_buf()
}

fn cpp_digest() -> PathBuf {
    std::env::var("CAS_DIGEST_CPP")
        .map(PathBuf::from)
        .unwrap_or_else(|_| workspace_root().join("build/cas-digest"))
}

fn corpus_gen() -> PathBuf {
    workspace_root().join("tests/fixtures/gen_corpus.sh")
}

fn rust_digest(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_cas_digest"))
        .args(args)
        .output()
        .expect("run rust cas_digest");
    assert!(out.status.success(), "rust cas_digest failed: {}",
            String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("utf8 stdout")
}

fn cpp(args: &[&str]) -> String {
    let out = Command::new(cpp_digest())
        .args(args)
        .output()
        .expect("run C++ cas-digest (build it: cmake --build build --target cas-digest)");
    assert!(out.status.success(), "C++ cas-digest failed: {}",
            String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("utf8 stdout")
}

fn corpus() -> PathBuf {
    // cargo runs tests in parallel threads of ONE process; both tests share
    // this cached corpus at a fixed temp path. A plain check-then-generate
    // races (two threads both see c01_empty missing, both run gen_corpus.sh,
    // whose `rm -rf`/`ln -s` then collide). OnceLock makes the generate
    // exactly-once per process while keeping the shared cached corpus.
    static CORPUS: OnceLock<PathBuf> = OnceLock::new();
    CORPUS.get_or_init(|| {
        let dir = std::env::temp_dir().join("agentvfs-corpus");
        if !dir.join("c01_empty").exists() {
            let st = Command::new(corpus_gen())
                .arg(&dir)
                .status()
                .expect("run gen_corpus.sh");
            assert!(st.success());
        }
        dir
    }).clone()
}

#[test]
fn test1_v1_byte_exactness() {
    let corpus = corpus();
    for case in ["c01_empty", "c02_single", "c03_nested", "c04_symlink",
                 "c05_utf8", "c06_sort", "c07_10k", "c08_modes", "c09_nonutf8"] {
        let dir = corpus.join(case);
        let dir_s = dir.to_str().expect("corpus path utf8");
        let cpp_hash = cpp(&["--v1", dir_s]);
        let rust_hash = rust_digest(&["--v1", dir_s]);
        assert_eq!(cpp_hash, rust_hash, "{case}: root hashes diverge — \
                    diagnose by comparing serialized tree bodies, not hashes");
        // and again with the mutation ops applied (tombstone paths)
        if case == "c04_symlink" {
            let ops = corpus.join("ops1.txt");
            let cpp_m = cpp(&["--v1", "--apply", ops.to_str().unwrap(), dir_s]);
            let rust_m = rust_digest(&["--v1", "--apply", ops.to_str().unwrap(), dir_s]);
            assert_eq!(cpp_m, rust_m, "{case}+ops: root hashes diverge");
        }
    }
}

#[test]
fn test1b_spaced_write_content_matches_cpp() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let ops = tmp.path().join("ops.txt");
    std::fs::write(&ops, "write /message hello  world\n").unwrap();
    let args = [
        "--v1",
        "--apply",
        ops.to_str().unwrap(),
        src.to_str().unwrap(),
    ];

    assert_eq!(
        cpp(&args),
        rust_digest(&args),
        "write content with repeated spaces diverged"
    );
}

#[test]
fn test2_v1_read_compatibility() {
    // Rust reads a v1 store written by C++; compare full entry listings so a
    // mismatch localizes to a path.
    let corpus = corpus();
    for case in ["c03_nested", "c04_symlink", "c06_sort", "c08_modes"] {
        let dir = corpus.join(case);
        let store = std::env::temp_dir().join(format!("agentvfs-ximpl-{case}"));
        let _ = std::fs::remove_dir_all(&store);
        let s = store.to_str().unwrap();
        let root = cpp(&["--v1", "--store", s, dir.to_str().unwrap()]);
        let root = root.trim();
        let dump_cpp = cpp(&["--v1", "--rebuild", root, "--store", s, "--dump"]);
        let dump_rust = rust_digest(&["--v1", "--rebuild", root, "--store", s, "--dump"]);
        assert_eq!(dump_cpp, dump_rust, "{case}: entry listings diverge");
        let _ = std::fs::remove_dir_all(&store);
    }
}

#[test]
fn test2b_cpp_reads_rust_v2_store() {
    // Rust writes a v2 store; the C++ oracle rebuilds and dumps it; the
    // listings must agree on path/kind/mode (uid/gid/attrs ride along on the
    // C++ side after Task 15).
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("etc")).unwrap();
    std::fs::write(src.join("etc/issue"), b"v2 cross-check\n").unwrap();
    let store = tmp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let root = rust_digest(&["--v2", "--store", store.to_str().unwrap(),
                             src.to_str().unwrap()]);
    let dump_cpp = cpp(&["--v1", "--rebuild", root.trim(), "--store",
                         store.to_str().unwrap(), "--dump"]);
    let dump_rust = rust_digest(&["--v1", "--rebuild", root.trim(), "--store",
                                  store.to_str().unwrap(), "--dump"]);
    assert_eq!(dump_cpp, dump_rust);
}
