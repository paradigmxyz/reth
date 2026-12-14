//! Abstractions for working with execution payloads.
//!
//! This crate provides types and traits for execution and building payloads.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloy_primitives::Bytes;
use reth_chainspec::EthereumHardforks;
use reth_primitives_traits::{NodePrimitives, SealedBlock};

mod error;
pub use error::{
    EngineObjectValidationError, InvalidPayloadAttributesError, NewPayloadError,
    PayloadBuilderError, VersionSpecificValidationError,
};

mod traits;
pub use traits::{
    payload_id, BuildNextEnv, BuiltPayload, BuiltPayloadExecutedBlock, PayloadAttributes,
    PayloadAttributesBuilder,
};

mod payload;
pub use payload::{ExecutionPayload, PayloadOrAttributes};

/// Core trait that defines the associated types for working with execution payloads.
pub trait PayloadTypes: Send + Sync + Unpin + core::fmt::Debug + Clone + 'static {
    /// The format for execution payload data that can be processed and validated.
    ///
    /// This type represents the canonical format for block data that includes
    /// all necessary information for execution and validation.
    type ExecutionData: ExecutionPayload + From<Self::BuiltPayload>;
    /// The type representing a successfully built payload/block.
    type BuiltPayload: BuiltPayload + Clone + Unpin;

    /// Attributes that specify how a payload should be constructed.
    ///
    /// These attributes typically come from external sources (e.g., consensus layer over RPC such
    /// as the Engine API) and contain parameters like timestamp, fee recipient, and randomness.
    type PayloadAttributes: PayloadAttributes + Unpin;

    /// Converts a sealed block into the execution payload format.
    fn block_to_payload(
        block: SealedBlock<
            <<Self::BuiltPayload as BuiltPayload>::Primitives as NodePrimitives>::Block,
        >,
        bal: Option<Bytes>,
    ) -> Self::ExecutionData;
}

