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
//!   * Values cross as `f64` by field name and are typed from the schema,
//!     here on the way in and in the host on the way out.
//!   * A schema crosses as text: the yaml, and its parsed form as JSON.

#![recursion_limit = "256"]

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
    /// Shifts this peer's raw clock, to test clock sync on one host.
    #[uniffi(default = 0)]
    pub clock_skew_us: i64,
}

impl From<Options> for core::Options {
    fn from(o: Options) -> Self {
        Self {
            e2ee_key: o.e2ee_key,
            time_sync_source: o.time_sync_source.into(),
            action_subscription: o.action_subscription.into(),
            clock_skew_us: o.clock_skew_us,
        }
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
        let group = |(name, g): (&String, &core::GroupSample)| {
            let sample = GroupSample {
                values: field_values(&g.values),
                timestamp_us: g.timestamp_us,
                source: g.source.into(),
            };
            (name.clone(), sample)
        };
        Self {
            view: o.view.clone(),
            timestamp_us: o.timestamp_us,
            groups: o.groups.iter().map(group).collect(),
            frames: o.frames.iter().map(|(name, f)| (name.clone(), f.into())).collect(),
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

/// Which state groups and cameras an observation holds, and how often one
/// is built.
#[derive(Debug, Clone, uniffi::Record)]
pub struct View {
    pub name: String,
    pub rate: f64,
    pub include: Vec<String>,
    /// The entry of `include` that times the observations. `None` is the
    /// first state group, or the first camera in a view of cameras.
    pub tick: Option<String>,
}

impl From<core::View> for View {
    fn from(v: core::View) -> Self {
        Self { name: v.name, rate: v.rate, include: v.include, tick: v.tick }
    }
}

/// A peer's own schema.
#[derive(Debug, Clone, uniffi::Record)]
pub struct OwnSchema {
    /// The yaml exactly as written.
    pub yaml: String,
    pub schema_json: String,
}

/// The robot an operator or observer found, with the schema it stored.
#[derive(Debug, Clone, uniffi::Record)]
pub struct RobotInfo {
    pub identity: String,
    /// `portal/` and a hash of the yaml.
    pub schema_name: String,
    /// The yaml exactly as the robot wrote it, comments included.
    pub yaml: String,
    /// The parsed schema, in the form `schema_to_json` returns.
    pub schema_json: String,
}

impl From<&core::RobotParticipant> for RobotInfo {
    fn from(robot: &core::RobotParticipant) -> Self {
        Self {
            identity: robot.identity().to_string(),
            schema_name: robot.schema_name().to_string(),
            yaml: robot.get_raw_schema().to_string(),
            schema_json: robot.get_schema().to_json().to_string(),
        }
    }
}

/// An operator or observer, with the schema it stored if it declared one.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ParticipantInfo {
    pub identity: String,
    pub role: Role,
    /// The yaml exactly as the participant wrote it.
    pub yaml: Option<String>,
    /// The parsed schema: `meta`, and `rpcs` declared in code.
    pub schema_json: Option<String>,
    /// Its RPCs as a JSON list of tool definitions; `[]` without a schema.
    pub rpc_tools_json: String,
}

impl From<&core::Participant> for ParticipantInfo {
    fn from(participant: &core::Participant) -> Self {
        let schema = participant.get_schema();
        Self {
            identity: participant.identity().to_string(),
            role: participant.role().into(),
            yaml: participant.get_raw_schema().map(str::to_string),
            schema_json: schema.map(|s| s.to_json().to_string()),
            rpc_tools_json: schema.map_or_else(|| "[]".to_string(), |s| s.rpc_tools().to_string()),
        }
    }
}

/// A view skipped a tick because `stream` was stale and set to `drop`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ObservationDrop {
    pub view: String,
    pub timestamp_us: u64,
    pub stream: String,
}

#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct SyncMetrics {
    pub observations_emitted: u64,
    /// Observations that carried at least one held sample.
    pub held_observations_emitted: u64,
    pub observations_dropped: u64,
    pub frames_omitted: HashMap<String, u64>,
    /// Age of the oldest sample in an observation, relative to it.
    pub sample_age_us_p50: Option<u64>,
    pub sample_age_us_p95: Option<u64>,
}

