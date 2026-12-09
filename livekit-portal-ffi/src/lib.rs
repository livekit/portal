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

//! This crate only maps types:
//!
//!   * `Portal` is one object for all three roles; the host language splits
//!     it into `Robot`, `Operator` and `Observer`.
//!   * Values cross as a `Value` (bool, int or float) by field name, and are
//!     typed from the schema in the core.
//!   * A schema crosses as text: the yaml, and its parsed form as JSON.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use livekit_portal as core;

uniffi::setup_scaffolding!();

#[ctor::ctor(unsafe)]
fn init_logging() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .try_init();
}

macro_rules! mirror_enum {
    ($(#[$meta:meta])* $name:ident => $core:path { $($variant:ident),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
        pub enum $name { $($variant),+ }

        impl From<$name> for $core {
            fn from(value: $name) -> Self {
                match value { $($name::$variant => <$core>::$variant),+ }
            }
        }

        impl From<$core> for $name {
            fn from(value: $core) -> Self {
                match value { $(<$core>::$variant => $name::$variant),+ }
            }
        }
    };
}

/// A record with the same fields as its core type, each converted with `From` both ways.
macro_rules! mirror_record {
    ($(#[$meta:meta])* $name:ident <= $core:path {
        $($(#[$fmeta:meta])* $field:ident: $ty:ty),+ $(,)?
    }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, uniffi::Record)]
        pub struct $name { $($(#[$fmeta])* pub $field: $ty),+ }

        impl From<$core> for $name {
            fn from(value: $core) -> Self {
                let $core { $($field),+ } = value;
                Self { $($field: $field.into()),+ }
            }
        }

        impl From<$name> for $core {
            fn from(value: $name) -> Self {
                let $name { $($field),+ } = value;
                Self { $($field: $field.into()),+ }
            }
        }
    };
}

mirror_enum!(Role => core::Role { Robot, Operator, Observer });

mirror_enum!(
    /// Where a sample inside an observation came from: `LIVE` (within
    /// `max_age`), `HELD` (older, `stall_behavior: hold`) or `OMITTED` (a
    /// stand-in, `stall_behavior: omit`). Always `LIVE` outside of one.
    Source => core::Source { Live, Held, Omitted }
);

mirror_enum!(
    /// Which actions an operator or observer hears: `NONE`, `ACTIVE` (the
    /// active operator's) or `ALL` (`Action.active` tells them apart).
    ActionSubscription => core::ActionSubscription { None, Active, All }
);

mirror_enum!(
    /// `PORTAL` syncs to the robot's clock; `SYSTEM` trusts the host clock,
    /// for hosts kept in step by PTP or GPS.
    TimeSyncSource => core::TimeSyncSource { Portal, System }
);

/// What one participant chooses for itself; none of it is in the schema.
#[derive(Debug, Clone, uniffi::Record)]
pub struct Options {
    #[uniffi(default = None)]
    pub e2ee_key: Option<Vec<u8>>,
    pub time_sync_source: TimeSyncSource,
    pub action_subscription: ActionSubscription,
    /// Operator and observer only: a JSON object, stored at connect as this peer's schema with
    /// the RPCs it declared.
    #[uniffi(default = "{}")]
    pub meta_json: String,
    /// Shifts this peer's raw clock, to test clock sync on one host.
    #[uniffi(default = 0)]
    pub clock_skew_us: i64,
}

impl TryFrom<Options> for core::Options {
    type Error = PortalError;

    fn try_from(o: Options) -> PortalResult<Self> {
        let meta = match serde_json::from_str(&o.meta_json) {
            Ok(serde_json::Value::Object(meta)) => meta,
            _ => {
                let message = "`meta` must be a JSON object".into();
                return Err(PortalError::Schema { message });
            }
        };
        Ok(Self {
            e2ee_key: o.e2ee_key,
            time_sync_source: o.time_sync_source.into(),
            action_subscription: o.action_subscription.into(),
            meta,
            clock_skew_us: o.clock_skew_us,
        })
    }
}

/// `data` is packed RGB24 (`W*H*3` bytes).
#[derive(Debug, Clone, uniffi::Record)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub data: FrameBytes,
    pub timestamp_us: u64,
    pub source: Source,
}

impl From<&core::VideoFrameData> for VideoFrame {
    fn from(f: &core::VideoFrameData) -> Self {
        Self {
            width: f.width,
            height: f.height,
            data: FrameBytes(f.data.clone()),
            timestamp_us: f.timestamp_us,
            source: f.source.into(),
        }
    }
}

/// Crosses the FFI exactly like `Vec<u8>`, but in one copy: uniffi writes a
/// `Vec<u8>` one element at a time, about 3 ms per 1080p frame.
#[derive(Debug, Clone)]
pub struct FrameBytes(bytes::Bytes);

// SAFETY: the FFI type, the serialized layout (a big-endian `i32` length,
// then the bytes) and the type metadata are all `Vec<u8>`'s, so foreign code
// reads and writes it as `bytes`.
unsafe impl uniffi::FfiConverter<crate::UniFfiTag> for FrameBytes {
    uniffi::ffi_converter_rust_buffer_lift_and_lower!(crate::UniFfiTag);

    fn write(obj: Self, buf: &mut Vec<u8>) {
        let len = i32::try_from(obj.0.len()).expect("frame larger than 2 GiB");
        buf.reserve(4 + obj.0.len());
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(&obj.0);
    }

    fn try_read(buf: &mut &[u8]) -> uniffi::Result<Self> {
        uniffi::check_remaining(buf, 4)?;
        let (len, rest) = buf.split_at(4);
        let len = usize::try_from(i32::from_be_bytes(len.try_into()?))?;
        uniffi::check_remaining(rest, len)?;
        let (data, rest) = rest.split_at(len);
        *buf = rest;
        Ok(Self(bytes::Bytes::copy_from_slice(data)))
    }

    const TYPE_ID_META: uniffi::MetadataBuffer =
        <Vec<u8> as uniffi::TypeId<crate::UniFfiTag>>::TYPE_ID_META;
}

uniffi::derive_ffi_traits!(local FrameBytes);

/// A field's value: a bool for a bool field, a number for any other. An integer field takes a
/// whole number, and the core clamps one out of range and says so.
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Enum)]
pub enum Value {
    Bool { v: bool },
    Int { v: i64 },
    Float { v: f64 },
}

impl From<core::TypedValue> for Value {
    fn from(value: core::TypedValue) -> Self {
        use core::TypedValue as T;
        match value {
            T::Bool(v) => Value::Bool { v },
            T::F64(v) => Value::Float { v },
            T::F32(v) => Value::Float { v: v.into() },
            // Integer fields are at most 32 bits wide.
            _ => Value::Int { v: value.as_f64() as i64 },
        }
    }
}

impl From<Value> for core::TypedValue {
    fn from(value: Value) -> Self {
        match value {
            Value::Bool { v } => core::TypedValue::Bool(v),
            // Exact: an integer field is at most 32 bits wide, and a wider one is clamped anyway.
            Value::Int { v } => core::TypedValue::F64(v as f64),
            Value::Float { v } => core::TypedValue::F64(v),
        }
    }
}

/// One field and its value. A list of them is in schema order.
#[derive(Debug, Clone, uniffi::Record)]
pub struct FieldValue {
    pub name: String,
    pub value: Value,
}

fn field_values(values: &core::Values) -> Vec<FieldValue> {
    let field = |(name, value): (&String, &core::TypedValue)| FieldValue {
        name: name.clone(),
        value: (*value).into(),
    };
    values.iter().map(field).collect()
}

fn core_values(values: HashMap<String, Value>) -> core::Values {
    values.into_iter().map(|(name, v)| (name, v.into())).collect()
}

/// A state group inside an observation.
#[derive(Debug, Clone, uniffi::Record)]
pub struct GroupSample {
    pub values: Vec<FieldValue>,
    /// The sample's own timestamp. 0 if the group was never heard from.
    pub timestamp_us: u64,
    pub source: Source,
}

/// From each state group and camera of a view, the newest sample stamped at
/// or before `timestamp_us`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct Observation {
    pub view: String,
    pub timestamp_us: u64,
    pub groups: HashMap<String, GroupSample>,
    pub frames: HashMap<String, VideoFrame>,
}