/// Validates the timestamp depending on the version called:
///
/// * If V2, this ensures that the payload timestamp is pre-Cancun.
/// * If V3, this ensures that the payload timestamp is within the Cancun timestamp.
/// * If V4, this ensures that the payload timestamp is within the Prague timestamp, and within the
///   Amsterdam timestamp for `engine_forkchoiceUpdatedV4` payload attributes.
/// * If V5, this ensures that the payload timestamp is within the Osaka timestamp, within the
///   Amsterdam timestamp for `engine_newPayloadV5` payloads, and within the Bogota timestamp for
///   `engine_forkchoiceUpdatedV5` payload attributes.
/// * If V6, this ensures that the payload timestamp is within the Amsterdam timestamp, and within
///   the Bogota timestamp for `engine_newPayloadV6` payloads.
///
/// Additionally, it ensures that `engine_getPayloadV4` is not used for an Osaka payload and that
/// staggered endpoint upgrades reject the next fork once a newer method version is required.
///
/// Otherwise, this will return [`EngineObjectValidationError::UnsupportedFork`].
pub fn validate_payload_timestamp(
    chain_spec: impl EthereumHardforks,
    version: EngineApiMessageVersion,
    timestamp: u64,
    kind: MessageValidationKind,
) -> Result<(), EngineObjectValidationError> {
    let is_cancun = chain_spec.is_cancun_active_at_timestamp(timestamp);
    if version.is_v2() && is_cancun {
        // From the Engine API spec:
        //
        // ### Update the methods of previous forks
        //
        // This document defines how Cancun payload should be handled by the [`Shanghai
        // API`](https://github.com/ethereum/execution-apis/blob/ff43500e653abde45aec0f545564abfb648317af/src/engine/shanghai.md).
        //
        // For the following methods:
        //
        // - [`engine_forkchoiceUpdatedV2`](https://github.com/ethereum/execution-apis/blob/ff43500e653abde45aec0f545564abfb648317af/src/engine/shanghai.md#engine_forkchoiceupdatedv2)
        // - [`engine_newPayloadV2`](https://github.com/ethereum/execution-apis/blob/ff43500e653abde45aec0f545564abfb648317af/src/engine/shanghai.md#engine_newpayloadV2)
        // - [`engine_getPayloadV2`](https://github.com/ethereum/execution-apis/blob/ff43500e653abde45aec0f545564abfb648317af/src/engine/shanghai.md#engine_getpayloadv2)
        //
        // a validation **MUST** be added:
        //
        // 1. Client software **MUST** return `-38005: Unsupported fork` error if the `timestamp` of
        //    payload or payloadAttributes is greater or equal to the Cancun activation timestamp.
        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    if version.is_v3() && !is_cancun {
        // From the Engine API spec:
        // <https://github.com/ethereum/execution-apis/blob/ff43500e653abde45aec0f545564abfb648317af/src/engine/cancun.md#specification-2>
        //
        // For `engine_getPayloadV3`:
        //
        // 1. Client software **MUST** return `-38005: Unsupported fork` error if the `timestamp` of
        //    the built payload does not fall within the time frame of the Cancun fork.
        //
        // For `engine_forkchoiceUpdatedV3`:
        //
        // 2. Client software **MUST** return `-38005: Unsupported fork` error if the
        //    `payloadAttributes` is set and the `payloadAttributes.timestamp` does not fall within
        //    the time frame of the Cancun fork.
        //
        // For `engine_newPayloadV3`:
        //
        // 2. Client software **MUST** return `-38005: Unsupported fork` error if the `timestamp` of
        //    the payload does not fall within the time frame of the Cancun fork.
        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    let is_prague = chain_spec.is_prague_active_at_timestamp(timestamp);
    if version.is_v3() && is_prague && kind != MessageValidationKind::PayloadAttributes {
        // From the Engine API spec:
        // <https://github.com/ethereum/execution-apis/blob/32fae20be73cdecc8881559682f533ec371e17d3/src/engine/prague.md#update-the-methods-of-previous-forks>
        //
        // For `engine_newPayloadV3` and `engine_getPayloadV3`:
        //
        // 1. Client software **MUST** return `-38005: Unsupported fork` error if the `timestamp` of
        //    payload is greater than or equal to the Prague activation timestamp.
        //
        // `engine_forkchoiceUpdatedV3` takes Prague payload attributes, so it is not subject to
        // this rule.
        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    if version.is_v4() && !is_prague {
        // From the Engine API spec:
        // <https://github.com/ethereum/execution-apis/blob/7907424db935b93c2fe6a3c0faab943adebe8557/src/engine/prague.md#specification-1>
        //
        // For `engine_getPayloadV4`:
        //
        // 1. Client software **MUST** return `-38005: Unsupported fork` error if the `timestamp` of
        //    the built payload does not fall within the time frame of the Prague fork.
        //
        // For `engine_forkchoiceUpdatedV4`:
        //
        // 2. Client software **MUST** return `-38005: Unsupported fork` error if the
        //    `payloadAttributes` is set and the `payloadAttributes.timestamp` does not fall within
        //    the time frame of the Prague fork.
        //
        // For `engine_newPayloadV4`:
        //
        // 2. Client software **MUST** return `-38005: Unsupported fork` error if the `timestamp` of
        //    the payload does not fall within the time frame of the Prague fork.
        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    let is_osaka = chain_spec.is_osaka_active_at_timestamp(timestamp);
    if version.is_v5() && !is_osaka {
        // From the Engine API spec:
        // <https://github.com/ethereum/execution-apis/blob/15399c2e2f16a5f800bf3f285640357e2c245ad9/src/engine/osaka.md#specification>
        //
        // For `engine_getPayloadV5`
        //
        // 1. Client software MUST return -38005: Unsupported fork error if the timestamp of the
        //    built payload does not fall within the time frame of the Osaka fork.
        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    let is_amsterdam = chain_spec.is_amsterdam_active_at_timestamp(timestamp);

    if !is_amsterdam &&
        matches!(
            (version, kind),
            (EngineApiMessageVersion::V4, MessageValidationKind::PayloadAttributes) |
                (EngineApiMessageVersion::V5, MessageValidationKind::Payload)
        )
    {
        // From the Engine API spec:
        // <https://github.com/ethereum/execution-apis/blob/main/src/engine/amsterdam.md>
        //
        // For `engine_newPayloadV5`:
        //
        // 1. Client software MUST return -38005: Unsupported fork error if the timestamp of the
        //    payload does not fall within the time frame of the Amsterdam fork.
        //
        // For `engine_forkchoiceUpdatedV4`:
        //
        // 2. payloadAttributes.timestamp does not fall within the time frame of the Amsterdam fork,
        //    return -38005: Unsupported fork on failure.
        //
        // `engine_getPayloadV5` is the Osaka method and is not subject to this rule.
        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    // Staggered endpoint upgrades must reject Amsterdam payloads until the Amsterdam-specific
    // method version is used.
    if is_amsterdam &&
        matches!(
            (version, kind),
            (EngineApiMessageVersion::V3, MessageValidationKind::PayloadAttributes) |
                (EngineApiMessageVersion::V4, MessageValidationKind::Payload) |
                (EngineApiMessageVersion::V5, MessageValidationKind::GetPayload)
        )
    {
        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    // `engine_getPayloadV4` MUST reject payloads with a timestamp >= Osaka.
    if version.is_v4() && kind == MessageValidationKind::GetPayload && is_osaka {
        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    if version.is_v6() && !is_amsterdam {
        // From the Engine API spec:
        // <https://github.com/ethereum/execution-apis/blob/15399c2e2f16a5f800bf3f285640357e2c245ad9/src/engine/osaka.md#specification>
        //
        // For `engine_getPayloadV6`
        //
        // 1. Client software MUST return -38005: Unsupported fork error if the timestamp of the
        //    built payload does not fall within the time frame of the Amsterdam fork.

        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    let is_bogota = chain_spec.is_bogota_active_at_timestamp(timestamp);

    // Staggered endpoint upgrades must reject Bogota payloads until the Bogota-specific method
    // version is used.
    //
    // From the Engine API spec:
    // <https://github.com/ethereum/execution-apis/blob/main/src/engine/bogota.md#update-the-methods-of-previous-forks>
    //
    // For `engine_newPayloadV5` and `engine_forkchoiceUpdatedV4`:
    //
    // 1. Client software MUST return -38005: Unsupported fork error if the timestamp of payload is
    //    greater than or equal to the Bogota activation timestamp.
    if is_bogota &&
        matches!(
            (version, kind),
            (EngineApiMessageVersion::V4, MessageValidationKind::PayloadAttributes) |
                (EngineApiMessageVersion::V5, MessageValidationKind::Payload)
        )
    {
        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    if !is_bogota &&
        matches!(
            (version, kind),
            (EngineApiMessageVersion::V5, MessageValidationKind::PayloadAttributes) |
                (EngineApiMessageVersion::V6, MessageValidationKind::Payload)
        )
    {
        // From the Engine API spec:
        // <https://github.com/ethereum/execution-apis/blob/main/src/engine/bogota.md>
        //
        // For `engine_newPayloadV6`:
        //
        // 1. Client software MUST return -38005: Unsupported fork error if the timestamp of the
        //    payload does not fall within the time frame of the Bogota fork.
        //
        // For `engine_forkchoiceUpdatedV5`:
        //
        // 2. Client software MUST return -38005: Unsupported fork error if the payloadAttributes is
        //    set and the payloadAttributes.timestamp does not fall within the time frame of the
        //    Bogota fork.
        return Err(EngineObjectValidationError::UnsupportedFork)
    }

    Ok(())
}

/// Validates the presence of the `block access list` field for the engine method version.
///
/// `engine_newPayloadV5` and `engine_newPayloadV6` take an `ExecutionPayloadV4`, so the field must
/// be [Some]; every other method must leave it [None]. Presence does not depend on the payload
/// timestamp, so a well-formed payload outside the method's fork reaches the fork check in
/// [`validate_payload_timestamp`] and fails with `-38005: Unsupported fork`.
pub fn validate_block_access_list_presence(
    version: EngineApiMessageVersion,
    message_validation_kind: MessageValidationKind,
    has_block_access_list: bool,
) -> Result<(), EngineObjectValidationError> {
    match version {
        EngineApiMessageVersion::V1 |
        EngineApiMessageVersion::V2 |
        EngineApiMessageVersion::V3 |
        EngineApiMessageVersion::V4 => {
            if has_block_access_list {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::BlockAccessListNotSupported))
            }
        }

        EngineApiMessageVersion::V5 => {
            if message_validation_kind == MessageValidationKind::Payload {
                if !has_block_access_list {
                    return Err(message_validation_kind
                        .to_error(VersionSpecificValidationError::NoBlockAccessListPostAmsterdam))
                }
            } else if has_block_access_list {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::BlockAccessListNotSupported))
            }
        }

        EngineApiMessageVersion::V6 => {
            if !has_block_access_list {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::NoBlockAccessListPostAmsterdam))
            }
        }
    };

    Ok(())
}

/// Validates the presence of the `slot number` field for the engine method version.
///
/// `engine_newPayloadV5`, `engine_newPayloadV6`, `engine_forkchoiceUpdatedV4` and
/// `engine_forkchoiceUpdatedV5` carry the field, so it must be [Some] for them; every other method
/// must leave it [None]. Presence does not depend on the payload timestamp, so a well-formed
/// request outside the method's fork reaches the fork check in [`validate_payload_timestamp`] and
/// fails with `-38005: Unsupported fork`.
pub fn validate_slot_number_presence(
    version: EngineApiMessageVersion,
    message_validation_kind: MessageValidationKind,
    has_slot_number: bool,
) -> Result<(), EngineObjectValidationError> {
    match version {
        EngineApiMessageVersion::V1 | EngineApiMessageVersion::V2 | EngineApiMessageVersion::V3 => {
            if has_slot_number {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::SlotNumberNotSupported))
            }
        }

        EngineApiMessageVersion::V4 => {
            if message_validation_kind == MessageValidationKind::PayloadAttributes {
                if !has_slot_number {
                    return Err(message_validation_kind
                        .to_error(VersionSpecificValidationError::NoSlotNumberPostAmsterdam))
                }
            } else if has_slot_number {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::SlotNumberNotSupported))
            }
        }

        EngineApiMessageVersion::V5 => {
            if matches!(
                message_validation_kind,
                MessageValidationKind::Payload | MessageValidationKind::PayloadAttributes
            ) {
                if !has_slot_number {
                    return Err(message_validation_kind
                        .to_error(VersionSpecificValidationError::NoSlotNumberPostAmsterdam))
                }
            } else if has_slot_number {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::SlotNumberNotSupported))
            }
        }

        EngineApiMessageVersion::V6 => {
            if !has_slot_number {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::NoSlotNumberPostAmsterdam))
            }
        }
    };

    Ok(())
}

