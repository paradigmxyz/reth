// Copyright 2019-2021 Parity Technologies (UK) Ltd.
//
// Permission is hereby granted, free of charge, to any
// person obtaining a copy of this software and associated
// documentation files (the "Software"), to deal in the
// Software without restriction, including without
// limitation the rights to use, copy, modify, merge,
// publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software
// is furnished to do so, subject to the following
// conditions:
//
// The above copyright notice and this permission notice
// shall be included in all copies or substantial portions
// of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
// ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
// TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
// PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
// SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
// CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
// OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
// IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

//! Represent a method response.

const LOG_TARGET: &str = "jsonrpsee-core";

use std::{
    future::Future,
    io::{self, Write},
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{ready, Context, Poll},
};

use bytes::Bytes;
use futures_util::{future::BoxFuture, FutureExt, Stream, StreamExt};
use jsonrpsee_types::{
    error::{reject_too_big_batch_response, reject_too_big_response, ErrorCode, ErrorObject},
    ErrorObjectOwned, Id, Response,
};
use serde::Serialize;
use tokio::sync::mpsc;

pub use jsonrpsee_types::ResponsePayload;

#[derive(Debug)]
enum ResponseKind {
    MethodCall,
    /// A method call whose result is still being produced, see [`ResponseStream`]. Boxed, so it
    /// doesn't grow every other response.
    Stream(Box<StreamedJson>),
    Subscription,
    Batch,
    Notification,
}

/// Represents a response to a method call.
///
/// Call [`Self::buffer`] before inspecting its JSON or appending it to a batch.
/// Use [`Self::into_body`] to forward a response while it is still streaming.
///
/// NOTE: A subscription is also a method call but it's
/// possible determine whether a method response
/// is "subscription" or "ordinary method call"
/// by calling [`MethodResponse::is_subscription`]
#[derive(Debug)]
pub struct MethodResponse {
    /// Complete serialized response. Empty while the body is held by [`ResponseKind::Stream`].
    json: String,
    /// Indicates whether the call was successful or not.
    success_or_error: MethodResponseResult,
    /// Indicates whether the call was a subscription response.
    kind: ResponseKind,
}

impl MethodResponse {
    /// Returns whether the call was successful.
    pub fn is_success(&self) -> bool {
        self.success_or_error.is_success()
    }

    /// Returns whether the call failed.
    pub fn is_error(&self) -> bool {
        self.success_or_error.is_error()
    }

    /// Returns whether the response is a subscription response.
    pub fn is_subscription(&self) -> bool {
        matches!(self.kind, ResponseKind::Subscription)
    }

    /// Returns whether the response is a method response, streamed or not.
    pub fn is_method_call(&self) -> bool {
        matches!(self.kind, ResponseKind::MethodCall | ResponseKind::Stream(_))
    }

    /// Returns whether the response is a batch response.
    pub fn is_batch(&self) -> bool {
        matches!(self.kind, ResponseKind::Batch)
    }

    /// Returns the complete serialized response if it is already buffered.
    ///
    /// Returns the original response if it is still streaming. Call [`Self::buffer`] to wait
    /// for the whole response or [`Self::into_body`] to forward its parts.
    pub fn try_into_json(self) -> Result<String, Self> {
        match self.kind {
            ResponseKind::Stream(_) => Err(self),
            _ => Ok(self.json),
        }
    }

    /// Consume the method response and return its body, whole or as a stream of parts.
    pub fn into_body(self) -> ResponseBody {
        match self.kind {
            ResponseKind::Stream(stream) => ResponseBody::Stream(*stream),
            _ => ResponseBody::Json(self.json),
        }
    }

    /// Waits for the rest of a streamed response and returns it as a whole. Other responses are
    /// returned unchanged.
    ///
    /// If the result fails or exceeds the response size limit after it started, the response is
    /// replaced with that error, because none of it was sent yet.
    pub async fn buffer(self) -> BufferedMethodResponse {
        let ResponseKind::Stream(mut stream) = self.kind else {
            return BufferedMethodResponse(self)
        };
        let mut json = Vec::with_capacity(stream.head.iter().map(Bytes::len).sum());
        while let Some(part) = stream.next().await {
            match part {
                Ok(part) => json.extend_from_slice(&part),
                Err(err) => {
                    return BufferedMethodResponse(Self::bounded_error(
                        stream.id,
                        err,
                        stream.max_response_size,
                    ))
                }
            }
        }
        BufferedMethodResponse(Self::from_parts(stream.id, json))
    }

    /// Get the error code
    ///
    /// Returns `Some(error code)` if the call failed.
    pub fn as_error_code(&self) -> Option<i32> {
        self.success_or_error.as_error_code()
    }

    /// This is similar to [`MethodResponse::response`] but sets a flag to indicate
    /// that response is a subscription.
    pub fn subscription_response<T>(
        id: Id,
        result: ResponsePayload<T>,
        max_response_size: usize,
    ) -> Self
    where
        T: Serialize + Clone,
    {
        let mut rp = Self::response(id, result, max_response_size);
        rp.kind = ResponseKind::Subscription;
        rp
    }