impl From<&core::Observation> for Observation {
    fn from(o: &core::Observation) -> Self {
        let group = |(name, g): (&std::sync::Arc<str>, &core::GroupSample)| {
            let sample = GroupSample {
                values: field_values(&g.values),
                timestamp_us: g.timestamp_us,
                source: g.source.into(),
            };
            (name.to_string(), sample)
        };
        Self {
            view: o.view.to_string(),
            timestamp_us: o.timestamp_us,
            groups: o.groups.iter().map(group).collect(),
            frames: o.frames.iter().map(|(name, f)| (name.to_string(), f.into())).collect(),
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct Action {
    pub group: String,
    pub values: Vec<FieldValue>,
    pub timestamp_us: u64,
    /// Timestamp of the observation this action answers, if any.
    pub in_reply_to_ts_us: Option<u64>,
    /// The operator that sent it.
    pub sender: String,
    /// Whether `sender` was the active operator when the action arrived.
    pub active: bool,
}

impl From<&core::Action> for Action {
    fn from(a: &core::Action) -> Self {
        Self {
            group: a.group.clone(),
            values: field_values(&a.values),
            timestamp_us: a.timestamp_us,
            in_reply_to_ts_us: a.in_reply_to_ts_us,
            sender: a.sender.clone(),
            active: a.active,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct State {
    pub group: String,
    pub values: Vec<FieldValue>,
    pub timestamp_us: u64,
}

impl From<&core::State> for State {
    fn from(s: &core::State) -> Self {
        Self {
            group: s.group.clone(),
            values: field_values(&s.values),
            timestamp_us: s.timestamp_us,
        }
    }
}

/// A telemetry sample from any peer. Never part of an `Observation`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct Telemetry {
    pub values: Vec<FieldValue>,
    pub timestamp_us: u64,
    pub sender: String,
}

impl From<&core::Telemetry> for Telemetry {
    fn from(t: &core::Telemetry) -> Self {
        Self {
            values: field_values(&t.values),
            timestamp_us: t.timestamp_us,
            sender: t.sender.clone(),
        }
    }
}

/// `payload_json` is a JSON object, as text because UniFFI has no dynamic
/// value type.
#[derive(Debug, Clone, uniffi::Record)]
pub struct Keypoint {
    pub kind: String,
    pub payload_json: String,
    pub timestamp_us: u64,
    pub sender: String,
}

impl From<&core::Keypoint> for Keypoint {
    fn from(k: &core::Keypoint) -> Self {
        Self {
            kind: k.kind.clone(),
            payload_json: serde_json::Value::Object(k.payload.clone()).to_string(),
            timestamp_us: k.timestamp_us,
            sender: k.sender.clone(),
        }
    }
}

mirror_record!(
    /// Which state groups and cameras an observation holds, and how often one
    /// is built.
    View <= core::View {
        name: String,
        rate: f64,
        include: Vec<String>,
        /// The entry of `include` that times the observations. `None` is the
        /// first state group, or the first camera in a view of cameras.
        tick: Option<String>,
    }
);

/// The robot as an operator or observer sees it, with the schema it stored.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct RobotParticipantInfo {
    pub identity: String,
    /// The yaml exactly as the robot wrote it, comments included, with its RPCs.
    pub yaml: String,
    /// The parsed schema, in the form `schema_to_json` returns.
    pub schema_json: String,
    /// Its RPCs as a JSON list of `{name, description, parameters}` tool definitions.
    pub rpc_tools_json: String,
}

impl From<&core::RobotParticipant> for RobotParticipantInfo {
    fn from(robot: &core::RobotParticipant) -> Self {
        Self {
            identity: robot.identity().to_string(),
            yaml: robot.get_raw_schema().to_string(),
            schema_json: robot.get_schema().to_json().to_string(),
            rpc_tools_json: tools_json(robot.get_rpc_tool_schemas("")),
        }
    }
}

fn tools_json(tools: Vec<serde_json::Value>) -> String {
    serde_json::Value::Array(tools).to_string()
}

/// An operator or observer, with the schema Portal stored for it.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ParticipantInfo {
    pub identity: String,
    pub role: Role,
    /// The schema as stored.
    pub yaml: String,
    /// The parsed schema: `meta`, and `rpcs` declared in code.
    pub schema_json: String,
    /// Its RPCs as a JSON list of `{name, description, parameters}` tool definitions.
    pub rpc_tools_json: String,
}

impl From<&core::Participant> for ParticipantInfo {
    fn from(participant: &core::Participant) -> Self {
        Self {
            identity: participant.identity().to_string(),
            role: participant.role().into(),
            yaml: participant.get_raw_schema().to_string(),
            schema_json: participant.get_schema().to_json().to_string(),
            rpc_tools_json: tools_json(participant.get_rpc_tool_schemas("")),
        }
    }
}

fn participant_infos(participants: &[core::Participant]) -> Vec<ParticipantInfo> {
    participants.iter().map(Into::into).collect()
}

mirror_record!(SyncMetrics <= core::SyncMetrics {
    observations_emitted: u64,
    /// Observations that carried at least one held sample.
    held_observations_emitted: u64,
    observations_dropped: u64,
    frames_omitted: HashMap<String, u64>,
    /// Per video: frames let go over the sync's byte budget.
    frames_evicted: HashMap<String, u64>,
    /// Streams that went back in time by over a second, and started over.
    streams_restarted: u64,
    /// Age of the oldest sample in an observation, relative to it.
    sample_age_us_p50: Option<u64>,
    sample_age_us_p95: Option<u64>,
});

mirror_record!(TransportMetrics <= core::TransportMetrics {
    frames_sent: HashMap<String, u64>,
    frames_received: HashMap<String, u64>,
    states_sent: u64,
    states_received: u64,
    actions_sent: u64,
    actions_received: u64,
    actions_dropped_stale: u64,
    telemetry_sent: u64,
    telemetry_received: u64,
    frame_jitter_us: HashMap<String, u64>,
    state_jitter_us: u64,
    action_jitter_us: u64,
});

mirror_record!(PolicyMetrics <= core::PolicyMetrics {
    e2e_us_p50: Option<u64>,
    e2e_us_p95: Option<u64>,
    correlated_received: u64,
});

mirror_record!(RttMetrics <= core::RttMetrics {
    rtt_us_last: Option<u64>,
    rtt_us_mean: Option<u64>,
    rtt_us_p95: Option<u64>,
    pings_sent: u64,
    pongs_received: u64,
});

mirror_record!(
    /// Clock sync with the robot.
    TimeSyncMetrics <= core::TimeSyncMetrics {
        source: TimeSyncSource,
        synced: bool,
        offset_us: i64,
        uncertainty_us: Option<u64>,
        measured_offset_us: Option<i64>,
        resyncs: u64,
        samples_rejected: u64,
    }
);

mirror_record!(
    PortalMetrics
        <= core::PortalMetrics {
            sync: SyncMetrics,
            transport: TransportMetrics,
            rtt: RttMetrics,
            time_sync: TimeSyncMetrics,
            policy: PolicyMetrics,
        }
);

/// Each variant carries the core's message, and `Rpc` the fields of the error a call was
/// answered with.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum PortalError {
    #[error("{message}")]
    Room { message: String },
    #[error("{message}")]
    AlreadyConnected { message: String },
    #[error("{message}")]
    NotConnected { message: String },
    #[error("{message}")]
    NoRobot { message: String },
    #[error("{message}")]
    NoPeer { message: String },
    #[error("{message}")]
    NoParticipant { message: String },
    #[error("{message}")]
    AmbiguousPeer { message: String },
    #[error("{message}")]
    Schema { message: String },
    #[error("{message}")]
    SchemaFile { message: String },
    #[error("{message}")]
    NoTelemetrySchema { message: String },
    #[error("{message}")]
    UnknownGroup { message: String },
    #[error("{message}")]
    UnknownField { message: String },
    #[error("{message}")]
    MissingFields { message: String },
    #[error("{message}")]
    UnknownView { message: String },
    #[error("{message}")]
    InvalidView { message: String },
    #[error("{message}")]
    UnknownVideo { message: String },
    #[error("{message}")]
    WrongFrameSize { message: String },
    #[error("{message}")]
    InvalidFrameDimensions { message: String },
    #[error("{message}")]
    WrongRole { message: String },
    #[error("{message}")]
    DtypeMismatch { message: String },
    #[error("{message}")]
    InvalidKeypoint { message: String },
    #[error("{message}")]
    RpcAfterConnect { message: String },
    #[error("{message}")]
    InvalidRpc { message: String },
    #[error("rpc error {code}: {message}")]
    Rpc { code: u32, message: String, data: Option<String> },
    #[error("{message}")]
    TimeSyncTimeout { message: String },
}

impl From<core::PortalError> for PortalError {
    fn from(e: core::PortalError) -> Self {
        use core::PortalError as E;
        let message = e.to_string();
        match e {
            E::Room(_) => Self::Room { message },
            E::AlreadyConnected => Self::AlreadyConnected { message },
            E::NotConnected => Self::NotConnected { message },
            E::NoRobot => Self::NoRobot { message },
            E::NoPeer => Self::NoPeer { message },
            E::NoParticipant(_) => Self::NoParticipant { message },
            E::AmbiguousPeer => Self::AmbiguousPeer { message },
            E::Schema(_) => Self::Schema { message },
            E::SchemaFile { .. } => Self::SchemaFile { message },
            E::NoTelemetrySchema => Self::NoTelemetrySchema { message },
            E::UnknownGroup { .. } => Self::UnknownGroup { message },
            E::UnknownField { .. } => Self::UnknownField { message },
            E::MissingFields { .. } => Self::MissingFields { message },
            E::UnknownView { .. } => Self::UnknownView { message },
            E::InvalidView(_) => Self::InvalidView { message },
            E::UnknownVideo { .. } => Self::UnknownVideo { message },
            E::WrongFrameSize { .. } => Self::WrongFrameSize { message },
            E::InvalidFrameDimensions { .. } => Self::InvalidFrameDimensions { message },
            E::WrongRole(_) => Self::WrongRole { message },
            E::DtypeMismatch { .. } => Self::DtypeMismatch { message },
            E::InvalidKeypoint(_) => Self::InvalidKeypoint { message },
            E::RpcAfterConnect => Self::RpcAfterConnect { message },
            E::InvalidRpc(_) => Self::InvalidRpc { message },
            E::Rpc(core::RpcError { code, message, data }) => Self::Rpc { code, message, data },
            E::TimeSyncTimeout(_) => Self::TimeSyncTimeout { message },
        }
    }
}

pub type PortalResult<T> = Result<T, PortalError>;

fn wrong_role(role: core::Role) -> PortalError {
    core::PortalError::WrongRole(role).into()
}

/// What an RPC handler is called with.
#[derive(Debug, Clone, uniffi::Record)]
pub struct RpcInvocationData {
    pub request_id: String,
    pub caller_identity: String,
    pub payload: String,
    pub response_timeout_ms: u64,
}

impl From<core::RpcInvocationData> for RpcInvocationData {
    fn from(d: core::RpcInvocationData) -> Self {
        Self {
            request_id: d.request_id,
            caller_identity: d.caller_identity,
            payload: d.payload,
            response_timeout_ms: u64::try_from(d.response_timeout.as_millis()).unwrap_or(u64::MAX),
        }
    }
}

/// What an RPC handler raises to answer with an error. One variant, because a UniFFI error
/// must be an enum.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum RpcError {
    #[error("rpc error {code}: {message}")]
    Error { code: u32, message: String, data: Option<String> },
}

impl From<RpcError> for core::RpcError {
    fn from(e: RpcError) -> Self {
        match e {
            RpcError::Error { code, message, data } => core::RpcError { code, message, data },
        }
    }
}

/// A handler that raised something other than `RpcError`: the caller gets an application
/// error instead of the process panicking.
impl From<uniffi::UnexpectedUniFFICallbackError> for RpcError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        let message = format!("the handler failed: {}", e.reason);
        RpcError::Error { code: core::RPC_APPLICATION_ERROR, message, data: None }
    }
}

