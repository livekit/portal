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

use std::sync::Arc;

use livekit_portal_wire::{ParticipantSchema, RobotSchema};

use crate::keypoint::Keypoint;
use crate::rpc::RpcError;
use crate::session::{PeerId, Presence};
use crate::types::{Action, Observation, Role, State, Telemetry};

/// Payload: the operator's identity, empty to clear.
pub const SET_ACTIVE_OPERATOR_RPC: &str = "portal.set_active_operator";

pub const RPC_NOT_CONNECTED: u32 = 2001;
pub const RPC_PRESENCE_FAILED: u32 = 2002;
pub const RPC_NOT_AUTHORIZED: u32 = 2003;
/// An operator's or observer's `set_active_operator` found no robot to ask.
pub const RPC_NO_ROBOT: u32 = 2004;
/// LiveKit's own codes, reused so callers see one vocabulary.
pub const RPC_UNSUPPORTED_METHOD: u32 = 1400;
pub const RPC_APPLICATION_ERROR: u32 = 1500;
pub const RPC_RECIPIENT_DISCONNECTED: u32 = 1503;

/// How long the robot waits for a `set_active_operator` caller to appear in the rosters before
/// refusing it.
pub const RPC_CALLER_ROSTER_WAIT_US: u64 = 1_500_000;

/// Numbered by the driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RpcId(pub u64);

/// Numbered by the core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Packet {
    Clock,
    Keypoint,
}

impl Packet {
    pub fn topic(self) -> &'static str {
        match self {
            Packet::Clock => "portal_clock",
            Packet::Keypoint => "portal_keypoint",
        }
    }

    pub fn from_topic(topic: &str) -> Option<Self> {
        [Packet::Clock, Packet::Keypoint].into_iter().find(|p| p.topic() == topic)
    }
}

pub struct Connect {
    pub local_peer: PeerId,
    /// Robot only: seeded before connect (a token attribute), so the gate holds from the start.
    pub active_operator: Option<PeerId>,
    pub peers: Vec<(PeerId, Presence)>,
    pub now_us: u64,
}

pub struct Step<'a, F> {
    pub input: Input<'a, F>,
    pub now_us: u64,
}

pub enum Input<'a, F> {
    PresenceChanged {
        peer: &'a str,
        presence: Presence,
    },
    PeerLeft {
        peer: &'a str,
    },
    /// `schema` is the name half of the track's schema ID.
    TrackPublished {
        peer: &'a str,
        track: &'a str,
        schema: Option<&'a str>,
    },
    TrackUnpublished {
        peer: &'a str,
        track: &'a str,
    },
    Frame {
        peer: &'a str,
        track: &'a str,
        timestamp_us: Option<u64>,
        payload: &'a [u8],
    },
    Packet {
        kind: Packet,
        from: &'a str,
        payload: &'a [u8],
    },
    /// Answers `Output::FetchSchema` with the same `id`: the yaml, or why not.
    Schema {
        id: OpId,
        peer: &'a str,
        name: &'a str,
        result: Result<&'a str, String>,
    },
    VideoFrame {
        peer: &'a str,
        track: &'a str,
        frame: F,
    },
    /// A call to one of Portal's own RPC methods.
    RpcRequest(RpcRequest<'a>),
    /// Answers `Output::Rpc`.
    RpcResponse {
        id: OpId,
        result: Result<String, RpcError>,
    },
    /// Answers `Output::SetPresence` with an id.
    PresenceSet {
        id: OpId,
        result: Result<(), String>,
    },
    LinkRestored,
    /// Answers `Output::ScheduleWake`.
    Wake,
}

pub struct RpcRequest<'a> {
    pub id: RpcId,
    pub method: &'a str,
    pub from: &'a str,
    pub payload: &'a str,
}

#[derive(Debug)]
pub enum Output<F> {
    DefineSchema {
        name: String,
        yaml: Arc<str>,
    },
    /// Answered by `Input::Schema`. A fetch that is no longer wanted is answered anyway,
    /// and ignored by its `id`.
    FetchSchema {
        id: OpId,
        peer: PeerId,
        name: String,
    },
    OpenTrack {
        track: String,
        schema: String,
    },
    CloseTrack {
        track: String,
    },
    /// Lossy: dropped if the track is not up yet.
    PushFrame {
        track: String,
        timestamp_us: u64,
        payload: Vec<u8>,
    },
    Subscribe {
        peer: PeerId,
        track: String,
    },
    Unsubscribe {
        peer: PeerId,
        track: String,
    },
    SendPacket {
        kind: Packet,
        payload: Vec<u8>,
        reliable: bool,
        to: Option<PeerId>,
    },
    /// With an id, answered by `Input::PresenceSet`.
    SetPresence {
        id: Option<OpId>,
        presence: Presence,
    },
    /// Answered by `Input::RpcResponse`.
    Rpc {
        id: OpId,
        to: PeerId,
        method: String,
        payload: String,
        timeout_ms: Option<u32>,
    },
    /// Answers `Input::RpcRequest`.
    RpcReply {
        id: RpcId,
        result: Result<String, RpcError>,
    },
    Emit(Event<F>),
    /// Answered by `Input::Wake` at this local time. Replaces any earlier request; `None` cancels.
    ScheduleWake {
        at_us: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct RobotInfo {
    pub identity: PeerId,
    pub schema_name: String,
    /// Exactly as the robot wrote it, comments included.
    pub yaml: Arc<str>,
    pub schema: Arc<RobotSchema>,
}

/// An operator or observer, as any other peer sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ParticipantInfo {
    pub identity: PeerId,
    pub role: Role,
    /// `None` when it declared no schema, or its schema could not be read.
    pub schema_name: Option<String>,
    /// Exactly as the participant wrote it.
    pub yaml: Option<Arc<str>>,
    pub schema: Option<Arc<ParticipantSchema>>,
}

impl ParticipantInfo {
    pub(crate) fn bare(identity: &str, role: Role) -> Self {
        Self { identity: identity.to_string(), role, schema_name: None, yaml: None, schema: None }
    }
}

#[derive(Debug)]
pub enum Event<F> {
    Action(Action),
    State(State),
    Telemetry(Telemetry),
    VideoFrame {
        track: String,
        frame: F,
    },
    Observation(Observation<F>),
    /// A view skipped a tick: `stream` was stale and set to `drop`.
    ObservationDropped {
        view: String,
        timestamp_us: u64,
        stream: String,
    },
    Keypoint(Keypoint),
    TimeSynced,
    OperatorJoined(PeerId),
    OperatorLeft(PeerId),
    ActiveOperatorChanged(Option<PeerId>),
    RobotChanged(Option<Arc<RobotInfo>>),
    RobotRejected {
        identity: PeerId,
        reason: String,
    },
    /// An operator or observer is ready to be read, or left (`None`).
    ParticipantChanged {
        identity: PeerId,
        info: Option<Arc<ParticipantInfo>>,
    },
    /// Answers `perform_rpc` or `set_active_operator`.
    RpcResult {
        id: OpId,
        result: Result<String, RpcError>,
    },
}
