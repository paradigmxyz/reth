//! Executes fixture conversations against the harness HTTP endpoint.

use crate::{
    case::RpcTestCase,
    config::RunConfig,
    matcher,
    report::{Outcome, Report, TestResult},
    script,
};
use eyre::{eyre, Context, Result};
use futures_util::future::BoxFuture;
use reth_e2e_test_utils::testsuite::{actions::Action, Environment};
use reth_node_api::EngineTypes;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub(crate) struct RunRpcCompatTests {
    pub(crate) config: RunConfig,
    pub(crate) tests: Vec<RpcTestCase>,
    pub(crate) expected: BTreeSet<String>,
}

impl<Engine: EngineTypes> Action<Engine> for RunRpcCompatTests {
    fn execute<'a>(&'a mut self, env: &'a mut Environment<Engine>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(self.config.timeout_secs))
                .build()?;
            let url = env.node_clients[env.active_node_idx].rpc_url();
            let started = Instant::now();
            let mut results = Vec::new();
            for test in &self.tests {
                let test_started = Instant::now();
                let result =
                    execute_test(&client, url.as_str(), test, self.config.check_error_data).await;
                let (outcome, detail) = classify(result, self.expected.contains(&test.id));
                println!("{outcome:?} {}", test.id);
                if outcome.unexpected() &&
                    let Some(detail) = &detail
                {
                    eprintln!("{detail}");
                }
                results.push(TestResult {
                    id: test.id.clone(),
                    outcome,
                    duration_ms: test_started.elapsed().as_millis(),
                    detail,
                });
                if self.config.fail_fast && outcome.unexpected() {
                    break
                }
            }
            let fixture_revision = self
                .config
                .fixture_revision
                .clone()
                .unwrap_or_else(|| format!("local:{}", self.config.fixture.display()));
            let report =
                Report { fixture_revision, duration_ms: started.elapsed().as_millis(), results };
            report.write(&self.config.report_json, &self.config.report_junit)?;
            for outcome in [Outcome::Pass, Outcome::Fail, Outcome::Xfail, Outcome::Xpass] {
                println!(
                    "{outcome:?}: {}",
                    report.results.iter().filter(|result| result.outcome == outcome).count()
                );
            }
            if report.results.iter().any(|result| result.outcome.unexpected()) {
                return Err(eyre!("RPC compatibility run contained unexpected results"))
            }
            Ok(())
        })
    }
}

async fn execute_test(
    client: &reqwest::Client,
    url: &str,
    test: &RpcTestCase,
    check_error_data: bool,
) -> Result<Option<String>> {
    let mut messages = Vec::new();
    let mut failures = Vec::new();
    for (index, exchange) in test.exchanges.iter().enumerate() {
        let response = client
            .post(url)
            .header("content-type", "application/json")
            .body(exchange.request_raw.clone())
            .send()
            .await
            .wrap_err("RPC request failed")?
            .error_for_status()?
            .bytes()
            .await?;
        let actual =
            serde_json::from_slice::<Value>(&response).wrap_err("RPC response is not JSON")?;
        matcher::validate_envelope(&actual, &exchange.request)?;
        if let Some(error) = matcher::compare(
            &actual,
            &exchange.expected,
            &exchange.request,
            test.spec_only,
            check_error_data,
        )? {
            failures.push(format!("exchange {}: {error}", index + 1));
        }
        if !test.script.is_empty() {
            messages.push(json!({"send": exchange.request}));
            messages.push(json!({"expected": exchange.expected, "response": actual}));
        }
    }
    if !test.script.is_empty() {
        // Boa is synchronous and thread-local; keep it off Tokio's executor threads.
        let source = test.script.clone();
        let result =
            tokio::task::spawn_blocking(move || script::evaluate(&source, &Value::Array(messages)))
                .await??;
        if let Some(error) = result {
            failures.push(error);
        }
    }
    Ok((!failures.is_empty()).then(|| failures.join("\n\n")))
}

fn classify(result: Result<Option<String>>, expected: bool) -> (Outcome, Option<String>) {
    // Protocol and transport failures cannot be waived by the baseline.
    match result {
        Err(error) => (Outcome::Fail, Some(format!("{error:#}"))),
        Ok(detail) => {
            let outcome = match (detail.is_some(), expected) {
                (false, false) => Outcome::Pass,
                (true, false) => Outcome::Fail,
                (false, true) => Outcome::Xpass,
                (true, true) => Outcome::Xfail,
            };
            (outcome, detail)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::RpcExchange;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::timeout,
    };

    #[tokio::test]
    async fn distinguishes_protocol_failures_from_expected_mismatches() {
        let request =
            json!({"jsonrpc":"2.0","id":1,"method":"eth_maxPriorityFeePerGas","params":[]});
        let expected = json!({"jsonrpc":"2.0","id":1,"result":"0x1"});
        let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
        let invalid_utf8 = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"\xff\"}".to_vec();
        let cases = [
            (br#"{"jsonrpc":"2.0","id":2,"result":"0x1"}"#.to_vec(), false, "", Outcome::Fail),
            (br#"{"id":1,"result":"0x1"}"#.to_vec(), false, "", Outcome::Fail),
            (
                br#"{"jsonrpc":"2.0","id":1,"result":"0x1","error":{"code":-1,"message":"bad"}}"#
                    .to_vec(),
                false,
                "",
                Outcome::Fail,
            ),
            (br#"{"jsonrpc":"2.0","id":1,"error":{"code":-1}}"#.to_vec(), false, "", Outcome::Fail),
            (invalid_utf8, false, "", Outcome::Fail),
            (br#"{"jsonrpc":"2.0","id":1,"result":"0x2"}"#.to_vec(), false, "true", Outcome::Xfail),
            (br#"{"jsonrpc":"2.0","id":1,"result":"0x2"}"#.to_vec(), true, "true", Outcome::Xpass),
            (
                serde_json::to_vec(&expected).unwrap(),
                false,
                "throw Error('assertion failed')",
                Outcome::Xfail,
            ),
            (serde_json::to_vec(&expected).unwrap(), false, "true", Outcome::Xpass),
            (serde_json::to_vec(&expected).unwrap(), false, "Promise.resolve(1)", Outcome::Fail),
            (serde_json::to_vec(&expected).unwrap(), false, "const =", Outcome::Fail),
            (
                serde_json::to_vec(&expected).unwrap(),
                false,
                "Object.defineProperty(Object.prototype, 'error', { set() {} }); try { openrpc.isValid('unsupported', 1); } catch (_) {}",
                Outcome::Fail,
            ),
        ];
        for (body, spec_only, script, outcome) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut socket, _) =
                    timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
                let mut request = [0; 4096];
                timeout(Duration::from_secs(5), socket.read(&mut request)).await.unwrap().unwrap();
                let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                socket.write_all(header.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
                socket.shutdown().await.unwrap();
            });
            let test = RpcTestCase {
                id: "test".into(),
                spec_only,
                exchanges: vec![RpcExchange {
                    request_raw: request.to_string(),
                    request: request.clone(),
                    expected: expected.clone(),
                }],
                script: script.into(),
            };
            let result = execute_test(&client, &url, &test, false).await;
            assert_eq!(classify(result, true).0, outcome);
            timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
        }
        assert_eq!(classify(Ok(None), false), (Outcome::Pass, None));
        assert_eq!(
            classify(Ok(Some("mismatch".into())), false),
            (Outcome::Fail, Some("mismatch".into()))
        );
    }
}