    /// Create a new method response.
    ///
    /// If the serialization of `result` exceeds `max_response_size` then
    /// the response is changed to an JSON-RPC error object.
    pub fn response<T>(id: Id, rp: ResponsePayload<T>, max_response_size: usize) -> Self
    where
        T: Serialize + Clone,
    {
        Self::response_with_capacity(id, rp, max_response_size, 128)
    }

    /// Same as [`MethodResponse::response`], but sizes the serialization buffer from the method's
    /// previous responses and records the size of this one if it is a success.
    pub(crate) fn sized_response<T>(
        id: Id,
        rp: ResponsePayload<T>,
        max_response_size: usize,
        size_hint: &ResponseSizeHint,
    ) -> Self
    where
        T: Serialize + Clone,
    {
        // An error's size says nothing about the method's results, so it neither uses nor updates
        // the hint.
        if matches!(rp, ResponsePayload::Error(_)) {
            return Self::response(id, rp, max_response_size)
        }
        let mut rp = Self::response_with_capacity(id, rp, max_response_size, size_hint.capacity());
        // A response much smaller than the hint would otherwise keep the unused capacity until it
        // is sent.
        let unused = rp.json.capacity() - rp.json.len();
        if unused > rp.json.len() && unused > RESPONSE_SHRINK_THRESHOLD {
            rp.json.shrink_to_fit();
        }
        // A success that exceeded the limit was replaced with an error, which isn't recorded.
        if rp.is_success() {
            size_hint.record(rp.json.len());
        }
        rp
    }

    fn response_with_capacity<T>(
        id: Id,
        rp: ResponsePayload<T>,
        max_response_size: usize,
        capacity: usize,
    ) -> Self
    where
        T: Serialize + Clone,
    {
        let mut writer = BoundedWriter::new(max_response_size, capacity);

        let success_or_error = if let ResponsePayload::Error(e) = &rp {
            MethodResponseResult::Failed(e.code())
        } else {
            MethodResponseResult::Success
        };

        let kind = ResponseKind::MethodCall;

        match serde_json::to_writer(&mut writer, &Response::new(rp, id.clone())) {
            Ok(_) => {
                // SAFETY: serde_json does not emit invalid UTF-8.
                let json = unsafe { String::from_utf8_unchecked(writer.into_bytes()) };

                Self { json, success_or_error, kind }
            }
            Err(err) => {
                // The writer only fails once the response exceeds the size limit.
                if err.is_io() {
                    tracing::debug!(target: LOG_TARGET, max_response_size, "Response is too big");
                    Self::error(id, reject_too_big_response(max_response_size))
                } else {
                    tracing::error!(target: LOG_TARGET, "Error serializing response: {:?}", err);
                    let err = ErrorCode::InternalError;
                    let payload = ResponsePayload::<()>::error(err);
                    let json = serde_json::to_string(&Response::new(payload, id))
                        .expect("JSON serialization infallible; qed");
                    Self { json, success_or_error: MethodResponseResult::Failed(err.code()), kind }
                }
            }
        }
    }

