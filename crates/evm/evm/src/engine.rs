use crate::{
    execute::{ExecutableTxFor, ExecutableTxParts, RecoveredTx},
    ConfigureEvm, EvmEnvFor, ExecutionCtxFor, TxEnvFor,
};
use alloy_consensus::transaction::Either;
use reth_concurrency::sync::rayon::{iter::Map, prelude::*};
use reth_primitives_traits::TxTy;

/// [`ConfigureEvm`] extension providing methods for executing payloads.
pub trait ConfigureEngineEvm<ExecutionData>: ConfigureEvm {
    /// Returns an [`crate::EvmEnv`] for the given payload.
    fn evm_env_for_payload(&self, payload: &ExecutionData) -> Result<EvmEnvFor<Self>, Self::Error>;

    /// Returns an [`ExecutionCtxFor`] for the given payload.
    fn context_for_payload<'a>(
        &self,
        payload: &'a ExecutionData,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error>;

    /// Returns an [`ExecutableTxIterator`] for the given payload.
    fn tx_iterator_for_payload(
        &self,
        payload: &ExecutionData,
    ) -> Result<impl ExecutableTxIterator<Self>, Self::Error>;
}

/// Converts a raw transaction into an executable transaction.
///
/// This trait abstracts the conversion logic (e.g., decoding, signature recovery) that is
/// parallelized in the engine.
pub trait ConvertTx<RawTx>: Send + Sync + 'static {
    /// The executable transaction type.
    type Tx;
    /// Errors that may occur during conversion.
    type Error;
    /// Converts a raw transaction.
    fn convert(&self, raw: RawTx) -> Result<Self::Tx, Self::Error>;
}

// Blanket impl so closures still work.
impl<F, RawTx, Tx, Err> ConvertTx<RawTx> for F
where
    F: Fn(RawTx) -> Result<Tx, Err> + Send + Sync + 'static,
{
    type Tx = Tx;
    type Error = Err;
    fn convert(&self, raw: RawTx) -> Result<Tx, Err> {
        self(raw)
    }
}

impl<A, B, RA, RB> ConvertTx<Either<RA, RB>> for Either<A, B>
where
    A: ConvertTx<RA>,
    B: ConvertTx<RB>,
{
    type Tx = Either<A::Tx, B::Tx>;
    type Error = Either<A::Error, B::Error>;
    fn convert(&self, raw: Either<RA, RB>) -> Result<Self::Tx, Self::Error> {
        match (self, raw) {
            (Self::Left(a), Either::Left(raw)) => {
                a.convert(raw).map(Either::Left).map_err(Either::Left)
            }
            (Self::Right(b), Either::Right(raw)) => {
                b.convert(raw).map(Either::Right).map_err(Either::Right)
            }
            _ => unreachable!(),
        }
    }
}

/// A helper trait representing a pair of a "raw" transactions iterator and a closure that can be
/// used to convert them to an executable transaction. This tuple is used in the engine to
/// parallelize heavy work like decoding or recovery.
pub trait ExecutableTxTuple: Send + 'static {
    /// Raw transaction that can be converted to an [`ExecutableTxTuple::Tx`]
    ///
    /// This can be any type that can be converted to an [`ExecutableTxTuple::Tx`]. For example,
    /// an unrecovered transaction or just the transaction bytes.
    type RawTx: Send + Sync + 'static;
    /// The executable transaction type iterator yields.
    type Tx: Clone + Send + Sync + 'static;
    /// Errors that may occur while recovering or decoding transactions.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Iterator over [`ExecutableTxTuple::RawTx`].
    type IntoIter: IntoParallelIterator<Item = Self::RawTx, Iter: IndexedParallelIterator>
        + IntoIterator<Item = Self::RawTx, IntoIter: Send>
        + Send
        + 'static;
    /// Converter that can be used to convert a [`ExecutableTxTuple::RawTx`] to a
    /// [`ExecutableTxTuple::Tx`]. This might involve heavy work like decoding or recovery
    /// and will be parallelized in the engine.
    type Convert: ConvertTx<Self::RawTx, Tx = Self::Tx, Error = Self::Error>;

    /// Decomposes into the raw transaction iterator and converter.
    fn into_parts(self) -> (Self::IntoIter, Self::Convert);

    /// Estimated cost of converting all transactions, in units of one typical transaction.
    ///
    /// The engine converts sequentially below a cost threshold; `None` uses the transaction count.
    fn conversion_cost(&self) -> Option<usize> {
        None
    }
}

impl<RawTx, Tx, Err, I, F> ExecutableTxTuple for (I, F)
where
    RawTx: Send + Sync + 'static,
    Tx: Clone + Send + Sync + 'static,
    Err: core::error::Error + Send + Sync + 'static,
    I: IntoParallelIterator<Item = RawTx, Iter: IndexedParallelIterator>
        + IntoIterator<Item = RawTx, IntoIter: Send>
        + Send
        + 'static,
    F: Fn(RawTx) -> Result<Tx, Err> + Send + Sync + 'static,
{
    type RawTx = RawTx;
    type Tx = Tx;
    type Error = Err;

    type IntoIter = I;
    type Convert = F;

    fn into_parts(self) -> (I, F) {
        self
    }
}