/// Validates the presence of the `target gas limit` field in payload attributes.
///
/// The attributes of `engine_forkchoiceUpdatedV4` and `engine_forkchoiceUpdatedV5` include the
/// field, so it must be [Some] for them. A missing field is a structural error and fails with
/// `-38003: Invalid payload attributes`.
pub fn validate_target_gas_limit_presence(
    version: EngineApiMessageVersion,
    message_validation_kind: MessageValidationKind,
    has_target_gas_limit: bool,
) -> Result<(), EngineObjectValidationError> {
    if message_validation_kind == MessageValidationKind::PayloadAttributes &&
        matches!(version, EngineApiMessageVersion::V4 | EngineApiMessageVersion::V5) &&
        !has_target_gas_limit
    {
        return Err(message_validation_kind
            .to_error(VersionSpecificValidationError::NoTargetGasLimitPostAmsterdam))
    }

    Ok(())
}

/// Validates the presence of `withdrawals` for the engine method version.
///
/// V1 forbids withdrawals. V2 supports both Paris and Shanghai payloads, so withdrawals must be
/// present exactly when Shanghai is active. V3 and later require withdrawals regardless of the
/// timestamp, allowing complete requests outside the method's fork to reach the timeframe check.
pub fn validate_withdrawals_presence<T: EthereumHardforks>(
    chain_spec: &T,
    version: EngineApiMessageVersion,
    message_validation_kind: MessageValidationKind,
    timestamp: u64,
    has_withdrawals: bool,
) -> Result<(), EngineObjectValidationError> {
    match version {
        EngineApiMessageVersion::V1 => {
            if has_withdrawals {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::WithdrawalsNotSupportedInV1))
            }
        }
        EngineApiMessageVersion::V2 => {
            let is_shanghai_active = chain_spec.is_shanghai_active_at_timestamp(timestamp);
            if is_shanghai_active && !has_withdrawals {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::NoWithdrawalsPostShanghai))
            }
            if !is_shanghai_active && has_withdrawals {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::HasWithdrawalsPreShanghai))
            }
        }
        EngineApiMessageVersion::V3 |
        EngineApiMessageVersion::V4 |
        EngineApiMessageVersion::V5 |
        EngineApiMessageVersion::V6 => {
            if !has_withdrawals {
                return Err(message_validation_kind
                    .to_error(VersionSpecificValidationError::NoWithdrawalsPostShanghai))
            }
        }
    };

    Ok(())
}

