use alloy_primitives::hex::ToHexExt;
use futures_util::StreamExt;
use reth_era::era1::types::execution::MAX_BLOCKS_PER_ERA1;
use reth_era_downloader::{read_dir, read_era_dir};
use sha2::Digest;
use tokio::fs;

const CONTENTS_0: &[u8; 1] = b"a";
const CONTENTS_1: &[u8; 1] = b"b";

#[test_case::test_case(
    Ok(format!(
        "{}\n{}",
        sha2::Sha256::digest(CONTENTS_0).encode_hex(),
        sha2::Sha256::digest(CONTENTS_1).encode_hex()
    )),
    [
        Ok("mainnet-00000-5ec1ffb8.era1"),
        Ok("mainnet-00001-a5364e9a.era1"),
    ];
    "Reads all files successfully"
)]
#[test_case::test_case(
    Ok("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
    [
        Err("Checksum mismatch, \
            got: ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb, \
            expected: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        Err("Checksum mismatch, \
            got: 3e23e8160039594a33894f6564e1b1348bbd7a0088d42c4acb73eeaed59c009d, \
            expected: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
    ];
    "With invalid checksums fails"
)]
#[test_case::test_case(
    Ok(format!(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n{}",
        sha2::Sha256::digest(CONTENTS_1).encode_hex()
    )),
    [
        Err("Checksum mismatch, \
            got: ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb, \
            expected: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        Ok("mainnet-00001-a5364e9a.era1"),
    ];
    "With one invalid checksum partially fails"
)]
#[test_case::test_case(
    Err::<&str, _>("Missing file `checksums.txt` in the `dir`"),
    [
        Err("Checksum mismatch, \
            got: ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb, \
            expected: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        Ok("mainnet-00001-a5364e9a.era1"),
    ];
    "With missing checksums file fails"
)]
#[reth_concurrency::test]
async fn test_streaming_from_local_directory(
    checksums: Result<impl AsRef<[u8]>, &str>,
    expected: [Result<&str, &str>; 2],
) {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path().to_owned();

    if let Ok(checksums) = &checksums {
        fs::write(folder.join("checksums.txt"), checksums).await.unwrap();
    }
    fs::write(folder.join("mainnet-00000-5ec1ffb8.era1"), CONTENTS_0).await.unwrap();
    fs::write(folder.join("mainnet-00001-a5364e9a.era1"), CONTENTS_1).await.unwrap();

    let folder = folder.into_boxed_path();
    let actual = read_dir(folder.clone(), 0);

    match checksums {
        Ok(_) => match actual {
            Ok(mut stream) => {
                for expected in expected {
                    let actual = stream.next().await.unwrap();

                    match expected {
                        Ok(expected_file) => {
                            let actual_file = actual.expect("should be ok");
                            let expected_file = folder.join(expected_file).into_boxed_path();

                            assert_eq!(actual_file, expected_file)
                        }
                        Err(expected_err) => {
                            let actual_err = actual.expect_err("should be err").to_string();

                            assert_eq!(actual_err, expected_err)
                        }
                    }
                }
            }

            Err(err) => panic!("expected ok, got: {err:?}"),
        },
        Err(expected_err) => match actual {
            Ok(_) => panic!("should be err"),
            Err(actual_err) => assert_eq!(actual_err.to_string(), expected_err),
        },
    }
}

#[test_case::test_case(
    "mainnet-00000-a6860fef-noproofs.erae";
    "ERE profile postfix"
)]
#[test_case::test_case(
    "mainnet-00000-00001-5ec1ffb8.era1";
    "era count segment"
)]
#[test_case::test_case(
    "mainnet-00000-00001-5ec1ffb8-noproofs.ere";
    "ERE era count with profile postfix"
)]
#[reth_concurrency::test]
async fn test_streaming_from_local_directory_accepts_supported_filename_variants(file_name: &str) {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path().to_owned();

    let checksums = sha2::Sha256::digest(CONTENTS_0).encode_hex();
    fs::write(folder.join("checksums.txt"), checksums).await.unwrap();
    fs::write(folder.join(file_name), CONTENTS_0).await.unwrap();

    let folder = folder.into_boxed_path();
    let mut stream = read_dir(folder.clone(), 0).unwrap();

    let actual = stream.next().await.unwrap().expect("should be ok");
    assert_eq!(actual, folder.join(file_name).into_boxed_path());
    assert!(stream.next().await.is_none(), "no extra files should be streamed");
}

