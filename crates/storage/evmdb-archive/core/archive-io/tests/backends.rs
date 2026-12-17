#![allow(clippy::unwrap_used)]
use archive_io::*;
use archive_primitives::{Error, PAGE_SIZE, Refusal, SECTOR_SIZE};

const PAGE: u32 = PAGE_SIZE as u32;
const SECTOR: u32 = SECTOR_SIZE as u32;
fn sim() -> SimIo {
    SimIo::new(9, 4, PAGE_SIZE, FaultConfig::default()).unwrap()
}

#[test]
fn pool_and_batch_bounds() {
    assert!(AlignedPagePool::new(0, PAGE_SIZE).is_err());
    assert!(AlignedPagePool::new(2, SECTOR_SIZE).is_err());
    assert!(AlignedPagePool::new(65537, PAGE_SIZE).is_err());
    let mut pool = AlignedPagePool::new(4, PAGE_SIZE * 2).unwrap();
    for i in 0..4 {
        assert_eq!(pool.slot_mut_ptr(i) as usize % PAGE_SIZE, 0);
        assert_eq!(pool.slot(i), &[0; PAGE_SIZE * 2]);
    }
    let mut batch = SubmitBatch::with_capacity(1);
    let op = IoOp::read_sector(42, FileSlot(23), 512, 0);
    assert_eq!(op.len, SECTOR);
    assert!(op.is_sector_aligned());
    assert!(batch.push(op));
    assert!(!batch.push(op));
    assert_eq!(batch.as_slice(), &[op]);
    batch.clear();
    assert!(batch.is_empty());
    assert_eq!(batch.capacity(), 1);
}

fn exercise(io: &mut dyn IoEngine) {
    for bad in ["", ".", "..", "/absolute", "sub/file", "nul\0"] {
        assert!(io.open_file(bad, 0).is_err());
        assert!(!io.file_exists(bad));
    }
    let a = io.open_file("epoch", PAGE_SIZE as u64).unwrap();
    assert_eq!(io.file_len(a).unwrap(), PAGE_SIZE as u64);
    assert!(io.file_exists("epoch"));
    assert_eq!(io.list_files().unwrap(), ["epoch"]);
    let b = io.open_file("epoch", 1).unwrap();
    assert_ne!(a, b);
    assert_eq!(io.file_len(b).unwrap(), PAGE_SIZE as u64);
    for (i, sector) in io.buf_mut(0).chunks_mut(SECTOR_SIZE).enumerate() {
        sector.fill(10 + i as u8);
    }
    io.write_sync(a, 0, PAGE, 0).unwrap();
    io.fdatasync_sync(b).unwrap();
    io.reset_stats();
    let ops: [IoOp; 9] = std::array::from_fn(|i| {
        IoOp::read_sector(
            100 + i as u64,
            b,
            (i % 8 * SECTOR_SIZE) as u64,
            (i % 4) as u16,
        )
    });
    let mut out = [Completion::default(); 9];
    assert_eq!(io.read_batch(&ops, &mut out).unwrap(), 9);
    out.sort_unstable_by_key(|c| c.id);
    for (i, c) in out.iter().enumerate() {
        assert_eq!(c.id, 100 + i as u64);
        assert_eq!(c.res, SECTOR as i32);
    }
    for (i, value) in [10, 15, 16, 17].into_iter().enumerate() {
        assert_eq!(&io.buf(i as u16)[..SECTOR_SIZE], &[value; SECTOR_SIZE]);
    }
    assert_eq!(
        io.stats(),
        IoStats {
            reads: 9,
            read_bytes: 9 * SECTOR_SIZE as u64,
            batches: 3,
            ..IoStats::default()
        }
    );
    let before = io.stats();
    assert!(io.read_batch(&[IoOp::fdatasync(1, a)], &mut out).is_err());
    assert!(io.submit_and_wait(&ops[..2], &mut out[..1]).is_err());
    for bad in [
        IoOp::read(0, FileSlot(u16::MAX), 0, PAGE, 0),
        IoOp::read(0, a, u64::MAX, PAGE, 0),
        IoOp::read(0, a, 0, PAGE + SECTOR, 0),
        IoOp::read(0, a, 0, PAGE, 4),
    ] {
        assert!(
            io.submit_and_wait(&[IoOp::write(2, a, 0, PAGE, 0), bad], &mut out)
                .is_err()
        );
    }
    assert_eq!(io.stats(), before);
    io.truncate_file(b, 512).unwrap();
    assert_eq!(io.file_len(a).unwrap(), 512);
    assert!(matches!(
        io.read_sync(a, 0, PAGE, 0),
        Err(Error::Io { errno: 5, .. })
    ));
    io.remove_file("epoch").unwrap();
    assert!(!io.file_exists("epoch"));
    let new = io.open_file("epoch", 0).unwrap();
    assert_eq!(io.file_len(new).unwrap(), 0);
    io.buf_mut(0).fill(55);
    io.write_sync(new, 512, SECTOR, 0).unwrap();
    assert_eq!(io.file_len(new).unwrap(), 1024);
    io.read_sync(b, 0, SECTOR, 1).unwrap();
    assert_eq!(&io.buf(1)[..SECTOR_SIZE], &[10; SECTOR_SIZE]);
    io.close_file(a).unwrap();
    assert!(io.close_file(a).is_err());
    let reused = io.open_file("epoch", 0).unwrap();
    assert_eq!(reused, a);
    io.read_sync(reused, 512, SECTOR, 2).unwrap();
    assert_eq!(&io.buf(2)[..SECTOR_SIZE], &[55; SECTOR_SIZE]);
    for slot in [b, new, reused] {
        io.close_file(slot).unwrap();
    }
    io.remove_file("epoch").unwrap();
    assert!(io.list_files().unwrap().is_empty());
}

