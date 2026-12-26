//! Models for the `blockchain_test_engine_reorg` fixture format.

use super::ReorgTest;
use crate::Error;
use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, Bytes, U256, U64};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

impl ReorgTest {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        let mut pending = vec![self.steps.as_slice()];
        while let Some(steps) = pending.pop() {
            for step in steps {
                let (outcomes, forkchoice) = match step {
                    Step::NewPayload { outcomes, .. } => (outcomes, false),
                    Step::ForkchoiceUpdated { outcomes, payload_attributes, .. } => {
                        if payload_attributes.is_none() &&
                            outcomes
                                .expect
                                .iter()
                                .any(|outcome| outcome.payload_id.as_deref() == Some("nonNull"))
                        {
                            return Err(Error::Assertion(
                                "nonNull payloadId requires payloadAttributes".into(),
                            ))
                        }
                        (outcomes, true)
                    }
                    Step::SendRawTransaction { expect, .. } => {
                        if expect.is_empty() ||
                            expect
                                .iter()
                                .any(|value| !matches!(value.as_str(), "accepted" | "rejected"))
                        {
                            return Err(Error::Assertion(
                                "sendRawTransaction requires accepted/rejected expectations".into(),
                            ))
                        }
                        continue
                    }
                    Step::AssertTxStatus { expect, .. } => {
                        if expect.is_empty() ||
                            expect.iter().any(|value| {
                                !matches!(value.as_str(), "included" | "pending" | "dropped")
                            })
                        {
                            return Err(Error::Assertion(
                                "assertTxStatus requires included/pending/dropped expectations"
                                    .into(),
                            ))
                        }
                        continue
                    }
                    _ => continue,
                };
                outcomes.validate(forkchoice)?;
                pending.extend(outcomes.branches.values().map(Vec::as_slice));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ReorgBlock {
    pub payload: PayloadRequest,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PayloadRequest {
    pub params: Vec<Value>,
    pub new_payload_version: U64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum Step {
    NewPayload {
        block: String,
        #[serde(flatten)]
        outcomes: Expected,
    },
    ForkchoiceUpdated {
        head: String,
        #[serde(default = "zero")]
        safe: String,
        #[serde(default = "zero")]
        finalized: String,
        version: U64,
        payload_attributes: Option<Value>,
        #[serde(flatten)]
        outcomes: Expected,
    },
    GetPayload {
        bind: String,
        version: U64,
        parent: String,
        #[serde(default)]
        transactions_include: Vec<TxRef>,
        #[serde(default)]
        transactions_exclude: Vec<TxRef>,
    },
    AssertHead {
        latest: Option<String>,
        safe: Option<String>,
        finalized: Option<String>,
    },
    AssertCanonical {
        blocks: BTreeMap<U64, Option<String>>,
    },
    AssertState {
        at: Option<String>,
        accounts: BTreeMap<Address, AccountExpectation>,
    },
    AssertReceipt {
        tx: TxRef,
        block: Option<String>,
        status: Option<U64>,
    },
    AssertLogs {
        address: Option<Address>,
        from_block: Option<BlockNumberOrTag>,
        to_block: Option<BlockNumberOrTag>,
        blocks: Vec<String>,
    },
    SendRawTransaction {
        tx: TxRef,
        #[serde(default = "accepted")]
        expect: Vec<String>,
    },
    AssertTxStatus {
        tx: TxRef,
        expect: Vec<String>,
        included_in: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
pub(crate) struct Expected {
    pub expect: Vec<Outcome>,
    #[serde(default)]
    pub branches: BTreeMap<String, Vec<Step>>,
}

impl Expected {
    pub(crate) fn validate(&self, forkchoice: bool) -> Result<(), Error> {
        if self.expect.is_empty() {
            return Err(Error::Assertion("step has no expected outcomes".into()))
        }
        let mut ids = BTreeSet::new();
        for outcome in &self.expect {
            if outcome
                .validation_error
                .as_deref()
                .is_some_and(|value| !matches!(value, "required" | "none")) ||
                outcome
                    .payload_id
                    .as_deref()
                    .is_some_and(|value| !matches!(value, "nonNull" | "null"))
            {
                return Err(Error::Assertion(format!(
                    "outcome {:?} has an unknown presence constraint",
                    outcome.id
                )))
            }
            if !ids.insert(&outcome.id) {
                return Err(Error::Assertion(format!("duplicate outcome id {:?}", outcome.id)))
            }
            let has_error = outcome.error_code.is_some() || outcome.any_error == Some(true);
            if has_error &&
                (outcome.status.is_some() ||
                    outcome.latest_valid_hash.is_some() ||
                    outcome.head_moved.is_some() ||
                    outcome.validation_error.is_some() ||
                    outcome.payload_id.is_some())
            {
                return Err(Error::Assertion(format!(
                    "outcome {:?} combines RPC error and response constraints",
                    outcome.id
                )))
            }
            if !has_error && outcome.status.is_none() && outcome.head_moved.is_none() {
                return Err(Error::Assertion(format!(
                    "outcome {:?} has no status, headMoved or error constraint",
                    outcome.id
                )))
            }
            if !forkchoice && (outcome.head_moved.is_some() || outcome.payload_id.is_some()) {
                return Err(Error::Assertion(
                    "newPayload cannot observe headMoved or payloadId".into(),
                ))
            }
        }
        if self.branches.keys().any(|id| !ids.contains(id)) {
            return Err(Error::Assertion("branch names an unknown outcome".into()))
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Outcome {
    pub id: String,
    pub disputed: Option<String>,
    pub status: Option<String>,
    pub latest_valid_hash: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_error_code")]
    pub error_code: Option<i64>,
    pub any_error: Option<bool>,
    pub head_moved: Option<bool>,
    pub validation_error: Option<String>,
    pub payload_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TxRef {
    pub block: String,
    #[serde(default)]
    pub index: U64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AccountExpectation {
    pub balance: Option<U256>,
    pub nonce: Option<U256>,
    pub storage: Option<BTreeMap<U256, U256>>,
    pub code: Option<Bytes>,
}

fn zero() -> String {
    "zero".to_string()
}

fn accepted() -> Vec<String> {
    vec!["accepted".to_string()]
}
