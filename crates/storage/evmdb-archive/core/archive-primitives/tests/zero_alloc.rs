//! Keep the process-wide counting allocator isolated from concurrent tests.
use archive_primitives::{
    AllocGuard, CountingAllocator, Result, fuse::BinaryFuse16, lz4, mphf::PthashMphf, posting,
};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

#[test]
fn zero_allocation_lookups_and_slice_codecs() -> Result<()> {
    let blocks: Vec<_> = (0..10_000u64).map(|x| x * 3).collect();
    let mut encoded = Vec::new();
    posting::encode_postings(&blocks, &mut encoded);
    let mut compressed = vec![0; lz4::max_compressed_len(encoded.len())];
    let mut restored = vec![0; encoded.len()];
    let filter = BinaryFuse16::build(&blocks)?;
    let mphf = PthashMphf::build(&blocks)?;
    let mut lists = Vec::new();
    for n in [0, 1, 2, 64, 1024] {
        let values: Vec<u64> = (0..n).map(|i| i + i / 16 * 1024).collect();
        let mut bytes = Vec::new();
        posting::encode_postings(&values, &mut bytes);
        lists.push((values, bytes));
    }
    assert_eq!(encoded[0], 4);
    assert_eq!(lists[4].1[0], 5);
    let guard = AllocGuard::enter("rank + filter + MPHF + slice codecs");
    for &key in &blocks {
        assert!(filter.contains(key));
        assert!(mphf.index(key) < blocks.len() as u64);
    }
    for (values, bytes) in &lists {
        for target in 0..65536 {
            let rank = values.partition_point(|&x| x < target);
            assert_eq!(
                posting::lower_bound_and_rank(bytes, target)?,
                (rank as u64, values.get(rank).copied())
            );
        }
    }
    for target in 0..=30_000u64 {
        let rank = target.div_ceil(3);
        assert_eq!(
            posting::lower_bound_and_rank(&encoded, target)?,
            (rank, blocks.get(rank as usize).copied())
        );
    }
    let n = lz4::compress_into(&encoded, &mut compressed)?;
    assert_eq!(
        lz4::decompress_into(&compressed[..n], &mut restored)?,
        encoded.len()
    );
    assert_eq!(restored, encoded);
    guard.assert_zero();
    Ok(())
}