/// An [`ExecutableTxTuple`] with a known [`ExecutableTxTuple::conversion_cost`], for chains whose
/// transactions are not all as cheap to recover as a typical one.
#[derive(Debug)]
pub struct WithConversionCost<T> {
    inner: T,
    cost: usize,
}

impl<T> WithConversionCost<T> {
    /// Wraps `inner` with the given conversion cost.
    pub const fn new(inner: T, cost: usize) -> Self {
        Self { inner, cost }
    }
}

impl<T: ExecutableTxTuple> ExecutableTxTuple for WithConversionCost<T> {
    type RawTx = T::RawTx;
    type Tx = T::Tx;
    type Error = T::Error;
    type IntoIter = T::IntoIter;
    type Convert = T::Convert;

    fn into_parts(self) -> (Self::IntoIter, Self::Convert) {
        self.inner.into_parts()
    }

    fn conversion_cost(&self) -> Option<usize> {
        Some(self.cost)
    }
}

/// Iterator over executable transactions.
///
/// See also [`ExecutableTxTuple`] for the raw transaction iterator and converter this extension
/// trait builds on.
pub trait ExecutableTxIterator<Evm: ConfigureEvm>:
    ExecutableTxTuple<Tx: ExecutableTxFor<Evm, Recovered = Self::Recovered>>
{
    /// HACK: for some reason, this duplicated AT is the only way to enforce the inner Recovered:
    /// Send + Sync bound. Effectively alias for `Self::Tx::Recovered`.
    type Recovered: RecoveredTx<TxTy<Evm::Primitives>> + Send + Sync;
}

impl<T, Evm: ConfigureEvm> ExecutableTxIterator<Evm> for T
where
    T: ExecutableTxTuple<Tx: ExecutableTxFor<Evm, Recovered: Send + Sync>>,
{
    type Recovered = <T::Tx as ExecutableTxParts<TxEnvFor<Evm>, TxTy<Evm::Primitives>>>::Recovered;
}

/// Wraps `Either<L, R>` to implement both [`IntoParallelIterator`] and [`IntoIterator`],
/// mapping items through [`Either::Left`] / [`Either::Right`] on demand without collecting.
#[derive(Debug)]
pub struct EitherIter<L, R>(Either<L, R>);

impl<L, R> IntoParallelIterator for EitherIter<L, R>
where
    L: IntoParallelIterator,
    R: IntoParallelIterator,
    L::Iter: IndexedParallelIterator,
    R::Iter: IndexedParallelIterator,
{
    type Item = Either<L::Item, R::Item>;
    type Iter = Either<
        Map<L::Iter, fn(L::Item) -> Either<L::Item, R::Item>>,
        Map<R::Iter, fn(R::Item) -> Either<L::Item, R::Item>>,
    >;

    fn into_par_iter(self) -> Self::Iter {
        match self.0 {
            Either::Left(l) => Either::Left(l.into_par_iter().map(Either::Left)),
            Either::Right(r) => Either::Right(r.into_par_iter().map(Either::Right)),
        }
    }
}

impl<L, R> IntoIterator for EitherIter<L, R>
where
    L: IntoIterator,
    R: IntoIterator,
{
    type Item = Either<L::Item, R::Item>;
    type IntoIter = Either<
        core::iter::Map<L::IntoIter, fn(L::Item) -> Either<L::Item, R::Item>>,
        core::iter::Map<R::IntoIter, fn(R::Item) -> Either<L::Item, R::Item>>,
    >;

    fn into_iter(self) -> Self::IntoIter {
        match self.0 {
            Either::Left(l) => Either::Left(l.into_iter().map(Either::Left)),
            Either::Right(r) => Either::Right(r.into_iter().map(Either::Right)),
        }
    }
}

impl<A: ExecutableTxTuple, B: ExecutableTxTuple> ExecutableTxTuple for Either<A, B> {
    type RawTx = Either<A::RawTx, B::RawTx>;
    type Tx = Either<A::Tx, B::Tx>;
    type Error = Either<A::Error, B::Error>;
    type IntoIter = EitherIter<A::IntoIter, B::IntoIter>;
    type Convert = Either<A::Convert, B::Convert>;

    fn into_parts(self) -> (Self::IntoIter, Self::Convert) {
        match self {
            Self::Left(a) => {
                let (iter, convert) = a.into_parts();
                (EitherIter(Either::Left(iter)), Either::Left(convert))
            }
            Self::Right(b) => {
                let (iter, convert) = b.into_parts();
                (EitherIter(Either::Right(iter)), Either::Right(convert))
            }
        }
    }

    fn conversion_cost(&self) -> Option<usize> {
        match self {
            Self::Left(a) => a.conversion_cost(),
            Self::Right(b) => b.conversion_cost(),
        }
    }
}
