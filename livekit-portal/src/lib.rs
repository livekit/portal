// Copyright 2026 LiveKit, Inc.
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

//! LiveKit Portal over the LiveKit Rust SDK: a `Robot`, an `Operator` or an `Observer` in a room.

mod clock;
mod data;
mod driver;
mod peer;
mod remote;
mod robot;
pub mod rpc;
mod sinks;
mod video;

pub use livekit_portal_core::{error, keypoint, metrics, pixels, session, types, wire};

pub use livekit_portal_core::error::{PortalError, PortalResult};
pub use livekit_portal_core::keypoint::Keypoint;
pub use livekit_portal_core::metrics::{
    PolicyMetrics, PortalMetrics, RttMetrics, SyncMetrics, TimeSyncMetrics, TransportMetrics,
};
pub use livekit_portal_core::pixels::Pixels;
pub use livekit_portal_core::types::{
    Action, ActionSubscription, GroupSample, Observation, Options, Role, Source, State, Telemetry,
    TimeSyncSource, TypedValue, Values, VideoFrameData,
};
pub use livekit_portal_core::{
    AsOf, AsOfRow, AsOfSample, Codec, DEFAULT_RPC_TIMEOUT, DType, Field, Group, Meta,
    PROTOCOL_VERSION, ParticipantSchema, RPC_APPLICATION_ERROR, RPC_NOT_AUTHORIZED, RobotSchema,
    Rpc, SET_ACTIVE_OPERATOR_RPC, SchemaError, StallBehavior, Video, View, as_of,
};
pub use peer::{Participant, Peer, PerformRpc, RpcMethod, SendKeypoint, SendTelemetry};
pub use remote::{Observer, Operator, Remote, RobotParticipant, SendAction};
pub use robot::{Robot, SendState, SendVideoFrame};
pub use rpc::{RpcError, RpcHandler, RpcHandlerFuture, RpcInvocationData};

/// A task that stops when its handle is dropped.
pub(crate) struct AbortOnDrop(pub tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