    /// This is similar to [`MethodResponse::error`] but sets a flag to indicate
    /// that error is a subscription.
    pub fn subscription_error<'a>(id: Id, err: impl Into<ErrorObject<'a>>) -> Self {
        let mut rp = Self::error(id, err);
        rp.kind = ResponseKind::Subscription;
        rp
    }

    /// Create a [`MethodResponse`] from a JSON-RPC error.
    pub fn error<'a>(id: Id, err: impl Into<ErrorObject<'a>>) -> Self {
        let err: ErrorObject = err.into();
        let err_code = err.code();
        let err = ResponsePayload::<()>::error_borrowed(err);
        let json = serde_json::to_string(&Response::new(err, id))
            .expect("JSON serialization infallible; qed");
        Self {
            json,
            success_or_error: MethodResponseResult::Failed(err_code),
            kind: ResponseKind::MethodCall,
        }
    }

    /// Same as [`MethodResponse::error`], but if the serialization of `err` exceeds
    /// `max_response_size`, the response is changed to the oversized response error.
    pub(crate) fn bounded_error(id: Id, err: ErrorObjectOwned, max_response_size: usize) -> Self {
        Self::response(id, ResponsePayload::<()>::error(err), max_response_size)
    }

    /// Create notification response which is a response that doesn't expect a reply.
    pub fn notification() -> Self {
        Self {
            json: String::from("null"),
            success_or_error: MethodResponseResult::Success,
            kind: ResponseKind::Notification,
        }
    }

    /// Create a response whose result is produced in parts by `stream`.
    ///
    /// Buffers the parts until they reach [`STREAM_THRESHOLD`] bytes, so a result that finishes or
    /// fails before that is answered as a whole response or a regular JSON-RPC error. Only a larger
    /// result is streamed.
    pub(crate) async fn stream(
        id: Id<'static>,
        stream: ResponseStream,
        max_response_size: usize,
    ) -> Self {
        let mut json = String::from(r#"{"jsonrpc":"2.0","id":"#);
        // SAFETY: serde_json does not emit invalid UTF-8.
        serde_json::to_writer(unsafe { json.as_mut_vec() }, &id)
            .expect("JSON serialization infallible; qed");
        json.push_str(r#","result":"#);

        // The closing brace needs one byte, so a response that fits leaves `remaining` above zero.
        let Some(left) = max_response_size.checked_sub(json.len()).filter(|&left| left > 0) else {
            return Self::error(id, reject_too_big_response(max_response_size))
        };
        let (tx, parts) = mpsc::unbounded_channel();
        let remaining = Arc::new(AtomicUsize::new(left));
        let producer = (stream.producer)(ResponseSink { parts: tx, remaining: remaining.clone() });
        let mut stream = StreamedJson {
            id,
            head: Default::default(),
            parts,
            producer: Some(producer),
            outcome: Ok(()),
            remaining,
            max_response_size,
            done: false,
        };
        let envelope_len = json.len();
        let mut head = json.into_bytes();
        while let Some(part) = stream.next().await {
            match part {
                // A producer that finished without a part yields only the closing brace, but a
                // result needs at least one part to be a JSON value.
                Ok(_) if stream.done && head.len() == envelope_len => {
                    return Self::error(stream.id, ErrorCode::InternalError)
                }
                // The part that reaches the threshold can be most of the result, so it is kept as
                // it is instead of being copied. Only result bytes count, so a large id can't skip
                // the first part.
                Ok(part)
                    if !stream.done &&
                        head.len() - envelope_len + part.len() >= STREAM_THRESHOLD =>
                {
                    stream.head = [head.into(), part];
                    return Self {
                        json: String::new(),
                        success_or_error: MethodResponseResult::Success,
                        kind: ResponseKind::Stream(Box::new(stream)),
                    }
                }
                Ok(part) => head.extend_from_slice(&part),
                Err(err) => return Self::bounded_error(stream.id, err, max_response_size),
            }
        }
        // The result ended below the threshold, so the buffered parts are the whole response.
        Self::from_parts(stream.id, head)
    }

    /// Creates the response of a streamed method call from its parts, joined into `json`.
    fn from_parts(id: Id, json: Vec<u8>) -> Self {
        let Ok(json) = String::from_utf8(json) else {
            tracing::error!(target: LOG_TARGET, "Streamed response is not valid UTF-8");
            return Self::error(id, ErrorCode::InternalError)
        };
        Self {
            json,
            success_or_error: MethodResponseResult::Success,
            kind: ResponseKind::MethodCall,
        }
    }
}

/// A complete JSON-RPC response, obtained by calling [`MethodResponse::buffer`].
///
/// Middleware can read its JSON, append it to a batch, or convert it back to a
/// [`MethodResponse`] to forward it.
#[derive(Debug)]
pub struct BufferedMethodResponse(MethodResponse);

impl BufferedMethodResponse {
    /// Returns a copy of the complete serialized response.
    pub fn to_json(&self) -> String {
        self.0.json.clone()
    }

    /// Returns the complete serialized response, consuming the buffer.
    pub fn into_json(self) -> String {
        self.0.json
    }
}

impl std::ops::Deref for BufferedMethodResponse {
    type Target = MethodResponse;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for BufferedMethodResponse {
    fn as_ref(&self) -> &str {
        &self.0.json
    }
}

impl std::fmt::Display for BufferedMethodResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_ref())
    }
}

impl From<BufferedMethodResponse> for MethodResponse {
    fn from(response: BufferedMethodResponse) -> Self {
        response.0
    }
}

/// Serialized response of a method call, see [`MethodResponse::into_body`].
#[derive(Debug)]
pub enum ResponseBody {
    /// The whole response.
    Json(String),
    /// A response whose result is still being produced.
    Stream(StreamedJson),
}

/// A response that is serialized while its result is produced.
///
/// It drives the producer of the [`ResponseStream`] and yields the response in parts that together
/// form one JSON-RPC response. Once the result fails or exceeds the response size limit, it yields
/// an error and ends. Parts that were already sent can't be taken back, so the transport has to
/// abort the response instead of completing it. Dropping it drops the producer.
pub struct StreamedJson {
    id: Id<'static>,
    /// The parts buffered by [`MethodResponse::stream`], yielded first: the envelope with the
    /// result up to [`STREAM_THRESHOLD`] bytes, and the part that reached the threshold.
    head: [Bytes; 2],
    parts: mpsc::UnboundedReceiver<Bytes>,
    /// `None` once the producer finished with `outcome`.
    producer: Option<Producer>,
    outcome: Result<(), ErrorObjectOwned>,
    /// See [`ResponseSink::remaining`].
    remaining: Arc<AtomicUsize>,
    max_response_size: usize,
    done: bool,
}

impl std::fmt::Debug for StreamedJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamedJson").field("id", &self.id).finish_non_exhaustive()
    }
}

impl Stream for StreamedJson {
    type Item = Result<Bytes, ErrorObjectOwned>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if let Some(part) = this.head.iter_mut().find(|part| !part.is_empty()) {
            return Poll::Ready(Some(Ok(std::mem::take(part))))
        }
        if this.done {
            return Poll::Ready(None)
        }

