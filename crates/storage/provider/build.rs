//! Detect the optional execution API in the same headers used by librocksdb-sys.

use std::{env, path::PathBuf};

fn main() {
    println!("cargo::rustc-check-cfg=cfg(rocksdb_execution)");
    println!("cargo::rerun-if-env-changed=ROCKSDB_INCLUDE_DIR");
    println!("cargo::rerun-if-env-changed=ROCKSDB_LIB_DIR");
    if let (Some(include), Some(lib)) =
        (env::var_os("ROCKSDB_INCLUDE_DIR"), env::var_os("ROCKSDB_LIB_DIR"))
    {
        let header = PathBuf::from(include).join("rocksdb/execution.h");
        if header.is_file() {
            println!("cargo::rerun-if-changed={}", header.display());
            println!(
                "cargo::rerun-if-changed={}",
                PathBuf::from(lib).join("librocksdb.a").display()
            );
            println!("cargo::rustc-cfg=rocksdb_execution");
        }
    }
}
