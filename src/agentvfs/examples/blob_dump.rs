//! blob_dump — host-side CAS blob extraction (debug tool): write a blob's
//! payload (chunked manifests reassembled) to stdout.
//!
//! usage: blob_dump <store-root> <hex-hash> > out

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use agentvfs::ObjectStore;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: blob_dump <store-root> <hex-hash>");
        return ExitCode::from(2);
    }
    let Some(hash) = agentvfs::hex_to_hash_strict(&args[2]) else {
        eprintln!("malformed hash: {}", args[2]);
        return ExitCode::from(2);
    };
    let store = match ObjectStore::new_pack_read_only(Path::new(&args[1])) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("blob_dump: open store: {e}");
            return ExitCode::FAILURE;
        }
    };
    match store.read_blob(&hash) {
        Ok(bytes) => {
            std::io::stdout().write_all(&bytes).expect("write stdout");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("blob_dump: read blob: {e}");
            ExitCode::FAILURE
        }
    }
}