        loop {
            let Some(producer) = &mut this.producer else {
                // Unlike `poll_recv`, `try_recv` doesn't return `Pending` for queued parts once the
                // task used up its cooperative budget.
                if let Ok(part) = this.parts.try_recv() {
                    return Poll::Ready(Some(Ok(part)))
                }
                this.done = true;
                let outcome = std::mem::replace(&mut this.outcome, Ok(()));
                if this.remaining.load(Ordering::Relaxed) == 0 {
                    return Poll::Ready(Some(Err(reject_too_big_response(this.max_response_size))))
                }
                return Poll::Ready(Some(outcome.map(|()| Bytes::from_static(b"}"))))
            };
            if let Poll::Ready(Some(part)) = this.parts.poll_recv(cx) {
                return Poll::Ready(Some(Ok(part)))
            }
            this.outcome = ready!(producer.as_mut().poll(cx));
            this.producer = None;
        }
    }
}

/// A method result that is produced in parts.
///
/// Return it from a method registered with
/// [`RpcModule::register_streaming_method`](crate::server::RpcModule::register_streaming_method).
pub struct ResponseStream {
    /// Called once the response size limit is known, so every part counts towards it.
    producer: Box<dyn FnOnce(ResponseSink) -> Producer + Send>,
}

type Producer = BoxFuture<'static, Result<(), ErrorObjectOwned>>;

impl ResponseStream {
    /// Creates a result that `producer` sends in parts through the given sink.
    ///
    /// The parts are concatenated as they are, so together they must form the result as one JSON
    /// value. The transport polls the future while it sends the response and drops it with the
    /// response. The result is complete once the future returns `Ok` and fails with the error it
    /// returns or when it panics.
    pub fn new<F, Fut, E>(producer: F) -> Self
    where
        F: FnOnce(ResponseSink) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
        E: Into<ErrorObjectOwned>,
    {
        let producer = |sink| {
            let producer = producer(sink);
            AssertUnwindSafe(async move { producer.await.map_err(Into::into) })
                .catch_unwind()
                .map(|outcome| outcome.unwrap_or_else(|_| Err(ErrorCode::InternalError.into())))
                .boxed()
        };
        Self { producer: Box::new(producer) }
    }
}

impl std::fmt::Debug for ResponseStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponseStream").finish_non_exhaustive()
    }
}

/// Sends the parts of a [`ResponseStream`].
///
/// Sending never waits for the client, so a slow client can't hold the producer's resources. The
/// parts it has not read yet stay in memory, up to the response size limit.
#[derive(Debug, Clone)]
pub struct ResponseSink {
    parts: mpsc::UnboundedSender<Bytes>,
    /// Bytes left for the parts and the closing brace of the response, or zero once a part
    /// exceeded the response size limit.
    remaining: Arc<AtomicUsize>,
}

impl ResponseSink {
    /// Queues the next part of the result.
    ///
    /// Fails once the response was dropped or `part` would exceed the response size limit, so the
    /// producer can stop.
    pub fn send(&self, part: Bytes) -> Result<(), mpsc::error::SendError<Bytes>> {
        let fits = self.remaining.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
            left.checked_sub(part.len()).filter(|&left| left > 0)
        });
        if fits.is_err() {
            self.remaining.store(0, Ordering::Relaxed);
            return Err(mpsc::error::SendError(part))
        }
        self.parts.send(part)
    }

    /// Serializes `value` after `prefix` and queues it as the next part.
    ///
    /// Serialization stops once the part exceeds the response size limit, so an oversized value is
    /// never written in full. Fails with an I/O error once the response was dropped or the part
    /// would exceed the limit, so the producer can stop, and with a serialization error if `value`
    /// can't be serialized.
    pub fn send_json<T: Serialize + ?Sized>(
        &self,
        prefix: &[u8],
        value: &T,
    ) -> Result<(), serde_json::Error> {
        // `send` keeps one byte for the closing brace.
        let max_len = self.remaining.load(Ordering::Relaxed).saturating_sub(1);
        let mut writer = BoundedWriter::new(max_len, 128);
        let written = (&mut writer)
            .write_all(prefix)
            .map_err(serde_json::Error::io)
            .and_then(|()| serde_json::to_writer(&mut writer, value));
        if let Err(err) = written {
            if err.is_io() {
                self.remaining.store(0, Ordering::Relaxed);
            }
            return Err(err)
        }
        self.send(writer.into_bytes().into())
            .map_err(|_| serde_json::Error::io(io::ErrorKind::BrokenPipe.into()))
    }
}

/// Represent the outcome of a method call success or failed.
#[derive(Debug, Copy, Clone)]
enum MethodResponseResult {
    /// The method call was successful.
    Success,
    /// The method call failed with error code.
    Failed(i32),
}

impl MethodResponseResult {
    /// Returns whether the call was successful.
    fn is_success(&self) -> bool {
        matches!(self, MethodResponseResult::Success)
    }

    /// Returns whether the call failed.
    fn is_error(&self) -> bool {
        matches!(self, MethodResponseResult::Failed(_))
    }

    /// Get the error code
    ///
    /// Returns `Some(error code)` if the call failed.
    fn as_error_code(&self) -> Option<i32> {
        match self {
            Self::Failed(e) => Some(*e),
            _ => None,
        }
    }
}

/// Builder for the response to a batch request.
#[derive(Debug)]
pub struct BatchResponseBuilder {
    /// Serialized JSON-RPC response,
    result: String,
    /// Max limit for the batch
    max_response_size: usize,
}