/// An RPC this peer declares, as listed in the schema it stores unless hidden.
#[derive(Debug, Clone, uniffi::Record)]
pub struct RpcMethod {
    pub name: String,
    pub description: String,
    /// JSON Schema of the payload, a JSON object of the arguments.
    pub params_json: String,
    pub timeout_ms: u64,
    #[uniffi(default = false)]
    pub hidden: bool,
}

/// The host's handler for one RPC method.
#[uniffi::export(rust, foreign)]
#[async_trait::async_trait]
pub trait RpcHandler: Send + Sync {
    async fn handle(&self, data: RpcInvocationData) -> Result<String, RpcError>;
}

/// Everything a `Portal` pushes. The host implements it once.
#[uniffi::export(rust, foreign)]
pub trait PortalCallbacks: Send + Sync {
    fn on_action(&self, action: Action);
    fn on_state(&self, state: State);
    /// Only once `Portal::watch_observations` was called.
    fn on_observation(&self, observation: Observation);
    /// Only for videos asked for with `Portal::watch_video`.
    fn on_video_frame(&self, video: String, frame: VideoFrame);
    /// Every operator and observer, as `get_participants` lists them: when one joins (once its
    /// schema has arrived), leaves, or comes back with another schema.
    fn on_participants_changed(&self, participants: Vec<ParticipantInfo>);
    /// The active operator is not cleared when it leaves.
    fn on_active_operator_changed(&self, identity: Option<String>);
    /// Every keypoint in the room, this peer's own included.
    fn on_keypoint(&self, keypoint: Keypoint);
    fn on_telemetry(&self, telemetry: Telemetry);
    /// Operator or observer: the robot's schema arrived or changed, or the
    /// robot left (`None`).
    fn on_robot_changed(&self, robot: Option<RobotParticipantInfo>);
    /// The server or the network ended the connection, with LiveKit's name for the reason, such
    /// as `PARTICIPANT_REMOVED`. The peer can connect again. Not called by `disconnect`.
    fn on_disconnected(&self, reason: String);
}

