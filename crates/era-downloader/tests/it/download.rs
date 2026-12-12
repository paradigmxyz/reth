//! Tests fetching a file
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
async fn test_getting_era1_file_url_after_fetching_file_list(url: &str) {
    let base_url = Url::from_str(url).unwrap();
    let folder = tempdir().unwrap();
    let folder = folder.path();
    let client = EraClient::new(StubClient, base_url.clone(), folder);

    client.fetch_file_list().await.unwrap();

    let expected_url = Some(base_url.join("mainnet-00000-5ec1ffb8.era1").unwrap());
    let actual_url = client.url(0).await.unwrap();

    assert_eq!(actual_url, expected_url);
}

#[test_case("https://mainnet.era1.nimbus.team/"; "nimbus")]
#[test_case("https://era1.ethportal.net/"; "ethportal")]
#[test_case("https://era.ithaca.xyz/era1/index.html"; "ithaca")]
#[reth_concurrency::test]
async fn test_getting_file_after_fetching_file_list(url: &str) {
    let base_url = Url::from_str(url).unwrap();
    let folder = tempdir().unwrap();
    let folder = folder.path();
    let mut client = EraClient::new(StubClient, base_url, folder);

    client.fetch_file_list().await.unwrap();

    let url = client.url(0).await.unwrap().unwrap();

    let expected_count = 0;
    let actual_count = client.files_count().await;
    assert_eq!(actual_count, expected_count);

    let path = client.download_to_file(url).await.unwrap();
    assert_eq!(reth_fs_util::read(path).unwrap(), crate::ERA1_MAINNET_0);

    let expected_count = 1;
    let actual_count = client.files_count().await;
    assert_eq!(actual_count, expected_count);
}

#[test_case(ERE_ETHPANDAOPS_URL; "ethpandaops")]
#[reth_concurrency::test]
async fn test_getting_ere_file_url_after_fetching_file_list(url: &str) {
    let base_url = Url::from_str(url).unwrap();
    let folder = tempdir().unwrap();
    let folder = folder.path();
    let client = EraClient::new(StubClient, base_url.clone(), folder);

    client.fetch_file_list().await.unwrap();

    let expected_url = Some(base_url.join("mainnet-00000-a6860fef.erae").unwrap());
    let actual_url = client.url(0).await.unwrap();

    assert_eq!(actual_url, expected_url);
}

#[test_case(ERE_ETHPANDAOPS_URL; "ethpandaops")]
#[reth_concurrency::test]
async fn test_getting_ere_file_after_fetching_file_list(url: &str) {
    let base_url = Url::from_str(url).unwrap();
    let folder = tempdir().unwrap();
    let folder = folder.path();
    let mut client = EraClient::new(StubClient, base_url, folder);

    client.fetch_file_list().await.unwrap();

    let url = client.url(0).await.unwrap().unwrap();

    let expected_count = 0;
    let actual_count = client.files_count().await;
    assert_eq!(actual_count, expected_count);

    client.download_to_file(url).await.unwrap();

    let expected_count = 1;
    let actual_count = client.files_count().await;
    assert_eq!(actual_count, expected_count);
}

#[test_case("https://mainnet.era.nimbus.team/"; "nimbus")]
#[reth_concurrency::test]
async fn test_getting_era_file_url_after_fetching_file_list(url: &str) {
    let base_url = Url::from_str(url).unwrap();
    let folder = tempdir().unwrap();
    let folder = folder.path();
    let client = EraClient::new(StubClient, base_url.clone(), folder);

    client.fetch_file_list().await.unwrap();

    let expected_url = Some(base_url.join("mainnet-00000-4b363db9.era").unwrap());
    let actual_url = client.url(0).await.unwrap();

    assert_eq!(actual_url, expected_url);
}