impl BatchResponseBuilder {
    /// Create a new batch response builder with limit.
    pub fn new_with_limit(limit: usize) -> Self {
        let mut initial = String::with_capacity(2048);
        initial.push('[');

        Self { result: initial, max_response_size: limit }
    }

    /// Append a [buffered](MethodResponse::buffer) method result to the batch response.
    ///
    /// Fails if the max limit is exceeded and returns to error response to
    /// return early in order to not process method call responses which are thrown away anyway.
    pub fn append(&mut self, response: BufferedMethodResponse) -> Result<(), MethodResponse> {
        // `,` will occupy one extra byte for each entry
        // on the last item the `,` is replaced by `]`.
        let json = response.as_ref();
        let len = json.len() + self.result.len() + 1;

        if len > self.max_response_size {
            Err(MethodResponse::error(
                Id::Null,
                reject_too_big_batch_response(self.max_response_size),
            ))
        } else {
            self.result.push_str(json);
            self.result.push(',');
            Ok(())
        }
    }

    /// Check if the batch is empty.
    pub fn is_empty(&self) -> bool {
        self.result.len() <= 1
    }

    /// Finish the batch response.
    ///
    /// An empty batch is answered with an invalid request error.
    pub fn finish(mut self) -> MethodResponse {
        if self.is_empty() {
            return MethodResponse::error(Id::Null, ErrorObject::from(ErrorCode::InvalidRequest))
        }
        // Replace the trailing `,` of the last entry.
        self.result.pop();
        self.result.push(']');
        MethodResponse {
            json: self.result,
            success_or_error: MethodResponseResult::Success,
            kind: ResponseKind::Batch,
        }
    }
}

/// Expected size of a method's next successful response.
///
/// Responses of the same method tend to have similar sizes, so serializing into a buffer of the
/// previous size avoids growing (and copying) large responses step by step. The hint is a decaying
/// maximum of the method's successful responses, so a `null` or a short response between large
/// ones barely lowers it, and errors don't change it.
#[derive(Debug)]
pub(crate) struct ResponseSizeHint(AtomicUsize);

impl ResponseSizeHint {
    pub(crate) const fn new() -> Self {
        Self(AtomicUsize::new(128))
    }

    /// Returns the capacity to reserve for the next response.
    ///
    /// It has a quarter more room than the hint, so a response slightly larger than the previous
    /// ones doesn't double the buffer.
    fn capacity(&self) -> usize {
        let hint = self.0.load(Ordering::Relaxed);
        (hint + hint / 4).min(MAX_RESPONSE_SIZE_HINT)
    }

    /// Records the size of a successful response.
    fn record(&self, len: usize) {
        // Concurrent calls may overwrite each other's update. The hint is only an estimate, so a
        // lost update costs at most one regrown buffer.
        let hint = self.0.load(Ordering::Relaxed);
        let decayed = hint - hint / 8;
        self.0.store(len.max(decayed).min(MAX_RESPONSE_SIZE_HINT), Ordering::Relaxed);
    }
}

/// Largest capacity a [`ResponseSizeHint`] reserves, so one huge response doesn't make every later
/// call of the method, from any connection, reserve as much.
const MAX_RESPONSE_SIZE_HINT: usize = 8 * 1024 * 1024;

/// A streamed result is buffered up to this many bytes, see [`MethodResponse::stream`].
const STREAM_THRESHOLD: usize = 1024 * 1024;

/// A response is shrunk only if more than half of its buffer, and more than this many bytes, is
/// unused. Smaller buffers aren't worth reallocating.
const RESPONSE_SHRINK_THRESHOLD: usize = 16 * 1024;

/// Bounded writer that allows writing at most `max_len` bytes.
#[derive(Debug, Clone)]
struct BoundedWriter {
    max_len: usize,
    buf: Vec<u8>,
}

impl BoundedWriter {
    /// Create a new bounded writer with room for `capacity` bytes.
    pub fn new(max_len: usize, capacity: usize) -> Self {
        Self { max_len, buf: Vec::with_capacity(capacity.min(max_len)) }
    }

    /// Consume the writer and extract the written bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

// serde_json emits a response as many small writes, so both methods are inlined into the
// serializer and only check the limit, instead of going through the default `write_all` loop.
impl io::Write for &mut BoundedWriter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_all(buf)?;
        Ok(buf.len())
    }

    #[inline]
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        if buf.len() > self.max_len - self.buf.len() {
            return Err(limit_exceeded());
        }
        self.buf.extend_from_slice(buf);
        Ok(())
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cold]
fn limit_exceeded() -> io::Error {
    io::Error::new(io::ErrorKind::OutOfMemory, "Memory capacity exceeded")
}

#[cfg(all(test, not(all(feature = "fuzz", dst))))]
mod tests {
    use super::*;
    use jsonrpsee_types::error::OVERSIZED_RESPONSE_CODE;