/// The parsed schema as one JSON document, defaults filled in.
#[uniffi::export]
pub fn schema_to_json(yaml: String) -> PortalResult<String> {
    let schema = core::RobotSchema::parse(&yaml).map_err(core::PortalError::from)?;
    Ok(schema.to_json().to_string())
}

/// Values the bindings take from the core rather than repeat.
#[derive(Debug, Clone, uniffi::Record)]
pub struct Constants {
    pub protocol_version: String,
    /// The RPC error code for a caller that may not call.
    pub rpc_not_authorized: u32,
    /// LiveKit's RPC error code for a failure in the handler.
    pub rpc_application_error: u32,
}

#[uniffi::export]
pub fn constants() -> Constants {
    Constants {
        protocol_version: core::PROTOCOL_VERSION.to_string(),
        rpc_not_authorized: core::RPC_NOT_AUTHORIZED,
        rpc_application_error: core::RPC_APPLICATION_ERROR,
    }
}

/// A view over recorded streams, for `as_of`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct AsOf {
    /// The robot's schema as stored.
    pub schema_yaml: String,
    pub view: View,
    /// Per state group or video of the view, the timestamps of its samples, ascending. A stream
    /// left out never sent a sample.
    pub timestamps: HashMap<String, Vec<u64>>,
}

