#![allow(clippy::unwrap_used)]

use archive_io::{Completion, FaultConfig, IoEngine, IoOp, SimIo};
#[cfg(unix)]
mod common;
#[cfg(unix)]
use archive_io::PreadIo;
#[cfg(unix)]
use common::Dir;

const QD: usize = 128;
const SIZE: usize = 65536;

fn round_trip(io: &mut dyn IoEngine) {
    let file = io.open_file("burst", (QD * SIZE) as u64).unwrap();
    let ops: [IoOp; QD] = std::array::from_fn(|i| {
        let buf = io.buf_mut(i as u16);
        assert_eq!(buf.len(), SIZE);
        assert_eq!(buf.as_ptr() as usize % 4096, 0);
        buf.fill(i as u8);
        IoOp::write(i as u64, file, (i * SIZE) as u64, SIZE as u32, i as u16)
    });
    let mut out = [Completion::default(); QD];
    assert_eq!(io.submit_and_wait(&ops, &mut out).unwrap(), QD);
    assert!(out.iter().all(|c| c.res == SIZE as i32));
    io.fdatasync_sync(file).unwrap();
    let reads = ops.map(|op| {
        let idx = QD as u16 - 1 - op.buf_idx;
        io.buf_mut(idx).fill(255);
        IoOp::read(op.id, file, op.offset, op.len, idx)
    });
    assert_eq!(io.read_batch(&reads, &mut out).unwrap(), QD);
    assert!(out.iter().all(|c| c.res == SIZE as i32));
    for op in reads {
        assert!(io.buf(op.buf_idx).iter().all(|&b| b == op.id as u8));
    }
    assert_eq!(io.stats().read_bytes, (QD * SIZE) as u64);
    assert_eq!(io.stats().write_bytes, (QD * SIZE) as u64);
}

#[test]
fn simulated_128_by_64k() {
    let mut io = SimIo::new(1, QD, SIZE, FaultConfig::default()).unwrap();
    round_trip(&mut io);
}

#[cfg(unix)]
#[test]
fn posix_128_by_64k() {
    let root = Dir::new("posix-burst");
    let mut io = PreadIo::new(
        &root.0,
        QD,
        SIZE,
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
    )
    .unwrap();
    round_trip(&mut io);
    let ro = io.open_file_ro("burst").unwrap();
    assert!(io.write_sync(ro, 0, SIZE as u32, 0).is_err());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn uring_direct_128_by_64k() {
    use archive_io::{UringConfig, UringIo};

    let root = Dir::new("uring-burst");
    let cfg = UringConfig {
        sq_entries: QD as u32,
        buf_count: QD,
        buf_size: SIZE,
        direct_io: true,
    };
    let Some(mut io) = common::available(UringIo::new(&root.0, cfg)) else {
        return;
    };
    eprintln!("8 MiB pool registered: {}", io.buffers_registered());
    assert!(io.files_registered());
    round_trip(&mut io);
    let ro = io.open_file_ro("burst").unwrap();
    assert!(io.write_sync(ro, 0, SIZE as u32, 0).is_err());
    io.read_sync(ro, SIZE as u64, SIZE as u32, 0).unwrap();
    assert!(io.buf(0).iter().all(|&b| b == 1));
}
