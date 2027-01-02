//! Ethereum transaction validator.

use super::{
    constants::{DEFAULT_MAX_TX_INPUT_BYTES, MAX_VERIFY_GAS},
    FrameValidation, FrameValidationContext,
};
use crate::{
    blobstore::{cells::to_full_sidecar, BlobStore, PooledBlobSidecar},
    error::{
        Eip4844PoolTransactionError, Eip7702PoolTransactionError, Eip8141PoolTransactionError,
        InvalidPoolTransactionError,
    },
    metrics::TxPoolValidationMetrics,
    traits::TransactionOrigin,
    validate::ValidTransaction,
    Address, EthBlobTransactionSidecar, EthPoolTransaction, LocalTransactionConfig,
    TransactionValidationOutcome, TransactionValidationTaskExecutor, TransactionValidator,
};

use alloy_consensus::{
    constants::{
        EIP1559_TX_TYPE_ID, EIP2930_TX_TYPE_ID, EIP4844_TX_TYPE_ID, EIP7702_TX_TYPE_ID,
        KECCAK_EMPTY, LEGACY_TX_TYPE_ID,
    },
    BlockHeader,
};
use alloy_eips::{
    eip2718::EIP8141_TX_TYPE_ID, eip4844::env_settings::EnvKzgSettings, eip7840::BlobParams,
    merge::SLOT_DURATION_SECS, BlockId,
};
use alloy_primitives::U256;
use alloy_rlp::Encodable;
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_concurrency::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize},
    parking_lot::{RwLock, RwLockReadGuard},
    time::Instant,
};
use reth_evm::{ConfigureEvm, EvmEnv, EvmTransactionValidationGasRules};
use reth_primitives_traits::{
    transaction::error::InvalidTransactionError, Account, BlockTy, GotExpected, HeaderTy,
    SealedBlock, TxTy,
};
use reth_storage_api::{
    errors::ProviderError, AccountInfoReader, BlockReaderIdExt, BytecodeReader, StateProviderBox,
    StateProviderFactory,
};
use reth_tasks::Runtime;
use std::{fmt, marker::PhantomData, sync::Arc, time::SystemTime};

/// Additional stateless validation function signature.
///
/// Receives the transaction origin and a reference to the transaction. Returns `Ok(())` if the
/// transaction passes or `Err` to reject it.
pub type StatelessValidationFn<T> =
    Arc<dyn Fn(TransactionOrigin, &T) -> Result<(), InvalidPoolTransactionError> + Send + Sync>;

/// Executes public frame validation against one pinned canonical state snapshot.
pub type FrameValidationFn<T> =
    Arc<dyn Fn(&T) -> Result<Arc<FrameValidation>, FrameValidationError> + Send + Sync>;

/// Separates invalid frame transactions from failures of the canonical validation snapshot.
#[derive(Debug, thiserror::Error)]
pub enum FrameValidationError {
    /// The transaction violates consensus or public-pool policy.
    #[error(transparent)]
    Invalid(#[from] InvalidPoolTransactionError),
    /// The canonical snapshot cannot provide the environment required for validation.
    #[error("{0}")]
    Unavailable(&'static str),
    /// A provider or EVM configuration failed while validating the transaction.
    #[error(transparent)]
    Other(Box<dyn core::error::Error + Send + Sync>),
}

impl FrameValidationError {
    /// Preserves a provider or configuration failure without rejecting the transaction as invalid.
    pub fn other(error: impl core::error::Error + Send + Sync + 'static) -> Self {
        Self::Other(Box::new(error))
    }
}

impl From<ProviderError> for FrameValidationError {
    fn from(error: ProviderError) -> Self {
        Self::other(error)
    }
}

/// Additional stateful validation function signature.
///
/// Receives the transaction origin, a reference to the transaction, and an account state reader.
/// Returns `Ok(())` if the transaction passes or `Err` to reject it.
pub type StatefulValidationFn<T> = Arc<
    dyn Fn(TransactionOrigin, &T, &dyn AccountInfoReader) -> Result<(), InvalidPoolTransactionError>
        + Send
        + Sync,
>;

/// A [`TransactionValidator`] implementation that validates ethereum transaction.
///
/// It supports all known ethereum transaction types:
/// - Legacy
/// - EIP-2718
/// - EIP-1559
/// - EIP-4844
/// - EIP-7702
/// - EIP-8141
///
/// And enforces additional constraints such as:
/// - Maximum transaction size
/// - Maximum gas limit
///
/// And adheres to the configured [`LocalTransactionConfig`].
pub struct EthTransactionValidator<Client, T, Evm> {
    /// This type fetches account info from the db
    client: Client,
    /// The chain ID transactions must use.
    chain_id: u64,
    /// Blobstore used for fetching re-injected blob transactions.
    blob_store: Box<dyn BlobStore>,
    /// tracks activated forks relevant for transaction validation
    fork_tracker: ForkTracker,
    /// Cached transaction validation gas rules from EVM config.
    transaction_validation_gas_rules: AtomicTransactionValidationGasRules,
    /// Fork indicator whether we are using EIP-2718 type transactions.
    eip2718: bool,
    /// Fork indicator whether we are using EIP-1559 type transactions.
    eip1559: bool,
    /// Fork indicator whether we are using EIP-4844 blob transactions.
    eip4844: bool,
    /// Fork indicator whether we are using EIP-7702 type transactions.
    eip7702: bool,
    /// The current max gas limit
    block_gas_limit: AtomicU64,
    /// The current tx fee cap limit in wei locally submitted into the pool.
    tx_fee_cap: Option<u128>,
    /// Minimum priority fee to enforce for acceptance into the pool.
    ///
    /// For legacy and EIP-2930 transactions the gas price is used as the priority fee.
    minimum_priority_fee: Option<u128>,
    /// Stores the setup and parameters needed for validating KZG proofs.
    kzg_settings: EnvKzgSettings,
    /// How to handle [`TransactionOrigin::Local`](TransactionOrigin) transactions.
    local_transactions_config: LocalTransactionConfig,
    /// Maximum size in bytes a single transaction can have in order to be accepted into the pool.
    max_tx_input_bytes: usize,
    /// Maximum gas limit for individual transactions
    max_tx_gas_limit: Option<u64>,
    /// Disable balance checks during transaction validation
    disable_balance_check: bool,
    /// EVM configuration for fetching execution limits
    evm_config: Evm,
    /// Marker for the transaction type
    _marker: PhantomData<T>,
    /// Metrics for tsx pool validation
    validation_metrics: TxPoolValidationMetrics,
    /// Bitmap of custom transaction types that are allowed.
    other_tx_types: U256,
    /// Whether EIP-7594 blob sidecars are accepted.
    /// When false, EIP-7594 (v1) sidecars are always rejected and EIP-4844 (v0) sidecars
    /// are always accepted, regardless of Osaka fork activation.
    eip7594: bool,
    /// Optional additional stateless validation check applied at the end of
    /// [`validate_stateless`](Self::validate_stateless).
    additional_stateless_validation: Option<StatelessValidationFn<T>>,
    /// Optional additional stateful validation check applied at the end of
    /// [`validate_stateful`](Self::validate_stateful).
    additional_stateful_validation: Option<StatefulValidationFn<T>>,
    /// Prefix executor using the pool's provider and EVM configuration.
    frame_validation: Option<FrameValidationFn<T>>,
    /// Only the built-in prefix executor guarantees the dependencies used for selective updates.
    standard_frame_validation: bool,
}

impl<Client, Tx, Evm> fmt::Debug for EthTransactionValidator<Client, Tx, Evm> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EthTransactionValidator")
            .field("fork_tracker", &self.fork_tracker)
            .field("eip2718", &self.eip2718)
            .field("eip1559", &self.eip1559)
            .field("eip4844", &self.eip4844)
            .field("eip7702", &self.eip7702)
            .field("block_gas_limit", &self.block_gas_limit)
            .field("tx_fee_cap", &self.tx_fee_cap)
            .field("minimum_priority_fee", &self.minimum_priority_fee)
            .field("max_tx_input_bytes", &self.max_tx_input_bytes)
            .field("max_tx_gas_limit", &self.max_tx_gas_limit)
            .field("disable_balance_check", &self.disable_balance_check)
            .field("eip7594", &self.eip7594)
            .field(
                "additional_stateless_validation",
                &self.additional_stateless_validation.as_ref().map(|_| "..."),
            )
            .field(
                "additional_stateful_validation",
                &self.additional_stateful_validation.as_ref().map(|_| "..."),
            )
            .finish()
    }
}

impl<Client, Tx, Evm> EthTransactionValidator<Client, Tx, Evm> {
    /// Installs public frame validation. Pool admission must also enforce reservations.
    pub fn set_frame_validation(&mut self, validation: FrameValidationFn<Tx>) {
        self.frame_validation = Some(validation);
        self.standard_frame_validation = false;
    }

    /// Enables public frame validation using this pool's provider and configured EVM.
    pub fn with_frame_validation(self) -> Self
    where
        Client: StateProviderFactory
            + BlockReaderIdExt<Header = HeaderTy<Evm::Primitives>>
            + Clone
            + 'static,
        Tx: EthPoolTransaction<Consensus = TxTy<Evm::Primitives>>,
        Evm: ConfigureEvm + 'static,
    {
        self.with_frame_validation_max_verify_gas(MAX_VERIFY_GAS)
    }

    /// Enables public frame validation with a cap no higher than the devnet admission limit.
    pub fn with_frame_validation_max_verify_gas(mut self, max_verify_gas: u64) -> Self
    where
        Client: StateProviderFactory
            + BlockReaderIdExt<Header = HeaderTy<Evm::Primitives>>
            + Clone
            + 'static,
        Tx: EthPoolTransaction<Consensus = TxTy<Evm::Primitives>>,
        Evm: ConfigureEvm + 'static,
    {
        let client = self.client.clone();
        let evm_config = self.evm_config.clone();
        self.set_frame_validation(Arc::new(move |tx| {
            super::frame::validate(&client, &evm_config, tx, max_verify_gas)
        }));
        self.standard_frame_validation = true;
        self
    }

    /// Returns the configured chain spec
    pub fn chain_spec(&self) -> Arc<Client::ChainSpec>
    where
        Client: ChainSpecProvider,
    {
        self.client().chain_spec()
    }

    /// Returns the configured chain id
    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// Returns the configured client
    pub const fn client(&self) -> &Client {
        &self.client
    }

    /// Returns the tracks activated forks relevant for transaction validation
    pub const fn fork_tracker(&self) -> &ForkTracker {
        &self.fork_tracker
    }

    /// Returns the EVM config used for transaction validation.
    pub const fn evm_config(&self) -> &Evm {
        &self.evm_config
    }

    /// Returns if there are EIP-2718 type transactions
    pub const fn eip2718(&self) -> bool {
        self.eip2718
    }

    /// Returns if there are EIP-1559 type transactions
    pub const fn eip1559(&self) -> bool {
        self.eip1559
    }

    /// Returns if there are EIP-4844 blob transactions
    pub const fn eip4844(&self) -> bool {
        self.eip4844
    }

    /// Returns if there are EIP-7702 type transactions
    pub const fn eip7702(&self) -> bool {
        self.eip7702
    }

    /// Returns the current tx fee cap limit in wei locally submitted into the pool
    pub const fn tx_fee_cap(&self) -> &Option<u128> {
        &self.tx_fee_cap
    }

    /// Returns the minimum priority fee to enforce for acceptance into the pool
    pub const fn minimum_priority_fee(&self) -> &Option<u128> {
        &self.minimum_priority_fee
    }

    /// Returns the setup and parameters needed for validating KZG proofs.
    pub const fn kzg_settings(&self) -> &EnvKzgSettings {
        &self.kzg_settings
    }

    /// Returns the config to handle [`TransactionOrigin::Local`](TransactionOrigin) transactions..
    pub const fn local_transactions_config(&self) -> &LocalTransactionConfig {
        &self.local_transactions_config
    }

    /// Returns the maximum size in bytes a single transaction can have in order to be accepted into
    /// the pool.
    pub const fn max_tx_input_bytes(&self) -> usize {
        self.max_tx_input_bytes
    }

    /// Returns whether balance checks are disabled for this validator.
    pub const fn disable_balance_check(&self) -> bool {
        self.disable_balance_check
    }

    /// Sets an additional stateless validation check that is applied at the end of
    /// [`validate_stateless`](Self::validate_stateless).
    ///
    /// The check receives the transaction origin and a reference to the transaction, and
    /// should return `Ok(())` if the transaction is valid or
    /// `Err(InvalidPoolTransactionError)` to reject it.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use reth_transaction_pool::{error::InvalidPoolTransactionError, TransactionOrigin};
    ///
    /// let mut validator = builder.build(blob_store);
    /// // Reject external transactions with input data exceeding 1KB
    /// validator.set_additional_stateless_validation(|origin, tx| {
    ///     if origin.is_external() && tx.input().len() > 1024 {
    ///         return Err(InvalidPoolTransactionError::OversizedData {
    ///             size: tx.input().len(),
    ///             limit: 1024,
    ///         });
    ///     }
    ///     Ok(())
    /// });
    /// ```
    pub fn set_additional_stateless_validation<F>(&mut self, f: F)
    where
        F: Fn(TransactionOrigin, &Tx) -> Result<(), InvalidPoolTransactionError>
            + Send
            + Sync
            + 'static,
    {
        self.additional_stateless_validation = Some(Arc::new(f));
    }

    /// Sets the additional stateless validation check from an already shared
    /// [`StatelessValidationFn`].
    ///
    /// This is useful when the same hook is shared across multiple validators, avoiding an extra
    /// allocation compared to
    /// [`set_additional_stateless_validation`](Self::set_additional_stateless_validation).
    pub fn set_additional_stateless_validation_fn(&mut self, f: StatelessValidationFn<Tx>) {
        self.additional_stateless_validation = Some(f);
    }

    /// Sets or clears the additional stateless validation check from an optional
    /// [`StatelessValidationFn`].
    ///
    /// Passing `None` removes any previously configured check.
    pub fn set_additional_stateless_validation_fn_opt(
        &mut self,
        f: Option<StatelessValidationFn<Tx>>,
    ) {
        self.additional_stateless_validation = f;
    }

    /// Sets an additional stateful validation check that is applied at the end of
    /// [`validate_stateful`](Self::validate_stateful).
    ///
    /// The check receives the transaction origin, a reference to the transaction, and the
    /// account state reader, and should return `Ok(())` if the transaction is valid or
    /// `Err(InvalidPoolTransactionError)` to reject it.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use reth_transaction_pool::{error::InvalidPoolTransactionError, TransactionOrigin};
    ///
    /// let mut validator = builder.build(blob_store);
    /// // Reject transactions from accounts with zero balance
    /// validator.set_additional_stateful_validation(|origin, tx, state| {
    ///     let account = state.basic_account(tx.sender_ref())?.unwrap_or_default();
    ///     if account.balance.is_zero() {
    ///         return Err(InvalidPoolTransactionError::Other(Box::new(
    ///             std::io::Error::new(std::io::ErrorKind::Other, "zero balance"),
    ///         )));
    ///     }
    ///     Ok(())
    /// });
    /// ```
    pub fn set_additional_stateful_validation<F>(&mut self, f: F)
    where
        F: Fn(
                TransactionOrigin,
                &Tx,
                &dyn AccountInfoReader,
            ) -> Result<(), InvalidPoolTransactionError>
            + Send
            + Sync
            + 'static,
    {
        self.additional_stateful_validation = Some(Arc::new(f));
    }

    /// Sets the additional stateful validation check from an already shared
    /// [`StatefulValidationFn`].
    ///
    /// This is useful when the same hook is shared across multiple validators, avoiding an extra
    /// allocation compared to
    /// [`set_additional_stateful_validation`](Self::set_additional_stateful_validation).
    pub fn set_additional_stateful_validation_fn(&mut self, f: StatefulValidationFn<Tx>) {
        self.additional_stateful_validation = Some(f);
    }

    /// Sets or clears the additional stateful validation check from an optional
    /// [`StatefulValidationFn`].
    ///
    /// Passing `None` removes any previously configured check.
    pub fn set_additional_stateful_validation_fn_opt(
        &mut self,
        f: Option<StatefulValidationFn<Tx>>,
    ) {
        self.additional_stateful_validation = f;
    }
}

