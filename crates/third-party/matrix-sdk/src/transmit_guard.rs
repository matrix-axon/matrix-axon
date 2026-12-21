// Copyright 2026 The Matrix.org Foundation C.I.C.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A caller-supplied check that runs immediately before a request is handed
//! to the HTTP transport.
//!
//! A caller that must record, durably, that it is about to send a
//! non-idempotent request (for example, a room event whose transaction ID the
//! homeserver may have forgotten by the time of a retry) can attach a
//! [`TransmitGuard`]. The guard runs after the request has been serialized,
//! with its final method and path, and the transport is not reached unless
//! the guard succeeds. It runs again before every further transmission of the
//! same request, and is told why that transmission is happening.

use std::{error::Error as StdError, fmt, sync::Arc};

use matrix_sdk_common::{BoxFuture, SendOutsideWasm, SyncOutsideWasm};

/// Why a request is about to be handed to the transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransmitReason {
    /// The first transmission of this request.
    Initial,
    /// A resend after the homeserver rejected the previous transmission's
    /// access token with `M_UNKNOWN_TOKEN`. The SDK either found a newer
    /// token or refreshed the rejected one.
    ///
    /// The previous transmission received an explicit rejection, so the
    /// homeserver did not act on that transmission. The SDK runs the
    /// request's [`RequestConfig`] retries before it handles
    /// `M_UNKNOWN_TOKEN`, so if the guard allowed a [`TransmitReason::Retry`]
    /// of the same request earlier, an earlier transmission may still have
    /// reached the homeserver. A guard sees every transmission and can track
    /// this itself; one that refuses every `Retry` knows the rejected
    /// transmission was the only one.
    ///
    /// [`RequestConfig`]: crate::config::RequestConfig
    AuthResend,
    /// A retry, under the request's [`RequestConfig`], of a transmission that
    /// failed. The earlier transmission may or may not have reached the
    /// homeserver.
    ///
    /// [`RequestConfig`]: crate::config::RequestConfig
    Retry,
}

/// The transmission a [`TransmitGuard`] is asked to allow.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TransmitAttempt {
    /// Why this transmission is happening.
    pub reason: TransmitReason,
    /// The HTTP method of the serialized request.
    pub method: http::Method,
    /// The path of the serialized request, without its query string.
    pub path: String,
}

/// The error a [`TransmitGuard`] refuses a transmission with.
pub type TransmitGuardError = Box<dyn StdError + Send + Sync>;

/// A check that must succeed before a request reaches the transport.
///
/// See the [module documentation](self).
pub trait TransmitGuard: fmt::Debug + SendOutsideWasm + SyncOutsideWasm {
    /// Allow or refuse `attempt`.
    ///
    /// The request is not handed to the transport until the returned future
    /// resolves, and never if it resolves to an error. The error is returned
    /// to the caller as [`HttpError::TransmitRefused`], which records
    /// `attempt.reason`.
    ///
    /// [`HttpError::TransmitRefused`]: crate::HttpError::TransmitRefused
    fn before_transmit(
        &self,
        attempt: TransmitAttempt,
    ) -> BoxFuture<'_, Result<(), TransmitGuardError>>;
}

/// A shared [`TransmitGuard`].
pub type SharedTransmitGuard = Arc<dyn TransmitGuard>;