/// One observation of the view.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AsOfRow {
    pub timestamp_us: u64,
    /// In the view's `include` order.
    pub samples: Vec<AsOfSample>,
}

/// Which sample of a stream an observation takes, by its index in `AsOf.timestamps`.
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Enum)]
pub enum AsOfSample {
    Live {
        index: u64,
    },
    /// Older than its `max_age`, under `stall_behavior: hold`.
    Held {
        index: u64,
    },
    /// A stand-in, under `stall_behavior: omit`.
    Omitted,
}

impl From<core::AsOfSample> for AsOfSample {
    fn from(sample: core::AsOfSample) -> Self {
        match sample {
            core::AsOfSample::Live(index) => Self::Live { index: index as u64 },
            core::AsOfSample::Held(index) => Self::Held { index: index as u64 },
            core::AsOfSample::Omitted => Self::Omitted,
        }
    }
}

/// The observations a peer would have built live from recorded streams, by sample index. A
/// tick dropped under `stall_behavior: drop` has no row.
#[uniffi::export]
pub fn as_of(input: AsOf) -> PortalResult<Vec<AsOfRow>> {
    let AsOf { schema_yaml, view, timestamps } = input;
    let schema = core::RobotSchema::parse(&schema_yaml).map_err(core::PortalError::from)?;
    let view = view.into();
    let rows = core::as_of(core::AsOf { schema: &schema, view: &view, timestamps: &timestamps })?;
    let row = |row: core::AsOfRow| AsOfRow {
        timestamp_us: row.timestamp_us,
        samples: row.samples.into_iter().map(Into::into).collect(),
    };
    Ok(rows.into_iter().map(row).collect())
}

/// What a `Portal` is made as.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PortalInit {
    pub role: Role,
    /// The robot's own schema; only a robot passes it. An operator or observer describes itself
    /// with `options.meta_json`.
    #[uniffi(default = None)]
    pub robot_schema_yaml: Option<String>,
    pub options: Options,
}

/// `values` may span several groups; each group whose fields are all present is sent, or only
/// `group`. `timestamp_us` defaults to `get_time_us()`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct SendState {
    pub values: HashMap<String, Value>,
    #[uniffi(default = None)]
    pub group: Option<String>,
    #[uniffi(default = None)]
    pub timestamp_us: Option<u64>,
}

/// As `SendState`; `in_reply_to_ts_us` is the timestamp of the observation the action answers.
#[derive(Debug, Clone, uniffi::Record)]
pub struct SendAction {
    pub values: HashMap<String, Value>,
    #[uniffi(default = None)]
    pub group: Option<String>,
    #[uniffi(default = None)]
    pub timestamp_us: Option<u64>,
    #[uniffi(default = None)]
    pub in_reply_to_ts_us: Option<u64>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SendTelemetry {
    pub values: HashMap<String, Value>,
    #[uniffi(default = None)]
    pub timestamp_us: Option<u64>,
}

/// One frame of a video: `rgb` is packed RGB24, `width * height * 3` bytes.
#[derive(Debug, Clone, uniffi::Record)]
pub struct SendVideoFrame {
    pub video: String,
    pub rgb: FrameBytes,
    pub width: u32,
    pub height: u32,
    #[uniffi(default = None)]
    pub timestamp_us: Option<u64>,
}

/// `payload_json` is a JSON object.
#[derive(Debug, Clone, uniffi::Record)]
pub struct SendKeypoint {
    pub kind: String,
    #[uniffi(default = "{}")]
    pub payload_json: String,
    #[uniffi(default = None)]
    pub timestamp_us: Option<u64>,
}

/// Without `destination` the call goes to the robot from an operator or observer, the active
/// operator from the robot, else the only other Portal peer. Without `timeout_ms` it waits the
/// timeout the destination declared for `method`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PerformRpc {
    pub method: String,
    #[uniffi(default = "")]
    pub payload: String,
    #[uniffi(default = None)]
    pub destination: Option<String>,
    #[uniffi(default = None)]
    pub timeout_ms: Option<u64>,
}

/// A call to one of the RPCs of the robot or of an operator or observer: the arguments as a
/// JSON object.
#[derive(Debug, Clone, uniffi::Record)]
pub struct CallPeer {
    pub identity: String,
    pub method: String,
    #[uniffi(default = "{}")]
    pub arguments_json: String,
}