/// Validate the presence of the `parentBeaconBlockRoot` field according to the given timestamp.
/// This method is meant to be used with either a `payloadAttributes` field or a full payload, with
/// the `engine_forkchoiceUpdated` and `engine_newPayload` methods respectively.
///
/// After Cancun, the `parentBeaconBlockRoot` field must be [Some].
/// Before Cancun, the `parentBeaconBlockRoot` field must be [None].
///
/// If the engine API message version is V1 or V2, and the timestamp is post-Cancun, then this will
/// return [`EngineObjectValidationError::UnsupportedFork`].
///
/// If the timestamp is before the Cancun fork and the engine API message version is V3, then this
/// will return [`EngineObjectValidationError::UnsupportedFork`].
///
/// If the engine API message version is V3, but the `parentBeaconBlockRoot` is [None], then
/// this will return [`VersionSpecificValidationError::NoParentBeaconBlockRootPostCancun`].
///
/// This implements the following Engine API spec rules:
///
/// 1. Client software **MUST** check that provided set of parameters and their fields strictly
///    matches the expected one and return `-32602: Invalid params` error if this check fails. Any
///    field having `null` value **MUST** be considered as not provided.
///
/// For `engine_forkchoiceUpdatedV3`:
///
/// 1. Client software **MUST** check that provided set of parameters and their fields strictly
///    matches the expected one and return `-32602: Invalid params` error if this check fails. Any
///    field having `null` value **MUST** be considered as not provided.
///
/// 2. Extend point (7) of the `engine_forkchoiceUpdatedV1` specification by defining the following
///    sequence of checks that **MUST** be run over `payloadAttributes`:
///     1. `payloadAttributes` matches the `PayloadAttributesV3` structure, return `-38003: Invalid
///        payload attributes` on failure.
///     2. `payloadAttributes.timestamp` falls within the time frame of the Cancun fork, return
///        `-38005: Unsupported fork` on failure.
///     3. `payloadAttributes.timestamp` is greater than `timestamp` of a block referenced by
///        `forkchoiceState.headBlockHash`, return `-38003: Invalid payload attributes` on failure.
///     4. If any of the above checks fails, the `forkchoiceState` update **MUST NOT** be rolled
///        back.
///
/// For `engine_newPayloadV3`:
///
/// 2. Client software **MUST** return `-38005: Unsupported fork` error if the `timestamp` of the
///    payload does not fall within the time frame of the Cancun fork.
///
/// For `engine_newPayloadV4`:
///
/// 2. Client software **MUST** return `-38005: Unsupported fork` error if the `timestamp` of the
///    payload does not fall within the time frame of the Prague fork.
///
/// Returning the right error code (ie, if the client should return `-38003: Invalid payload
/// attributes` is handled by the `message_validation_kind` parameter. If the parameter is
/// `MessageValidationKind::Payload`, then the error code will be `-32602: Invalid params`. If the
/// parameter is `MessageValidationKind::PayloadAttributes`, then the error code will be `-38003:
/// Invalid payload attributes`.
pub fn validate_parent_beacon_block_root_presence<T: EthereumHardforks>(
    chain_spec: &T,
    version: EngineApiMessageVersion,
    validation_kind: MessageValidationKind,
    timestamp: u64,
    has_parent_beacon_block_root: bool,
) -> Result<(), EngineObjectValidationError> {
    // 1. Client software **MUST** check that provided set of parameters and their fields strictly
    //    matches the expected one and return `-32602: Invalid params` error if this check fails.
    //    Any field having `null` value **MUST** be considered as not provided.
    //
    // For `engine_forkchoiceUpdatedV3`:
    //
    // 2. Extend point (7) of the `engine_forkchoiceUpdatedV1` specification by defining the
    //    following sequence of checks that **MUST** be run over `payloadAttributes`:
    //     1. `payloadAttributes` matches the `PayloadAttributesV3` structure, return `-38003:
    //        Invalid payload attributes` on failure.
    //     2. `payloadAttributes.timestamp` falls within the time frame of the Cancun fork, return
    //        `-38005: Unsupported fork` on failure.
    //     3. `payloadAttributes.timestamp` is greater than `timestamp` of a block referenced by
    //        `forkchoiceState.headBlockHash`, return `-38003: Invalid payload attributes` on
    //        failure.
    //     4. If any of the above checks fails, the `forkchoiceState` update **MUST NOT** be rolled
    //        back.
    match version {
        EngineApiMessageVersion::V1 | EngineApiMessageVersion::V2 => {
            if has_parent_beacon_block_root {
                return Err(validation_kind.to_error(
                    VersionSpecificValidationError::ParentBeaconBlockRootNotSupportedBeforeV3,
                ))
            }
        }
        EngineApiMessageVersion::V3 |
        EngineApiMessageVersion::V4 |
        EngineApiMessageVersion::V5 |
        EngineApiMessageVersion::V6 => {
            if !has_parent_beacon_block_root {
                return Err(validation_kind
                    .to_error(VersionSpecificValidationError::NoParentBeaconBlockRootPostCancun))
            }
        }
    };

    // For `engine_forkchoiceUpdatedV3`:
    //
    // 2. Client software **MUST** return `-38005: Unsupported fork` error if the
    //    `payloadAttributes` is set and the `payloadAttributes.timestamp` does not fall within the
    //    time frame of the Cancun fork.
    //
    // For `engine_newPayloadV3`:
    //
    // 2. Client software **MUST** return `-38005: Unsupported fork` error if the `timestamp` of the
    //    payload does not fall within the time frame of the Cancun fork.
    validate_payload_timestamp(chain_spec, version, timestamp, validation_kind)?;

    Ok(())
}