impl<Client, Tx, Evm> EthTransactionValidator<Client, Tx, Evm>
where
    Client: ChainSpecProvider<ChainSpec: EthChainSpec + EthereumHardforks> + StateProviderFactory,
    Tx: EthPoolTransaction,
    Evm: ConfigureEvm,
{
    /// Returns the current max gas limit
    pub fn block_gas_limit(&self) -> u64 {
        self.max_gas_limit()
    }

    /// Validates a single transaction.
    ///
    /// See also [`TransactionValidator::validate_transaction`]
    pub fn validate_one(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
    ) -> TransactionValidationOutcome<Tx> {
        let mut state: Option<StateProviderBox> = None;
        self.validate_one_with_provider(origin, transaction, &mut state, || self.client.latest())
    }

    /// Validates a single transaction with the provided state provider.
    ///
    /// This allows reusing the same provider across multiple transaction validations,
    /// which can improve performance when validating many transactions.
    ///
    /// If `state` is `None`, a new state provider will be created.
    pub fn validate_one_with_state(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
        state: &mut Option<Box<dyn AccountInfoReader + Send>>,
    ) -> TransactionValidationOutcome<Tx> {
        self.validate_one_with_provider(origin, transaction, state, || {
            self.client.latest().map(|state| Box::new(state) as Box<dyn AccountInfoReader + Send>)
        })
    }

    /// Validates a single transaction using an optional cached state provider.
    /// If no provider is passed, a new one will be created. This allows reusing
    /// the same provider across multiple txs.
    fn validate_one_with_provider<P, F>(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
        maybe_state: &mut Option<P>,
        state_provider: F,
    ) -> TransactionValidationOutcome<Tx>
    where
        P: AccountInfoReader,
        F: FnOnce() -> Result<P, ProviderError>,
    {
        match self.validate_stateless(origin, &transaction) {
            Ok(()) => {
                // stateless checks passed, pass transaction down stateful validation pipeline
                // If we don't have a state provider yet, fetch the latest state
                if maybe_state.is_none() {
                    match state_provider() {
                        Ok(new_state) => {
                            *maybe_state = Some(new_state);
                        }
                        Err(err) => {
                            return TransactionValidationOutcome::Error(
                                *transaction.hash(),
                                Box::new(err),
                            )
                        }
                    }
                }

                let state = maybe_state.as_ref().expect("provider is set");

                self.validate_stateful(origin, transaction, state)
            }
            Err(err) => TransactionValidationOutcome::Invalid(transaction, err),
        }
    }

    /// Validates a single transaction against the given state provider, performing both
    /// [stateless](Self::validate_stateless) and [stateful](Self::validate_stateful) checks.
    pub fn validate_one_with_state_provider(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
        state: impl AccountInfoReader,
    ) -> TransactionValidationOutcome<Tx> {
        if let Err(err) = self.validate_stateless(origin, &transaction) {
            return TransactionValidationOutcome::Invalid(transaction, err);
        }
        self.validate_stateful(origin, transaction, state)
    }

    /// Validates a single transaction without requiring any state access (stateless checks only).
    ///
    /// Checks tx type support, nonce bounds, size limits, gas limits, fee constraints, chain ID,
    /// intrinsic gas, and blob tx pre-checks.
    pub fn validate_stateless(
        &self,
        origin: TransactionOrigin,
        transaction: &Tx,
    ) -> Result<(), InvalidPoolTransactionError> {
        // Checks for tx_type
        match transaction.ty() {
            // Accept only legacy transactions until EIP-2718/2930 activates
            EIP2930_TX_TYPE_ID if !self.eip2718 => {
                return Err(InvalidTransactionError::Eip2930Disabled.into())
            }
            // Reject dynamic fee transactions until EIP-1559 activates.
            EIP1559_TX_TYPE_ID if !self.eip1559 => {
                return Err(InvalidTransactionError::Eip1559Disabled.into())
            }
            // Reject blob transactions.
            EIP4844_TX_TYPE_ID if !self.eip4844 => {
                return Err(InvalidTransactionError::Eip4844Disabled.into())
            }
            // Reject EIP-7702 transactions.
            EIP7702_TX_TYPE_ID if !self.eip7702 => {
                return Err(InvalidTransactionError::Eip7702Disabled.into())
            }
            // Accept known transaction types when their respective fork is active
            LEGACY_TX_TYPE_ID | EIP2930_TX_TYPE_ID | EIP1559_TX_TYPE_ID | EIP4844_TX_TYPE_ID |
            EIP7702_TX_TYPE_ID | EIP8141_TX_TYPE_ID => {}

            ty if !self.other_tx_types.bit(ty as usize) => {
                return Err(InvalidTransactionError::TxTypeNotSupported.into())
            }

            _ => {}
        };

        // Check the chain id before any fork exemption can mask it.
        if let Some(chain_id) = transaction.chain_id() &&
            chain_id != self.chain_id()
        {
            return Err(if transaction.is_eip8141() {
                Eip8141PoolTransactionError::ChainIdMismatch.into()
            } else {
                InvalidTransactionError::ChainIdMismatch.into()
            })
        }

        if transaction.is_eip8141() {
            transaction
                .validate_eip8141_structure()
                .map_err(Eip8141PoolTransactionError::InvalidTransaction)?;

            // Reject EIP-8141 transactions until Bogotá activates, without penalizing the peer.
            if !self.fork_tracker.is_bogota_activated() {
                return Err(Eip8141PoolTransactionError::NotActivated.into())
            }

            // Generic validators fail closed without the node's prefix executor. Explicitly
            // local/private transactions retain their non-propagating devnet behavior.
            if origin.is_external() && self.frame_validation.is_none() {
                return Err(Eip8141PoolTransactionError::PublicMempoolValidationUnavailable.into())
            }
        }

        // Reject transactions with a nonce equal to U64::max according to EIP-2681
        if transaction.requires_nonce_bound_check() && transaction.nonce() == u64::MAX {
            return Err(InvalidPoolTransactionError::Eip2681)
        }

        // Reject transactions over defined size to prevent DOS attacks
        if transaction.is_eip4844() {
            // Since blob transactions are pulled instead of pushed, and only the consensus data is
            // kept in memory while the sidecar is cached on disk, there is no critical limit that
            // should be enforced. Still, enforcing some cap on the dynamic transaction data. blob
            // txs also must be executable right away when they enter the pool.
            let tx_size = transaction.input().len().saturating_add(
                transaction
                    .access_list()
                    .map(|access_list| access_list.length())
                    .unwrap_or_default(),
            );
            if tx_size > self.max_tx_input_bytes {
                self.validation_metrics.rejected_oversized_data.increment(1);
                return Err(InvalidPoolTransactionError::OversizedData {
                    size: tx_size,
                    limit: self.max_tx_input_bytes,
                })
            }
        } else if transaction.is_blob_transaction() {
            let tx_size = transaction.encoded_2718_consensus().len();
            if tx_size > self.max_tx_input_bytes {
                return Err(InvalidPoolTransactionError::OversizedData {
                    size: tx_size,
                    limit: self.max_tx_input_bytes,
                })
            }
        } else {
            // ensure the size of the non-blob transaction
            let tx_size = transaction.encoded_length();
            if tx_size > self.max_tx_input_bytes {
                self.validation_metrics.rejected_oversized_data.increment(1);
                return Err(InvalidPoolTransactionError::OversizedData {
                    size: tx_size,
                    limit: self.max_tx_input_bytes,
                })
            }
        }

        // Checks for gas limit
        let transaction_gas_limit = transaction.gas_limit();
        let (execution_reservation, state_reservation) = transaction.gas_reservations();
        let block_reservation = execution_reservation.max(state_reservation);
        let block_gas_limit = self.max_gas_limit();
        if block_reservation > block_gas_limit {
            return Err(InvalidPoolTransactionError::exceeds_block_gas_limit(
                transaction.is_eip8141(),
                block_reservation,
                block_gas_limit,
            ))
        }

        // Check individual transaction gas limit if configured
        if let Some(max_tx_gas_limit) = self.max_tx_gas_limit &&
            transaction_gas_limit > max_tx_gas_limit
        {
            return Err(InvalidPoolTransactionError::MaxTxGasLimitExceeded(
                transaction_gas_limit,
                max_tx_gas_limit,
            ))
        }

        // Ensure max_priority_fee_per_gas (if EIP1559) is less than max_fee_per_gas if any.
        if !transaction.is_eip8141() &&
            transaction.max_priority_fee_per_gas() > Some(transaction.max_fee_per_gas())
        {
            self.validation_metrics.rejected_tip_above_fee_cap.increment(1);
            return Err(InvalidTransactionError::TipAboveFeeCap.into())
        }

        // Ensure max possible transaction fee doesn't exceed configured transaction fee cap.
        // Only for transactions locally submitted for acceptance into the pool.
        if origin.is_local() {
            match self.tx_fee_cap {
                Some(0) | None => {} // Skip if cap is 0 or None
                Some(tx_fee_cap_wei) => {
                    let max_tx_fee_wei = transaction.cost().saturating_sub(transaction.value());
                    if max_tx_fee_wei > tx_fee_cap_wei {
                        self.validation_metrics.rejected_exceeds_fee_cap.increment(1);
                        return Err(InvalidPoolTransactionError::ExceedsFeeCap {
                            max_tx_fee_wei: max_tx_fee_wei.saturating_to(),
                            tx_fee_cap_wei,
                        })
                    }
                }
            }
        }

        // Drop transactions with a priority fee lower than the configured minimum for acceptance
        // into the pool. This applies to all transaction types: legacy and EIP-2930 transactions
        // use their gas price as the priority fee.
        if let Some(minimum_priority_fee) = self.minimum_priority_fee &&
            transaction.priority_fee_or_price() < minimum_priority_fee
        {
            self.validation_metrics.rejected_priority_fee_below_minimum.increment(1);
            return Err(InvalidPoolTransactionError::PriorityFeeBelowMinimum {
                minimum_priority_fee,
            })
        }

        if transaction.is_eip7702() {
            // Prague fork is required for 7702 txs
            if !self.fork_tracker.is_prague_activated() {
                return Err(InvalidTransactionError::TxTypeNotSupported.into())
            }

            if transaction.authorization_list().is_none_or(|l| l.is_empty()) {
                return Err(Eip7702PoolTransactionError::MissingEip7702AuthorizationList.into())
            }
        }

        // Reject malformed blob counts before a fork-dependent gas error can mask them.
        if transaction.is_blob_transaction() {
            // Cancun fork is required for blob txs, including blob-carrying frames.
            if !self.fork_tracker.is_cancun_activated() {
                return Err(InvalidTransactionError::TxTypeNotSupported.into())
            }

            let blob_count = transaction.blob_count().unwrap_or(0);
            if blob_count == 0 {
                // no blobs
                self.validation_metrics.invalid_4844.increment(1);
                return Err(InvalidPoolTransactionError::Eip4844(
                    Eip4844PoolTransactionError::NoEip4844Blobs,
                ))
            }

            let max_blob_count = self.fork_tracker.max_blob_count();
            if blob_count > max_blob_count {
                self.validation_metrics.invalid_4844.increment(1);
                return Err(InvalidPoolTransactionError::Eip4844(
                    Eip4844PoolTransactionError::TooManyEip4844Blobs {
                        have: blob_count,
                        permitted: max_blob_count,
                    },
                ))
            }
        }

        // Only relayed transactions can be from a peer on the other side of the fork.
        let fits_peer_fork = || {
            origin.is_external() &&
                fits_adjacent_fork(transaction, &self.transaction_validation_gas_rules.load())
        };

        // Check the init code size after the checks the adjacent-fork exemption could mask.
        if self.fork_tracker.is_shanghai_activated() {
            let max_initcode_size =
                self.fork_tracker.max_initcode_size.load(std::sync::atomic::Ordering::Relaxed);
            if let Err(err) = transaction.ensure_max_init_code_size(max_initcode_size) {
                if fits_peer_fork() {
                    return Err(InvalidPoolTransactionError::OversizedData {
                        size: transaction.input().len(),
                        limit: max_initcode_size,
                    })
                }
                return Err(err)
            }
        }

        ensure_intrinsic_gas(transaction, &self.transaction_validation_gas_rules.load())
            .inspect_err(|err| {
                if matches!(
                    err,
                    InvalidPoolTransactionError::IntrinsicGasTooLow |
                        InvalidPoolTransactionError::Consensus(
                            InvalidTransactionError::GasTooLow
                        )
                ) {
                    self.validation_metrics.rejected_intrinsic_gas_too_low.increment(1);
                } else {
                    self.validation_metrics.rejected_intrinsic_gas_too_high.increment(1);
                }
            })?;

        // Transaction gas limit validation (EIP-7825 for Osaka+)
        let tx_gas_limit_cap =
            self.fork_tracker.tx_gas_limit_cap.load(std::sync::atomic::Ordering::Relaxed);
        if tx_gas_limit_cap > 0 && execution_reservation > tx_gas_limit_cap {
            if fits_peer_fork() {
                return Err(InvalidTransactionError::GasTooHigh.into())
            }
            return Err(InvalidTransactionError::GasLimitTooHigh.into())
        }

        // Run additional stateless validation if configured
        if let Some(check) = &self.additional_stateless_validation {
            check(origin, transaction)?;
        }

        Ok(())
    }

    /// Validates a single transaction against the given state (stateful checks only).
    ///
    /// Checks sender account balance, nonce, bytecode, and validates blob sidecars. The
    /// transaction must have already passed [`validate_stateless`](Self::validate_stateless).
    pub fn validate_stateful<P>(
        &self,
        origin: TransactionOrigin,
        mut transaction: Tx,
        state: P,
    ) -> TransactionValidationOutcome<Tx>
    where
        P: AccountInfoReader,
    {
        // Use provider to get account info
        let frame_metadata = if transaction.is_eip8141() && !origin.is_private() {
            match &self.frame_validation {
                Some(validate) => match validate(&transaction) {
                    Ok(metadata) => Some(metadata),
                    Err(FrameValidationError::Invalid(err)) => {
                        return TransactionValidationOutcome::Invalid(transaction, err)
                    }
                    Err(err) => {
                        return TransactionValidationOutcome::Error(
                            *transaction.hash(),
                            Box::new(err),
                        )
                    }
                },
                None => None,
            }
        } else {
            None
        };
        let account = if let Some(metadata) = frame_metadata {
            let account = Account::new(
                metadata.state_nonce,
                metadata.sender_balance,
                metadata.sender_code_hash,
            );
            if let Err(reason) = transaction.set_frame_validation(metadata) {
                return TransactionValidationOutcome::Invalid(
                    transaction,
                    Eip8141PoolTransactionError::PublicMempoolPolicy(reason).into(),
                )
            }
            account
        } else {
            match state.basic_account(transaction.sender_ref()) {
                Ok(account) => account.unwrap_or_default(),
                Err(err) => {
                    return TransactionValidationOutcome::Error(*transaction.hash(), Box::new(err))
                }
            }
        };

        // check for bytecode
        if !transaction.is_eip8141() {
            match self.validate_sender_bytecode(&transaction, &account, &state) {
                Err(outcome) => return outcome,
                Ok(Err(err)) => return TransactionValidationOutcome::Invalid(transaction, err),
                _ => {}
            };
        }

        // Checks for nonce
        if transaction.requires_nonce_check() &&
            let Err(err) = self.validate_sender_nonce(&transaction, &account)
        {
            return TransactionValidationOutcome::Invalid(transaction, err)
        }

        // checks for max cost not exceedng account_balance
        if !transaction.is_eip8141() &&
            let Err(err) = self.validate_sender_balance(&transaction, &account)
        {
            return TransactionValidationOutcome::Invalid(transaction, err)
        }

        // heavy blob tx validation
        let maybe_blob_sidecar = match self.validate_eip4844(&mut transaction) {
            Err(err) => return TransactionValidationOutcome::Invalid(transaction, err),
            Ok(sidecar) => sidecar,
        };

        // Run additional stateful validation if configured
        if let Some(check) = &self.additional_stateful_validation &&
            let Err(err) = check(origin, &transaction, &state)
        {
            return TransactionValidationOutcome::Invalid(transaction, err)
        }

        let authorities = self.recover_authorities(&transaction);
        let unvalidated_frame =
            transaction.is_eip8141() && transaction.frame_validation().is_none();
        // Return the valid transaction
        TransactionValidationOutcome::Valid {
            balance: account.balance,
            state_nonce: account.nonce,
            bytecode_hash: account.bytecode_hash,
            transaction: ValidTransaction::new(transaction, maybe_blob_sidecar),
            // by this point assume all external transactions should be propagated
            propagate: if unvalidated_frame {
                false
            } else {
                match origin {
                    TransactionOrigin::External => true,
                    TransactionOrigin::Local => {
                        self.local_transactions_config.propagate_local_transactions
                    }
                    TransactionOrigin::Private => false,
                }
            },
            authorities,
        }
    }

    /// Validates that the sender’s account has valid or no bytecode.
    pub fn validate_sender_bytecode(
        &self,
        transaction: &Tx,
        sender: &Account,
        state: impl BytecodeReader,
    ) -> Result<Result<(), InvalidPoolTransactionError>, TransactionValidationOutcome<Tx>> {
        // Unless Prague is active, the signer account shouldn't have bytecode.
        //
        // If Prague is active, only EIP-7702 bytecode is allowed for the sender.
        //
        // Any other case means that the account is not an EOA, and should not be able to send
        // transactions.
        if let Some(code_hash) = &sender.bytecode_hash &&
            *code_hash != KECCAK_EMPTY
        {
            let is_eip7702 = if self.fork_tracker.is_prague_activated() {
                match state.bytecode_by_hash(code_hash) {
                    Ok(bytecode) => {
                        bytecode.is_some_and(|b| b.is_eip7702() && !b.is_ecdsa_disabled())
                    }
                    Err(err) => {
                        return Err(TransactionValidationOutcome::Error(
                            *transaction.hash(),
                            Box::new(err),
                        ))
                    }
                }
            } else {
                false
            };

            if !is_eip7702 {
                return Ok(Err(InvalidTransactionError::SignerAccountHasBytecode.into()))
            }
        }
        Ok(Ok(()))
    }

    /// Checks if the transaction nonce is valid.
    pub fn validate_sender_nonce(
        &self,
        transaction: &Tx,
        sender: &Account,
    ) -> Result<(), InvalidPoolTransactionError> {
        let tx_nonce = transaction.nonce();

        if tx_nonce < sender.nonce {
            return Err(InvalidTransactionError::NonceNotConsistent {
                tx: tx_nonce,
                state: sender.nonce,
            }
            .into())
        }
        Ok(())
    }

    /// Ensures the sender has sufficient account balance.
    pub fn validate_sender_balance(
        &self,
        transaction: &Tx,
        sender: &Account,
    ) -> Result<(), InvalidPoolTransactionError> {
        let cost = transaction.cost();

        if !self.disable_balance_check && cost > &sender.balance {
            let expected = *cost;
            return Err(InvalidTransactionError::InsufficientFunds(
                GotExpected { got: sender.balance, expected }.into(),
            )
            .into())
        }
        Ok(())
    }

    /// Validates EIP-4844 blob sidecar data and returns the extracted sidecar, if any.
    pub fn validate_eip4844(
        &self,
        transaction: &mut Tx,
    ) -> Result<Option<PooledBlobSidecar>, InvalidPoolTransactionError> {
        let mut maybe_blob_sidecar = None;

        // heavy blob tx validation
        if transaction.is_blob_transaction() {
            // extract the blob from the transaction
            match transaction.take_blob() {
                EthBlobTransactionSidecar::None => {
                    // this should not happen
                    self.validation_metrics.invalid_4844.increment(1);
                    return Err(InvalidTransactionError::TxTypeNotSupported.into())
                }
                EthBlobTransactionSidecar::Missing => {
                    // This can happen for re-injected blob transactions (on re-org), since the blob
                    // is stripped from the transaction and not included in a block.
                    // check if the blob is in the store, if it's included we previously validated
                    // it and inserted it
                    if self.blob_store.contains(*transaction.hash()).is_ok_and(|c| c) {
                        // validated transaction is already in the store
                    } else {
                        self.validation_metrics.invalid_4844.increment(1);
                        return Err(InvalidPoolTransactionError::Eip4844(
                            Eip4844PoolTransactionError::MissingEip4844BlobSidecar,
                        ))
                    }
                }
                EthBlobTransactionSidecar::Present(mut sidecar) => {
                    let now = Instant::now();

                    // EIP-7594 sidecar version handling
                    if self.eip7594 {
                        // Standard Ethereum behavior
                        if self.fork_tracker.is_osaka_activated() {
                            if sidecar.is_eip4844() {
                                self.validation_metrics.invalid_4844.increment(1);
                                return Err(InvalidPoolTransactionError::Eip4844(
                                    Eip4844PoolTransactionError::UnexpectedEip4844SidecarAfterOsaka,
                                ))
                            }
                        } else if sidecar.is_eip7594() && !self.allow_7594_sidecars() {
                            self.validation_metrics.invalid_4844.increment(1);
                            return Err(InvalidPoolTransactionError::Eip4844(
                                Eip4844PoolTransactionError::UnexpectedEip7594SidecarBeforeOsaka,
                            ))
                        }
                    } else {
                        // EIP-7594 disabled: always reject v1 sidecars, accept v0
                        if sidecar.is_eip7594() {
                            self.validation_metrics.invalid_4844.increment(1);
                            return Err(InvalidPoolTransactionError::Eip4844(
                                Eip4844PoolTransactionError::Eip7594SidecarDisallowed,
                            ))
                        }
                    }

                    // Fetched cells that can rebuild the blobs are validated like any full sidecar.
                    // A sampler keeps fewer, which are checked against their proofs and kept as is.
                    if let Some(cells) = sidecar.cells() {
                        if cells.mask().count() == 0 {
                            self.validation_metrics.invalid_4844.increment(1);
                            return Err(InvalidPoolTransactionError::Eip4844(
                                Eip4844PoolTransactionError::TooFewEip7594Cells,
                            ))
                        }
                        if !cells.is_recoverable() {
                            let hashes = transaction.blob_versioned_hashes().unwrap_or_default();
                            if let Err(err) = cells.validate(hashes, self.kzg_settings.get()) {
                                self.validation_metrics.invalid_4844.increment(1);
                                return Err(InvalidPoolTransactionError::Eip4844(
                                    Eip4844PoolTransactionError::InvalidEip4844Blob(err),
                                ))
                            }
                            self.validation_metrics.blob_validation_duration.record(now.elapsed());
                            return Ok(Some(sidecar))
                        }
                        match to_full_sidecar(cells, self.kzg_settings.get()) {
                            Ok(full) => sidecar.set_full_sidecar(full),
                            Err(err) => {
                                self.validation_metrics.invalid_4844.increment(1);
                                return Err(InvalidPoolTransactionError::Eip4844(
                                    Eip4844PoolTransactionError::InvalidEip4844Blob(err),
                                ))
                            }
                        }
                    }

                    // validate the blob
                    if let Err(err) = transaction.validate_blob(&sidecar, self.kzg_settings.get()) {
                        self.validation_metrics.invalid_4844.increment(1);
                        return Err(InvalidPoolTransactionError::Eip4844(
                            Eip4844PoolTransactionError::InvalidEip4844Blob(err),
                        ))
                    }
                    // Every blob is now present, including those rebuilt from fetched cells.
                    sidecar.availability().set_full();
                    // Record the duration of successful blob validation as histogram
                    self.validation_metrics.blob_validation_duration.record(now.elapsed());
                    // store the extracted blob
                    maybe_blob_sidecar = Some(sidecar);
                }
            }
        }
        Ok(maybe_blob_sidecar)
    }

    /// Returns recovered authorities from authorizations for this chain or all chains.
    fn recover_authorities(&self, transaction: &Tx) -> std::option::Option<Vec<Address>> {
        transaction.authorization_list().map(|auths| {
            let chain_id = U256::from(self.chain_id());
            auths
                .iter()
                .filter(|auth| auth.chain_id().is_zero() || auth.chain_id() == &chain_id)
                .flat_map(|auth| auth.recover_authority())
                .collect()
        })
    }

    /// Validates all given transactions.
    fn validate_batch(
        &self,
        transactions: impl IntoIterator<Item = (TransactionOrigin, Tx)>,
    ) -> Vec<TransactionValidationOutcome<Tx>> {
        let mut provider: Option<StateProviderBox> = None;
        transactions
            .into_iter()
            .map(|(origin, tx)| {
                self.validate_one_with_provider(origin, tx, &mut provider, || self.client.latest())
            })
            .collect()
    }

    /// Validates all given transactions with origin.
    fn validate_batch_with_origin(
        &self,
        origin: TransactionOrigin,
        transactions: impl IntoIterator<Item = Tx> + Send,
    ) -> Vec<TransactionValidationOutcome<Tx>> {
        let mut provider: Option<StateProviderBox> = None;
        transactions
            .into_iter()
            .map(|tx| {
                self.validate_one_with_provider(origin, tx, &mut provider, || self.client.latest())
            })
            .collect()
    }

    fn on_new_head_block(&self, new_tip_block: &HeaderTy<Evm::Primitives>) {
        // update all forks
        if self.chain_spec().is_shanghai_active_at_timestamp(new_tip_block.timestamp()) {
            self.fork_tracker.shanghai.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        if self.chain_spec().is_cancun_active_at_timestamp(new_tip_block.timestamp()) {
            self.fork_tracker.cancun.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        if self.chain_spec().is_prague_active_at_timestamp(new_tip_block.timestamp()) {
            self.fork_tracker.prague.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        if self.chain_spec().is_osaka_active_at_timestamp(new_tip_block.timestamp()) {
            self.fork_tracker.osaka.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        if self.chain_spec().is_amsterdam_active_at_timestamp(new_tip_block.timestamp()) {
            self.fork_tracker.amsterdam.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        if self.chain_spec().is_bogota_active_at_timestamp(new_tip_block.timestamp()) {
            self.fork_tracker.bogota.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        self.fork_tracker
            .tip_timestamp
            .store(new_tip_block.timestamp(), std::sync::atomic::Ordering::Relaxed);

        if let Some(blob_params) =
            self.chain_spec().blob_params_at_timestamp(new_tip_block.timestamp())
        {
            self.fork_tracker
                .max_blob_count
                .store(blob_params.max_blobs_per_tx, std::sync::atomic::Ordering::Relaxed);
        }

        self.block_gas_limit.store(new_tip_block.gas_limit(), std::sync::atomic::Ordering::Relaxed);

        let validation_rules = transaction_validation_rules(&self.evm_config, new_tip_block)
            .expect("evm_env should not fail for executed block");
        self.store_validation_rules(validation_rules);
    }

    fn max_gas_limit(&self) -> u64 {
        self.block_gas_limit.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns whether EIP-7594 sidecars are allowed
    fn allow_7594_sidecars(&self) -> bool {
        let tip_timestamp = self.fork_tracker.tip_timestamp();

        // If next block is Osaka, allow 7594 sidecars
        if self
            .chain_spec()
            .is_osaka_active_at_timestamp(tip_timestamp.saturating_add(SLOT_DURATION_SECS))
        {
            true
        } else if self
            .chain_spec()
            .is_osaka_active_at_timestamp(tip_timestamp.saturating_add(2 * SLOT_DURATION_SECS))
        {
            let current_timestamp =
                SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();

            // Allow after 4 seconds into last non-Osaka slot
            current_timestamp >= tip_timestamp.saturating_add(4)
        } else {
            false
        }
    }
}

impl<Client, Tx, Evm> TransactionValidator for EthTransactionValidator<Client, Tx, Evm>
where
    Client: ChainSpecProvider<ChainSpec: EthChainSpec + EthereumHardforks> + StateProviderFactory,
    Tx: EthPoolTransaction,
    Evm: ConfigureEvm,
{
    type Transaction = Tx;
    type Block = BlockTy<Evm::Primitives>;

    async fn validate_transaction(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> TransactionValidationOutcome<Self::Transaction> {
        self.validate_one(origin, transaction)
    }

    async fn validate_transactions(
        &self,
        transactions: impl IntoIterator<Item = (TransactionOrigin, Self::Transaction), IntoIter: Send>
            + Send,
    ) -> Vec<TransactionValidationOutcome<Self::Transaction>> {
        self.validate_batch(transactions)
    }

    async fn validate_transactions_with_origin(
        &self,
        origin: TransactionOrigin,
        transactions: impl IntoIterator<Item = Self::Transaction, IntoIter: Send> + Send,
    ) -> Vec<TransactionValidationOutcome<Self::Transaction>> {
        self.validate_batch_with_origin(origin, transactions)
    }

    fn on_new_head_block(&self, new_tip_block: &SealedBlock<Self::Block>) {
        Self::on_new_head_block(self, new_tip_block.header())
    }

    fn frame_validation_context(
        &self,
        new_tip_block: &SealedBlock<Self::Block>,
    ) -> Option<FrameValidationContext> {
        if !self.standard_frame_validation ||
            self.additional_stateless_validation.is_some() ||
            self.additional_stateful_validation.is_some()
        {
            return None;
        }
        let Ok(env) = self.evm_config.evm_env(new_tip_block.header()) else {
            return None;
        };
        Some(FrameValidationContext {
            version: *env.version(),
            base_fee: env.block_env().basefee,
            blob_fee: env.block_env().blob_basefee,
        })
    }

    fn max_tx_input_bytes(&self) -> usize {
        Self::max_tx_input_bytes(self)
    }

    fn kzg_settings(&self) -> EnvKzgSettings {
        Self::kzg_settings(self).clone()
    }
}

/// A builder for [`EthTransactionValidator`] and [`TransactionValidationTaskExecutor`]
#[derive(Debug)]
pub struct EthTransactionValidatorBuilder<Client, Evm> {
    client: Client,
    /// The chain ID transactions must use.
    chain_id: u64,
    /// The EVM configuration to use for validation.
    evm_config: Evm,
    /// Fork indicator whether we are in the Shanghai stage.
    shanghai: bool,
    /// Fork indicator whether we are in the Cancun hardfork.
    cancun: bool,
    /// Fork indicator whether we are in the Prague hardfork.
    prague: bool,
    /// Fork indicator whether we are in the Osaka hardfork.
    osaka: bool,
    /// Fork indicator whether we are in the Amsterdam hardfork.
    amsterdam: bool,
    /// Fork indicator whether we are in the Bogotá hardfork.
    bogota: bool,
    /// Timestamp of the tip block.
    tip_timestamp: u64,
    /// Max blob count at the block's timestamp.
    max_blob_count: u64,
    /// Whether using EIP-2718 type transactions is allowed
    eip2718: bool,
    /// Whether using EIP-1559 type transactions is allowed
    eip1559: bool,
    /// Whether using EIP-4844 type transactions is allowed
    eip4844: bool,
    /// Whether using EIP-7702 type transactions is allowed
    eip7702: bool,
    /// The current max gas limit
    block_gas_limit: AtomicU64,
    /// The current tx fee cap limit in wei locally submitted into the pool.
    tx_fee_cap: Option<u128>,
    /// Minimum priority fee to enforce for acceptance into the pool.
    ///
    /// For legacy and EIP-2930 transactions the gas price is used as the priority fee.
    minimum_priority_fee: Option<u128>,
    /// Determines how many additional tasks to spawn
    ///
    /// Default is 1
    additional_tasks: usize,

    /// Stores the setup and parameters needed for validating KZG proofs.
    kzg_settings: EnvKzgSettings,
    /// How to handle [`TransactionOrigin::Local`](TransactionOrigin) transactions.
    local_transactions_config: LocalTransactionConfig,
    /// Max size in bytes of a single transaction allowed
    max_tx_input_bytes: usize,
    /// Maximum gas limit for individual transactions
    max_tx_gas_limit: Option<u64>,
    /// Disable balance checks during transaction validation
    disable_balance_check: bool,
    /// Bitmap of custom transaction types that are allowed.
    other_tx_types: U256,
    /// Cached transaction validation rules from EVM config.
    validation_rules: TransactionValidationRules,
    /// Whether EIP-7594 blob sidecars are accepted.
    /// When false, EIP-7594 (v1) sidecars are always rejected and EIP-4844 (v0) sidecars
    /// are always accepted, regardless of Osaka fork activation.
    eip7594: bool,
}

impl<Client, Evm> EthTransactionValidatorBuilder<Client, Evm> {
    /// Creates a new builder for the given client and EVM config
    ///
    /// By default this assumes the network is on the `Prague` hardfork and the following
    /// transactions are allowed:
    ///  - Legacy
    ///  - EIP-2718
    ///  - EIP-1559
    ///  - EIP-4844
    ///  - EIP-7702
    pub fn new(client: Client, evm_config: Evm) -> Self
    where
        Client: ChainSpecProvider<ChainSpec: EthChainSpec + EthereumHardforks>
            + BlockReaderIdExt<Header = HeaderTy<Evm::Primitives>>,
        Evm: ConfigureEvm,
    {
        let chain_spec = client.chain_spec();
        let tip = client
            .header_by_id(BlockId::latest())
            .expect("failed to fetch latest header")
            .expect("latest header is not found");
        let validation_rules = transaction_validation_rules(&evm_config, &tip)
            .expect("evm_env should not fail for latest block");

        Self {
            block_gas_limit: tip.gas_limit().into(),
            client,
            chain_id: chain_spec.chain().id(),
            evm_config,
            minimum_priority_fee: None,
            additional_tasks: 1,
            kzg_settings: EnvKzgSettings::Default,
            local_transactions_config: Default::default(),
            max_tx_input_bytes: DEFAULT_MAX_TX_INPUT_BYTES,
            tx_fee_cap: Some(1e18 as u128),
            max_tx_gas_limit: None,
            // by default all transaction types are allowed
            eip2718: true,
            eip1559: true,
            eip4844: true,
            eip7702: true,

            shanghai: chain_spec.is_shanghai_active_at_timestamp(tip.timestamp()),
            cancun: chain_spec.is_cancun_active_at_timestamp(tip.timestamp()),
            prague: chain_spec.is_prague_active_at_timestamp(tip.timestamp()),
            osaka: chain_spec.is_osaka_active_at_timestamp(tip.timestamp()),
            amsterdam: chain_spec.is_amsterdam_active_at_timestamp(tip.timestamp()),
            bogota: chain_spec.is_bogota_active_at_timestamp(tip.timestamp()),

            tip_timestamp: tip.timestamp(),

            max_blob_count: chain_spec
                .blob_params_at_timestamp(tip.timestamp())
                .unwrap_or_else(BlobParams::prague)
                .max_blobs_per_tx,

            // balance checks are enabled by default
            disable_balance_check: false,

            // no custom transaction types by default
            other_tx_types: U256::ZERO,

            validation_rules,

            // EIP-7594 sidecars are accepted by default (standard Ethereum behavior)
            eip7594: true,
        }
    }

    /// Disables the Cancun fork.
    pub const fn no_cancun(self) -> Self {
        self.set_cancun(false)
    }

    /// Whether to allow exemptions for local transaction exemptions.
    pub fn with_local_transactions_config(
        mut self,
        local_transactions_config: LocalTransactionConfig,
    ) -> Self {
        self.local_transactions_config = local_transactions_config;
        self
    }

    /// Set the Cancun fork.
    pub const fn set_cancun(mut self, cancun: bool) -> Self {
        self.cancun = cancun;
        self
    }

    /// Disables the Shanghai fork.
    pub const fn no_shanghai(self) -> Self {
        self.set_shanghai(false)
    }

    /// Set the Shanghai fork.
    pub const fn set_shanghai(mut self, shanghai: bool) -> Self {
        self.shanghai = shanghai;
        self
    }

    /// Disables the Prague fork.
    pub const fn no_prague(self) -> Self {
        self.set_prague(false)
    }

    /// Set the Prague fork.
    pub const fn set_prague(mut self, prague: bool) -> Self {
        self.prague = prague;
        self
    }

    /// Disables the Osaka fork.
    pub const fn no_osaka(self) -> Self {
        self.set_osaka(false)
    }

    /// Set the Osaka fork.
    pub const fn set_osaka(mut self, osaka: bool) -> Self {
        self.osaka = osaka;
        self
    }

    /// Disables the Amsterdam fork.
    pub const fn no_amsterdam(self) -> Self {
        self.set_amsterdam(false)
    }

    /// Set the Amsterdam fork.
    pub const fn set_amsterdam(mut self, amsterdam: bool) -> Self {
        self.amsterdam = amsterdam;
        self
    }

    /// Disables the Bogotá fork.
    pub const fn no_bogota(self) -> Self {
        self.set_bogota(false)
    }

    /// Sets the Bogotá fork activation state.
    pub const fn set_bogota(mut self, bogota: bool) -> Self {
        self.bogota = bogota;
        self
    }

    /// Disables the support for EIP-2718 transactions.
    pub const fn no_eip2718(self) -> Self {
        self.set_eip2718(false)
    }

    /// Set the support for EIP-2718 transactions.
    pub const fn set_eip2718(mut self, eip2718: bool) -> Self {
        self.eip2718 = eip2718;
        self
    }

    /// Disables the support for EIP-1559 transactions.
    pub const fn no_eip1559(self) -> Self {
        self.set_eip1559(false)
    }

    /// Set the support for EIP-1559 transactions.
    pub const fn set_eip1559(mut self, eip1559: bool) -> Self {
        self.eip1559 = eip1559;
        self
    }

    /// Disables the support for EIP-4844 transactions.
    pub const fn no_eip4844(self) -> Self {
        self.set_eip4844(false)
    }

    /// Set the support for EIP-4844 transactions.
    pub const fn set_eip4844(mut self, eip4844: bool) -> Self {
        self.eip4844 = eip4844;
        self
    }

    /// Disables the support for EIP-7702 transactions.
    pub const fn no_eip7702(self) -> Self {
        self.set_eip7702(false)
    }

    /// Set the support for EIP-7702 transactions.
    pub const fn set_eip7702(mut self, eip7702: bool) -> Self {
        self.eip7702 = eip7702;
        self
    }

    /// Disables EIP-7594 blob sidecar support.
    ///
    /// When disabled, EIP-7594 (v1) blob sidecars are always rejected and EIP-4844 (v0)
    /// sidecars are always accepted, regardless of Osaka fork activation.
    ///
    /// Use this for chains that do not adopt EIP-7594 (`PeerDAS`).
    pub const fn no_eip7594(self) -> Self {
        self.set_eip7594(false)
    }

    /// Set EIP-7594 blob sidecar support.
    ///
    /// When true (default), standard Ethereum behavior applies: v0 sidecars before Osaka,
    /// v1 sidecars after Osaka. When false, v1 sidecars are always rejected.
    pub const fn set_eip7594(mut self, eip7594: bool) -> Self {
        self.eip7594 = eip7594;
        self
    }

    /// Sets the [`EnvKzgSettings`] to use for validating KZG proofs.
    pub fn kzg_settings(mut self, kzg_settings: EnvKzgSettings) -> Self {
        self.kzg_settings = kzg_settings;
        self
    }

    /// Sets a minimum priority fee that's enforced for acceptance into the pool.
    ///
    /// This applies to all transaction types. For legacy and EIP-2930 transactions the gas price
    /// is used as the priority fee.
    pub const fn with_minimum_priority_fee(mut self, minimum_priority_fee: Option<u128>) -> Self {
        self.minimum_priority_fee = minimum_priority_fee;
        self
    }

    /// Sets the number of additional tasks to spawn.
    pub const fn with_additional_tasks(mut self, additional_tasks: usize) -> Self {
        self.additional_tasks = additional_tasks;
        self
    }

    /// Sets a max size in bytes of a single transaction allowed into the pool
    pub const fn with_max_tx_input_bytes(mut self, max_tx_input_bytes: usize) -> Self {
        self.max_tx_input_bytes = max_tx_input_bytes;
        self
    }

    /// Sets the block gas limit
    ///
    /// Transactions with a gas limit greater than this will be rejected.
    pub fn set_block_gas_limit(self, block_gas_limit: u64) -> Self {
        self.block_gas_limit.store(block_gas_limit, std::sync::atomic::Ordering::Relaxed);
        self
    }

    /// Sets the block gas limit
    ///
    /// Transactions with a gas limit greater than this will be rejected.
    pub const fn set_tx_fee_cap(mut self, tx_fee_cap: u128) -> Self {
        self.tx_fee_cap = Some(tx_fee_cap);
        self
    }

    /// Sets the maximum gas limit for individual transactions
    pub const fn with_max_tx_gas_limit(mut self, max_tx_gas_limit: Option<u64>) -> Self {
        self.max_tx_gas_limit = max_tx_gas_limit;
        self
    }

    /// Disables balance checks during transaction validation
    pub const fn disable_balance_check(mut self) -> Self {
        self.disable_balance_check = true;
        self
    }

    /// Adds a custom transaction type to the validator.
    pub const fn with_custom_tx_type(mut self, tx_type: u8) -> Self {
        self.other_tx_types.set_bit(tx_type as usize, true);
        self
    }

    /// Builds a the [`EthTransactionValidator`] without spawning validator tasks.
    pub fn build<Tx, S>(self, blob_store: S) -> EthTransactionValidator<Client, Tx, Evm>
    where
        S: BlobStore,
    {
        let Self {
            client,
            chain_id,
            evm_config,
            shanghai,
            cancun,
            prague,
            osaka,
            amsterdam,
            bogota,
            tip_timestamp,
            eip2718,
            eip1559,
            eip4844,
            eip7702,
            block_gas_limit,
            tx_fee_cap,
            minimum_priority_fee,
            kzg_settings,
            local_transactions_config,
            max_tx_input_bytes,
            max_tx_gas_limit,
            disable_balance_check,
            max_blob_count,
            additional_tasks: _,
            other_tx_types,
            validation_rules,
            eip7594,
        } = self;

        let fork_tracker = ForkTracker {
            shanghai: AtomicBool::new(shanghai),
            cancun: AtomicBool::new(cancun),
            prague: AtomicBool::new(prague),
            osaka: AtomicBool::new(osaka),
            amsterdam: AtomicBool::new(amsterdam),
            bogota: AtomicBool::new(bogota),
            tip_timestamp: AtomicU64::new(tip_timestamp),
            max_blob_count: AtomicU64::new(max_blob_count),
            max_initcode_size: AtomicUsize::new(validation_rules.max_initcode_size),
            tx_gas_limit_cap: AtomicU64::new(validation_rules.tx_gas_limit_cap),
        };
        let transaction_validation_gas_rules =
            AtomicTransactionValidationGasRules::new(validation_rules.gas_rules);

        EthTransactionValidator {
            client,
            chain_id,
            eip2718,
            eip1559,
            fork_tracker,
            transaction_validation_gas_rules,
            eip4844,
            eip7702,
            block_gas_limit,
            tx_fee_cap,
            minimum_priority_fee,
            blob_store: Box::new(blob_store),
            kzg_settings,
            local_transactions_config,
            max_tx_input_bytes,
            max_tx_gas_limit,
            disable_balance_check,
            evm_config,
            _marker: Default::default(),
            validation_metrics: TxPoolValidationMetrics::default(),
            other_tx_types,
            eip7594,
            additional_stateless_validation: None,
            additional_stateful_validation: None,
            frame_validation: None,
            standard_frame_validation: false,
        }
    }

    /// Builds a [`EthTransactionValidator`] and spawns validation tasks via the
    /// [`TransactionValidationTaskExecutor`]
    ///
    /// The validator will spawn `additional_tasks` additional tasks for validation.
    ///
    /// By default this will spawn 1 additional task.
    pub fn build_with_tasks<Tx, S>(
        self,
        tasks: Runtime,
        blob_store: S,
    ) -> TransactionValidationTaskExecutor<EthTransactionValidator<Client, Tx, Evm>>
    where
        S: BlobStore,
    {
        let additional_tasks = self.additional_tasks;
        let validator = self.build::<Tx, S>(blob_store);
        TransactionValidationTaskExecutor::spawn(validator, &tasks, additional_tasks)
    }
}

/// Keeps track of whether certain forks are activated
#[derive(Debug)]
pub struct ForkTracker {
    /// Tracks if shanghai is activated at the block's timestamp.
    pub shanghai: AtomicBool,
    /// Tracks if cancun is activated at the block's timestamp.
    pub cancun: AtomicBool,
    /// Tracks if prague is activated at the block's timestamp.
    pub prague: AtomicBool,
    /// Tracks if osaka is activated at the block's timestamp.
    pub osaka: AtomicBool,
    /// Tracks if amsterdam is activated at the block's timestamp.
    pub amsterdam: AtomicBool,
    /// Tracks if Bogotá is activated at the block's timestamp.
    pub bogota: AtomicBool,
    /// Tracks max blob count per transaction at the block's timestamp.
    pub max_blob_count: AtomicU64,
    /// Tracks the timestamp of the tip block.
    pub tip_timestamp: AtomicU64,
    /// Cached max initcode size from EVM config
    pub max_initcode_size: AtomicUsize,
    /// Cached transaction gas limit cap from EVM config (0 = no cap)
    pub tx_gas_limit_cap: AtomicU64,
}

/// Transaction validation rules resolved by the configured EVM for a specific block.
#[derive(Debug, Clone, Copy)]
struct TransactionValidationRules {
    max_initcode_size: usize,
    tx_gas_limit_cap: u64,
    gas_rules: EvmTransactionValidationGasRules,
}

fn transaction_validation_rules<Evm>(
    evm_config: &Evm,
    header: &HeaderTy<Evm::Primitives>,
) -> Result<TransactionValidationRules, Evm::Error>
where
    Evm: ConfigureEvm,
{
    let evm_env = evm_config.evm_env(header)?;
    let limits = evm_env.transaction_validation_limits();

    Ok(TransactionValidationRules {
        max_initcode_size: limits.max_initcode_size,
        tx_gas_limit_cap: limits.tx_gas_limit_cap,
        gas_rules: evm_env.transaction_validation_gas_rules(),
    })
}

/// Publishes a coherent gas schedule when the head crosses a fork boundary.
#[derive(Debug)]
struct AtomicTransactionValidationGasRules(RwLock<EvmTransactionValidationGasRules>);

impl AtomicTransactionValidationGasRules {
    const fn new(rules: EvmTransactionValidationGasRules) -> Self {
        Self(RwLock::new(rules))
    }

    fn load(&self) -> RwLockReadGuard<'_, EvmTransactionValidationGasRules> {
        self.0.read()
    }

    fn store(&self, rules: EvmTransactionValidationGasRules) {
        *self.0.write() = rules;
    }
}

impl<Client, Tx, Evm> EthTransactionValidator<Client, Tx, Evm> {
    fn store_validation_rules(&self, rules: TransactionValidationRules) {
        self.fork_tracker
            .max_initcode_size
            .store(rules.max_initcode_size, std::sync::atomic::Ordering::Relaxed);
        self.fork_tracker
            .tx_gas_limit_cap
            .store(rules.tx_gas_limit_cap, std::sync::atomic::Ordering::Relaxed);
        self.transaction_validation_gas_rules.store(rules.gas_rules);
    }
}

impl ForkTracker {
    /// Returns `true` if Shanghai fork is activated.
    pub fn is_shanghai_activated(&self) -> bool {
        self.shanghai.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns `true` if Cancun fork is activated.
    pub fn is_cancun_activated(&self) -> bool {
        self.cancun.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns `true` if Prague fork is activated.
    pub fn is_prague_activated(&self) -> bool {
        self.prague.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns `true` if Osaka fork is activated.
    pub fn is_osaka_activated(&self) -> bool {
        self.osaka.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns `true` if Amsterdam fork is activated.
    pub fn is_amsterdam_activated(&self) -> bool {
        self.amsterdam.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns `true` if Bogotá fork is activated.
    pub fn is_bogota_activated(&self) -> bool {
        self.bogota.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the timestamp of the tip block.
    pub fn tip_timestamp(&self) -> u64 {
        self.tip_timestamp.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the max allowed blob count per transaction.
    pub fn max_blob_count(&self) -> u64 {
        self.max_blob_count.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Ensures that gas limit of the transaction exceeds the intrinsic gas of the transaction, and
/// that its intrinsic regular gas fits the EIP-8037 regular gas cap.
///
/// Caution: This only checks past the Merge hardfork.
pub fn ensure_intrinsic_gas<T: EthPoolTransaction>(
    transaction: &T,
    gas_rules: &EvmTransactionValidationGasRules,
) -> Result<(), InvalidPoolTransactionError> {
    // Native frame validation owns the derived intrinsic and calldata-floor rules.
    if transaction.is_eip8141() {
        if transaction.gas_limit() > gas_rules.version.tx_gas_caps().0 {
            return Err(InvalidTransactionError::GasLimitTooHigh.into())
        }
        return Ok(())
    }

    let required = gas_rules.required_gas(transaction.sender(), transaction);
    // EIP-8037: `tx.gas` may exceed the cap, but intrinsic regular gas and the calldata floor may
    // not, otherwise the transaction can never be included.
    let regular_gas_cap = gas_rules.regular_gas_cap();
    if transaction.gas_limit() < required {
        if fits_adjacent_fork(transaction, gas_rules) {
            return Err(InvalidTransactionError::GasTooLow.into())
        }
        Err(InvalidPoolTransactionError::IntrinsicGasTooLow)
    } else if regular_gas_cap > 0 && required > regular_gas_cap {
        // `GasTooHigh` is not a bad transaction, so peers that still relay these, such as nodes
        // without this check, are not penalized.
        Err(InvalidTransactionError::GasTooHigh.into())
    } else {
        Ok(())
    }
}

/// Whether the adjacent fork would accept the transaction.
fn fits_adjacent_fork<T: EthPoolTransaction>(
    transaction: &T,
    rules: &EvmTransactionValidationGasRules,
) -> bool {
    !transaction.is_eip8141() &&
        rules
            .adjacent_fork_rules()
            .is_some_and(|adjacent| adjacent.fits_limits(transaction.sender(), transaction))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        blobstore::{BlobTransactionCellSidecar, InMemoryBlobStore},
        error::{PoolError, PoolErrorKind},
        test_utils::TransactionBuilder,
        traits::PoolTransaction,
        CoinbaseTipOrdering, EthPooledTransaction, Pool, TransactionPool, TxEip8141ValidationError,
    };
    use alloy_consensus::{
        Header, SignableTransaction, Transaction, TxEip4844, TxEip4844WithSidecar, TxEip8141,
    };
    use alloy_eips::{
        eip1559::ETHEREUM_BLOCK_GAS_LIMIT_30M,
        eip2718::{Decodable2718, Encodable2718},
        eip2930::{AccessList, AccessListItem},
        eip4844::{c_kzg, env_settings::EnvKzgSettings, Blob, BlobTransactionValidationError},
        eip7594::{
            BlobCellMask, BlobTransactionSidecarEip7594, Cell, CELLS_PER_EXT_BLOB,
            MAX_BLOBS_PER_TX_FUSAKA,
        },
        eip7702::Authorization,
        eip7825::MAX_TX_GAS_LIMIT_OSAKA,
        eip8141::{Frame, FrameLimits, FrameMode, TransactionFees},
    };
    use alloy_primitives::{hex, Address, Bytes, Sealable, Signature, TxKind, B256, U256};
    use reth_chainspec::{ChainSpecBuilder, EthereumHardfork, MAINNET};
    use reth_ethereum_primitives::PooledTransactionVariant;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_primitives_traits::{Recovered, SignedTransaction};
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_storage_api::AccountReader;

    fn test_evm_config() -> EthEvmConfig {
        EthEvmConfig::mainnet()
    }

    fn validation_gas_rules(timestamp: u64) -> EvmTransactionValidationGasRules {
        let header = Header { number: 15_537_394, timestamp, ..Default::default() };
        test_evm_config().evm_env(&header).unwrap().transaction_validation_gas_rules()
    }

    /// Mainnet with a 30M genesis gas limit instead of 5,000, since the validator takes its block
    /// gas limit from the latest header.
    fn mock_provider() -> MockEthProvider {
        mock_provider_with_gas_limit(ETHEREUM_BLOCK_GAS_LIMIT_30M)
    }

    fn mock_provider_with_gas_limit(gas_limit: u64) -> MockEthProvider {
        let mut genesis = MAINNET.genesis.clone();
        genesis.gas_limit = gas_limit;
        MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().genesis(genesis).build())
            .with_genesis_block()
    }

    fn get_transaction() -> EthPooledTransaction {
        let raw = "0x02f914950181ad84b2d05e0085117553845b830f7df88080b9143a6040608081523462000414576200133a803803806200001e8162000419565b9283398101608082820312620004145781516001600160401b03908181116200041457826200004f9185016200043f565b92602092838201519083821162000414576200006d9183016200043f565b8186015190946001600160a01b03821692909183900362000414576060015190805193808511620003145760038054956001938488811c9816801562000409575b89891014620003f3578190601f988981116200039d575b50899089831160011462000336576000926200032a575b505060001982841b1c191690841b1781555b8751918211620003145760049788548481811c9116801562000309575b89821014620002f457878111620002a9575b5087908784116001146200023e5793839491849260009562000232575b50501b92600019911b1c19161785555b6005556007805460ff60a01b19169055600880546001600160a01b0319169190911790553015620001f3575060025469d3c21bcecceda100000092838201809211620001de57506000917fddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef9160025530835282815284832084815401905584519384523093a351610e889081620004b28239f35b601190634e487b7160e01b6000525260246000fd5b90606493519262461bcd60e51b845283015260248201527f45524332303a206d696e7420746f20746865207a65726f2061646472657373006044820152fd5b0151935038806200013a565b9190601f198416928a600052848a6000209460005b8c8983831062000291575050501062000276575b50505050811b0185556200014a565b01519060f884600019921b161c191690553880808062000267565b86860151895590970196948501948893500162000253565b89600052886000208880860160051c8201928b8710620002ea575b0160051c019085905b828110620002dd5750506200011d565b60008155018590620002cd565b92508192620002c4565b60228a634e487b7160e01b6000525260246000fd5b90607f16906200010b565b634e487b7160e01b600052604160045260246000fd5b015190503880620000dc565b90869350601f19831691856000528b6000209260005b8d8282106200038657505084116200036d575b505050811b018155620000ee565b015160001983861b60f8161c191690553880806200035f565b8385015186558a979095019493840193016200034c565b90915083600052896000208980850160051c8201928c8610620003e9575b918891869594930160051c01915b828110620003d9575050620000c5565b60008155859450889101620003c9565b92508192620003bb565b634e487b7160e01b600052602260045260246000fd5b97607f1697620000ae565b600080fd5b6040519190601f01601f191682016001600160401b038111838210176200031457604052565b919080601f84011215620004145782516001600160401b038111620003145760209062000475601f8201601f1916830162000419565b92818452828287010111620004145760005b8181106200049d57508260009394955001015290565b85810183015184820184015282016200048756fe608060408181526004918236101561001657600080fd5b600092833560e01c91826306fdde0314610a1c57508163095ea7b3146109f257816318160ddd146109d35781631b4c84d2146109ac57816323b872dd14610833578163313ce5671461081757816339509351146107c357816370a082311461078c578163715018a6146107685781638124f7ac146107495781638da5cb5b1461072057816395d89b411461061d578163a457c2d714610575578163a9059cbb146104e4578163c9567bf914610120575063dd62ed3e146100d557600080fd5b3461011c578060031936011261011c57806020926100f1610b5a565b6100f9610b75565b6001600160a01b0391821683526001865283832091168252845220549051908152f35b5080fd5b905082600319360112610338576008546001600160a01b039190821633036104975760079283549160ff8360a01c1661045557737a250d5630b4cf539739df2c5dacb4c659f2488d92836bffffffffffffffffffffffff60a01b8092161786553087526020938785528388205430156104065730895260018652848920828a52865280858a205584519081527f8c5be1e5ebec7d5bd14f71427d1e84f3dd0314c0f7b2291e5b200ac8c7c3b925863092a38554835163c45a015560e01b815290861685828581845afa9182156103dd57849187918b946103e7575b5086516315ab88c960e31b815292839182905afa9081156103dd576044879289928c916103c0575b508b83895196879586946364e329cb60e11b8652308c870152166024850152165af19081156103b6579086918991610389575b50169060065416176006558385541660604730895288865260c4858a20548860085416928751958694859363f305d71960e01b8552308a86015260248501528d60448501528d606485015260848401524260a48401525af1801561037f579084929161034c575b50604485600654169587541691888551978894859363095ea7b360e01b855284015260001960248401525af1908115610343575061030c575b5050805460ff60a01b1916600160a01b17905580f35b81813d831161033c575b6103208183610b8b565b8101031261033857518015150361011c5738806102f6565b8280fd5b503d610316565b513d86823e3d90fd5b6060809293503d8111610378575b6103648183610b8b565b81010312610374578290386102bd565b8580fd5b503d61035a565b83513d89823e3d90fd5b6103a99150863d88116103af575b6103a18183610b8b565b810190610e33565b38610256565b503d610397565b84513d8a823e3d90fd5b6103d79150843d86116103af576103a18183610b8b565b38610223565b85513d8b823e3d90fd5b6103ff919450823d84116103af576103a18183610b8b565b92386101fb565b845162461bcd60e51b81528085018790526024808201527f45524332303a20617070726f76652066726f6d20746865207a65726f206164646044820152637265737360e01b6064820152608490fd5b6020606492519162461bcd60e51b8352820152601760248201527f74726164696e6720697320616c7265616479206f70656e0000000000000000006044820152fd5b608490602084519162461bcd60e51b8352820152602160248201527f4f6e6c79206f776e65722063616e2063616c6c20746869732066756e6374696f6044820152603760f91b6064820152fd5b9050346103385781600319360112610338576104fe610b5a565b9060243593303303610520575b602084610519878633610bc3565b5160018152f35b600594919454808302908382041483151715610562576127109004820391821161054f5750925080602061050b565b634e487b7160e01b815260118552602490fd5b634e487b7160e01b825260118652602482fd5b9050823461061a578260031936011261061a57610590610b5a565b918360243592338152600160205281812060018060a01b03861682526020522054908282106105c9576020856105198585038733610d31565b608490602086519162461bcd60e51b8352820152602560248201527f45524332303a2064656372656173656420616c6c6f77616e63652062656c6f77604482015264207a65726f60d81b6064820152fd5b80fd5b83833461011c578160031936011261011c57805191809380549160019083821c92828516948515610716575b6020958686108114610703578589529081156106df5750600114610687575b6106838787610679828c0383610b8b565b5191829182610b11565b0390f35b81529295507f8a35acfbc15ff81a39ae7d344fd709f28e8600b4aa8c65c6b64bfe7fe36bd19b5b8284106106cc57505050826106839461067992820101948680610668565b80548685018801529286019281016106ae565b60ff19168887015250505050151560051b8301019250610679826106838680610668565b634e487b7160e01b845260228352602484fd5b93607f1693610649565b50503461011c578160031936011261011c5760085490516001600160a01b039091168152602090f35b50503461011c578160031936011261011c576020906005549051908152f35b833461061a578060031936011261061a57600880546001600160a01b031916905580f35b50503461011c57602036600319011261011c5760209181906001600160a01b036107b4610b5a565b16815280845220549051908152f35b82843461061a578160031936011261061a576107dd610b5a565b338252600160209081528383206001600160a01b038316845290528282205460243581019290831061054f57602084610519858533610d31565b50503461011c578160031936011261011c576020905160128152f35b83833461011c57606036600319011261011c5761084e610b5a565b610856610b75565b6044359160018060a01b0381169485815260209560018752858220338352875285822054976000198903610893575b505050906105199291610bc3565b85891061096957811561091a5733156108cc5750948481979861051997845260018a528284203385528a52039120558594938780610885565b865162461bcd60e51b8152908101889052602260248201527f45524332303a20617070726f766520746f20746865207a65726f206164647265604482015261737360f01b6064820152608490fd5b865162461bcd60e51b81529081018890526024808201527f45524332303a20617070726f76652066726f6d20746865207a65726f206164646044820152637265737360e01b6064820152608490fd5b865162461bcd60e51b8152908101889052601d60248201527f45524332303a20696e73756666696369656e7420616c6c6f77616e63650000006044820152606490fd5b50503461011c578160031936011261011c5760209060ff60075460a01c1690519015158152f35b50503461011c578160031936011261011c576020906002549051908152f35b50503461011c578060031936011261011c57602090610519610a12610b5a565b6024359033610d31565b92915034610b0d5783600319360112610b0d57600354600181811c9186908281168015610b03575b6020958686108214610af05750848852908115610ace5750600114610a75575b6106838686610679828b0383610b8b565b929550600383527fc2575a0e9e593c00f959f8c92f12db2869c3395a3b0502d05e2516446f71f85b5b828410610abb575050508261068394610679928201019438610a64565b8054868501880152928601928101610a9e565b60ff191687860152505050151560051b83010192506106798261068338610a64565b634e487b7160e01b845260229052602483fd5b93607f1693610a44565b8380fd5b6020808252825181830181905290939260005b828110610b4657505060409293506000838284010152601f8019910116010190565b818101860151848201604001528501610b24565b600435906001600160a01b0382168203610b7057565b600080fd5b602435906001600160a01b0382168203610b7057565b90601f8019910116810190811067ffffffffffffffff821117610bad57604052565b634e487b7160e01b600052604160045260246000fd5b6001600160a01b03908116918215610cde5716918215610c8d57600082815280602052604081205491808310610c3957604082827fddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef958760209652828652038282205586815220818154019055604051908152a3565b60405162461bcd60e51b815260206004820152602660248201527f45524332303a207472616e7366657220616d6f756e7420657863656564732062604482015265616c616e636560d01b6064820152608490fd5b60405162461bcd60e51b815260206004820152602360248201527f45524332303a207472616e7366657220746f20746865207a65726f206164647260448201526265737360e81b6064820152608490fd5b60405162461bcd60e51b815260206004820152602560248201527f45524332303a207472616e736665722066726f6d20746865207a65726f206164604482015264647265737360d81b6064820152608490fd5b6001600160a01b03908116918215610de25716918215610d925760207f8c5be1e5ebec7d5bd14f71427d1e84f3dd0314c0f7b2291e5b200ac8c7c3b925918360005260018252604060002085600052825280604060002055604051908152a3565b60405162461bcd60e51b815260206004820152602260248201527f45524332303a20617070726f766520746f20746865207a65726f206164647265604482015261737360f01b6064820152608490fd5b60405162461bcd60e51b8152602060048201526024808201527f45524332303a20617070726f76652066726f6d20746865207a65726f206164646044820152637265737360e01b6064820152608490fd5b90816020910312610b7057516001600160a01b0381168103610b70579056fea2646970667358221220285c200b3978b10818ff576bb83f2dc4a2a7c98dfb6a36ea01170de792aa652764736f6c63430008140033000000000000000000000000000000000000000000000000000000000000008000000000000000000000000000000000000000000000000000000000000000c0000000000000000000000000d3fd4f95820a9aa848ce716d6c200eaefb9a2e4900000000000000000000000000000000000000000000000000000000000000640000000000000000000000000000000000000000000000000000000000000003543131000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000035431310000000000000000000000000000000000000000000000000000000000c001a04e551c75810ffdfe6caff57da9f5a8732449f42f0f4c57f935b05250a76db3b6a046cd47e6d01914270c1ec0d9ac7fae7dfb240ec9a8b6ec7898c4d6aa174388f2";

        let data = hex::decode(raw).unwrap();
        let tx = PooledTransactionVariant::decode_2718(&mut data.as_ref()).unwrap();

        EthPooledTransaction::from_pooled(tx.try_into_recovered().unwrap())
    }

    fn eip1559_tx(
        to: Address,
        sender: Address,
        value: u64,
        gas_limit: u64,
    ) -> EthPooledTransaction {
        let tx = alloy_consensus::TxEip1559 {
            chain_id: 1,
            nonce: 0,
            gas_limit,
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 0,
            to: to.into(),
            value: U256::from(value),
            ..Default::default()
        };
        pooled_eip1559_tx(tx, sender)
    }

    fn pooled_eip1559_tx(tx: alloy_consensus::TxEip1559, sender: Address) -> EthPooledTransaction {
        let signed = reth_ethereum_primitives::TransactionSigned::new_unhashed(
            tx.into(),
            alloy_primitives::Signature::test_signature(),
        );
        EthPooledTransaction::new(
            alloy_consensus::transaction::Recovered::new_unchecked(signed, sender),
            200,
        )
    }

    fn eip8141_tx(chain_id: u64, sender: Address) -> EthPooledTransaction {
        eip8141_tx_with_blobs(chain_id, sender, 0)
    }

    fn eip8141_tx_with_blobs(chain_id: u64, sender: Address, blobs: usize) -> EthPooledTransaction {
        let tx = TxEip8141 {
            chain_id,
            sender,
            frames: vec![Frame::default()],
            fees: TransactionFees { max_priority_fee_per_gas: U256::ZERO, max_fee: U256::from(1) },
            blob_versioned_hashes: vec![B256::repeat_byte(1); blobs],
            ..Default::default()
        };
        let encoded_length = tx.eip2718_encoded_length();
        let tx = reth_ethereum_primitives::TransactionSigned::Eip8141(tx.seal_slow());
        EthPooledTransaction::new(
            alloy_consensus::transaction::Recovered::new_unchecked(tx, sender),
            encoded_length,
        )
    }

    #[reth_concurrency::test]
    fn eip8141_validated_prefix_still_checks_state_nonce() {
        let sender = Address::repeat_byte(0x41);
        for (tx_nonce, state_nonce, valid) in [(0, 0, true), (0, 1, false), (2, 1, true)] {
            let provider = MockEthProvider::default().with_genesis_block();
            let mut validator =
                EthTransactionValidatorBuilder::new(provider.clone(), test_evm_config())
                    .set_bogota(true)
                    .build(InMemoryBlobStore::default());
            validator.set_frame_validation(Arc::new(move |tx: &EthPooledTransaction| {
                Ok(Arc::new(FrameValidation {
                    sender,
                    sender_nonce: tx.nonce(),

                    state_nonce,
                    sender_balance: U256::MAX,
                    sender_code_hash: None,
                    payer: sender,
                    max_cost: U256::ZERO,
                    payer_balance: U256::MAX,
                    head_hash: B256::ZERO,
                    dependencies: Default::default(),
                    expires_at: None,
                }))
            }));
            let mut frame = eip8141_tx(validator.chain_id(), sender)
                .transaction
                .as_eip8141()
                .unwrap()
                .clone()
                .into_inner();
            frame.nonce = tx_nonce;
            let encoded_length = frame.eip2718_encoded_length();
            let transaction = EthPooledTransaction::new(
                alloy_consensus::transaction::Recovered::new_unchecked(
                    reth_ethereum_primitives::TransactionSigned::Eip8141(frame.seal_slow()),
                    sender,
                ),
                encoded_length,
            );
            let outcome =
                validator.validate_stateful(TransactionOrigin::External, transaction, &provider);
            if valid {
                assert!(outcome.is_valid());
            } else {
                assert!(matches!(
                    outcome,
                    TransactionValidationOutcome::Invalid(
                        _,
                        InvalidPoolTransactionError::Consensus(
                            InvalidTransactionError::NonceNotConsistent { tx: 0, state: 1 }
                        )
                    )
                ));
            }
        }
    }

    #[reth_concurrency::test]
    fn frame_provider_failure_preserves_source_and_is_not_invalid() {
        let provider = MockEthProvider::default().with_genesis_block();
        let mut validator =
            EthTransactionValidatorBuilder::new(provider.clone(), test_evm_config())
                .set_bogota(true)
                .build(InMemoryBlobStore::default());
        validator.set_frame_validation(Arc::new(|_| {
            Err(FrameValidationError::other(std::io::Error::other("frame snapshot unavailable")))
        }));
        let transaction = eip8141_tx(validator.chain_id(), Address::repeat_byte(1));
        let hash = *transaction.hash();
        let outcome =
            validator.validate_stateful(TransactionOrigin::External, transaction, &provider);
        let TransactionValidationOutcome::Error(actual_hash, error) = outcome else {
            panic!("provider failure must remain a validation service error")
        };
        assert_eq!(actual_hash, hash);
        let FrameValidationError::Other(source) = error.downcast_ref().unwrap() else {
            panic!("provider failure source was not preserved")
        };
        let source = source.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(source.kind(), std::io::ErrorKind::Other);
        assert_eq!(source.to_string(), "frame snapshot unavailable");
    }

    #[reth_concurrency::test]
    fn unavailable_frame_snapshot_is_not_invalid() {
        let provider = MockEthProvider::default().with_genesis_block();
        let mut validator =
            EthTransactionValidatorBuilder::new(provider.clone(), test_evm_config())
                .set_bogota(true)
                .build(InMemoryBlobStore::default());
        validator.set_frame_validation(Arc::new(|_| {
            Err(FrameValidationError::Unavailable("canonical head unavailable"))
        }));
        let outcome = validator.validate_stateful(
            TransactionOrigin::External,
            eip8141_tx(validator.chain_id(), Address::repeat_byte(1)),
            &provider,
        );
        let TransactionValidationOutcome::Error(_, error) = outcome else {
            panic!("an unavailable canonical snapshot must remain a validation service error")
        };
        assert!(matches!(
            error.downcast_ref::<FrameValidationError>(),
            Some(FrameValidationError::Unavailable("canonical head unavailable"))
        ));
    }

    #[reth_concurrency::test]
    fn frame_context_uses_evm_rules_and_falls_back_for_custom_validation() {
        let provider = mock_provider();
        let mut validator: EthTransactionValidator<_, EthPooledTransaction, _> =
            EthTransactionValidatorBuilder::new(provider, test_evm_config())
                .build(InMemoryBlobStore::default())
                .with_frame_validation();
        let mut block = reth_ethereum_primitives::Block::default();
        block.header.gas_limit = 30_000_000;
        block.header.base_fee_per_gas = Some(7);
        let tip = SealedBlock::seal_slow(block);
        let env = validator.evm_config.evm_env(tip.header()).unwrap();
        assert_eq!(
            validator.frame_validation_context(&tip),
            Some(FrameValidationContext {
                version: *env.version(),
                base_fee: env.block_env().basefee,
                blob_fee: env.block_env().blob_basefee,
            })
        );
        validator.set_additional_stateless_validation(|_, _| Ok(()));
        assert_eq!(validator.frame_validation_context(&tip), None);
        validator.set_additional_stateless_validation_fn_opt(None);
        validator.set_additional_stateful_validation(|_, _, _| Ok(()));
        assert_eq!(validator.frame_validation_context(&tip), None);
        validator.set_additional_stateful_validation_fn_opt(None);
        validator.set_frame_validation(Arc::new(|_| {
            Err(FrameValidationError::Unavailable("custom prefix executor"))
        }));
        assert_eq!(validator.frame_validation_context(&tip), None);
    }

    #[reth_concurrency::test]
    fn frame_policy_failure_is_invalid() {
        let provider = MockEthProvider::default().with_genesis_block();
        let mut validator =
            EthTransactionValidatorBuilder::new(provider.clone(), test_evm_config())
                .set_bogota(true)
                .build(InMemoryBlobStore::default());
        validator.set_frame_validation(Arc::new(|_| {
            Err(FrameValidationError::Invalid(
                Eip8141PoolTransactionError::PublicMempoolPolicy("invalid validation prefix")
                    .into(),
            ))
        }));
        let outcome = validator.validate_stateful(
            TransactionOrigin::External,
            eip8141_tx(validator.chain_id(), Address::repeat_byte(1)),
            &provider,
        );
        assert!(matches!(
            outcome,
            TransactionValidationOutcome::Invalid(
                _,
                InvalidPoolTransactionError::Eip8141(
                    Eip8141PoolTransactionError::PublicMempoolPolicy("invalid validation prefix")
                )
            )
        ));
    }

    #[reth_concurrency::test]
    fn eip8141_external_transactions_require_public_validation() {
        let provider = mock_provider();
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .set_bogota(true)
            .build(InMemoryBlobStore::default());
        let transaction = eip8141_tx(validator.chain_id(), Address::repeat_byte(0x41));

        assert!(matches!(
            validator.validate_stateless(TransactionOrigin::External, &transaction),
            Err(InvalidPoolTransactionError::Eip8141(
                Eip8141PoolTransactionError::PublicMempoolValidationUnavailable
            ))
        ));
        let validator = validator.with_frame_validation();
        validator.validate_stateless(TransactionOrigin::External, &transaction).unwrap();
    }

    #[reth_concurrency::test]
    fn eip8141_rejected_without_penalty_before_bogota() {
        let validator = EthTransactionValidatorBuilder::new(mock_provider(), test_evm_config())
            .set_bogota(false)
            .build(InMemoryBlobStore::default());
        let transaction = eip8141_tx(validator.chain_id(), Address::repeat_byte(0x41));

        for origin in [TransactionOrigin::Local, TransactionOrigin::External] {
            let error = validator.validate_stateless(origin, &transaction).unwrap_err();
            assert!(matches!(
                error,
                InvalidPoolTransactionError::Eip8141(Eip8141PoolTransactionError::NotActivated)
            ));
            assert!(!PoolError::new(*transaction.hash(), error).is_bad_transaction());
        }

        // A frame for another chain is still a bad transaction before Bogota.
        let wrong_chain = eip8141_tx(validator.chain_id() + 1, transaction.sender());
        let error =
            validator.validate_stateless(TransactionOrigin::External, &wrong_chain).unwrap_err();
        assert!(matches!(
            error,
            InvalidPoolTransactionError::Eip8141(Eip8141PoolTransactionError::ChainIdMismatch)
        ));
        assert!(PoolError::new(*wrong_chain.hash(), error).is_bad_transaction());

        // A malformed frame is still a bad transaction before Bogota.
        let count = MAX_BLOBS_PER_TX_FUSAKA as usize + 1;
        let malformed = eip8141_tx_with_blobs(validator.chain_id(), transaction.sender(), count);
        let error =
            validator.validate_stateless(TransactionOrigin::External, &malformed).unwrap_err();
        assert!(matches!(
            error,
            InvalidPoolTransactionError::Eip8141(Eip8141PoolTransactionError::InvalidTransaction(
                TxEip8141ValidationError::BlobCount(n)
            )) if n == count
        ));
        assert!(PoolError::new(*malformed.hash(), error).is_bad_transaction());
    }

    #[reth_concurrency::test]
    fn eip8141_pool_validation_uses_configured_evm() {
        let sender = Address::repeat_byte(0x41);
        let balance = U256::from(1_000_000);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().bogota_activated().build());
        let evm_config = EthEvmConfig::new(provider.chain_spec());
        let header = Header {
            gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
            timestamp: 1,
            base_fee_per_gas: Some(1),
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            slot_number: Some(1),
            ..Default::default()
        };
        let head_hash = header.hash_slow();
        provider
            .add_block(head_hash, reth_ethereum_primitives::Block::new(header, Default::default()));
        provider.add_account(
            sender,
            ExtendedAccount::new(0, balance).with_bytecode(hex!("60035f5faa00").into()),
        );
        for (configured, execution, valid) in [
            (None, MAX_VERIFY_GAS, true),
            (None, MAX_VERIFY_GAS + 1, false),
            (Some(MAX_VERIFY_GAS + 1), MAX_VERIFY_GAS + 1, false),
            (Some(MAX_VERIFY_GAS + 1), MAX_VERIFY_GAS, true),
            (Some(MAX_VERIFY_GAS - 1), MAX_VERIFY_GAS, false),
            (Some(MAX_VERIFY_GAS - 1), MAX_VERIFY_GAS - 1, true),
            (Some(0), MAX_VERIFY_GAS, false),
        ] {
            let validator =
                EthTransactionValidatorBuilder::new(provider.clone(), evm_config.clone())
                    .build(InMemoryBlobStore::default());
            let validator = match configured {
                Some(limit) => validator.with_frame_validation_max_verify_gas(limit),
                None => validator.with_frame_validation(),
            };
            let frame = TxEip8141 {
                chain_id: validator.chain_id(),
                sender,
                nonce_keys: Some(vec![]),
                frames: vec![Frame {
                    mode: FrameMode::Verify,
                    flags: 3,
                    limits: FrameLimits { execution, state: 0 },
                    ..Default::default()
                }],
                fees: TransactionFees { max_fee: balance, ..Default::default() },
                ..Default::default()
            };
            let maximum_cost = frame.fees.max_fee;
            let encoded_length = frame.eip2718_encoded_length();
            let transaction = EthPooledTransaction::new(
                alloy_consensus::transaction::Recovered::new_unchecked(
                    reth_ethereum_primitives::TransactionSigned::Eip8141(frame.seal_slow()),
                    sender,
                ),
                encoded_length,
            );
            let outcome = validator.validate_one(TransactionOrigin::External, transaction);
            if !valid {
                assert!(matches!(
                    outcome,
                    TransactionValidationOutcome::Invalid(
                        _,
                        InvalidPoolTransactionError::Eip8141(
                            Eip8141PoolTransactionError::PublicMempoolPolicy(
                                "verification gas budget exceeded"
                            )
                        )
                    )
                ));
                continue;
            }
            let TransactionValidationOutcome::Valid { transaction, propagate, .. } = outcome else {
                panic!("public frame validation failed: {outcome:?}")
            };
            let metadata = transaction.transaction().frame_validation().unwrap();
            assert!(propagate);
            assert_eq!(metadata.head_hash, head_hash);
            assert_eq!(metadata.sender, sender);
            assert_eq!(metadata.payer, sender);
            assert_eq!(metadata.max_cost, maximum_cost);
            assert_eq!(metadata.payer_balance, balance);
            assert_eq!(provider.basic_account(&sender).unwrap().unwrap().balance, balance);
        }
    }

    #[reth_concurrency::test]
    fn frame_state_reservation_can_fit_a_later_head() {
        let limit = ETHEREUM_BLOCK_GAS_LIMIT_30M;
        let validator = EthTransactionValidatorBuilder::new(mock_provider(), test_evm_config())
            .set_bogota(true)
            .build(InMemoryBlobStore::default())
            .with_frame_validation();
        let frame = TxEip8141 {
            chain_id: validator.chain_id(),
            frames: vec![
                Frame { mode: FrameMode::Verify, flags: 3, ..Default::default() },
                Frame {
                    limits: FrameLimits { execution: 0, state: limit + 1 },
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let tx = EthPooledTransaction::new(
            Recovered::new_unchecked(
                reth_ethereum_primitives::TransactionSigned::Eip8141(frame.seal_slow()),
                Address::ZERO,
            ),
            0,
        );
        let error = validator.validate_stateless(TransactionOrigin::External, &tx).unwrap_err();
        assert!(matches!(
            error,
            InvalidPoolTransactionError::Eip8141(Eip8141PoolTransactionError::ExceedsBlockGasLimit(
                gas, block
            )) if gas == limit + 1 && block == limit
        ));
        assert!(!PoolError::new(*tx.hash(), error).is_bad_transaction());
        validator.on_new_head_block(&Header { gas_limit: limit + 1, ..Default::default() });
        validator.validate_stateless(TransactionOrigin::External, &tx).unwrap();
    }

    #[reth_concurrency::test]
    fn blob_count_obeys_active_limit() {
        let provider = mock_provider();
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .set_bogota(true)
            .set_cancun(true)
            .build(InMemoryBlobStore::default());
        validator.fork_tracker.max_blob_count.store(1, std::sync::atomic::Ordering::Relaxed);
        let sender = Address::repeat_byte(0x41);
        for count in [0, 1] {
            let transaction = eip8141_tx_with_blobs(validator.chain_id(), sender, count);
            validator.validate_stateless(TransactionOrigin::Local, &transaction).unwrap();
        }
        let transaction = eip8141_tx_with_blobs(validator.chain_id(), sender, 2);
        assert!(matches!(
            validator.validate_stateless(TransactionOrigin::Local, &transaction),
            Err(InvalidPoolTransactionError::Eip4844(
                Eip4844PoolTransactionError::TooManyEip4844Blobs { have: 2, permitted: 1 }
            ))
        ));

        // 15k gas fits Amsterdam but not Osaka. Only a valid blob count gets the exemption.
        validator.transaction_validation_gas_rules.store(EvmTransactionValidationGasRules {
            version: evm2::Version::new(evm2::SpecId::OSAKA),
        });
        for count in 0..=2 {
            let tx = TxEip4844 {
                chain_id: validator.chain_id(),
                gas_limit: 15_000,
                max_fee_per_gas: 1,
                max_fee_per_blob_gas: 1,
                blob_versioned_hashes: vec![B256::repeat_byte(1); count],
                ..Default::default()
            };
            let signed = tx.into_signed(Signature::test_signature());
            let pooled = EthPooledTransaction::new(
                alloy_consensus::transaction::Recovered::new_unchecked(signed.into(), sender),
                0,
            );
            let error =
                validator.validate_stateless(TransactionOrigin::External, &pooled).unwrap_err();
            assert_eq!(
                PoolError::new(*pooled.hash(), error).is_bad_transaction(),
                count != 1,
                "blob count {count}"
            );
        }
    }

    #[reth_concurrency::test]
    fn eip8141_local_transaction_skips_eoa_and_sender_balance_checks() {
        let sender = Address::repeat_byte(0x41);
        let provider = mock_provider();
        provider.add_account(
            sender,
            ExtendedAccount::new(0, U256::ZERO).with_bytecode(Bytes::from_static(&[0x60, 0x00])),
        );
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .set_bogota(true)
            .build(InMemoryBlobStore::default());
        let transaction = eip8141_tx(validator.chain_id(), sender);

        assert!(matches!(
            validator.validate_one(TransactionOrigin::Local, transaction),
            TransactionValidationOutcome::Valid { propagate: false, .. }
        ));
    }

    /// EIP-2780 replaces the flat 21k intrinsic base with a decomposed one: 12k base, plus a cold
    /// account access for `tx.to` and a transfer charge when `tx.value` is non-zero, with a
    /// carve-out for self-transfers.
    #[test]
    fn intrinsic_gas_eip2780() {
        let sender = Address::repeat_byte(1);
        let recipient = Address::repeat_byte(2);

        let amsterdam = || EvmTransactionValidationGasRules {
            version: evm2::Version::new(evm2::SpecId::AMSTERDAM),
        };
        let pre_amsterdam = || EvmTransactionValidationGasRules {
            version: evm2::Version::new(evm2::SpecId::OSAKA),
        };

        // Self-transfer: base cost only (12k), where pre-Amsterdam it pays the flat 21k.
        let self_transfer = eip1559_tx(sender, sender, 1, 15_000);
        assert!(ensure_intrinsic_gas(&self_transfer, &amsterdam()).is_ok());
        assert!(ensure_intrinsic_gas(&self_transfer, &pre_amsterdam()).is_err());

        // Zero-value call to another account: base + cold account access (15k).
        let zero_value = eip1559_tx(recipient, sender, 0, 15_000);
        assert!(ensure_intrinsic_gas(&zero_value, &amsterdam()).is_ok());
        assert!(
            ensure_intrinsic_gas(&eip1559_tx(recipient, sender, 0, 14_999), &amsterdam()).is_err()
        );

        // Value transfer to another account: base + cold access + transfer log + value cost (21k).
        assert!(
            ensure_intrinsic_gas(&eip1559_tx(recipient, sender, 1, 15_000), &amsterdam()).is_err()
        );
        assert!(
            ensure_intrinsic_gas(&eip1559_tx(recipient, sender, 1, 21_000), &amsterdam()).is_ok()
        );
    }

    #[reth_concurrency::test]
    fn osaka_head_skips_penalty_for_amsterdam_valid_txs() {
        let validator = EthTransactionValidatorBuilder::new(mock_provider(), test_evm_config())
            .build(InMemoryBlobStore::default());
        let max_gas = evm2::constants::MAX_TX_TOTAL_GAS_LIMIT_AMSTERDAM;
        validator.on_new_head_block(&Header {
            timestamp: MAINNET
                .ethereum_fork_activation(EthereumHardfork::Osaka)
                .as_timestamp()
                .unwrap(),
            gas_limit: max_gas + 2,
            ..Default::default()
        });

        let osaka = evm2::Version::base(evm2::SpecId::OSAKA).max_initcode_size;
        let amsterdam = evm2::Version::base(evm2::SpecId::AMSTERDAM).max_initcode_size;
        for (gas_limit, initcode_len, bad) in [
            (MAX_TX_GAS_LIMIT_OSAKA + 1, 0, false),
            (max_gas, 0, false),
            (max_gas + 1, 0, true),
            (10_000_000, osaka + 1, false),
            (10_000_000, amsterdam, false),
            (10_000_000, amsterdam + 1, true),
            (21_000, osaka + 1, true), // Too little gas on both forks.
        ] {
            let tx = pooled_eip1559_tx(
                alloy_consensus::TxEip1559 {
                    chain_id: validator.chain_id(),
                    gas_limit,
                    max_fee_per_gas: 1,
                    to: if initcode_len == 0 { Address::ZERO.into() } else { TxKind::Create },
                    input: vec![0; initcode_len].into(),
                    ..Default::default()
                },
                Address::repeat_byte(1),
            );
            let local = validator.validate_stateless(TransactionOrigin::Local, &tx).unwrap_err();
            if initcode_len == 0 {
                assert!(matches!(
                    local,
                    InvalidPoolTransactionError::Consensus(
                        InvalidTransactionError::GasLimitTooHigh
                    )
                ));
            } else {
                assert!(matches!(local, InvalidPoolTransactionError::ExceedsMaxInitCodeSize(..)));
            }
            let error = validator.validate_stateless(TransactionOrigin::External, &tx).unwrap_err();
            assert_eq!(
                PoolError::new(*tx.hash(), error).is_bad_transaction(),
                bad,
                "gas {gas_limit}, initcode {initcode_len}"
            );
        }

        // The adjacent fork does not mask a wrong chain id.
        let tx = pooled_eip1559_tx(
            alloy_consensus::TxEip1559 {
                chain_id: validator.chain_id() + 1,
                gas_limit: 10_000_000,
                max_fee_per_gas: 1,
                to: TxKind::Create,
                input: vec![0; osaka + 1].into(),
                ..Default::default()
            },
            Address::repeat_byte(1),
        );
        assert!(matches!(
            validator.validate_stateless(TransactionOrigin::External, &tx),
            Err(InvalidPoolTransactionError::Consensus(InvalidTransactionError::ChainIdMismatch))
        ));

        // Covering Amsterdam's intrinsic cost still exceeds its execution cap.
        let sender = Address::repeat_byte(1);
        let mut tx = alloy_consensus::TxEip1559 {
            chain_id: validator.chain_id(),
            max_fee_per_gas: 1,
            to: Address::repeat_byte(2).into(),
            access_list: AccessList(vec![AccessListItem::default(); 4_011]),
            ..Default::default()
        };
        let amsterdam_rules = EvmTransactionValidationGasRules {
            version: evm2::Version::new(evm2::SpecId::AMSTERDAM),
        };
        tx.gas_limit = amsterdam_rules.required_gas(sender, &tx);
        assert!(tx.gas_limit > MAX_TX_GAS_LIMIT_OSAKA);
        let tx = pooled_eip1559_tx(tx, sender);
        let error = validator.validate_stateless(TransactionOrigin::External, &tx).unwrap_err();
        assert!(PoolError::new(*tx.hash(), error).is_bad_transaction());
    }

    #[test]
    fn intrinsic_gas_fork_rejections_are_not_bad() {
        let sender = Address::repeat_byte(1);
        let recipient = Address::repeat_byte(2);
        let mut calldata = alloy_consensus::TxEip1559 {
            chain_id: 1,
            gas_limit: 61_000,
            max_fee_per_gas: 1,
            to: recipient.into(),
            input: vec![1; 1_000].into(),
            ..Default::default()
        };
        for (spec, transaction) in [
            (evm2::SpecId::OSAKA, eip1559_tx(sender, sender, 1, 15_000)),
            (evm2::SpecId::AMSTERDAM, pooled_eip1559_tx(calldata.clone(), sender)),
            (evm2::SpecId::BOGOTA, pooled_eip1559_tx(calldata.clone(), sender)),
        ] {
            let rules = EvmTransactionValidationGasRules { version: evm2::Version::new(spec) };
            let error = ensure_intrinsic_gas(&transaction, &rules).unwrap_err();
            assert!(matches!(
                error,
                InvalidPoolTransactionError::Consensus(InvalidTransactionError::GasTooLow)
            ));
            assert!(!PoolError::new(*transaction.hash(), error).is_bad_transaction());
        }

        // An access list can fit Osaka's intrinsic cost but exceed Amsterdam's execution cap.
        let mut access_list = calldata.clone();
        access_list.access_list = AccessList(vec![AccessListItem::default(); 4_011]);
        let rules = EvmTransactionValidationGasRules {
            version: evm2::Version::new(evm2::SpecId::AMSTERDAM),
        };
        for (limit, bad) in [(MAX_TX_GAS_LIMIT_OSAKA, false), (MAX_TX_GAS_LIMIT_OSAKA + 1, true)] {
            access_list.gas_limit = limit;
            let tx = pooled_eip1559_tx(access_list.clone(), sender);
            let error = ensure_intrinsic_gas(&tx, &rules).unwrap_err();
            assert_eq!(PoolError::new(*tx.hash(), error).is_bad_transaction(), bad);
        }

        // Both sizes fit Osaka's gas floor, but only creation is subject to its initcode limit.
        let max = evm2::Version::base(evm2::SpecId::OSAKA).max_initcode_size;
        for (to, len, bad) in [
            (TxKind::Create, max, false),
            (TxKind::Create, max + 1, true),
            (calldata.to, max + 1, false),
        ] {
            let tx = alloy_consensus::TxEip1559 {
                to,
                input: vec![0; len].into(),
                gas_limit: 1_000_000,
                ..calldata.clone()
            };
            let tx = pooled_eip1559_tx(tx, sender);
            let error = ensure_intrinsic_gas(&tx, &rules).unwrap_err();
            assert_eq!(PoolError::new(*tx.hash(), error).is_bad_transaction(), bad);
        }

        calldata.gas_limit = 20_999;
        let transaction = pooled_eip1559_tx(calldata, sender);
        for spec in [evm2::SpecId::OSAKA, evm2::SpecId::AMSTERDAM, evm2::SpecId::BOGOTA] {
            let rules = EvmTransactionValidationGasRules { version: evm2::Version::new(spec) };
            let error = ensure_intrinsic_gas(&transaction, &rules).unwrap_err();
            assert!(matches!(error, InvalidPoolTransactionError::IntrinsicGasTooLow));
            assert!(PoolError::new(*transaction.hash(), error).is_bad_transaction());
        }

        // A custom initcode limit is not a canonical schedule.
        let mut custom = evm2::Version::new(evm2::SpecId::OSAKA);
        custom.max_initcode_size -= 1;
        assert!(EvmTransactionValidationGasRules { version: custom }
            .adjacent_fork_rules()
            .is_none());

        let mut custom = evm2::Version::new(evm2::SpecId::AMSTERDAM);
        custom.gas_params.set(evm2::version::GasId::TxBaseStipend, 30_000);
        let transaction = eip1559_tx(recipient, sender, 0, 21_000);
        let error = ensure_intrinsic_gas(
            &transaction,
            &EvmTransactionValidationGasRules { version: custom },
        )
        .unwrap_err();
        assert!(matches!(error, InvalidPoolTransactionError::IntrinsicGasTooLow));
        assert!(PoolError::new(*transaction.hash(), error).is_bad_transaction());
    }

    /// EIP-8037: `tx.gas` may exceed the cap, but intrinsic regular gas and the calldata floor may
    /// not.
    #[test]
    fn intrinsic_regular_gas_cap_eip8037() {
        let cap = evm2::Version::new(evm2::SpecId::AMSTERDAM).tx_gas_limit_cap;
        let fork_tracker = EvmTransactionValidationGasRules {
            version: evm2::Version::new(evm2::SpecId::AMSTERDAM),
        };
        let is_too_high = |res| {
            matches!(
                res,
                Err(InvalidPoolTransactionError::Consensus(InvalidTransactionError::GasTooHigh))
            )
        };
        let tx = |tx| {
            pooled_eip1559_tx(
                alloy_consensus::TxEip1559 {
                    chain_id: 1,
                    gas_limit: 2 * cap,
                    max_fee_per_gas: 1,
                    to: Address::repeat_byte(2).into(),
                    ..tx
                },
                Address::repeat_byte(1),
            )
        };

        // Zero-value call with `addresses` access list entries: 15,000 + 4,180 intrinsic regular
        // gas per address.
        let access_list_tx = |addresses: u64| {
            tx(alloy_consensus::TxEip1559 {
                access_list: AccessList(
                    (0..addresses)
                        .map(|i| AccessListItem {
                            address: Address::left_padding_from(&i.to_be_bytes()),
                            storage_keys: vec![],
                        })
                        .collect(),
                ),
                ..Default::default()
            })
        };
        // 16,776,800 intrinsic regular gas fits the cap.
        assert!(ensure_intrinsic_gas(&access_list_tx(4_010), &fork_tracker).is_ok());
        // 16,780,980 exceeds it.
        assert!(is_too_high(ensure_intrinsic_gas(&access_list_tx(4_011), &fork_tracker)));

        // Zero-value call with `len` non-zero calldata bytes: the calldata floor (15,000 + 64 per
        // byte) exceeds the cap while intrinsic regular gas (15,000 + 16 per byte) stays below it.
        let calldata_tx = |len: usize| {
            tx(alloy_consensus::TxEip1559 { input: vec![1; len].into(), ..Default::default() })
        };
        // 16,777,176 floor gas fits the cap.
        assert!(ensure_intrinsic_gas(&calldata_tx(261_909), &fork_tracker).is_ok());
        // 16,777,240 exceeds it.
        assert!(is_too_high(ensure_intrinsic_gas(&calldata_tx(261_910), &fork_tracker)));

        // Without the regular gas cap (pre EIP-8037), only the gas limit is checked.
        let mut no_cap = fork_tracker;
        no_cap.version.tx_gas_limit_cap = u64::MAX;
        assert!(ensure_intrinsic_gas(&access_list_tx(4_011), &no_cap).is_ok());
        assert!(ensure_intrinsic_gas(&calldata_tx(261_910), &no_cap).is_ok());
    }

    // <https://github.com/paradigmxyz/reth/issues/5178>
    #[reth_concurrency::test]
    async fn validate_transaction() {
        let transaction = get_transaction();

        let res = ensure_intrinsic_gas(&transaction, &validation_gas_rules(1681338454));
        assert!(res.is_ok());

        let res = ensure_intrinsic_gas(&transaction, &validation_gas_rules(1681338455));
        assert!(res.is_ok());

        let provider = mock_provider();
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), U256::MAX),
        );
        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .build(blob_store.clone());

        let outcome = validator.validate_one(TransactionOrigin::External, transaction.clone());

        assert!(outcome.is_valid());

        let pool =
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default());

        let res = pool.add_external_transaction(transaction.clone()).await;
        assert!(res.is_ok());
        let tx = pool.get(transaction.hash());
        assert!(tx.is_some());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn accepts_sender_with_empty_bytecode() {
        let transaction = get_transaction();
        let provider = mock_provider();
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), U256::MAX).with_bytecode(Bytes::new()),
        );
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .build(InMemoryBlobStore::default());

        let outcome = validator.validate_one(TransactionOrigin::External, transaction);

        assert!(outcome.is_valid());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn validates_nonce_bound() {
        let provider = mock_provider();
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .build(InMemoryBlobStore::default());
        let transaction = |nonce| {
            EthPooledTransaction::try_from_consensus(
                TransactionBuilder::default()
                    .chain_id(validator.chain_id())
                    .nonce(nonce)
                    .gas_limit(21_000)
                    .to(Address::ZERO)
                    .into_eip1559()
                    .try_into_recovered()
                    .unwrap(),
            )
            .unwrap()
        };

        assert!(validator
            .validate_stateless(TransactionOrigin::External, &transaction(u64::MAX - 1))
            .is_ok());
        assert!(matches!(
            validator.validate_stateless(TransactionOrigin::External, &transaction(u64::MAX)),
            Err(InvalidPoolTransactionError::Eip2681)
        ));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn validates_configured_chain_id() {
        let provider = mock_provider();
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .build(InMemoryBlobStore::default());
        let transaction = |chain_id| {
            EthPooledTransaction::try_from_consensus(
                TransactionBuilder::default()
                    .chain_id(chain_id)
                    .gas_limit(21_000)
                    .to(Address::ZERO)
                    .into_eip1559()
                    .try_into_recovered()
                    .unwrap(),
            )
            .unwrap()
        };

        assert!(validator
            .validate_stateless(TransactionOrigin::External, &transaction(validator.chain_id()))
            .is_ok());
        assert!(matches!(
            validator.validate_stateless(
                TransactionOrigin::External,
                &transaction(validator.chain_id() + 1)
            ),
            Err(InvalidPoolTransactionError::Consensus(InvalidTransactionError::ChainIdMismatch))
        ));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn only_recovers_authorities_for_matching_chain_id() {
        let validator = EthTransactionValidatorBuilder::new(mock_provider(), test_evm_config())
            .build(InMemoryBlobStore::default());
        let auth = |chain_id, address| {
            Authorization { chain_id, address, nonce: 0 }.into_signed(Signature::test_signature())
        };
        let universal = auth(U256::ZERO, Address::repeat_byte(1));
        let local = auth(U256::from(validator.chain_id()), Address::repeat_byte(2));
        let foreign = auth(U256::from(validator.chain_id() + 1), Address::repeat_byte(3));
        let oversized = auth(U256::from(u64::MAX) + U256::from(1), Address::repeat_byte(4));
        let expected =
            vec![universal.recover_authority().unwrap(), local.recover_authority().unwrap()];
        let tx = alloy_consensus::TxEip7702 {
            chain_id: validator.chain_id(),
            authorization_list: vec![universal, foreign, local, oversized],
            ..Default::default()
        };
        let signed = reth_ethereum_primitives::TransactionSigned::new_unhashed(
            tx.into(),
            Signature::test_signature(),
        );
        let transaction = EthPooledTransaction::new(
            alloy_consensus::transaction::Recovered::new_unchecked(signed, Address::ZERO),
            200,
        );

        assert_eq!(validator.recover_authorities(&transaction), Some(expected));
    }

    // <https://github.com/paradigmxyz/reth/issues/8550>
    #[reth_concurrency::test]
    async fn invalid_on_gas_limit_too_high() {
        let transaction = get_transaction();

        let provider = MockEthProvider::default().with_genesis_block();
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), U256::MAX),
        );

        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .set_block_gas_limit(1_000_000) // tx gas limit is 1_015_288
            .build(blob_store.clone());

        let outcome = validator.validate_one(TransactionOrigin::External, transaction.clone());

        assert!(outcome.is_invalid());

        let pool =
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default());

        let res = pool.add_external_transaction(transaction.clone()).await;
        assert!(res.is_err());
        assert!(matches!(
            res.unwrap_err().kind,
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::ExceedsGasLimit(
                1_015_288, 1_000_000
            ))
        ));
        let tx = pool.get(transaction.hash());
        assert!(tx.is_none());
    }

    #[reth_concurrency::test]
    async fn invalid_on_fee_cap_exceeded() {
        let transaction = get_transaction();
        let provider = mock_provider();
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), U256::MAX),
        );

        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .set_tx_fee_cap(100) // 100 wei cap
            .build(blob_store.clone());

        let outcome = validator.validate_one(TransactionOrigin::Local, transaction.clone());
        assert!(outcome.is_invalid());

        if let TransactionValidationOutcome::Invalid(_, err) = outcome {
            assert!(matches!(
                err,
                InvalidPoolTransactionError::ExceedsFeeCap { max_tx_fee_wei, tx_fee_cap_wei }
                if (max_tx_fee_wei > tx_fee_cap_wei)
            ));
        }

        let pool =
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default());
        let res = pool.add_transaction(TransactionOrigin::Local, transaction.clone()).await;
        assert!(res.is_err());
        assert!(matches!(
            res.unwrap_err().kind,
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::ExceedsFeeCap { .. })
        ));
        let tx = pool.get(transaction.hash());
        assert!(tx.is_none());
    }

    #[reth_concurrency::test]
    async fn invalid_on_fee_cap_exceeded_with_no_exemptions() {
        let sender = Address::repeat_byte(1);
        let tx = alloy_consensus::TxEip1559 {
            chain_id: 1,
            gas_limit: 21_000,
            max_fee_per_gas: 1e15 as u128, // 21 ETH max fee
            to: Address::repeat_byte(2).into(),
            ..Default::default()
        };
        let transaction = pooled_eip1559_tx(tx, sender);
        let provider = mock_provider();
        provider.add_account(sender, ExtendedAccount::new(0, U256::MAX));

        // default 1 ETH cap
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .with_local_transactions_config(LocalTransactionConfig {
                no_exemptions: true,
                ..Default::default()
            })
            .build(InMemoryBlobStore::default());

        let outcome = validator.validate_one(TransactionOrigin::Local, transaction);
        let TransactionValidationOutcome::Invalid(_, err) = outcome else {
            panic!("expected invalid outcome, got {outcome:?}")
        };
        assert!(matches!(
            err,
            InvalidPoolTransactionError::ExceedsFeeCap { max_tx_fee_wei, tx_fee_cap_wei }
            if max_tx_fee_wei == 21_000 * 1e15 as u128 && tx_fee_cap_wei == 1e18 as u128
        ));
    }

    #[reth_concurrency::test]
    async fn valid_on_zero_fee_cap() {
        let transaction = get_transaction();
        let provider = mock_provider();
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), U256::MAX),
        );

        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .set_tx_fee_cap(0) // no cap
            .build(blob_store);

        let outcome = validator.validate_one(TransactionOrigin::Local, transaction);
        assert!(outcome.is_valid());
    }

    #[reth_concurrency::test]
    async fn valid_on_normal_fee_cap() {
        let transaction = get_transaction();
        let provider = mock_provider();
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), U256::MAX),
        );

        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .set_tx_fee_cap(2e18 as u128) // 2 ETH cap
            .build(blob_store);

        let outcome = validator.validate_one(TransactionOrigin::Local, transaction);
        assert!(outcome.is_valid());
    }

    #[reth_concurrency::test]
    async fn invalid_on_max_tx_gas_limit_exceeded() {
        let transaction = get_transaction();
        let provider = mock_provider();
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), U256::MAX),
        );

        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .with_max_tx_gas_limit(Some(500_000)) // Set limit lower than transaction gas limit (1_015_288)
            .build(blob_store.clone());

        let outcome = validator.validate_one(TransactionOrigin::External, transaction.clone());
        assert!(outcome.is_invalid());

        let pool =
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default());

        let res = pool.add_external_transaction(transaction.clone()).await;
        assert!(res.is_err());
        assert!(matches!(
            res.unwrap_err().kind,
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::MaxTxGasLimitExceeded(
                1_015_288, 500_000
            ))
        ));
        let tx = pool.get(transaction.hash());
        assert!(tx.is_none());
    }

    #[reth_concurrency::test]
    async fn valid_on_max_tx_gas_limit_disabled() {
        let transaction = get_transaction();
        let provider = mock_provider();
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), U256::MAX),
        );

        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .with_max_tx_gas_limit(None) // disabled
            .build(blob_store);

        let outcome = validator.validate_one(TransactionOrigin::External, transaction);
        assert!(outcome.is_valid());
    }

    #[reth_concurrency::test]
    async fn valid_on_max_tx_gas_limit_within_limit() {
        let transaction = get_transaction();
        let provider = mock_provider();
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), U256::MAX),
        );

        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .with_max_tx_gas_limit(Some(2_000_000)) // Set limit higher than transaction gas limit (1_015_288)
            .build(blob_store);

        let outcome = validator.validate_one(TransactionOrigin::External, transaction);
        assert!(outcome.is_valid());
    }

    // Helper function to set up common test infrastructure for priority fee tests
    fn setup_priority_fee_test() -> (EthPooledTransaction, MockEthProvider) {
        let transaction = get_transaction();
        let provider = mock_provider();
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), U256::MAX),
        );
        (transaction, provider)
    }

    // Helper function to create a validator with minimum priority fee
    fn create_validator_with_minimum_fee(
        provider: MockEthProvider,
        minimum_priority_fee: Option<u128>,
        local_config: Option<LocalTransactionConfig>,
    ) -> EthTransactionValidator<MockEthProvider, EthPooledTransaction, EthEvmConfig> {
        let blob_store = InMemoryBlobStore::default();
        let mut builder = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .with_minimum_priority_fee(minimum_priority_fee);

        if let Some(config) = local_config {
            builder = builder.with_local_transactions_config(config);
        }

        builder.build(blob_store)
    }

    #[reth_concurrency::test]
    async fn invalid_on_priority_fee_lower_than_configured_minimum() {
        let (transaction, provider) = setup_priority_fee_test();

        // Verify the test transaction is a dynamic fee transaction
        assert!(transaction.is_dynamic_fee());

        // Set minimum priority fee to be double the transaction's priority fee
        let minimum_priority_fee =
            transaction.max_priority_fee_per_gas().expect("priority fee is expected") * 2;

        let validator =
            create_validator_with_minimum_fee(provider, Some(minimum_priority_fee), None);

        for origin in
            [TransactionOrigin::External, TransactionOrigin::Local, TransactionOrigin::Private]
        {
            let outcome = validator.validate_one(origin, transaction.clone());
            assert!(matches!(
                outcome,
                TransactionValidationOutcome::Invalid(
                    _,
                    InvalidPoolTransactionError::PriorityFeeBelowMinimum {
                        minimum_priority_fee: min_fee
                    }
                ) if min_fee == minimum_priority_fee
            ));
        }

        // Local submission is the path used by `eth_sendRawTransaction`.
        let blob_store = InMemoryBlobStore::default();
        let pool =
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default());

        let res = pool.add_transaction(TransactionOrigin::Local, transaction.clone()).await;
        assert!(res.is_err());
        assert!(matches!(
            res.unwrap_err().kind,
            PoolErrorKind::InvalidTransaction(
                InvalidPoolTransactionError::PriorityFeeBelowMinimum { .. }
            )
        ));
        let tx = pool.get(transaction.hash());
        assert!(tx.is_none());
    }

    #[reth_concurrency::test]
    async fn valid_on_priority_fee_equal_to_minimum() {
        let (transaction, provider) = setup_priority_fee_test();

        // Set minimum priority fee equal to transaction's priority fee
        let tx_priority_fee =
            transaction.max_priority_fee_per_gas().expect("priority fee is expected");
        let validator = create_validator_with_minimum_fee(provider, Some(tx_priority_fee), None);

        let outcome = validator.validate_one(TransactionOrigin::External, transaction);
        assert!(outcome.is_valid());
    }

    #[reth_concurrency::test]
    async fn valid_on_priority_fee_above_minimum() {
        let (transaction, provider) = setup_priority_fee_test();

        // Set minimum priority fee below transaction's priority fee
        let tx_priority_fee =
            transaction.max_priority_fee_per_gas().expect("priority fee is expected");
        let minimum_priority_fee = tx_priority_fee / 2; // Half of transaction's priority fee

        let validator =
            create_validator_with_minimum_fee(provider, Some(minimum_priority_fee), None);

        let outcome = validator.validate_one(TransactionOrigin::External, transaction);
        assert!(outcome.is_valid());
    }

    #[reth_concurrency::test]
    async fn valid_on_minimum_priority_fee_disabled() {
        let (transaction, provider) = setup_priority_fee_test();

        // No minimum priority fee set (default is None)
        let validator = create_validator_with_minimum_fee(provider, None, None);

        let outcome = validator.validate_one(TransactionOrigin::External, transaction);
        assert!(outcome.is_valid());
    }

    #[reth_concurrency::test]
    async fn priority_fee_validation_applies_to_private_transactions() {
        let (transaction, provider) = setup_priority_fee_test();

        // Set minimum priority fee to be double the transaction's priority fee
        let minimum_priority_fee =
            transaction.max_priority_fee_per_gas().expect("priority fee is expected") * 2;

        let validator =
            create_validator_with_minimum_fee(provider, Some(minimum_priority_fee), None);

        // Private transactions are also subject to minimum priority fee validation
        // because they are not considered "local" by default unless specifically configured
        let outcome = validator.validate_one(TransactionOrigin::Private, transaction);
        assert!(outcome.is_invalid());

        if let TransactionValidationOutcome::Invalid(_, err) = outcome {
            assert!(matches!(
                err,
                InvalidPoolTransactionError::PriorityFeeBelowMinimum { minimum_priority_fee: min_fee }
                if min_fee == minimum_priority_fee
            ));
        }
    }

    #[reth_concurrency::test]
    async fn valid_on_local_config_exempts_private_transactions() {
        let (transaction, provider) = setup_priority_fee_test();

        // Set minimum priority fee to be double the transaction's priority fee
        let minimum_priority_fee =
            transaction.max_priority_fee_per_gas().expect("priority fee is expected") * 2;

        // Configure local transactions to include all private transactions
        let local_config =
            LocalTransactionConfig { propagate_local_transactions: true, ..Default::default() };

        let validator = create_validator_with_minimum_fee(
            provider,
            Some(minimum_priority_fee),
            Some(local_config),
        );

        // With appropriate local config, the behavior depends on the local transaction logic
        // This test documents the current behavior - private transactions are still validated
        // unless the sender is specifically whitelisted in local_transactions_config
        let outcome = validator.validate_one(TransactionOrigin::Private, transaction);
        assert!(outcome.is_invalid()); // Still invalid because sender not in whitelist
    }

    /// Returns a legacy and an EIP-2930 transaction with the given gas price, and a provider
    /// holding a funded sender account for both.
    fn setup_gas_price_txs(gas_price: u128) -> ([EthPooledTransaction; 2], MockEthProvider) {
        let sender = Address::repeat_byte(1);
        let to = Address::repeat_byte(2);

        let legacy = alloy_consensus::TxLegacy {
            chain_id: Some(1),
            gas_price,
            gas_limit: 21_000,
            to: to.into(),
            ..Default::default()
        };
        let eip2930 = alloy_consensus::TxEip2930 {
            chain_id: 1,
            gas_price,
            gas_limit: 21_000,
            to: to.into(),
            ..Default::default()
        };

        let txs = [legacy.into(), eip2930.into()].map(|tx: alloy_consensus::TypedTransaction| {
            let signed = reth_ethereum_primitives::TransactionSigned::new_unhashed(
                tx.into(),
                alloy_primitives::Signature::test_signature(),
            );
            EthPooledTransaction::new(
                alloy_consensus::transaction::Recovered::new_unchecked(signed, sender),
                200,
            )
        });

        let provider = mock_provider();
        provider.add_account(sender, ExtendedAccount::new(0, U256::MAX));

        (txs, provider)
    }

    #[reth_concurrency::test]
    async fn invalid_on_gas_price_lower_than_configured_minimum() {
        let gas_price = 1_000_000_000;
        let minimum_priority_fee = gas_price + 1;
        let (txs, provider) = setup_gas_price_txs(gas_price);
        let validator =
            create_validator_with_minimum_fee(provider, Some(minimum_priority_fee), None);

        // Legacy and EIP-2930 transactions use their gas price as the priority fee.
        for transaction in txs {
            assert!(!transaction.is_dynamic_fee());

            for origin in
                [TransactionOrigin::External, TransactionOrigin::Local, TransactionOrigin::Private]
            {
                let outcome = validator.validate_one(origin, transaction.clone());
                assert!(matches!(
                    outcome,
                    TransactionValidationOutcome::Invalid(
                        _,
                        InvalidPoolTransactionError::PriorityFeeBelowMinimum {
                            minimum_priority_fee: min_fee
                        }
                    ) if min_fee == minimum_priority_fee
                ));
            }
        }
    }

    #[reth_concurrency::test]
    async fn valid_on_gas_price_at_or_above_minimum() {
        let gas_price = 1_000_000_000;
        let (txs, provider) = setup_gas_price_txs(gas_price);

        for minimum_priority_fee in [gas_price, gas_price / 2] {
            let validator = create_validator_with_minimum_fee(
                provider.clone(),
                Some(minimum_priority_fee),
                None,
            );

            for transaction in txs.clone() {
                let outcome = validator.validate_one(TransactionOrigin::External, transaction);
                assert!(outcome.is_valid());
            }
        }
    }

    #[reth_concurrency::test]
    async fn valid_on_gas_price_with_minimum_priority_fee_disabled() {
        let (txs, provider) = setup_gas_price_txs(1);
        let validator = create_validator_with_minimum_fee(provider, None, None);

        for transaction in txs {
            let outcome = validator.validate_one(TransactionOrigin::External, transaction);
            assert!(outcome.is_valid());
        }
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn reject_oversized_tx() {
        let mut transaction = get_transaction();
        transaction.encoded_length = DEFAULT_MAX_TX_INPUT_BYTES + 1;
        let provider = MockEthProvider::default().with_genesis_block();

        // No minimum priority fee set (default is None)
        let validator = create_validator_with_minimum_fee(provider, None, None);

        let outcome = validator.validate_one(TransactionOrigin::External, transaction);
        let invalid = outcome.as_invalid().unwrap();
        assert!(invalid.is_oversized());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn reject_blob_tx_with_oversized_access_list() {
        let max_tx_input_bytes = 512;
        let kzg_settings = EnvKzgSettings::Custom(c_kzg::ethereum_kzg_settings_arc(0));
        let provider = MockEthProvider::default().with_genesis_block();
        let validator = EthTransactionValidatorBuilder::new(provider, test_evm_config())
            .with_max_tx_input_bytes(max_tx_input_bytes)
            .kzg_settings(kzg_settings.clone())
            .build(InMemoryBlobStore::default());

        let blob_tx_with_access_list = |storage_keys: usize| {
            let access_list = AccessList(vec![AccessListItem {
                address: Address::random(),
                storage_keys: (0..storage_keys).map(|_| B256::random()).collect(),
            }]);
            let tx = TransactionBuilder::default()
                .access_list(access_list)
                .into_eip4844()
                .try_into_recovered()
                .unwrap();
            let encoded_length = tx.encode_2718_len();
            EthPooledTransaction::new(tx, encoded_length)
        };

        let is_oversized = |tx: &EthPooledTransaction| {
            matches!(
                validator.validate_stateless(TransactionOrigin::External, tx),
                Err(InvalidPoolTransactionError::OversizedData { .. })
            )
        };

        let small = blob_tx_with_access_list(1);
        assert!(!is_oversized(&small));

        let large = blob_tx_with_access_list(64);
        assert!(large.input().is_empty());
        assert!(is_oversized(&large));

        // The executor reports the limit and KZG settings, so eth/72 stores bodies and checks
        // cells by the same rules.
        let (executor, _) = TransactionValidationTaskExecutor::new(validator);
        assert_eq!(TransactionValidator::max_tx_input_bytes(&executor), max_tx_input_bytes);
        assert_eq!(TransactionValidator::kzg_settings(&executor), kzg_settings);
    }

    #[reth_concurrency::test]
    async fn valid_with_disabled_balance_check() {
        let transaction = get_transaction();
        let provider = mock_provider();

        // Set account with 0 balance
        provider.add_account(
            transaction.sender(),
            ExtendedAccount::new(transaction.nonce(), alloy_primitives::U256::ZERO),
        );

        // Validate with balance check enabled
        let validator =
            EthTransactionValidatorBuilder::new(provider.clone(), EthEvmConfig::mainnet())
                .build(InMemoryBlobStore::default());

        let outcome = validator.validate_one(TransactionOrigin::External, transaction.clone());
        let expected_cost = *transaction.cost();
        if let TransactionValidationOutcome::Invalid(_, err) = outcome {
            assert!(matches!(
                err,
                InvalidPoolTransactionError::Consensus(InvalidTransactionError::InsufficientFunds(ref funds_err))
                if funds_err.got.is_zero() && funds_err.expected == expected_cost
            ));
        } else {
            panic!("Expected Invalid outcome with InsufficientFunds error");
        }

        // Validate with balance check disabled
        let validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .disable_balance_check()
            .build(InMemoryBlobStore::default());

        let outcome = validator.validate_one(TransactionOrigin::External, transaction);
        assert!(outcome.is_valid()); // Should be valid because balance check is disabled
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn block_gas_limit_from_latest_header() {
        let gas_limit = 60_000_000;
        let validator = EthTransactionValidatorBuilder::new(
            mock_provider_with_gas_limit(gas_limit),
            test_evm_config(),
        )
        .build(InMemoryBlobStore::default());
        let transaction = |gas_limit| {
            EthPooledTransaction::try_from_consensus(
                TransactionBuilder::default()
                    .chain_id(validator.chain_id())
                    .gas_limit(gas_limit)
                    .to(Address::ZERO)
                    .into_eip1559()
                    .try_into_recovered()
                    .unwrap(),
            )
            .unwrap()
        };

        assert_eq!(validator.block_gas_limit(), gas_limit);
        assert!(validator
            .validate_stateless(TransactionOrigin::External, &transaction(gas_limit))
            .is_ok());
        assert!(matches!(
            validator.validate_stateless(TransactionOrigin::External, &transaction(gas_limit + 1)),
            Err(InvalidPoolTransactionError::ExceedsGasLimit(60_000_001, 60_000_000))
        ));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn validate_blob_tx_fetched_as_cells() {
        let settings = EnvKzgSettings::Default.get();
        // A non-zero blob, so its cell proofs differ.
        let mut blob = Blob::default();
        blob[31] = 1;
        let full = BlobTransactionSidecarEip7594::try_from_blobs(vec![blob]).unwrap();
        let all = BlobTransactionCellSidecar::try_from_sidecar(&full, settings).unwrap();
        let sidecar = |mask: BlobCellMask, cells, proofs| {
            PooledBlobSidecar::from_cells(
                BlobTransactionCellSidecar::new(all.commitments().to_vec(), proofs, cells, mask)
                    .unwrap(),
            )
        };
        let data = BlobCellMask::from_bits(u64::MAX.into());
        let body = PooledTransactionVariant::Eip4844(
            TxEip4844WithSidecar {
                tx: TxEip4844 {
                    blob_versioned_hashes: all.versioned_hashes().collect(),
                    ..Default::default()
                },
                sidecar: all.without_blobs().into(),
            }
            .into_signed(Signature::test_signature()),
        );
        let validator = EthTransactionValidatorBuilder::new(mock_provider(), test_evm_config())
            .set_osaka(true)
            .build(InMemoryBlobStore::default());
        let validate = |cells: PooledBlobSidecar| {
            let mut tx = EthPooledTransaction::from_pooled(Recovered::new_unchecked(
                body.clone(),
                Address::ZERO,
            ));
            assert!(tx.set_blob_sidecar(cells));
            validator.validate_eip4844(&mut tx)
        };

        // A sampler's cells can't rebuild the blob, so they are only checked against their proofs
        // and kept as they are.
        let mask = BlobCellMask::from_bits(0b101 | 1 << 100);
        let sampled =
            validate(sidecar(mask, all.matching_cells(mask).unwrap(), all.proofs().to_vec()))
                .unwrap()
                .unwrap();
        assert_eq!(sampled.cells().unwrap().cells(), all.matching_cells(mask).unwrap());
        assert_eq!(sampled.availability().get(), mask);
        let mut bad = all.matching_cells(mask).unwrap();
        bad[2] = Cell::repeat_byte(1);
        assert!(matches!(
            validate(sidecar(mask, bad, all.proofs().to_vec())),
            Err(InvalidPoolTransactionError::Eip4844(
                Eip4844PoolTransactionError::InvalidEip4844Blob(
                    BlobTransactionValidationError::InvalidProof
                )
            ))
        ));

        // A bad cell rebuilds a wrong blob, whether joined from the data columns or recovered.
        let half = BlobCellMask::from_bits(u128::MAX / 3);
        for mask in [data, half] {
            let mut bad = all.matching_cells(mask).unwrap();
            bad[0] = Cell::repeat_byte(1);
            assert!(matches!(
                validate(sidecar(mask, bad, all.proofs().to_vec())),
                Err(InvalidPoolTransactionError::Eip4844(
                    Eip4844PoolTransactionError::InvalidEip4844Blob(_)
                ))
            ));
        }

        // Cells that can rebuild the blob, from the data columns, any other half or every column,
        // become the full sidecar.
        for mask in [data, half, BlobCellMask::from_bits(u128::MAX)] {
            let sidecar =
                validate(sidecar(mask, all.matching_cells(mask).unwrap(), all.proofs().to_vec()))
                    .unwrap()
                    .unwrap();
            assert_eq!(sidecar.cells(), None);
            assert_eq!(sidecar.as_eip7594(), Some(&full));
            assert!(sidecar.availability().is_full());
        }

        // A wrong proof of a column that isn't kept is caught once its cell is rebuilt, and leaves
        // only the kept columns available.
        let mut proofs = all.proofs().to_vec();
        proofs[CELLS_PER_EXT_BLOB - 1] = proofs[CELLS_PER_EXT_BLOB - 2];
        let cells = sidecar(data, all.matching_cells(data).unwrap(), proofs);
        let availability = cells.availability().clone();
        assert!(matches!(
            validate(cells),
            Err(InvalidPoolTransactionError::Eip4844(
                Eip4844PoolTransactionError::InvalidEip4844Blob(
                    BlobTransactionValidationError::InvalidProof
                )
            ))
        ));
        assert_eq!(availability.get(), data);
    }
}