enum Inner {
    Robot(core::Robot),
    Operator(core::Operator),
    Observer(core::Observer),
}

/// A peer whose RPCs this one can call.
enum Callee {
    Robot(core::RobotParticipant),
    Participant(core::Participant),
}

impl Inner {
    fn peer(&self) -> &core::Peer {
        match self {
            Inner::Robot(robot) => robot,
            Inner::Operator(operator) => operator,
            Inner::Observer(observer) => observer,
        }
    }

    fn robot(&self) -> PortalResult<&core::Robot> {
        match self {
            Inner::Robot(robot) => Ok(robot),
            _ => Err(wrong_role(self.peer().role())),
        }
    }

    fn remote(&self) -> PortalResult<&core::Remote> {
        match self {
            Inner::Operator(operator) => Ok(operator),
            Inner::Observer(observer) => Ok(observer),
            Inner::Robot(_) => Err(wrong_role(core::Role::Robot)),
        }
    }

    fn callee(&self, identity: &str) -> PortalResult<Callee> {
        let robot = self.remote().ok().and_then(core::Remote::get_robot_participant);
        if let Some(robot) = robot.filter(|robot| robot.identity() == identity) {
            return Ok(Callee::Robot(robot));
        }
        let participants = self.peer().get_participants();
        let participant = participants.into_iter().find(|p| p.identity() == identity);
        let participant = participant.ok_or(core::PortalError::NoParticipant(identity.into()))?;
        Ok(Callee::Participant(participant))
    }
}

/// One participant of a Portal session, of any role.
#[derive(uniffi::Object)]
pub struct Portal {
    inner: Inner,
    callbacks: Arc<dyn PortalCallbacks>,
}

#[uniffi::export(async_runtime = "tokio")]
impl Portal {
    /// RPCs are declared with `register_rpc`.
    #[uniffi::constructor]
    pub fn new(init: PortalInit, callbacks: Arc<dyn PortalCallbacks>) -> PortalResult<Arc<Self>> {
        let PortalInit { role, robot_schema_yaml, options } = init;
        let options = core::Options::try_from(options)?;
        let schema_error = |message: &str| PortalError::Schema { message: message.into() };
        let inner = match (role, robot_schema_yaml) {
            (Role::Robot, Some(yaml)) => Inner::Robot(core::Robot::new(yaml, options)?),
            (Role::Robot, None) => return Err(schema_error("a robot needs a schema")),
            (_, Some(_)) => return Err(schema_error("only a robot takes a schema")),
            (Role::Operator, None) => Inner::Operator(core::Operator::new(options)?),
            (Role::Observer, None) => Inner::Observer(core::Observer::new(options)?),
        };

        let peer = inner.peer();
        let cb = callbacks.clone();
        peer.on_action(move |action| cb.on_action(action.into()));
        let cb = callbacks.clone();
        peer.on_telemetry(move |telemetry| cb.on_telemetry(telemetry.into()));
        let cb = callbacks.clone();
        peer.on_keypoint(move |keypoint| cb.on_keypoint(keypoint.into()));
        let cb = callbacks.clone();
        peer.on_participants_changed(move |list| {
            cb.on_participants_changed(participant_infos(list))
        });
        let cb = callbacks.clone();
        peer.on_active_operator_changed(move |id| {
            cb.on_active_operator_changed(id.map(str::to_string))
        });
        let cb = callbacks.clone();
        peer.on_disconnected(move |reason| cb.on_disconnected(reason.to_string()));
        if let Ok(remote) = inner.remote() {
            let cb = callbacks.clone();
            remote.on_state(move |state| cb.on_state(state.into()));
            let cb = callbacks.clone();
            remote.on_robot_changed(move |robot| cb.on_robot_changed(robot.map(Into::into)));
        }
        Ok(Arc::new(Self { inner, callbacks }))
    }

    pub async fn connect(&self, url: String, token: String) -> PortalResult<()> {
        Ok(self.inner.peer().connect(&url, &token).await?)
    }

    pub async fn disconnect(&self) -> PortalResult<()> {
        Ok(self.inner.peer().disconnect().await?)
    }

    pub fn role(&self) -> Role {
        self.inner.peer().role().into()
    }

    pub fn send_state(&self, state: SendState) -> PortalResult<()> {
        let SendState { values, group, timestamp_us } = state;
        let values = core_values(values);
        let state = core::SendState { values: &values, group: group.as_deref(), timestamp_us };
        Ok(self.inner.robot()?.send_state(state)?)
    }

    /// Frames beyond the video's declared rate are skipped.
    pub fn send_video_frame(&self, frame: SendVideoFrame) -> PortalResult<()> {
        let SendVideoFrame { video, rgb, width, height, timestamp_us } = frame;
        let robot = self.inner.robot()?;
        let frame =
            core::SendVideoFrame { video: &video, rgb: &rgb.0, width, height, timestamp_us };
        Ok(robot.send_video_frame(frame)?)
    }

    /// The newest action of a group. On the robot, `None` once it is older than the group's
    /// `max_age`.
    pub fn get_action(&self, group: String) -> Option<Action> {
        let action = match &self.inner {
            Inner::Robot(robot) => robot.get_action(&group),
            Inner::Operator(operator) => operator.get_action(&group),
            Inner::Observer(observer) => observer.get_action(&group),
        };
        action.as_deref().map(Into::into)
    }