#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct TransportMetrics {
    pub frames_sent: HashMap<String, u64>,
    pub frames_received: HashMap<String, u64>,
    pub states_sent: u64,
    pub states_received: u64,
    pub actions_sent: u64,
    pub actions_received: u64,
    pub actions_dropped_stale: u64,
    pub telemetry_sent: u64,
    pub telemetry_received: u64,
    pub frame_jitter_us: HashMap<String, u64>,
    pub state_jitter_us: u64,
    pub action_jitter_us: u64,
}

#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct PolicyMetrics {
    pub e2e_us_p50: Option<u64>,
    pub e2e_us_p95: Option<u64>,
    pub correlated_received: u64,
}

#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct RttMetrics {
    pub rtt_us_last: Option<u64>,
    pub rtt_us_mean: Option<u64>,
    pub rtt_us_p95: Option<u64>,
    pub pings_sent: u64,
    pub pongs_received: u64,
}

/// Clock sync with the robot. `reset_metrics()` only zeroes the counters.
#[derive(Debug, Clone, uniffi::Record)]
pub struct TimeSyncMetrics {
    pub source: TimeSyncSource,
    pub synced: bool,
    pub offset_us: i64,
    pub uncertainty_us: Option<u64>,
    pub measured_offset_us: Option<i64>,
    pub resyncs: u64,
    pub samples_rejected: u64,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PortalMetrics {
    pub sync: SyncMetrics,
    pub transport: TransportMetrics,
    pub rtt: RttMetrics,
    pub time_sync: TimeSyncMetrics,
    pub policy: PolicyMetrics,
}

impl From<core::PortalMetrics> for PortalMetrics {
    fn from(m: core::PortalMetrics) -> Self {
        Self {
            sync: SyncMetrics {
                observations_emitted: m.sync.observations_emitted,
                held_observations_emitted: m.sync.held_observations_emitted,
                observations_dropped: m.sync.observations_dropped,
                frames_omitted: m.sync.frames_omitted,
                sample_age_us_p50: m.sync.sample_age_us_p50,
                sample_age_us_p95: m.sync.sample_age_us_p95,
            },
            transport: TransportMetrics {
                frames_sent: m.transport.frames_sent,
                frames_received: m.transport.frames_received,
                states_sent: m.transport.states_sent,
                states_received: m.transport.states_received,
                actions_sent: m.transport.actions_sent,
                actions_received: m.transport.actions_received,
                actions_dropped_stale: m.transport.actions_dropped_stale,
                telemetry_sent: m.transport.telemetry_sent,
                telemetry_received: m.transport.telemetry_received,
                frame_jitter_us: m.transport.frame_jitter_us,
                state_jitter_us: m.transport.state_jitter_us,
                action_jitter_us: m.transport.action_jitter_us,
            },
            rtt: RttMetrics {
                rtt_us_last: m.rtt.rtt_us_last,
                rtt_us_mean: m.rtt.rtt_us_mean,
                rtt_us_p95: m.rtt.rtt_us_p95,
                pings_sent: m.rtt.pings_sent,
                pongs_received: m.rtt.pongs_received,
            },
            time_sync: TimeSyncMetrics {
                source: m.time_sync.source.into(),
                synced: m.time_sync.synced,
                offset_us: m.time_sync.offset_us,
                uncertainty_us: m.time_sync.uncertainty_us,
                measured_offset_us: m.time_sync.measured_offset_us,
                resyncs: m.time_sync.resyncs,
                samples_rejected: m.time_sync.samples_rejected,
            },
            policy: PolicyMetrics {
                e2e_us_p50: m.policy.e2e_us_p50,
                e2e_us_p95: m.policy.e2e_us_p95,
                correlated_received: m.policy.correlated_received,
            },
        }
    }
}

macro_rules! portal_errors {
    (core { $($shared:ident),+ $(,)? } own { $($own:ident),+ $(,)? }) => {
        #[derive(Debug, thiserror::Error, uniffi::Error)]
        #[uniffi(flat_error)]
        pub enum PortalError {
            $(#[error("{0}")] $shared(String),)+
            $(#[error("{0}")] $own(String),)+
        }

        impl From<core::PortalError> for PortalError {
            fn from(e: core::PortalError) -> Self {
                let message = e.to_string();
                match e {
                    $(core::PortalError::$shared { .. } => PortalError::$shared(message),)+
                }
            }
        }
    };
}

portal_errors! {
    core {
        Room, AlreadyConnected, NotConnected, NoRobot, NoPeer, NoParticipant, AmbiguousPeer, Schema,
        SchemaFile,
        SchemaMismatch, SchemaFetch, RobotRejected, NoTelemetrySchema, UnknownGroup, UnknownField,
        MissingFields, UnknownView, InvalidView, UnknownVideoTrack, WrongFrameSize,
        InvalidFrameDimensions, WrongRole, DtypeMismatch, RpcAfterConnect, InvalidRpc, Rpc,
        TimeSyncTimeout,
    }
    own { InvalidKeypoint }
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

/// Raised by an RPC handler, or by `perform_rpc`. One variant, because a
/// UniFFI error must be an enum.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum RpcError {
    #[error("rpc error {code}: {message}")]
    Error { code: u32, message: String, data: Option<String> },
}

impl From<RpcError> for core::RpcError {
    fn from(e: RpcError) -> Self {
        match e {
            RpcError::Error { code, message, data } => core::RpcError::new(code, message, data),
        }
    }
}

/// An RPC this peer declares, as listed in the schema it stores.
#[derive(Debug, Clone, uniffi::Record)]
pub struct RpcMethod {
    pub name: String,
    pub description: String,
    /// JSON Schema of the payload, a JSON object of the arguments.
    pub params_json: String,
    pub timeout_ms: u64,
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
    fn on_observation(&self, observation: Observation);
    fn on_observation_dropped(&self, dropped: ObservationDrop);
    /// Only for tracks asked for with `Portal::watch_video`.
    fn on_video_frame(&self, track_name: String, frame: VideoFrame);
    fn on_operator_joined(&self, identity: String);
    /// The active operator is not cleared when it leaves.
    fn on_operator_left(&self, identity: String);
    fn on_active_operator_changed(&self, identity: Option<String>);
    /// First sync with the robot's clock, and after each resync.
    fn on_time_synced(&self);
    /// Every keypoint in the room, this peer's own included.
    fn on_keypoint(&self, keypoint: Keypoint);
    fn on_telemetry(&self, telemetry: Telemetry);
    /// Operator or observer: the robot's schema arrived or changed, or the
    /// robot left (`None`).
    fn on_robot_changed(&self, robot: Option<RobotInfo>);
}

/// The parsed schema as one JSON document, defaults filled in.
#[uniffi::export]
pub fn schema_to_json(yaml: String) -> PortalResult<String> {
    let schema = core::RobotSchema::parse(&yaml).map_err(core::PortalError::from)?;
    Ok(schema.to_json().to_string())
}

/// Every RPC of a schema as a JSON list of tool definitions: `name`,
/// `description`, `parameters` (JSON Schema).
#[uniffi::export]
pub fn schema_rpc_tools(yaml: String) -> PortalResult<String> {
    let schema = core::RobotSchema::parse(&yaml).map_err(core::PortalError::from)?;
    Ok(schema.rpc_tools().to_string())
}

/// An operator's or observer's schema as one JSON document: `meta`, and the
/// `rpcs` it declared in code. Fails on a robot's schema.
#[uniffi::export]
pub fn participant_schema_to_json(yaml: String) -> PortalResult<String> {
    let schema = core::ParticipantSchema::parse(&yaml).map_err(core::PortalError::from)?;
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

/// The name a schema is stored under: `portal/` and a hash of the text.
#[uniffi::export]
pub fn schema_name(yaml: String) -> String {
    core::wire::schema_name(&yaml)
}

enum Inner {
    Robot(core::Robot),
    Operator(core::Operator),
    Observer(core::Observer),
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
}

/// One participant of a Portal session, of any role.
#[derive(uniffi::Object)]
pub struct Portal {
    inner: Inner,
    callbacks: Arc<dyn PortalCallbacks>,
}

#[uniffi::export(async_runtime = "tokio")]
impl Portal {
    /// `schema_yaml` describes this peer. A robot must pass it. An operator or
    /// observer may pass one holding `meta`. RPCs are declared with `register_rpc`.
    ///
    /// `robot_schema_yaml` is for an operator or observer: the robot it
    /// expects. A robot whose schema differs on the wire is then rejected.
    #[uniffi::constructor]
    pub fn new(
        role: Role,
        schema_yaml: Option<String>,
        robot_schema_yaml: Option<String>,
        options: Options,
        callbacks: Arc<dyn PortalCallbacks>,
    ) -> PortalResult<Arc<Self>> {
        let options: core::Options = options.into();
        let inner = match role {
            Role::Robot => {
                let yaml = schema_yaml
                    .ok_or_else(|| PortalError::Schema("a robot needs a schema".to_string()))?;
                Inner::Robot(core::Robot::new(yaml, options)?)
            }
            Role::Operator => Inner::Operator(core::Operator::with_schemas(
                core::Schemas { schema: schema_yaml, robot_schema: robot_schema_yaml },
                options,
            )?),
            Role::Observer => Inner::Observer(core::Observer::with_schemas(
                core::Schemas { schema: schema_yaml, robot_schema: robot_schema_yaml },
                options,
            )?),
        };

        let peer = inner.peer();
        let cb = callbacks.clone();
        peer.on_telemetry(move |telemetry| cb.on_telemetry(telemetry.into()));
        let cb = callbacks.clone();
        peer.on_keypoint(move |keypoint| cb.on_keypoint(keypoint.into()));
        let cb = callbacks.clone();
        peer.on_time_synced(move || cb.on_time_synced());
        let cb = callbacks.clone();
        peer.on_operator_joined(move |id| cb.on_operator_joined(id.to_string()));
        let cb = callbacks.clone();
        peer.on_operator_left(move |id| cb.on_operator_left(id.to_string()));
        let cb = callbacks.clone();
        peer.on_active_operator_changed(move |id| {
            cb.on_active_operator_changed(id.map(str::to_string))
        });

        let cb = callbacks.clone();
        let on_action = move |action: &core::Action| cb.on_action(action.into());
        match &inner {
            Inner::Robot(robot) => robot.on_action(on_action),
            Inner::Operator(_) | Inner::Observer(_) => {
                let remote = inner.remote()?;
                remote.on_action(on_action);
                let cb = callbacks.clone();
                remote
                    .on_observation(None, move |observation| cb.on_observation(observation.into()));
                let cb = callbacks.clone();
                remote.on_observation_dropped(move |drop| {
                    cb.on_observation_dropped(ObservationDrop {
                        view: drop.view.clone(),
                        timestamp_us: drop.timestamp_us,
                        stream: drop.stream.clone(),
                    })
                });
                let cb = callbacks.clone();
                remote.on_state(move |state| cb.on_state(state.into()));
                let cb = callbacks.clone();
                remote.on_robot_changed(move |robot| cb.on_robot_changed(robot.map(Into::into)));
            }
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

    pub fn send_state(
        &self,
        values: HashMap<String, Value>,
        group: Option<String>,
        timestamp_us: Option<u64>,
    ) -> PortalResult<()> {
        let values = core_values(values);
        Ok(self.inner.robot()?.send_state(&values, group.as_deref(), timestamp_us)?)
    }

    pub fn send_video_frame(
        &self,
        track_name: String,
        rgb_data: Vec<u8>,
        width: u32,
        height: u32,
        timestamp_us: Option<u64>,
    ) -> PortalResult<()> {
        let robot = self.inner.robot()?;
        Ok(robot.send_video_frame(&track_name, &rgb_data, width, height, timestamp_us)?)
    }

    /// The newest action of each group. On the robot, a group older than
    /// its `max_age` is left out.
    pub fn get_actions(&self) -> HashMap<String, Action> {
        let actions = match &self.inner {
            Inner::Robot(robot) => robot.get_action(),
            Inner::Operator(operator) => operator.get_actions(),
            Inner::Observer(observer) => observer.get_actions(),
        };
        actions.iter().map(|(group, action)| (group.clone(), action.into())).collect()
    }

    pub fn send_action(
        &self,
        values: HashMap<String, Value>,
        group: Option<String>,
        timestamp_us: Option<u64>,
        in_reply_to_ts_us: Option<u64>,
    ) -> PortalResult<()> {
        let values = core_values(values);
        let Inner::Operator(operator) = &self.inner else {
            return Err(wrong_role(self.inner.peer().role()));
        };
        Ok(operator.send_action(&values, group.as_deref(), timestamp_us, in_reply_to_ts_us)?)
    }

    /// Wait for the robot, its schema, and the first sync with its clock.
    pub async fn find_robot(&self, timeout_ms: u64) -> PortalResult<RobotInfo> {
        let timeout = Duration::from_millis(timeout_ms);
        Ok((&self.inner.remote()?.find_robot_participant(timeout).await?).into())
    }

    /// The robot, if it is in the room and its schema has arrived.
    pub fn get_robot_participant(&self) -> Option<RobotInfo> {
        self.inner.remote().ok()?.get_robot_participant().as_ref().map(Into::into)
    }

    pub fn get_views(&self) -> Vec<View> {
        let views = self.inner.remote().map(|remote| remote.get_views()).unwrap_or_default();
        views.into_iter().map(Into::into).collect()
    }

    pub fn add_view(&self, view: View) -> PortalResult<()> {
        let view =
            core::View { name: view.name, rate: view.rate, include: view.include, tick: view.tick };
        Ok(self.inner.remote()?.add_view(view)?)
    }

    pub fn remove_view(&self, name: String) -> PortalResult<()> {
        Ok(self.inner.remote()?.remove_view(&name)?)
    }

    /// The latest observation of a view, or of the first view with `None`.
    pub fn get_observation(&self, view: Option<String>) -> PortalResult<Option<Observation>> {
        let observation = self.inner.remote()?.get_observation(view.as_deref());
        Ok(observation.as_ref().map(Into::into))
    }

    /// Receive every state group on `on_state`, not only those a view reads.
    pub fn set_raw_state(&self, raw_state: bool) -> PortalResult<()> {
        self.inner.remote()?.set_raw_state(raw_state);
        Ok(())
    }

    pub fn get_state(&self, group: String) -> PortalResult<Option<State>> {
        Ok(self.inner.remote()?.get_state(&group).as_ref().map(Into::into))
    }

    /// Deliver a camera's frames on `on_video_frame`.
    pub fn watch_video(&self, track_name: String) -> PortalResult<()> {
        let (cb, name) = (self.callbacks.clone(), track_name.clone());
        self.inner.remote()?.on_video_frame(&track_name, move |frame| {
            cb.on_video_frame(name.clone(), frame.into())
        });
        Ok(())
    }

    pub fn get_video_frame(&self, track_name: String) -> PortalResult<Option<VideoFrame>> {
        Ok(self.inner.remote()?.get_video_frame(&track_name).as_ref().map(Into::into))
    }

    /// This peer's own schema, with the RPCs declared so far. `None` for an operator or
    /// observer with neither a schema nor RPCs.
    pub fn get_own_schema(&self) -> Option<OwnSchema> {
        match &self.inner {
            Inner::Robot(robot) => Some(OwnSchema {
                yaml: robot.get_raw_schema().to_string(),
                schema_json: robot.get_schema().to_json().to_string(),
            }),
            Inner::Operator(_) | Inner::Observer(_) => {
                let remote = self.inner.remote().ok()?;
                let (yaml, schema) = (remote.get_raw_schema()?, remote.get_schema()?);
                Some(OwnSchema {
                    yaml: yaml.to_string(),
                    schema_json: schema.to_json().to_string(),
                })
            }
        }
    }

    pub fn send_telemetry(
        &self,
        values: HashMap<String, Value>,
        timestamp_us: Option<u64>,
    ) -> PortalResult<()> {
        let values = core_values(values);
        Ok(self.inner.peer().send_telemetry(&values, timestamp_us)?)
    }

    pub fn get_telemetry(&self, sender: String) -> Option<Telemetry> {
        self.inner.peer().get_telemetry(&sender).as_ref().map(Into::into)
    }

    /// Returns the observers that were present.
    pub async fn send_keypoint(
        &self,
        kind: String,
        payload_json: String,
        timestamp_us: Option<u64>,
    ) -> PortalResult<Vec<String>> {
        let payload = match serde_json::from_str(&payload_json) {
            Ok(serde_json::Value::Object(map)) => map,
            Ok(_) => {
                return Err(PortalError::InvalidKeypoint("payload must be a JSON object".into()));
            }
            Err(e) => {
                return Err(PortalError::InvalidKeypoint(format!(
                    "payload is not valid JSON: {e}"
                )));
            }
        };
        Ok(self.inner.peer().send_keypoint(&kind, payload, timestamp_us).await?)
    }

    pub fn get_time_us(&self) -> u64 {
        self.inner.peer().get_time_us()
    }

    pub fn is_time_synced(&self) -> bool {
        self.inner.peer().is_time_synced()
    }

    pub async fn wait_time_synced(&self, timeout_ms: u64) -> PortalResult<()> {
        Ok(self.inner.peer().wait_time_synced(Duration::from_millis(timeout_ms)).await?)
    }

    pub fn get_metrics(&self) -> PortalMetrics {
        self.inner.peer().get_metrics().into()
    }

    pub fn reset_metrics(&self) {
        self.inner.peer().reset_metrics();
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

    /// The operators in the room, this peer excluded. One that announced a
    /// schema is listed once the schema has arrived.
    pub fn get_operator_participants(&self) -> Vec<ParticipantInfo> {
        self.inner.peer().get_operator_participants().iter().map(Into::into).collect()
    }

    pub fn get_observer_participants(&self) -> Vec<ParticipantInfo> {
        self.inner.peer().get_observer_participants().iter().map(Into::into).collect()
    }

    /// Wait for an operator to join and for its schema, if it announced one.
    pub async fn find_operator_participant(
        &self,
        identity: String,
        timeout_ms: u64,
    ) -> PortalResult<ParticipantInfo> {
        let timeout = Duration::from_millis(timeout_ms);
        Ok((&self.inner.peer().find_operator_participant(&identity, timeout).await?).into())
    }

    pub async fn find_observer_participant(
        &self,
        identity: String,
        timeout_ms: u64,
    ) -> PortalResult<ParticipantInfo> {
        let timeout = Duration::from_millis(timeout_ms);
        Ok((&self.inner.peer().find_observer_participant(&identity, timeout).await?).into())
    }

    /// Before the first `connect`: the RPC is added to the schema this peer stores.
    pub fn register_rpc(
        &self,
        method: RpcMethod,
        handler: Arc<dyn RpcHandler>,
    ) -> PortalResult<()> {
        let RpcMethod { name, description, params_json, timeout_ms } = method;
        let params = serde_json::from_str(&params_json).map_err(|e| {
            PortalError::InvalidRpc(format!("RPC `{name}`: `params` is not JSON: {e}"))
        })?;
        let handler: core::RpcHandler = Arc::new(move |data: core::RpcInvocationData| {
            let handler = handler.clone();
            Box::pin(async move { handler.handle(data.into()).await.map_err(Into::into) })
        });
        let timeout = Duration::from_millis(timeout_ms);
        let method = core::RpcMethod { name, description, params, timeout, handler };
        Ok(self.inner.peer().register_rpc(method)?)
    }

    pub async fn perform_rpc(
        &self,
        destination: Option<String>,
        method: String,
        payload: String,
        response_timeout_ms: Option<u64>,
    ) -> PortalResult<String> {
        let timeout = response_timeout_ms.map(Duration::from_millis);
        let peer = self.inner.peer();
        Ok(peer.perform_rpc(destination.as_deref(), &method, payload, timeout).await?)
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
    fn truncated_frame_bytes_are_rejected() {
        let mut buf = Vec::new();
        <Vec<u8> as Lower<UniFfiTag>>::write(vec![1, 2, 3, 4], &mut buf);
        buf.pop();
        assert!(<FrameBytes as Lift<UniFfiTag>>::try_read(&mut buf.as_slice()).is_err());
    }
}