#[reth_concurrency::test]
async fn test_streaming_sparse_local_archives_matches_checksum_indices() {
    let dir = tempfile::tempdir().unwrap();
    let checksums = [b"a", b"b", b"c", b"d", b"e"]
        .map(|contents| sha2::Sha256::digest(contents).encode_hex())
        .join("\n");
    fs::write(dir.path().join("checksums.txt"), checksums).await.unwrap();

    let later = dir.path().join("mainnet-00004-aaaaaaaa.era1");
    let earlier = dir.path().join("mainnet-00002-bbbbbbbb.era1");
    for (path, contents) in [(&later, b"e"), (&earlier, b"c")] {
        fs::write(path, contents).await.unwrap();
    }

    let mut stream = read_dir(dir.path().to_owned(), MAX_BLOCKS_PER_ERA1 as u64).unwrap();
    assert_eq!(stream.next().await.unwrap().unwrap().as_ref(), earlier);
    assert_eq!(stream.next().await.unwrap().unwrap().as_ref(), later);
    assert!(stream.next().await.is_none());
}

#[reth_concurrency::test]
async fn test_duplicate_local_archive_does_not_consume_the_next_checksum() {
    let dir = tempfile::tempdir().unwrap();
    let checksums = [CONTENTS_0, CONTENTS_1]
        .map(|contents| sha2::Sha256::digest(contents).encode_hex())
        .join("\n");
    fs::write(dir.path().join("checksums.txt"), checksums).await.unwrap();
    for (name, contents) in [
        ("mainnet-00000-aaaaaaaa.era1", CONTENTS_0),
        ("mainnet-00000-bbbbbbbb.era1", CONTENTS_0),
        ("mainnet-00001-cccccccc.era1", CONTENTS_1),
    ] {
        fs::write(dir.path().join(name), contents).await.unwrap();
    }

    let mut stream = read_dir(dir.path().to_owned(), 0).unwrap();
    stream.next().await.unwrap().unwrap();
    assert_eq!(stream.next().await.unwrap().unwrap_err().to_string(), "Duplicate ERA file index 0");
    assert_eq!(
        stream.next().await.unwrap().unwrap().as_ref(),
        dir.path().join("mainnet-00001-cccccccc.era1")
    );
    assert!(stream.next().await.is_none());
}

/// Consensus `.era` files are streamed in ascending era order without requiring a `checksums.txt`,
/// and non-`.era` files in the directory are ignored.
#[test_case::test_case(
    // Written out of order to confirm the stream sorts by era number.
    &["mainnet-00001-40cf2f3c.era", "mainnet-00000-4b363db9.era"],
    &["mainnet-00000-4b363db9.era", "mainnet-00001-40cf2f3c.era"];
    "sorts by era number"
)]
#[test_case::test_case(
    // No `checksums.txt` required; execution-layer `.era1`/`.ere` and unrelated files are ignored.
    &[
        "mainnet-00000-4b363db9.era",
        "mainnet-00000-5ec1ffb8.era1",
        "mainnet-00000-a6860fef.ere",
        "unrelated.txt",
    ],
    &["mainnet-00000-4b363db9.era"];
    "ignores non-era files and needs no checksums"
)]
#[test_case::test_case(
    &["mainnet-00000-5ec1ffb8.era1"],
    &[];
    "no era files yields an empty stream"
)]
#[test_case::test_case(
    &["mainnet-00000-00001-4b363db9.era"],
    &["mainnet-00000-00001-4b363db9.era"];
    "accepts era count segment"
)]
#[reth_concurrency::test]
async fn test_streaming_era_from_local_directory(input: &[&str], expected: &[&str]) {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path().to_owned();

    for name in input {
        fs::write(folder.join(name), CONTENTS_0).await.unwrap();
    }

    let folder = folder.into_boxed_path();
    let mut stream = read_era_dir(folder.clone()).unwrap();

    for name in expected {
        let actual = stream.next().await.unwrap().expect("should be ok");
        assert_eq!(actual, folder.join(name).into_boxed_path());
    }
    assert!(stream.next().await.is_none(), "no extra files should be streamed");
}
