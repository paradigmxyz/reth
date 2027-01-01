//! Tests fetching a list of files
use crate::{StubClient, ERE_ETHPANDAOPS_URL};
use reqwest::Url;
use reth_era_downloader::EraClient;
use std::str::FromStr;
use tempfile::tempdir;
use test_case::test_case;

#[test_case("https://mainnet.era1.nimbus.team/"; "nimbus")]
#[test_case("https://era1.ethportal.net/"; "ethportal")]
#[test_case("https://era.ithaca.xyz/era1/index.html"; "ithaca")]
#[reth_concurrency::test]
async fn test_getting_era1_file_name_after_fetching_file_list(url: &str) {
    let url = Url::from_str(url).unwrap();
    let folder = tempdir().unwrap();
    let folder = folder.path();
    let client = EraClient::new(StubClient, url, folder);

    client.fetch_file_list().await.unwrap();

    let actual = client.number_to_file_name(600).await.unwrap();
    let expected = Some("mainnet-00600-a81ae85f.era1".to_owned());

    assert_eq!(actual, expected);
}

#[test_case(ERE_ETHPANDAOPS_URL; "ethpandaops")]
#[reth_concurrency::test]
async fn test_getting_ere_file_name_after_fetching_file_list(url: &str) {
    let url = Url::from_str(url).unwrap();
    let folder = tempdir().unwrap();
    let folder = folder.path();
    let client = EraClient::new(StubClient, url, folder);

    client.fetch_file_list().await.unwrap();

    let actual = client.number_to_file_name(1).await.unwrap();
    let expected = Some("mainnet-00001-05c64fc4.erae".to_owned());

    assert_eq!(actual, expected);
}

#[test_case("https://mainnet.era.nimbus.team/"; "nimbus")]
#[reth_concurrency::test]
async fn test_getting_era_file_name_after_fetching_file_list(url: &str) {
    let url = Url::from_str(url).unwrap();
    let folder = tempdir().unwrap();
    let folder = folder.path();
    let client = EraClient::new(StubClient, url, folder);

    client.fetch_file_list().await.unwrap();

    let actual = client.number_to_file_name(500).await.unwrap();
    let expected = Some("mainnet-00500-87109713.era".to_owned());

    assert_eq!(actual, expected);
}
