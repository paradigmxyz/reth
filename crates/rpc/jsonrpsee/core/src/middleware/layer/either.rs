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

//! [`RpcServiceT`] for [`tower::util::Either`].

use crate::{
    middleware::{Batch, Notification, RpcServiceT},
    server::MethodResponse,
};
use jsonrpsee_types::Request;

pub use tower::util::Either;

impl<A, B> RpcServiceT for Either<A, B>
where
    A: RpcServiceT + Send,
    B: RpcServiceT + Send,
{
    fn call<'a>(&self, request: Request<'a>) -> impl Future<Output = MethodResponse> + Send + 'a {
        match self {
            Either::Left(service) => futures_util::future::Either::Left(service.call(request)),
            Either::Right(service) => futures_util::future::Either::Right(service.call(request)),
        }
    }

    fn batch<'a>(&self, batch: Batch<'a>) -> impl Future<Output = MethodResponse> + Send + 'a {
        match self {
            Either::Left(service) => futures_util::future::Either::Left(service.batch(batch)),
            Either::Right(service) => futures_util::future::Either::Right(service.batch(batch)),
        }
    }

    fn notification<'a>(
        &self,
        n: Notification<'a>,
    ) -> impl Future<Output = MethodResponse> + Send + 'a {
        match self {
            Either::Left(service) => futures_util::future::Either::Left(service.notification(n)),
            Either::Right(service) => futures_util::future::Either::Right(service.notification(n)),
        }
    }
}