    /// Streams `parts`, which then finish with `outcome`, as the result of a call with id 1.
    async fn stream(
        parts: &'static [&'static str],
        outcome: Result<(), ErrorObjectOwned>,
        max_response_size: usize,
    ) -> MethodResponse {
        let stream = ResponseStream::new(move |tx| async move {
            for part in parts {
                let _ = tx.send(Bytes::from_static(part.as_bytes()));
            }
            outcome
        });
        MethodResponse::stream(Id::Number(1), stream, max_response_size).await
    }

    #[tokio::test]
    async fn stream_buffers_parts_and_errors() {
        let ok = r#"{"jsonrpc":"2.0","id":1,"result":[1,2]}"#;
        let custom = ErrorObject::owned(1, "custom", None::<()>);
        let failed = r#"{"jsonrpc":"2.0","id":1,"error":{"code":1,"message":"custom"}}"#;

        // A small result is already available as a whole.
        let rp = stream(&["[1", ",2", "]"], Ok(()), usize::MAX).await;
        assert_eq!(rp.try_into_json().unwrap(), ok);
        // So is one with an id past the threshold.
        let id = "1".repeat(STREAM_THRESHOLD);
        let stream_ok = ResponseStream::new(|tx| async move {
            let _ = tx.send(Bytes::from_static(b"[1,2]"));
            Ok::<_, ErrorObjectOwned>(())
        });
        let rp = MethodResponse::stream(Id::Str(id.clone().into()), stream_ok, usize::MAX).await;
        assert_eq!(
            rp.try_into_json().unwrap(),
            format!(r#"{{"jsonrpc":"2.0","id":"{id}","result":[1,2]}}"#)
        );
        // Fails before the first part, after it, and without any part.
        let rp = stream(&[], Err(custom.clone()), usize::MAX).await;
        assert_eq!(rp.try_into_json().unwrap(), failed);
        let rp = stream(&["[1"], Err(custom.clone()), usize::MAX).await;
        assert_eq!(rp.try_into_json().unwrap(), failed);
        let rp = stream(&[], Ok(()), usize::MAX).await;
        assert_eq!(rp.as_error_code(), Some(ErrorCode::InternalError.code()));
        // More parts than tokio's cooperative budget lets a task receive in one poll.
        let parts = Vec::leak([["[0"].as_slice(), &[",0"; 300], &["]"]].concat());
        let json = stream(parts, Ok(()), usize::MAX).await.buffer().await.into_json();
        assert_eq!(json, format!(r#"{{"jsonrpc":"2.0","id":1,"result":[0{}]}}"#, ",0".repeat(300)));

        // Past the buffered bytes, the result is streamed and a failure ends it with the error.
        // The part that reaches the threshold is not copied to the buffered ones.
        let big: &'static str = String::leak("1".repeat(STREAM_THRESHOLD));
        let rp = stream(Vec::leak(vec!["[", big]), Err(custom.clone()), usize::MAX).await;
        let ResponseBody::Stream(mut body) = rp.into_body() else { panic!("not a stream") };
        let head = body.next().await.unwrap().unwrap();
        assert_eq!(head, r#"{"jsonrpc":"2.0","id":1,"result":["#);
        let part = body.next().await.unwrap().unwrap();
        assert_eq!((part.as_ptr(), part.len()), (big.as_ptr(), big.len()));
        assert_eq!(body.next().await.unwrap().unwrap_err(), custom);
        assert!(body.next().await.is_none());

        // The closing brace, a later part, and the first part each exceed the limit.
        let rp = stream(&["[1", ",2", "]"], Ok(()), ok.len()).await;
        assert_eq!(rp.buffer().await.into_json(), ok);
        for limit in [ok.len() - 1, ok.len() - 2, ok.len() - 4] {
            let rp = stream(&["[1", ",2", "]"], Ok(()), limit).await;
            assert_eq!(rp.buffer().await.as_error_code(), Some(OVERSIZED_RESPONSE_CODE));
        }
        // An error that exceeds the limit, before and after the first part.
        let big = ErrorObject::owned(1, "custom", Some("a".repeat(ok.len())));
        let rp = stream(&[], Err(big.clone()), ok.len()).await;
        assert_eq!(rp.as_error_code(), Some(OVERSIZED_RESPONSE_CODE));
        let rp = stream(&["[1"], Err(big), ok.len()).await;
        assert_eq!(rp.buffer().await.as_error_code(), Some(OVERSIZED_RESPONSE_CODE));

        // A part past the limit isn't queued, and the producer learns it.
        let (sent_tx, sent_rx) = std::sync::mpsc::channel();
        let stream = ResponseStream::new(move |tx| async move {
            let sent = ["[1", ",2", "]"].map(|part| tx.send(Bytes::from_static(part.as_bytes())));
            sent_tx.send(sent.map(|sent| sent.is_ok())).unwrap();
            Ok::<_, ErrorObjectOwned>(())
        });
        let rp = MethodResponse::stream(Id::Number(1), stream, ok.len() - 2).await;
        assert_eq!(rp.as_error_code(), Some(OVERSIZED_RESPONSE_CODE));
        assert_eq!(sent_rx.recv().unwrap(), [true, false, false]);
        // So is a part sent before the producer returns its future.
        let stream = ResponseStream::new(|tx| {
            let _ = tx.send(Bytes::from_static(b"[1,2]"));
            async { Ok::<_, ErrorObjectOwned>(()) }
        });
        let rp = MethodResponse::stream(Id::Number(1), stream, ok.len() - 2).await;
        assert_eq!(rp.as_error_code(), Some(OVERSIZED_RESPONSE_CODE));

        // A panicking producer fails the result.
        let panics = || -> Result<(), ErrorObjectOwned> { panic!("producer panicked") };
        let stream = ResponseStream::new(move |_| async move { panics() });
        let rp = MethodResponse::stream(Id::Number(1), stream, usize::MAX).await;
        assert_eq!(rp.as_error_code(), Some(ErrorCode::InternalError.code()));
    }

    #[tokio::test]
    async fn send_json_stops_at_limit() {
        /// A list of 1000 numbers that counts how many of them were serialized.
        struct Counted(Arc<AtomicUsize>);

        impl Serialize for Counted {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_seq((0..1000).inspect(|_| {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }))
            }
        }

        let serialized = Arc::new(AtomicUsize::new(0));
        let counted = Counted(serialized.clone());
        let stream = ResponseStream::new(move |sink| async move {
            sink.send_json(b"", &counted).map_err(|_| ErrorCode::InternalError)
        });
        // The envelope leaves 30 bytes, so `[0,1,...,12` fits and `,13` crosses the limit.
        let rp = MethodResponse::stream(Id::Number(1), stream, 64).await;
        assert_eq!(rp.as_error_code(), Some(OVERSIZED_RESPONSE_CODE));
        assert_eq!(serialized.load(Ordering::Relaxed), 14);
    }

    #[tokio::test]
    async fn buffered_stream_exposes_the_complete_json() {
        let value = "x".repeat(STREAM_THRESHOLD);
        let expected = format!(r#"{{"jsonrpc":"2.0","id":1,"result":"{value}"}}"#);
        let stream = ResponseStream::new(move |sink| async move {
            sink.send_json(b"", &value).map_err(|_| ErrorCode::InternalError)
        });
        let response = MethodResponse::stream(Id::Number(1), stream, usize::MAX).await;
        let buffered = response.try_into_json().unwrap_err().buffer().await;
        assert_eq!(buffered.as_ref(), expected);
        assert_eq!(buffered.to_json(), expected);
        assert_eq!(buffered.to_string(), expected);

        let mut batch = BatchResponseBuilder::new_with_limit(expected.len() + 2);
        batch.append(buffered).unwrap();
        assert_eq!(batch.finish().try_into_json().unwrap(), format!("[{expected}]"));
    }

    #[tokio::test]
    async fn dropped_stream_closes_sender() {
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let stream = ResponseStream::new(move |tx| {
            std::thread::spawn(move || {
                while tx.send(Bytes::from(vec![b'0'; STREAM_THRESHOLD])).is_ok() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                closed_tx.send(()).unwrap();
            });
            std::future::pending::<Result<(), ErrorObjectOwned>>()
        });
        drop(MethodResponse::stream(Id::Number(1), stream, usize::MAX).await);
        closed_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    }

    #[tokio::test]
    async fn batch_with_single_works() {
        let method = MethodResponse::response(
            Id::Number(1),
            ResponsePayload::success_borrowed(&"a"),
            usize::MAX,
        );
        assert_eq!(method.json.len(), 37);

        // Recall a batch appends two bytes for the `[]`.
        let mut builder = BatchResponseBuilder::new_with_limit(39);
        builder.append(method.buffer().await).unwrap();
        let batch = builder.finish();

        assert_eq!(batch.json, r#"[{"jsonrpc":"2.0","id":1,"result":"a"}]"#)
    }

    #[tokio::test]
    async fn batch_with_multiple_works() {
        let m1 = MethodResponse::response(
            Id::Number(1),
            ResponsePayload::success_borrowed(&"a"),
            usize::MAX,
        );
        let m11 = MethodResponse::response(
            Id::Number(1),
            ResponsePayload::success_borrowed(&"a"),
            usize::MAX,
        );
        assert_eq!(m1.json.len(), 37);

        // Recall a batch appends two bytes for the `[]` and one byte for `,` to append a method
        // call. so it should be 2 + (37 * n) + (n-1)
        let limit = 2 + (37 * 2) + 1;
        let mut builder = BatchResponseBuilder::new_with_limit(limit);
        builder.append(m1.buffer().await).unwrap();
        builder.append(m11.buffer().await).unwrap();
        let batch = builder.finish();

        assert_eq!(
            batch.json,
            r#"[{"jsonrpc":"2.0","id":1,"result":"a"},{"jsonrpc":"2.0","id":1,"result":"a"}]"#
        )
    }

    #[test]
    fn batch_empty_err() {
        let batch = BatchResponseBuilder::new_with_limit(1024).finish();

        let exp_err =
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid request"}}"#;
        assert_eq!(batch.json, exp_err);
    }

    #[tokio::test]
    async fn batch_too_big() {
        let method = MethodResponse::response(
            Id::Number(1),
            ResponsePayload::success_borrowed(&"a".repeat(28)),
            128,
        );
        assert_eq!(method.json.len(), 64);

        let batch =
            BatchResponseBuilder::new_with_limit(63).append(method.buffer().await).unwrap_err();

        let exp_err = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32011,"message":"The batch response was too large","data":"Exceeded max limit of 63"}}"#;
        assert_eq!(batch.json, exp_err);
    }

    #[test]
    fn bounded_serializer_work() {
        use jsonrpsee_types::{Response, ResponsePayload};

        let mut writer = BoundedWriter::new(100, 128);
        let result = ResponsePayload::success(&"success");
        let rp = &Response::new(result, Id::Number(1));

        assert!(serde_json::to_writer(&mut writer, rp).is_ok());
        assert_eq!(
            String::from_utf8(writer.into_bytes()).unwrap(),
            r#"{"jsonrpc":"2.0","id":1,"result":"success"}"#
        );
    }

    #[test]
    fn bounded_serializer_cap_works() {
        let mut writer = BoundedWriter::new(100, 128);
        // NOTE: `"` is part of the serialization so 101 characters.
        assert!(serde_json::to_writer(&mut writer, &"x".repeat(99)).is_err());
    }

    /// Serializes `rp` like a method registered on a module.
    fn sized_response<T: Serialize + Clone>(
        rp: ResponsePayload<'_, T>,
        hint: &ResponseSizeHint,
    ) -> MethodResponse {
        MethodResponse::sized_response(Id::Number(1), rp, usize::MAX, hint)
    }

    fn success<T: Clone>(result: &T) -> ResponsePayload<'_, T> {
        ResponsePayload::success_borrowed(result)
    }

    #[test]
    fn size_hint_is_capped_and_small_responses_shrink() {
        let hint = ResponseSizeHint::new();
        let big = "x".repeat(MAX_RESPONSE_SIZE_HINT);
        let rp = sized_response(success(&big), &hint);
        assert!(rp.json.len() > MAX_RESPONSE_SIZE_HINT);
        assert_eq!(hint.0.load(Ordering::Relaxed), MAX_RESPONSE_SIZE_HINT);
        assert_eq!(hint.capacity(), MAX_RESPONSE_SIZE_HINT);

        let rp = sized_response(success(&"a"), &hint);
        assert_eq!(rp.json, r#"{"jsonrpc":"2.0","id":1,"result":"a"}"#);
        assert!(rp.json.capacity() < 2 * rp.json.len());
    }

    #[test]
    fn size_hint_survives_errors_and_null() {
        let hint = ResponseSizeHint::new();
        let big = "x".repeat(100_000);
        let big_len = sized_response(success(&big), &hint).json.len();

        let rp = sized_response(ResponsePayload::<()>::error(ErrorCode::InternalError), &hint);
        assert_eq!(rp.as_error_code(), Some(ErrorCode::InternalError.code()));
        let rp = sized_response(success(&None::<u64>), &hint);
        assert_eq!(rp.json, r#"{"jsonrpc":"2.0","id":1,"result":null}"#);

        let reserved = hint.capacity();
        assert!(reserved >= big_len, "reserved {reserved} for {big_len} bytes");
        let rp = sized_response(success(&big), &hint);
        // Growing the buffer would at least double it.
        assert!(rp.json.capacity() < 2 * reserved);
    }

    #[test]
    fn errors_do_not_reserve_the_hint() {
        let hint = ResponseSizeHint::new();
        sized_response(success(&"x".repeat(8 * 1024)), &hint);

        let rp = sized_response(ResponsePayload::<()>::error(ErrorCode::InternalError), &hint);
        assert!(rp.json.capacity() < hint.capacity());
    }

    #[test]
    fn oversized_response_does_not_change_the_hint() {
        let hint = ResponseSizeHint::new();
        let rp =
            MethodResponse::sized_response(Id::Number(1), success(&"x".repeat(100)), 64, &hint);
        assert_eq!(rp.as_error_code(), Some(OVERSIZED_RESPONSE_CODE));
        assert_eq!(
            hint.0.load(Ordering::Relaxed),
            ResponseSizeHint::new().0.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn slightly_larger_response_fits_the_reserved_buffer() {
        let hint = ResponseSizeHint::new();
        sized_response(success(&"x".repeat(100_000)), &hint);

        let reserved = hint.capacity();
        let rp = sized_response(success(&"x".repeat(110_000)), &hint);
        // Growing the buffer would at least double it.
        assert!(rp.json.capacity() < 2 * reserved);
    }

    #[test]
    fn size_hint_decays_to_smaller_responses() {
        let hint = ResponseSizeHint::new();
        sized_response(success(&"x".repeat(100_000)), &hint);

        let small = sized_response(success(&"a"), &hint).json.len();
        assert!(hint.0.load(Ordering::Relaxed) > 80_000);
        for _ in 0..100 {
            sized_response(success(&"a"), &hint);
        }
        assert_eq!(hint.0.load(Ordering::Relaxed), small);
    }

    #[test]
    fn small_unused_capacity_is_not_shrunk() {
        let hint = ResponseSizeHint::new();
        sized_response(success(&"x".repeat(8 * 1024)), &hint);

        let reserved = hint.capacity();
        let rp = sized_response(success(&"a"), &hint);
        // Most of the buffer is unused, but too little to be worth reallocating.
        assert!(rp.json.capacity() >= reserved);
    }
}
