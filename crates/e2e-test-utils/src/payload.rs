use eyre::eyre;
use futures_util::StreamExt;
use reth_concurrency::_async::stream::wrappers::BroadcastStream;
use reth_node_api::{PayloadAttributes, PayloadKind};
use reth_payload_builder::{PayloadBuilderHandle, PayloadId};
use reth_payload_builder_primitives::Events;
use reth_payload_primitives::PayloadTypes;

/// Helper for payload operations
#[derive(derive_more::Debug)]
pub struct PayloadTestContext<T: PayloadTypes> {
    /// Events of all payload jobs of the node since the context was created.
    ///
    /// The harness does not read the stream, so it also yields the events of the payloads built by
    /// [`NodeTestContext::new_payload`]. The payload builder only buffers the most recent events,
    /// so a reader that falls behind receives a lagged error first.
    ///
    /// [`NodeTestContext::new_payload`]: crate::node::NodeTestContext::new_payload
    pub payload_event_stream: BroadcastStream<Events<T>>,
    payload_builder: PayloadBuilderHandle<T>,
    /// Timestamp of the last generated payload attributes, or the starting point if none were
    /// generated yet.
    ///
    /// [`Self::next_attributes`] increments it before generating the next attributes. Prefer
    /// [`NodeTestContext::set_next_payload_timestamp`] over setting it directly.
    ///
    /// [`NodeTestContext::set_next_payload_timestamp`]: crate::node::NodeTestContext::set_next_payload_timestamp
    pub timestamp: u64,
    #[debug(skip)]
    attributes_generator: Box<dyn Fn(u64) -> T::PayloadAttributes + Send + Sync>,
}

impl<T: PayloadTypes> PayloadTestContext<T> {
    /// Creates a new payload helper
    pub async fn new(
        payload_builder: PayloadBuilderHandle<T>,
        attributes_generator: impl Fn(u64) -> T::PayloadAttributes + Send + Sync + 'static,
    ) -> eyre::Result<Self> {
        let payload_events = payload_builder.subscribe().await?;
        let payload_event_stream = payload_events.into_stream();
        // Cancun timestamp
        Ok(Self {
            payload_event_stream,
            payload_builder,
            timestamp: 1710338135,
            attributes_generator: Box::new(attributes_generator),
        })
    }

    /// Generates the next payload attributes
    pub fn next_attributes(&mut self) -> T::PayloadAttributes {
        self.timestamp += 1;
        (self.attributes_generator)(self.timestamp)
    }

    /// Asserts that the next event is a payload attributes event
    pub async fn expect_attr_event(&mut self, attrs: T::PayloadAttributes) -> eyre::Result<()> {
        let first_event = self.payload_event_stream.next().await.unwrap()?;
        if let Events::Attributes(attr) = first_event {
            assert_eq!(attrs.timestamp(), attr.timestamp());
        } else {
            panic!("Expect first event as payload attributes.")
        }
        Ok(())
    }

    /// Resolves the payload job with the given id like [`Self::resolve_payload`] and discards the
    /// payload.
    ///
    /// # Panics
    ///
    /// If the payload job can not be resolved.
    pub async fn wait_for_built_payload(&self, payload_id: PayloadId) {
        if let Err(err) = self.resolve_payload(payload_id).await {
            panic!("{err}")
        }
    }

    /// Expects the next event to be a built payload event or panics
    pub async fn expect_built_payload(&mut self) -> eyre::Result<T::BuiltPayload> {
        let second_event = self.payload_event_stream.next().await.unwrap()?;
        if let Events::BuiltPayload(payload) = second_event {
            Ok(payload)
        } else {
            panic!("Expect a built payload event.");
        }
    }

    /// Resolves the payload job with the given id and returns its payload.
    ///
    /// The job is resolved with [`PayloadKind::WaitForPending`], so if it has not built a payload
    /// yet, this waits for its build in progress instead of racing an empty payload against it like
    /// `engine_getPayload` does. The payload can still contain no transactions, e.g. if the pool
    /// had none when the build started. This has no timeout of its own.
    ///
    /// Returns an error if the payload builder has no job with the given id, e.g. because the job
    /// reached its deadline, or if the job fails to build a payload.
    pub async fn resolve_payload(&self, payload_id: PayloadId) -> eyre::Result<T::BuiltPayload> {
        self.payload_builder
            .resolve_kind(payload_id, PayloadKind::WaitForPending)
            .await
            .ok_or_else(|| eyre!("payload builder has no payload job {payload_id}"))?
            .map_err(|err| eyre!("failed to resolve payload job {payload_id}: {err}"))
    }
}
