//! Fresh-input policy, isolated from execution, mutation, validation and verdicts.

use crate::{input, mix, Error};

pub(crate) fn generate(seed: u64) -> Result<String, Error> {
    input::generated(mix(seed))
}
