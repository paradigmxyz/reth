use archive_primitives::{Result, WorkerPool, fuse::BinaryFuse16, mphf::PthashMphf, posting};

#[test]
fn ten_million_and_one_sequential_keys() -> Result<()> {
    let keys: Vec<u64> = (0..10_000_001).collect();
    let start = std::time::Instant::now();
    let f = BinaryFuse16::build(&keys)?;
    eprintln!(
        "10M+1 fuse took {:?} ram={}",
        start.elapsed(),
        f.ram_bytes()
    );
    assert!(f.ram_bytes() < 23_500_000);
    assert!(keys.iter().all(|&key| f.contains(key)));
    let pool = WorkerPool::new(4);
    let start = std::time::Instant::now();
    let mph = PthashMphf::build_parallel(&keys, &pool)?;
    eprintln!(
        "10M+1 mphf took {:?} ram={}",
        start.elapsed(),
        mph.ram_bytes()
    );
    let mut seen = vec![false; keys.len()];
    for &k in &keys {
        assert!(!std::mem::replace(&mut seen[mph.index(k) as usize], true));
    }
    Ok(())
}

#[test]
fn random_gap_distributions_and_damaged_bytes() -> Result<()> {
    let mut r = archive_primitives::Prng::from_seed(5469);
    let mut bytes = vec![];
    let mut decoded = vec![];
    for i in 0..if cfg!(debug_assertions) { 100 } else { 1300 } {
        let mut keys = vec![];
        let n = r.next_range(2000) + 65;
        let mut x = r.next_range(123456);
        let gap = 1u64 << r.next_range(51);
        for _ in 0..n {
            x += if r.next_range(100) < i % 101 {
                1 + r.next_range(gap)
            } else {
                1
            };
            keys.push(x);
        }
        posting::encode_postings(&keys, &mut bytes);
        posting::decode_postings(&bytes, &mut decoded)?;
        assert_eq!(keys, decoded);
        for _ in 0..64 {
            let target = r.next_range(x);
            let rank = keys.partition_point(|&v| v < target);
            assert_eq!(
                posting::lower_bound_and_rank(&bytes, target)?,
                (rank as u64, keys.get(rank).copied())
            );
            let ix = r.next_range(bytes.len() as u64) as usize;
            bytes[ix] ^= 255;
            // A mutation can produce another valid list, but must never panic.
            let _ = posting::lower_bound_and_rank(&bytes, target);
            let _ = posting::decode_postings(&bytes, &mut decoded);
            bytes[ix] ^= 255;
        }
    }
    Ok(())
}