/// A type that represents whether or not we are validating a payload or payload attributes.
///
/// This is used to ensure that the correct error code is returned when validating the payload or
/// payload attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageValidationKind {
    /// We are validating fields of a payload attributes.
    /// This corresponds to `engine_forkchoiceUpdated`.
    PayloadAttributes,
    /// We are validating fields of a payload.
    /// This corresponds to `engine_newPayload`.
    Payload,
    /// We are validating a built payload.
    /// This corresponds to `engine_getPayload`.
    GetPayload,
}

impl MessageValidationKind {
    /// Returns an `EngineObjectValidationError` based on the given
    /// `VersionSpecificValidationError` and the current validation kind.
    pub const fn to_error(
        self,
        error: VersionSpecificValidationError,
    ) -> EngineObjectValidationError {
        match self {
            // Both NewPayload and GetPayload errors are treated as generic Payload validation
            // errors
            Self::Payload | Self::GetPayload => EngineObjectValidationError::Payload(error),
            Self::PayloadAttributes => EngineObjectValidationError::PayloadAttributes(error),
        }
    }
}

/// Validates the presence or exclusion of fork-specific fields based on the ethereum execution
/// payload, or payload attributes, and the message version.
///
/// The object being validated is provided by the [`PayloadOrAttributes`] argument, which can be
/// either an execution payload, or payload attributes.
///
/// The version is provided by the [`EngineApiMessageVersion`] argument.
pub fn validate_version_specific_fields<Payload, Type, T>(
    chain_spec: &T,
    version: EngineApiMessageVersion,
    payload_or_attrs: PayloadOrAttributes<'_, Payload, Type>,
) -> Result<(), EngineObjectValidationError>
where
    Payload: ExecutionPayload,
    Type: PayloadAttributes,
    T: EthereumHardforks,
{
    // BAL only exists in ExecutionPayload, not PayloadAttributes (EIP-7928)
    if let PayloadOrAttributes::ExecutionPayload(_) = payload_or_attrs {
        validate_block_access_list_presence(
            version,
            payload_or_attrs.message_validation_kind(),
            payload_or_attrs.block_access_list().is_some(),
        )?;
    }

    validate_slot_number_presence(
        version,
        payload_or_attrs.message_validation_kind(),
        payload_or_attrs.slot_number().is_some(),
    )?;

    validate_target_gas_limit_presence(
        version,
        payload_or_attrs.message_validation_kind(),
        payload_or_attrs.target_gas_limit().is_some(),
    )?;

    validate_withdrawals_presence(
        chain_spec,
        version,
        payload_or_attrs.message_validation_kind(),
        payload_or_attrs.timestamp(),
        payload_or_attrs.withdrawals().is_some(),
    )?;
    validate_parent_beacon_block_root_presence(
        chain_spec,
        version,
        payload_or_attrs.message_validation_kind(),
        payload_or_attrs.timestamp(),
        payload_or_attrs.parent_beacon_block_root().is_some(),
    )
}

/// The version of Engine API message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum EngineApiMessageVersion {
    /// Version 1
    V1 = 1,
    /// Version 2
    ///
    /// Added in the Shanghai hardfork.
    V2 = 2,
    /// Version 3
    ///
    /// Added in the Cancun hardfork.
    V3 = 3,
    /// Version 4
    ///
    /// Added in the Prague hardfork.
    #[default]
    V4 = 4,
    /// Version 5
    ///
    /// Added in the Osaka hardfork.
    V5 = 5,
    /// Version 6
    ///
    /// Added in the Amsterdam hardfork.
    V6 = 6,
}

impl EngineApiMessageVersion {
    /// Returns true if the version is V1.
    pub const fn is_v1(&self) -> bool {
        matches!(self, Self::V1)
    }

    /// Returns true if the version is V2.
    pub const fn is_v2(&self) -> bool {
        matches!(self, Self::V2)
    }

    /// Returns true if the version is V3.
    pub const fn is_v3(&self) -> bool {
        matches!(self, Self::V3)
    }

    /// Returns true if the version is V4.
    pub const fn is_v4(&self) -> bool {
        matches!(self, Self::V4)
    }

    /// Returns true if the version is V5.
    pub const fn is_v5(&self) -> bool {
        matches!(self, Self::V5)
    }

    /// Returns true if the version is V6.
    pub const fn is_v6(&self) -> bool {
        matches!(self, Self::V6)
    }

    /// Returns the method name for the given version.
    pub const fn method_name(&self) -> &'static str {
        match self {
            Self::V1 => "engine_newPayloadV1",
            Self::V2 => "engine_newPayloadV2",
            Self::V3 => "engine_newPayloadV3",
            Self::V4 => "engine_newPayloadV4",
            Self::V5 | Self::V6 => "engine_newPayloadV5",
        }
    }
}