    /// The newest action of each group. On the robot, a group older than its `max_age` is left
    /// out.
    pub fn get_actions(&self) -> HashMap<String, Action> {
        let actions = match &self.inner {
            Inner::Robot(robot) => robot.get_actions(),
            Inner::Operator(operator) => operator.get_actions(),
            Inner::Observer(observer) => observer.get_actions(),
        };
        actions.iter().map(|(group, action)| (group.clone(), action.as_ref().into())).collect()
    }

    pub fn send_action(&self, action: SendAction) -> PortalResult<()> {
        let SendAction { values, group, timestamp_us, in_reply_to_ts_us } = action;
        let values = core_values(values);
        let Inner::Operator(operator) = &self.inner else {
            return Err(wrong_role(self.inner.peer().role()));
        };
        let action = core::SendAction {
            values: &values,
            group: group.as_deref(),
            timestamp_us,
            in_reply_to_ts_us,
        };
        Ok(operator.send_action(action)?)
    }

    /// Wait for the robot, its schema, and the first sync with its clock.
    pub async fn find_robot_participant(
        &self,
        timeout_ms: u64,
    ) -> PortalResult<RobotParticipantInfo> {
        let timeout = Duration::from_millis(timeout_ms);
        Ok((&self.inner.remote()?.find_robot_participant(timeout).await?).into())
    }

    /// The robot, if it is in the room and its schema has arrived.
    pub fn get_robot_participant(&self) -> PortalResult<Option<RobotParticipantInfo>> {
        Ok(self.inner.remote()?.get_robot_participant().as_ref().map(Into::into))
    }

    pub fn get_views(&self) -> PortalResult<Vec<View>> {
        Ok(self.inner.remote()?.get_views().into_iter().map(Into::into).collect())
    }

    pub fn add_view(&self, view: View) -> PortalResult<()> {
        Ok(self.inner.remote()?.add_view(view.into())?)
    }

    pub fn remove_view(&self, name: String) -> PortalResult<()> {
        Ok(self.inner.remote()?.remove_view(&name)?)
    }

    /// The latest observation of a view, or of the first view with `None`.
    pub fn get_observation(&self, view: Option<String>) -> PortalResult<Option<Observation>> {
        let observation = self.inner.remote()?.get_observation(view.as_deref());
        Ok(observation.as_ref().map(Into::into))
    }

    /// Deliver every view's observations on `on_observation`. Until then none is copied out.
    pub fn watch_observations(&self) -> PortalResult<()> {
        let cb = self.callbacks.clone();
        self.inner
            .remote()?
            .on_observation(None, move |observation| cb.on_observation(observation.into()));
        Ok(())
    }

    /// Receive every state group on `on_state`, not only those a view reads.
    pub fn set_raw_state(&self, raw_state: bool) -> PortalResult<()> {
        self.inner.remote()?.set_raw_state(raw_state);
        Ok(())
    }

    pub fn get_state(&self, group: String) -> PortalResult<Option<State>> {
        Ok(self.inner.remote()?.get_state(&group).as_ref().map(Into::into))
    }

    /// Deliver a video's frames on `on_video_frame`.
    pub fn watch_video(&self, video: String) -> PortalResult<()> {
        let (cb, name) = (self.callbacks.clone(), video.clone());
        self.inner
            .remote()?
            .on_video_frame(&video, move |frame| cb.on_video_frame(name.clone(), frame.into()));
        Ok(())
    }

    /// Stop delivering a video's frames on `on_video_frame`.
    pub fn unwatch_video(&self, video: String) -> PortalResult<()> {
        self.inner.remote()?.off_video_frame(&video);
        Ok(())
    }

    pub fn get_video_frame(&self, video: String) -> PortalResult<Option<VideoFrame>> {
        Ok(self.inner.remote()?.get_video_frame(&video).as_ref().map(Into::into))
    }

    /// This peer's own schema, parsed, with the RPCs declared so far, as JSON.
    pub fn get_schema_json(&self) -> String {
        let schema = match &self.inner {
            Inner::Robot(robot) => robot.get_schema().to_json(),
            Inner::Operator(remote) => remote.get_schema().to_json(),
            Inner::Observer(remote) => remote.get_schema().to_json(),
        };
        schema.to_string()
    }

    /// This peer's own schema as stored: as written, comments included, with the RPCs declared
    /// so far.
    pub fn get_raw_schema(&self) -> String {
        let yaml = match &self.inner {
            Inner::Robot(robot) => robot.get_raw_schema(),
            Inner::Operator(remote) => remote.get_raw_schema(),
            Inner::Observer(remote) => remote.get_raw_schema(),
        };
        yaml.to_string()
    }

    pub fn send_telemetry(&self, telemetry: SendTelemetry) -> PortalResult<()> {
        let SendTelemetry { values, timestamp_us } = telemetry;
        let values = core_values(values);
        let telemetry = core::SendTelemetry { values: &values, timestamp_us };
        Ok(self.inner.peer().send_telemetry(telemetry)?)
    }

    pub fn get_telemetry(&self, sender: String) -> Option<Telemetry> {
        self.inner.peer().get_telemetry(&sender).as_ref().map(Into::into)
    }

    /// Returns the observers that were present.
    pub async fn send_keypoint(&self, keypoint: SendKeypoint) -> PortalResult<Vec<String>> {
        let SendKeypoint { kind, payload_json, timestamp_us } = keypoint;
        let payload = core::keypoint::payload_from_json(&payload_json)?;
        let keypoint = core::SendKeypoint { kind: &kind, payload, timestamp_us };
        Ok(self.inner.peer().send_keypoint(keypoint).await?)
    }

    pub fn get_time_us(&self) -> u64 {
        self.inner.peer().get_time_us()
    }

    pub fn is_time_synced(&self) -> bool {
        self.inner.peer().is_time_synced()
    }

