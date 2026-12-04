//! Executes fixture conversations against the harness HTTP endpoint.

use crate::{
    case::RpcTestCase,
    config::RunConfig,
    matcher,
    report::{Outcome, Report, TestResult},
    schema::SchemaCatalog,
    script,
};
use eyre::{eyre, Context, Result};
use futures_util::future::BoxFuture;
use reth_e2e_test_utils::testsuite::{actions::Action, Environment};
use reth_node_api::EngineTypes;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub(crate) struct RunRpcCompatTests {
    pub(crate) config: RunConfig,
    pub(crate) tests: Vec<RpcTestCase>,
    pub(crate) expected: BTreeSet<String>,
    pub(crate) schemas: Arc<SchemaCatalog>,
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
                    execute_test(&client, url.as_str(), test, &self.config, self.schemas.clone())
                        .await;
                // Transport and malformed-response failures must never be accepted by the baseline.
                let (outcome, detail) = match result {
                    Err(error) => (Outcome::Fail, Some(format!("{error:#}"))),
                    Ok(detail) => {
                        let outcome = match (detail.is_some(), self.expected.contains(&test.id)) {
                            (false, false) => Outcome::Pass,
                            (true, false) => Outcome::Fail,
                            (false, true) => Outcome::Xpass,
                            (true, true) => Outcome::Xfail,
                        };
                        (outcome, detail)
                    }
                };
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
            let revision = self.config.fixture.join("fixture-revision.txt");
            let fixture_revision = if revision.is_file() {
                reth_fs_util::read_to_string(revision)?.trim().to_owned()
            } else {
                format!("local:{}", self.config.fixture.display())
            };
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
    config: &RunConfig,
    schemas: Arc<SchemaCatalog>,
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
            .text()
            .await?;
        let actual =
            serde_json::from_str::<Value>(&response).wrap_err("RPC response is not JSON")?;
        if let Err(error) = matcher::compare(
            &actual,
            &exchange.expected,
            &exchange.request,
            test.spec_only || !test.script.is_empty(),
            config.check_error_data,
            &schemas,
        ) {
            failures.push(format!("exchange {}: {error:#}", index + 1));
        }
        messages.push(json!({"send": exchange.request}));
        messages.push(json!({"expected": exchange.expected, "response": actual}));
    }
    if !test.script.is_empty() {
        // Boa is synchronous and thread-local; keep it off Tokio's executor threads.
        let source = test.script.clone();
        let result = tokio::task::spawn_blocking(move || {
            script::evaluate(&source, &Value::Array(messages), schemas)
        })
        .await?;
        if let Err(error) = result {
            failures.push(format!("{error:#}"));
        }
    }
    Ok((!failures.is_empty()).then(|| failures.join("\n\n")))
}