/// Determines how we should choose the payload to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PayloadKind {
    /// Returns the next best available payload (the earliest available payload).
    /// This does not wait for a real for pending job to finish if there's no best payload yet and
    /// is allowed to race various payload jobs (empty, pending best) against each other and
    /// returns whichever job finishes faster.
    ///
    /// This should be used when it's more important to return a valid payload as fast as possible.
    /// For example, the engine API timeout for `engine_getPayload` is 1s and clients should rather
    /// return an empty payload than indefinitely waiting for the pending payload job to finish and
    /// risk missing the deadline.
    #[default]
    Earliest,
    /// Only returns once we have at least one built payload.
    ///
    /// Compared to [`PayloadKind::Earliest`] this does not race an empty payload job against the
    /// already in progress one, and returns the best available built payload or awaits the job in
    /// progress.
    WaitForPending,
}

/// Validates that execution requests are valid according to Engine API specification.
///
/// `executionRequests`: `Array of DATA` - List of execution layer triggered requests. Each list
/// element is a `requests` byte array as defined by [EIP-7685](https://eips.ethereum.org/EIPS/eip-7685).
/// The first byte of each element is the `request_type` and the remaining bytes are the
/// `request_data`. Elements of the list **MUST** be ordered by `request_type` in ascending order.
/// Elements with empty `request_data` **MUST** be excluded from the list. If any element is out of
/// order, has a length of 1-byte or shorter, or more than one element has the same type byte,
/// client software **MUST** return `-32602: Invalid params` error.
pub fn validate_execution_requests(requests: &[Bytes]) -> Result<(), EngineObjectValidationError> {
    let mut last_request_type = None;
    for request in requests {
        if request.len() <= 1 {
            return Err(EngineObjectValidationError::InvalidParams("EmptyExecutionRequest".into()))
        }

        let request_type = request[0];
        if Some(request_type) < last_request_type {
            return Err(EngineObjectValidationError::InvalidParams(
                "OutOfOrderExecutionRequest".into(),
            ))
        }

        if Some(request_type) == last_request_type {
            return Err(EngineObjectValidationError::InvalidParams(
                "DuplicatedExecutionRequestType".into(),
            ))
        }

        last_request_type = Some(request_type);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use reth_chainspec::{ChainSpecBuilder, EthereumHardfork, ForkCondition};

    #[test]
    fn version_ord() {
        assert!(EngineApiMessageVersion::V4 > EngineApiMessageVersion::V3);
    }

    #[test]
    fn validate_osaka_get_payload_restrictions() {
        // Osaka activates at timestamp 1000
        let osaka_activation = 1000;
        let chain_spec = ChainSpecBuilder::mainnet()
            .with_fork(EthereumHardfork::Prague, ForkCondition::Timestamp(0))
            .with_fork(EthereumHardfork::Osaka, ForkCondition::Timestamp(osaka_activation))
            .build();

        // Osaka is Active + V4 + GetPayload
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V4,
            osaka_activation,
            MessageValidationKind::GetPayload,
        );
        assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

        // Osaka is Active + V4 + Payload (NewPayload)
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V4,
            osaka_activation,
            MessageValidationKind::Payload,
        );
        assert_matches!(res, Ok(()));
    }

    #[test]
    fn validate_prague_v3_restrictions() {
        // Prague activates at timestamp 1000
        let prague_activation = 1000;
        let chain_spec = ChainSpecBuilder::mainnet()
            .with_fork(EthereumHardfork::Cancun, ForkCondition::Timestamp(0))
            .with_fork(EthereumHardfork::Prague, ForkCondition::Timestamp(prague_activation))
            .build();

        // `engine_newPayloadV3` and `engine_getPayloadV3` reject a Prague timestamp
        for kind in [MessageValidationKind::Payload, MessageValidationKind::GetPayload] {
            let res = validate_payload_timestamp(
                &chain_spec,
                EngineApiMessageVersion::V3,
                prague_activation,
                kind,
            );
            assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

            let res = validate_payload_timestamp(
                &chain_spec,
                EngineApiMessageVersion::V3,
                prague_activation - 1,
                kind,
            );
            assert_matches!(res, Ok(()));
        }

        // `engine_forkchoiceUpdatedV3` takes Prague payload attributes
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V3,
            prague_activation,
            MessageValidationKind::PayloadAttributes,
        );
        assert_matches!(res, Ok(()));
    }

    #[test]
    fn validate_amsterdam_staggered_version_restrictions() {
        let chain_spec = ChainSpecBuilder::mainnet().amsterdam_activated().build();

        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V3,
            0,
            MessageValidationKind::PayloadAttributes,
        );
        assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V4,
            0,
            MessageValidationKind::Payload,
        );
        assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V5,
            0,
            MessageValidationKind::GetPayload,
        );
        assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V6,
            0,
            MessageValidationKind::GetPayload,
        );
        assert_matches!(res, Ok(()));
    }

    #[test]
    fn validate_bogota_fork_timeframe() {
        // Amsterdam active, Bogota not scheduled: the Bogota-specific methods must reject
        let chain_spec = ChainSpecBuilder::mainnet().amsterdam_activated().build();

        // `engine_newPayloadV6` requires a Bogota timestamp
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V6,
            0,
            MessageValidationKind::Payload,
        );
        assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

        // `engine_forkchoiceUpdatedV5` requires Bogota payload attributes
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V5,
            0,
            MessageValidationKind::PayloadAttributes,
        );
        assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

        // the Amsterdam methods remain valid pre-Bogota
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V5,
            0,
            MessageValidationKind::Payload,
        );
        assert_matches!(res, Ok(()));
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V4,
            0,
            MessageValidationKind::PayloadAttributes,
        );
        assert_matches!(res, Ok(()));
    }

    #[test]
    fn validate_bogota_staggered_version_restrictions() {
        let chain_spec = ChainSpecBuilder::mainnet().bogota_activated().build();

        // `engine_newPayloadV5` must reject Bogota payloads
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V5,
            0,
            MessageValidationKind::Payload,
        );
        assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

        // `engine_forkchoiceUpdatedV4` must reject Bogota payload attributes
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V4,
            0,
            MessageValidationKind::PayloadAttributes,
        );
        assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

        // the Bogota-specific methods are accepted
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V6,
            0,
            MessageValidationKind::Payload,
        );
        assert_matches!(res, Ok(()));
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V5,
            0,
            MessageValidationKind::PayloadAttributes,
        );
        assert_matches!(res, Ok(()));

        // Bogota defines no new getPayload version, `engine_getPayloadV6` remains valid
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V6,
            0,
            MessageValidationKind::GetPayload,
        );
        assert_matches!(res, Ok(()));
    }

    #[test]
    fn validate_amsterdam_slot_and_bal_presence() {
        let res = validate_slot_number_presence(
            EngineApiMessageVersion::V4,
            MessageValidationKind::PayloadAttributes,
            true,
        );
        assert_matches!(res, Ok(()));

        let res = validate_slot_number_presence(
            EngineApiMessageVersion::V5,
            MessageValidationKind::Payload,
            true,
        );
        assert_matches!(res, Ok(()));

        let res = validate_slot_number_presence(
            EngineApiMessageVersion::V5,
            MessageValidationKind::PayloadAttributes,
            true,
        );
        assert_matches!(res, Ok(()));

        let res = validate_block_access_list_presence(
            EngineApiMessageVersion::V5,
            MessageValidationKind::Payload,
            true,
        );
        assert_matches!(res, Ok(()));
    }

    #[test]
    fn validate_amsterdam_fork_timeframe() {
        // Osaka active, Amsterdam not scheduled: the Amsterdam methods must reject.
        let chain_spec = ChainSpecBuilder::mainnet().osaka_activated().build();
        assert!(!chain_spec.is_amsterdam_active_at_timestamp(0));

        // `engine_newPayloadV5` requires an Amsterdam timestamp.
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V5,
            0,
            MessageValidationKind::Payload,
        );
        assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

        // `engine_forkchoiceUpdatedV4` requires Amsterdam payload attributes.
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V4,
            0,
            MessageValidationKind::PayloadAttributes,
        );
        assert_matches!(res, Err(EngineObjectValidationError::UnsupportedFork));

        // `engine_getPayloadV5` is the Osaka method and remains valid pre-Amsterdam.
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V5,
            0,
            MessageValidationKind::GetPayload,
        );
        assert_matches!(res, Ok(()));

        // `engine_newPayloadV4` remains valid pre-Amsterdam.
        let res = validate_payload_timestamp(
            &chain_spec,
            EngineApiMessageVersion::V4,
            0,
            MessageValidationKind::Payload,
        );
        assert_matches!(res, Ok(()));
    }

    #[test]
    fn validate_slot_and_bal_presence_is_structural() {
        // The presence checks take no timestamp, a well-formed V5 payload passes them and the
        // fork timeframe check rejects it afterwards.
        let res = validate_block_access_list_presence(
            EngineApiMessageVersion::V5,
            MessageValidationKind::Payload,
            true,
        );
        assert_matches!(res, Ok(()));
        let res = validate_slot_number_presence(
            EngineApiMessageVersion::V5,
            MessageValidationKind::Payload,
            true,
        );
        assert_matches!(res, Ok(()));
        let res = validate_slot_number_presence(
            EngineApiMessageVersion::V4,
            MessageValidationKind::PayloadAttributes,
            true,
        );
        assert_matches!(res, Ok(()));

        // Missing fields are structural errors.
        let res = validate_block_access_list_presence(
            EngineApiMessageVersion::V5,
            MessageValidationKind::Payload,
            false,
        );
        assert_matches!(
            res,
            Err(EngineObjectValidationError::Payload(
                VersionSpecificValidationError::NoBlockAccessListPostAmsterdam
            ))
        );
        let res = validate_block_access_list_presence(
            EngineApiMessageVersion::V6,
            MessageValidationKind::Payload,
            false,
        );
        assert_matches!(
            res,
            Err(EngineObjectValidationError::Payload(
                VersionSpecificValidationError::NoBlockAccessListPostAmsterdam
            ))
        );
        let res = validate_slot_number_presence(
            EngineApiMessageVersion::V5,
            MessageValidationKind::Payload,
            false,
        );
        assert_matches!(
            res,
            Err(EngineObjectValidationError::Payload(
                VersionSpecificValidationError::NoSlotNumberPostAmsterdam
            ))
        );
        let res = validate_slot_number_presence(
            EngineApiMessageVersion::V4,
            MessageValidationKind::PayloadAttributes,
            false,
        );
        assert_matches!(
            res,
            Err(EngineObjectValidationError::PayloadAttributes(
                VersionSpecificValidationError::NoSlotNumberPostAmsterdam
            ))
        );

        // Methods that predate Amsterdam still reject the fields.
        let res = validate_block_access_list_presence(
            EngineApiMessageVersion::V4,
            MessageValidationKind::Payload,
            true,
        );
        assert_matches!(
            res,
            Err(EngineObjectValidationError::Payload(
                VersionSpecificValidationError::BlockAccessListNotSupported
            ))
        );
        let res = validate_slot_number_presence(
            EngineApiMessageVersion::V4,
            MessageValidationKind::Payload,
            true,
        );
        assert_matches!(
            res,
            Err(EngineObjectValidationError::Payload(
                VersionSpecificValidationError::SlotNumberNotSupported
            ))
        );
    }

    #[test]
    fn execution_requests_validation() {
        assert_matches!(validate_execution_requests(&[]), Ok(()));

        let valid_requests = [
            Bytes::from_iter([1, 2]),
            Bytes::from_iter([2, 3]),
            Bytes::from_iter([3, 4]),
            Bytes::from_iter([4, 5]),
        ];
        assert_matches!(validate_execution_requests(&valid_requests), Ok(()));

        let requests_with_empty = [
            Bytes::from_iter([1, 2]),
            Bytes::from_iter([2, 3]),
            Bytes::new(),
            Bytes::from_iter([3, 4]),
        ];
        assert_matches!(
            validate_execution_requests(&requests_with_empty),
            Err(EngineObjectValidationError::InvalidParams(_))
        );

        let mut requests_valid_reversed = valid_requests;
        requests_valid_reversed.reverse();
        assert_matches!(
            validate_execution_requests(&requests_valid_reversed),
            Err(EngineObjectValidationError::InvalidParams(_))
        );

        let requests_out_of_order = [
            Bytes::from_iter([1, 2]),
            Bytes::from_iter([2, 3]),
            Bytes::from_iter([4, 5]),
            Bytes::from_iter([3, 4]),
        ];
        assert_matches!(
            validate_execution_requests(&requests_out_of_order),
            Err(EngineObjectValidationError::InvalidParams(_))
        );

        let duplicate_request_types = [
            Bytes::from_iter([1, 2]),
            Bytes::from_iter([3, 3]),
            Bytes::from_iter([4, 5]),
            Bytes::from_iter([4, 4]),
        ];
        assert_matches!(
            validate_execution_requests(&duplicate_request_types),
            Err(EngineObjectValidationError::InvalidParams(_))
        );
    }

    #[test]
    fn validate_v2_withdrawals_follow_timestamp() {
        let chain_spec = ChainSpecBuilder::mainnet()
            .with_fork(EthereumHardfork::Shanghai, ForkCondition::Timestamp(100))
            .build();
        for (timestamp, has_withdrawals) in [(99, false), (100, true)] {
            assert_matches!(
                validate_withdrawals_presence(
                    &chain_spec,
                    EngineApiMessageVersion::V2,
                    MessageValidationKind::Payload,
                    timestamp,
                    has_withdrawals,
                ),
                Ok(())
            );
        }
        assert_matches!(
            validate_withdrawals_presence(
                &chain_spec,
                EngineApiMessageVersion::V2,
                MessageValidationKind::Payload,
                99,
                true,
            ),
            Err(EngineObjectValidationError::Payload(
                VersionSpecificValidationError::HasWithdrawalsPreShanghai
            ))
        );
        assert_matches!(
            validate_withdrawals_presence(
                &chain_spec,
                EngineApiMessageVersion::V2,
                MessageValidationKind::Payload,
                100,
                false,
            ),
            Err(EngineObjectValidationError::Payload(
                VersionSpecificValidationError::NoWithdrawalsPostShanghai
            ))
        );
    }

    #[test]
    fn validate_v3_and_later_withdrawals_are_structural() {
        let chain_spec = ChainSpecBuilder::mainnet()
            .with_fork(EthereumHardfork::Shanghai, ForkCondition::Timestamp(100))
            .build();
        for version in [
            EngineApiMessageVersion::V3,
            EngineApiMessageVersion::V4,
            EngineApiMessageVersion::V5,
            EngineApiMessageVersion::V6,
        ] {
            for timestamp in [99, 100] {
                assert_matches!(
                    validate_withdrawals_presence(
                        &chain_spec,
                        version,
                        MessageValidationKind::Payload,
                        timestamp,
                        true,
                    ),
                    Ok(())
                );
                assert_matches!(
                    validate_withdrawals_presence(
                        &chain_spec,
                        version,
                        MessageValidationKind::Payload,
                        timestamp,
                        false,
                    ),
                    Err(EngineObjectValidationError::Payload(
                        VersionSpecificValidationError::NoWithdrawalsPostShanghai
                    ))
                );
            }
        }
    }

    #[test]
    fn validate_target_gas_limit_presence_in_attributes() {
        // The fcU V4 and V5 attributes require the field.
        for version in [EngineApiMessageVersion::V4, EngineApiMessageVersion::V5] {
            let res = validate_target_gas_limit_presence(
                version,
                MessageValidationKind::PayloadAttributes,
                true,
            );
            assert_matches!(res, Ok(()));
            let res = validate_target_gas_limit_presence(
                version,
                MessageValidationKind::PayloadAttributes,
                false,
            );
            assert_matches!(
                res,
                Err(EngineObjectValidationError::PayloadAttributes(
                    VersionSpecificValidationError::NoTargetGasLimitPostAmsterdam
                ))
            );
        }

        // Earlier attributes and execution payloads do not carry the field.
        let res = validate_target_gas_limit_presence(
            EngineApiMessageVersion::V3,
            MessageValidationKind::PayloadAttributes,
            false,
        );
        assert_matches!(res, Ok(()));
        let res = validate_target_gas_limit_presence(
            EngineApiMessageVersion::V5,
            MessageValidationKind::Payload,
            false,
        );
        assert_matches!(res, Ok(()));
    }
}