    pub fn get_metrics(&self) -> PortalMetrics {
        self.inner.peer().get_metrics().into()
    }

    pub fn identity(&self) -> Option<String> {
        self.inner.peer().identity()
    }

    pub fn room_name(&self) -> Option<String> {
        self.inner.peer().room_name()
    }

    pub fn get_active_operator(&self) -> Option<String> {
        self.inner.peer().get_active_operator()
    }

    /// On an operator or observer, asks the robot to set it.
    pub async fn set_active_operator(&self, identity: Option<String>) -> PortalResult<()> {
        match &self.inner {
            Inner::Robot(robot) => Ok(robot.set_active_operator(identity).await?),
            _ => Ok(self.inner.remote()?.set_active_operator(identity).await?),
        }
    }

    /// Every operator and observer in the room, sorted by identity, each listed once its schema
    /// has arrived. This peer and the robot excluded.
    pub fn get_participants(&self) -> Vec<ParticipantInfo> {
        participant_infos(&self.inner.peer().get_participants())
    }

    /// Wait for the operator or observer `identity` to join and for its schema.
    pub async fn find_participant(
        &self,
        identity: String,
        timeout_ms: u64,
    ) -> PortalResult<ParticipantInfo> {
        let timeout = Duration::from_millis(timeout_ms);
        Ok((&self.inner.peer().find_participant(&identity, timeout).await?).into())
    }

    /// Before the first `connect`: unless hidden, the RPC is added to the schema this peer stores.
    pub fn register_rpc(
        &self,
        method: RpcMethod,
        handler: Arc<dyn RpcHandler>,
    ) -> PortalResult<()> {
        let RpcMethod { name, description, params_json, timeout_ms, hidden } = method;
        let params = serde_json::from_str(&params_json).map_err(|e| PortalError::InvalidRpc {
            message: format!("RPC `{name}`: `params` is not JSON: {e}"),
        })?;
        let handler: core::RpcHandler = Arc::new(move |data: core::RpcInvocationData| {
            let handler = handler.clone();
            Box::pin(async move { handler.handle(data.into()).await.map_err(Into::into) })
        });
        let timeout = Duration::from_millis(timeout_ms);
        let method = core::RpcMethod { name, description, params, timeout, hidden, handler };
        Ok(self.inner.peer().register_rpc(method)?)
    }

    /// The RPCs this peer declared, hidden ones included, as a JSON list.
    pub fn get_rpcs_json(&self) -> String {
        let rpcs = self.inner.peer().get_rpcs().iter().map(core::Rpc::to_json).collect();
        serde_json::Value::Array(rpcs).to_string()
    }

    /// The reply as sent. An error the call is answered with is `PortalError::Rpc`.
    pub async fn perform_rpc(&self, call: PerformRpc) -> PortalResult<String> {
        let PerformRpc { method, payload, destination, timeout_ms } = call;
        let call = core::PerformRpc {
            destination: destination.as_deref(),
            method: &method,
            payload,
            timeout: timeout_ms.map(Duration::from_millis),
        };
        Ok(self.inner.peer().perform_rpc(call).await?)
    }

    /// The reply parsed from JSON, as JSON text: `null` for an empty reply. Waits the RPC's
    /// declared timeout.
    pub async fn call_peer(&self, call: CallPeer) -> PortalResult<String> {
        let CallPeer { identity, method, arguments_json } = call;
        let arguments =
            serde_json::from_str(&arguments_json).map_err(|e| PortalError::InvalidRpc {
                message: format!("the arguments of {method} are not JSON: {e}"),
            })?;
        let reply = match self.inner.callee(&identity)? {
            Callee::Robot(robot) => robot.call(&method, arguments).await,
            Callee::Participant(participant) => participant.call(&method, arguments).await,
        };
        Ok(reply?.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uniffi::{Lift, Lower};

    #[test]
    fn frame_bytes_cross_exactly_like_vec_u8() {
        let pixels: Vec<u8> = (0..=255).cycle().take(3 * 64 * 48).collect();
        let mut ours = Vec::new();
        <FrameBytes as Lower<UniFfiTag>>::write(FrameBytes(pixels.clone().into()), &mut ours);
        let mut reference = Vec::new();
        <Vec<u8> as Lower<UniFfiTag>>::write(pixels.clone(), &mut reference);
        assert_eq!(ours, reference);

        let mut rest = ours.as_slice();
        let back = <FrameBytes as Lift<UniFfiTag>>::try_read(&mut rest).unwrap();
        assert_eq!(back.0.as_ref(), pixels.as_slice());
        assert!(rest.is_empty());
    }

    #[test]
    fn a_handler_raising_something_else_answers_with_an_application_error() {
        use uniffi::{LiftReturn, UnexpectedUniFFICallbackError};
        let raised = UnexpectedUniFFICallbackError::new("ValueError: boom");
        let answer =
            <Result<String, RpcError> as LiftReturn<UniFfiTag>>::handle_callback_unexpected_error(
                raised,
            );
        let Err(RpcError::Error { code, message, .. }) = answer else {
            panic!("expected an error");
        };
        assert_eq!(code, core::RPC_APPLICATION_ERROR);
        assert!(message.contains("boom"), "{message}");
    }

    #[test]
    fn truncated_frame_bytes_are_rejected() {
        let mut buf = Vec::new();
        <Vec<u8> as Lower<UniFfiTag>>::write(vec![1, 2, 3, 4], &mut buf);
        buf.pop();
        assert!(<FrameBytes as Lift<UniFfiTag>>::try_read(&mut buf.as_slice()).is_err());
    }
}
