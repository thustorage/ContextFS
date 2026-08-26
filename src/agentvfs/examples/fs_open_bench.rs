//! p68 spike helper: drive pack-store opens from the command line.
//!
//! usage:
//!   fs_open_bench <store> --migrate
//!       One RW open (init_layout) + one tiny blob + write_ref: a v1
//!       index.snap is rewritten as v2 (heads only) and the due merge
//!       writes data.idx. Idempotent; a migrated store just gains one
//!       blob and one head seqno.
//!   fs_open_bench <store> --reps [N]
//!       N read-only opens (ObjectStore::new_pack_read_only), the
//!       memsnap-per-checkpoint open path. With
//!       AGENTVFS_FS_OPEN_TIMING=1 each open prints its phase line.
use agentvfs::object_store::ObjectStore;
use std::path::Path;

fn main() {
    let mut args = std::env::args().skip(1);
    let root = args.next().expect("usage: fs_open_bench <store> [--migrate|--reps N]");
    let mode = args.next().unwrap_or_else(|| "--reps".into());
    let root = Path::new(&root);
    match mode.as_str() {
        "--migrate" => {
            let s = ObjectStore::new_pack(root);
            s.init_layout().expect("init_layout");
            let h = s.write_blob(b"p68 migration warm-up").expect("write_blob");
            let pending: Vec<_> = s.drain_pending().into_iter().collect();
            s.fsync_pending(&pending).expect("fsync_pending");
            s.write_ref("main", &h).expect("write_ref");
            eprintln!("migrated: data.idx exists = {}", root.join("data.idx").exists());
        }
        "--reps" => {
            let n: u32 = args.next().unwrap_or_else(|| "5".into()).parse().expect("N");
            for i in 0..n {
                let _s = ObjectStore::new_pack_read_only(root).expect("read-only open");
                eprintln!("rep {i} done");
            }
        }
        other => panic!("unknown mode {other}"),
    }
}
