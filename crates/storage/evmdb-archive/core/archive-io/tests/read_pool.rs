//! Isolated process: allocation counts include all four worker threads.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
#![allow(clippy::unwrap_used)]
mod common;
use archive_io::{IoStats, ReadReq, UringReadPool};
use archive_primitives::{AllocGuard, CountingAllocator, Error, PAGE_SIZE, SECTOR_SIZE};
use common::{Dir, available};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

// Check the actual kernel descriptor flags, not just the requested config.
fn assert_read_only_direct(path: &std::path::Path, rings: usize) {
    let path = path.canonicalize().unwrap();
    let mut count = 0;
    for fd in fs::read_dir("/proc/self/fd").unwrap() {
        let fd = fd.unwrap();
        if fs::read_link(fd.path()).as_ref().ok() != Some(&path) {
            continue;
        }
        let info =
            fs::read_to_string(std::path::Path::new("/proc/self/fdinfo").join(fd.file_name()))
                .unwrap();
        let flags = info.lines().find_map(|l| l.strip_prefix("flags:")).unwrap();
        let flags = u32::from_str_radix(flags.trim(), 8).unwrap();
        assert_eq!(flags & 0o40003, 0o40000, "expected O_RDONLY | O_DIRECT");
        count += 1;
    }
    assert_eq!(count, rings);
}

#[test]
fn four_direct_rings_read_1024_sectors_without_allocating() {
    const S: usize = SECTOR_SIZE;
    const STRIDE: usize = S + 13;
    let root = Dir::new("read-pool");
    let names = [
        "epoch-0".to_string(),
        "epoch-1".to_string(),
        "epoch-2".to_string(),
    ];
    let files: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(id, name)| {
            let data: Vec<_> = (0..512 * S)
                .map(|i| (id * 79 + (i / S) * 31 + i % S + i / (256 * S)) as u8)
                .collect();
            let path = root.0.join(name);
            fs::write(&path, &data).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
            data
        })
        .collect();
    let Some(pool) = available(UringReadPool::new(&root.0, 4, 64, PAGE_SIZE, true)) else {
        return;
    };
    assert_eq!(pool.num_rings(), 4);
    pool.register_read_files(&names).unwrap();
    for name in &names {
        assert_read_only_direct(&root.0.join(name), 4);
    }
    let reqs: Vec<_> = (0..1024)
        .map(|i| ReadReq {
            file_idx: (i % names.len()) as u16,
            offset: ((i * 173 % 512) * S) as u64,
            len: S as u32,
        })
        .collect();
    let mut dst = vec![0xcd; (reqs.len() - 1) * STRIDE + S];
    let expected = IoStats {
        reads: 1024,
        read_bytes: (1024 * S) as u64,
        batches: 16,
        ..IoStats::default()
    };
    let guard = AllocGuard::enter("multi-ring direct sector waves");
    for _ in 0..4 {
        assert_eq!(
            pool.read_sectors_parallel(&reqs, &mut dst, STRIDE).unwrap(),
            expected
        );
    }
    guard.assert_zero();
    for (r, slot) in reqs.iter().zip(dst.chunks(STRIDE)) {
        let off = r.offset as usize;
        assert_eq!(&slot[..S], &files[r.file_idx as usize][off..off + S]);
        assert!(slot[S..].iter().all(|&b| b == 0xcd));
    }

    // Reject malformed requests before any worker writes to the output.
    let good = reqs[0];
    let mut out = [0xaa; 2 * S];
    for bad in [
        ReadReq {
            file_idx: 3,
            ..good
        },
        ReadReq { offset: 1, ..good },
        ReadReq {
            offset: u64::MAX,
            ..good
        },
        ReadReq { len: 0, ..good },
        ReadReq { len: 77, ..good },
    ] {
        assert!(
            pool.read_sectors_parallel(&[good, bad], &mut out, S)
                .is_err()
        );
    }
    assert!(
        pool.read_sectors_parallel(&[good; 2], &mut out, usize::MAX)
            .is_err()
    );
    assert!(
        pool.read_sectors_parallel(&[good; 2], &mut out[..2 * S - 1], S)
            .is_err()
    );
    assert!(
        pool.read_sectors_parallel(&[good; 2], &mut out, S - 1)
            .is_err()
    );
    assert_eq!(out, [0xaa; 2 * S]);
    assert_eq!(
        pool.read_sectors_parallel(&[], &mut [], 0).unwrap(),
        IoStats::default()
    );

    // EOF on one ring cannot leave other workers borrowing the output.
    let mut eof = reqs.clone();
    eof[0].offset = files[0].len() as u64;
    assert!(matches!(
        pool.read_sectors_parallel(&eof, &mut dst, STRIDE),
        Err(Error::Io { errno: 5, .. })
    ));
    dst.fill(0);
    assert!(
        pool.register_read_files(&[names[0].clone(), "missing".into()])
            .is_err()
    );
    assert!(!root.0.join("missing").exists());
    assert!(pool.read_sectors_parallel(&[good], &mut out, S).is_err());
    pool.register_read_files(&[names[2].clone()]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert_eq!(
        pool.read_sectors_parallel(&[good], &mut out, S)
            .unwrap()
            .reads,
        1
    );
    assert_eq!(&out[..S], &files[2][..S]);
    drop(pool);
    for name in &names {
        assert_read_only_direct(&root.0.join(name), 0);
    }
}