#[test]
fn simulator_contract_and_slot_limit() {
    let mut io = sim();
    io.set_faults(FaultConfig {
        reorder_bps: 10_000,
        ..FaultConfig::default()
    });
    exercise(&mut io);
    for i in 0..MAX_FILES {
        assert_eq!(io.open_file("epoch", 0).unwrap(), FileSlot(i as u16));
    }
    assert!(matches!(
        io.open_file("extra", 0),
        Err(Error::Refusal(Refusal::Full {
            capacity: MAX_FILES,
            ..
        }))
    ));
    assert!(!io.file_exists("extra"));
    io.close_file(FileSlot(1023)).unwrap();
    assert_eq!(io.open_file("extra", 0).unwrap(), FileSlot(1023));
}

#[cfg(unix)]
mod common;
#[cfg(unix)]
use common::Dir;

#[cfg(unix)]
#[test]
fn posix_contract_and_persistence() {
    let root = Dir::new("pread");
    let mut io = PreadIo::new(&root.0, 4, PAGE_SIZE, false).unwrap();
    exercise(&mut io);
    let slot = io.open_file("persist", 0).unwrap();
    io.buf_mut(3)[..3].copy_from_slice(b"abc");
    io.write_sync(slot, 1, 3, 3).unwrap();
    io.fdatasync_sync(slot).unwrap();
    drop(io);
    assert_eq!(std::fs::read(root.0.join("persist")).unwrap(), b"\0abc");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn uring_fixed_files_direct_io_and_qd256() {
    let root = Dir::new("uring");
    let cfg = UringConfig {
        buf_count: 4,
        sq_entries: 2,
        ..Default::default()
    };
    let Some(mut ring) = common::available(UringIo::new(&root.0, cfg)) else {
        return;
    };
    assert!(ring.buffers_registered());
    assert!(ring.files_registered());
    exercise(&mut ring);
    assert!(ring.files_registered());
    drop(ring);
    let mut io = UringIo::new(
        &root.0,
        UringConfig {
            direct_io: false,
            ..Default::default()
        },
    )
    .unwrap();
    let file = io.open_file("qd256", 0).unwrap();
    let ops: [IoOp; 256] = std::array::from_fn(|i| {
        io.buf_mut(i as u16).fill(i as u8);
        IoOp::write(i as u64, file, (i * PAGE_SIZE) as u64, PAGE, i as u16)
    });
    let mut out = [Completion::default(); 256];
    assert_eq!(io.submit_and_wait(&ops, &mut out).unwrap(), 256);
    assert!(out.iter().all(|c| c.res == PAGE as i32));
    io.fdatasync_sync(file).unwrap();
    let reads = ops.map(|op| IoOp::read(99, file, op.offset, PAGE, 255 - op.buf_idx));
    for _ in 0..3 {
        io.read_batch(&reads, &mut out).unwrap();
    }
    for i in 0..256 {
        assert_eq!(io.buf(255 - i), &[i as u8; PAGE_SIZE]);
    }
    assert_eq!(io.stats().writes, 256);
    assert_eq!(io.stats().reads, 768);
    assert_eq!(io.stats().syncs, 1);
}

fn crash_image(seed: u64) -> Vec<u8> {
    let mut io = sim();
    let a = io.open_file("sectors", 0).unwrap();
    for value in [0x33, 0x55] {
        io.buf_mut(0).fill(value);
        for page in 0..8 {
            io.write_sync(a, page * PAGE as u64, PAGE, 0).unwrap();
        }
        if value == 0x33 {
            io.fdatasync_sync(a).unwrap();
        }
    }
    assert!(
        io.durable_bytes("sectors")
            .unwrap()
            .iter()
            .all(|&v| v == 0x33)
    );
    io.set_faults(FaultConfig {
        torn_sector_bps: 10_000,
        ..FaultConfig::default()
    });
    io.crash_and_reboot(seed);
    assert!(io.file_len(a).is_err());
    assert!(io.buf(0).iter().all(|&x| x == 0));
    let data = io.durable_bytes("sectors").unwrap();
    assert_eq!(data.len(), 8 * PAGE_SIZE);
    for sector in data.as_chunks::<SECTOR_SIZE>().0 {
        assert!(*sector == [0x33; SECTOR_SIZE] || *sector == [0x55; SECTOR_SIZE]);
    }
    assert!(data.contains(&0x33) && data.contains(&0x55));
    data.to_vec()
}

#[test]
fn seeded_replay_tears_only_between_sectors() {
    for seed in 0..16 {
        assert_eq!(crash_image(seed), crash_image(seed));
    }
    assert_ne!(crash_image(1), crash_image(2));
}

#[test]
fn lost_creation_truncation_and_unsynced_data() {
    let mut io = sim();
    let a = io.open_file("a", 0).unwrap();
    io.buf_mut(0).fill(0xa1);
    io.write_sync(a, 0, PAGE, 0).unwrap();
    io.fdatasync_sync(a).unwrap();
    io.truncate_file(a, 13).unwrap();
    io.open_file("scratch", 4096).unwrap();
    assert!(io.durable_bytes("scratch").is_none());
    io.set_faults(FaultConfig {
        drop_unsynced_bps: 10_000,
        ..FaultConfig::default()
    });
    io.crash_and_reboot(34);
    assert_eq!(io.list_files().unwrap(), ["a"]);
    assert_eq!(io.durable_bytes("a").unwrap(), &[0xa1; PAGE_SIZE]);
    let a = io.open_file("a", 0).unwrap();
    io.truncate_file(a, 13).unwrap();
    io.truncate_file(a, PAGE as u64).unwrap();
    io.fdatasync_sync(a).unwrap();
    let data = io.durable_bytes("a").unwrap();
    assert_eq!(&data[..13], &[0xa1; 13]);
    assert!(data[13..].iter().all(|&v| v == 0));
    io.truncate_file(a, 100).unwrap();
    io.fdatasync_sync(a).unwrap();
    io.buf_mut(0).fill(5);
    io.write_sync(a, 0, PAGE, 0).unwrap();
    io.crash_and_reboot(36);
    let data = io.durable_bytes("a").unwrap();
    assert_eq!(data.len(), 100);
    assert_eq!(&data[..13], &[0xa1; 13]);
    assert!(data[13..].iter().all(|&v| v == 0));
    io.remove_file("a").unwrap();
    io.crash_and_reboot(37);
    assert!(!io.file_exists("a"));
}

#[test]
fn injected_eio_bitflips_and_crash_prefix() {
    let mut io = sim();
    let a = io.open_file("a", 0).unwrap();
    io.buf_mut(0).fill(7);
    io.write_sync(a, 0, PAGE, 0).unwrap();
    io.fdatasync_sync(a).unwrap();
    io.set_faults(FaultConfig {
        eio_bps: 10_000,
        ..FaultConfig::default()
    });
    assert!(matches!(
        io.fdatasync_sync(a),
        Err(Error::Io { errno: 5, .. })
    ));
    io.set_faults(FaultConfig {
        read_bitflip_bps: 10_000,
        ..FaultConfig::default()
    });
    io.read_sync(a, 0, PAGE, 1).unwrap();
    let bits: u32 = io.buf(1).iter().map(|&v| (v ^ 7).count_ones()).sum();
    assert_eq!(bits, 1);
    assert_eq!(io.durable_bytes("a").unwrap(), &[7; PAGE_SIZE]);
    assert!(io.corrupt_sector("a", 1, 512, 1).is_err());
    assert!(io.corrupt_sector("a", usize::MAX, 0, 1).is_err());
    io.corrupt_sector("a", 1, 3, 0x80).unwrap();
    assert_eq!(io.durable_bytes("a").unwrap()[515], 0x87);
    io.set_faults(FaultConfig {
        drop_unsynced_bps: 10_000,
        ..FaultConfig::default()
    });
    io.set_crash_after_ops(Some(1));
    io.buf_mut(0).fill(33);
    let ops = [IoOp::write(0, a, 0, PAGE, 0), IoOp::fdatasync(1, a)];
    let mut out = [Completion::default(); 2];
    assert_eq!(io.submit_and_wait(&ops, &mut out).unwrap(), 2);
    assert_eq!(out[0].res, PAGE as i32);
    assert_eq!(out[1].res, -5);
    assert!(io.is_crashed());
    assert!(io.open_file("b", 0).is_err());
    assert!(io.fdatasync_sync(a).is_err());
    io.crash_and_reboot(0);
    assert!(!io.is_crashed());
    assert!(io.fdatasync_sync(a).is_err());
    let a = io.open_file("a", 0).unwrap();
    io.read_sync(a, 0, PAGE, 1).unwrap();
    assert_eq!(io.buf(1)[515], 0x87);
    assert_eq!(io.buf(1)[516], 7);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn uneven_buffered_read_pool_and_invalid_config() {
    let root = Dir::new("buffered-pool");
    for (rings, qd, size) in [
        (0, 1, PAGE_SIZE),
        (33, 1, PAGE_SIZE),
        (1, 0, PAGE_SIZE),
        (1, 257, PAGE_SIZE),
        (3, 1, 511),
    ] {
        assert!(matches!(
            UringReadPool::new(&root.0, rings, qd, size, false),
            Err(Error::InvalidConfig(_))
        ));
    }
    let Some(pool) = common::available(UringReadPool::new(&root.0, 3, 2, PAGE_SIZE, false)) else {
        return;
    };
    std::fs::write(root.0.join("bytes"), b"abcdefghijklmno").unwrap();
    pool.register_read_files(&["bytes".into()]).unwrap();
    let reqs: Vec<_> = (0..7)
        .map(|i| ReadReq {
            file_idx: 0,
            offset: i,
            len: (i % 3 + 1) as u32,
        })
        .collect();
    let mut dst = [b'-'; 25];
    for _ in 0..128 {
        let stats = pool.read_sectors_parallel(&reqs, &mut dst, 4).unwrap();
        assert_eq!(
            stats,
            IoStats {
                reads: 7,
                read_bytes: 13,
                batches: 4,
                ..IoStats::default()
            }
        );
        assert_eq!(&dst, b"a---bc--cde-d---ef--fgh-g");
    }
}
