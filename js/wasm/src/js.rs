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

//! The plain JS shapes that cross the boundary. Inputs and outputs are tagged
//! objects (`type`), events too (`kind`); the TS driver switches on them.

use std::collections::HashMap;
use std::sync::Arc;

use livekit_portal_core::metrics::PortalMetrics;
use livekit_portal_core::rpc::RpcError;
use livekit_portal_core::types::{GroupSample, Source, TimeSyncSource, TypedValue};
use livekit_portal_core::{Event, OpId, Output, ParticipantInfo, RobotInfo, View};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use serde_json::json;
use wasm_bindgen::prelude::*;

use crate::frame::WebFrame;

pub fn to_value<T: Serialize + ?Sized>(value: &T) -> Result<JsValue, JsError> {
    // Maps become objects and `None` becomes `null`. Not `json_compatible()`,
    // which would turn byte buffers into number arrays instead of `Uint8Array`.
    let serializer = serde_wasm_bindgen::Serializer::new()
        .serialize_maps_as_objects(true)
        .serialize_missing_as_null(true);
    value.serialize(&serializer).map_err(|e| JsError::new(&e.to_string()))
}

pub fn from_value<T: for<'de> Deserialize<'de>>(value: JsValue) -> Result<T, JsError> {
    serde_wasm_bindgen::from_value(value).map_err(|e| JsError::new(&e.to_string()))
}

/// A field value as JS spells it: `boolean` for `bool` fields, `number` otherwise.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Bool(bool),
    Num(f64),
}

impl From<TypedValue> for Value {
    fn from(v: TypedValue) -> Self {
        match v {
            TypedValue::Bool(b) => Value::Bool(b),
            other => Value::Num(other.as_f64()),
        }
    }
}

/// A number goes in as `F64`, which the core casts to any numeric field and
/// to a `bool` field as 0 or 1.
impl From<Value> for TypedValue {
    fn from(v: Value) -> Self {
        match v {
            Value::Bool(b) => TypedValue::Bool(b),
            Value::Num(n) => TypedValue::F64(n),
        }
    }
}

/// Values as JS passes them in.
pub type InValues = HashMap<String, Value>;

pub fn typed(values: InValues) -> livekit_portal_core::Values {
    values.into_iter().map(|(k, v)| (k, v.into())).collect()
}

/// Values as the core built them, kept in its order (the schema's).
pub struct Values(Vec<(String, Value)>);

impl Serialize for Values {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(k, v)| (k, v)))
    }
}

fn values(typed: impl IntoIterator<Item = (String, TypedValue)>) -> Values {
    Values(typed.into_iter().map(|(k, v)| (k, v.into())).collect())
}

#[derive(Serialize, Deserialize)]
pub struct RpcResult {
    pub ok: Option<String>,
    pub error: Option<JsRpcError>,
}

#[derive(Serialize, Deserialize)]
pub struct JsRpcError {
    pub code: u32,
    pub message: String,
    pub data: Option<String>,
}

impl From<Result<String, RpcError>> for RpcResult {
    fn from(result: Result<String, RpcError>) -> Self {
        match result {
            Ok(ok) => Self { ok: Some(ok), error: None },
            Err(e) => Self {
                ok: None,
                error: Some(JsRpcError { code: e.code, message: e.message, data: e.data }),
            },
        }
    }
}

impl From<RpcResult> for Result<String, RpcError> {
    fn from(result: RpcResult) -> Self {
        match result.error {
            Some(e) => Err(RpcError::new(e.code, e.message, e.data)),
            None => Ok(result.ok.unwrap_or_default()),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum JsOutput {
    DefineSchema {
        name: String,
        yaml: Arc<str>,
    },
    FetchSchema {
        id: u64,
        peer: String,
        name: String,
    },
    OpenTrack {
        track: String,
        schema: String,
    },
    CloseTrack {
        track: String,
    },
    PushFrame {
        track: String,
        timestamp_us: u64,
        payload: ByteBuf,
    },
    Subscribe {
        peer: String,
        track: String,
    },
    Unsubscribe {
        peer: String,
        track: String,
    },
    /// A LiveKit data packet on `topic`.
    SendPacket {
        topic: &'static str,
        payload: ByteBuf,
        reliable: bool,
        to: Option<String>,
    },
    /// The LiveKit attributes for `Output::SetPresence`.
    SetAttributes {
        id: Option<u64>,
        attributes: HashMap<String, String>,
    },
    Rpc {
        id: u64,
        to: String,
        method: String,
        payload: String,
        timeout_ms: Option<u32>,
    },
    RpcReply {
        id: u64,
        result: RpcResult,
    },
    Event {
        event: JsEvent,
    },
    ScheduleWake {
        at_us: Option<u64>,
    },
}

impl From<Output<WebFrame>> for JsOutput {
    fn from(output: Output<WebFrame>) -> Self {
        match output {
            Output::DefineSchema { name, yaml } => JsOutput::DefineSchema { name, yaml },
            Output::FetchSchema { id, peer, name } => {
                JsOutput::FetchSchema { id: id.0, peer, name }
            }
            Output::OpenTrack { track, schema } => JsOutput::OpenTrack { track, schema },
            Output::CloseTrack { track } => JsOutput::CloseTrack { track },
            Output::PushFrame { track, timestamp_us, payload } => {
                JsOutput::PushFrame { track, timestamp_us, payload: ByteBuf::from(payload) }
            }
            Output::Subscribe { peer, track } => JsOutput::Subscribe { peer, track },
            Output::Unsubscribe { peer, track } => JsOutput::Unsubscribe { peer, track },
            Output::SendPacket { kind, payload, reliable, to } => JsOutput::SendPacket {
                topic: kind.topic(),
                payload: ByteBuf::from(payload),
                reliable,
                to,
            },
            Output::SetPresence { id, presence } => JsOutput::SetAttributes {
                id: id.map(|id| id.0),
                attributes: presence.active_operator_attributes(),
            },
            Output::Rpc { id, to, method, payload, timeout_ms } => {
                JsOutput::Rpc { id: id.0, to, method, payload, timeout_ms }
            }
            Output::RpcReply { id, result } => {
                JsOutput::RpcReply { id: id.0, result: result.into() }
            }
            Output::Emit(event) => JsOutput::Event { event: event.into() },
            Output::ScheduleWake { at_us } => JsOutput::ScheduleWake { at_us },
        }
    }
}

pub fn outputs(out: Vec<Output<WebFrame>>) -> Result<JsValue, JsError> {
    let out: Vec<JsOutput> = out.into_iter().map(JsOutput::from).collect();
    to_value(&out)
}

/// What a call that the core answers later returns: its id, and the outputs.
#[derive(Serialize)]
struct Call {
    id: u64,
    outputs: Vec<JsOutput>,
}

pub fn call(id: OpId, out: Vec<Output<WebFrame>>) -> Result<JsValue, JsError> {
    to_value(&Call { id: id.0, outputs: out.into_iter().map(JsOutput::from).collect() })
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum JsEvent {
    Action(JsAction),
    State {
        group: String,
        values: Values,
        timestamp_us: u64,
    },
    Telemetry {
        values: Values,
        timestamp_us: u64,
        sender: String,
    },
    VideoFrame {
        track: String,
        frame: JsFrame,
    },
    Observation {
        view: String,
        timestamp_us: u64,
        groups: HashMap<String, JsGroupSample>,
        frames: HashMap<String, JsFrame>,
    },
    ObservationDropped {
        view: String,
        timestamp_us: u64,
        stream: String,
    },
    Keypoint {
        #[serde(rename = "type")]
        kind: String,
        payload: serde_json::Map<String, serde_json::Value>,
        timestamp_us: u64,
        sender: String,
    },
    TimeSynced,
    OperatorJoined {
        identity: String,
    },
    OperatorLeft {
        identity: String,
    },
    ActiveOperatorChanged {
        identity: Option<String>,
    },
    RobotChanged {
        robot: Option<JsRobot>,
    },
    RobotRejected {
        identity: String,
        reason: String,
    },
    ParticipantChanged {
        identity: String,
        participant: Option<JsParticipant>,
    },
    RpcResult {
        id: u64,
        result: RpcResult,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsAction {
    group: String,
    values: Values,
    timestamp_us: u64,
    in_reply_to_ts_us: Option<u64>,
    sender: String,
    active: bool,
}

impl From<livekit_portal_core::Action> for JsAction {
    fn from(a: livekit_portal_core::Action) -> Self {
        Self {
            group: a.group,
            values: values(a.values),
            timestamp_us: a.timestamp_us,
            in_reply_to_ts_us: a.in_reply_to_ts_us,
            sender: a.sender,
            active: a.active,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsGroupSample {
    values: Values,
    timestamp_us: u64,
    source: &'static str,
}

impl From<GroupSample> for JsGroupSample {
    fn from(g: GroupSample) -> Self {
        Self {
            values: values(g.values),
            timestamp_us: g.timestamp_us,
            source: source_name(g.source),
        }
    }
}

/// A frame as JS sees it: a `handle` to a browser `VideoFrame` the driver
/// holds, or rendered RGB24 `data`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsFrame {
    handle: Option<u32>,
    data: Option<ByteBuf>,
    width: u32,
    height: u32,
    timestamp_us: u64,
    source: &'static str,
}

impl From<WebFrame> for JsFrame {
    fn from(frame: WebFrame) -> Self {
        match frame {
            WebFrame::Pixels(f) => Self {
                handle: None,
                data: Some(ByteBuf::from(f.data.to_vec())),
                width: f.width,
                height: f.height,
                timestamp_us: f.timestamp_us,
                source: source_name(f.source),
            },
            WebFrame::Handle(h) => Self {
                handle: Some(h.id),
                data: None,
                width: h.width,
                height: h.height,
                timestamp_us: h.timestamp_us,
                source: source_name(h.source),
            },
        }
    }
}

fn source_name(source: Source) -> &'static str {
    match source {
        Source::Live => "live",
        Source::Held => "held",
        Source::Omitted => "omitted",
    }
}

/// `schema` is the parsed schema with its defaults filled in, spelled as in YAML.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsRobot {
    identity: String,
    schema_name: String,
    yaml: Arc<str>,
    schema: serde_json::Value,
}

impl From<&RobotInfo> for JsRobot {
    fn from(r: &RobotInfo) -> Self {
        Self {
            identity: r.identity.clone(),
            schema_name: r.schema_name.clone(),
            yaml: r.yaml.clone(),
            schema: r.schema.to_json(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsParticipant {
    identity: String,
    role: &'static str,
    schema_name: Option<String>,
    yaml: Option<Arc<str>>,
    schema: Option<serde_json::Value>,
}

impl From<&ParticipantInfo> for JsParticipant {
    fn from(p: &ParticipantInfo) -> Self {
        Self {
            identity: p.identity.clone(),
            role: p.role.name(),
            schema_name: p.schema_name.clone(),
            yaml: p.yaml.clone(),
            schema: p.schema.as_ref().map(|s| s.to_json()),
        }
    }
}

pub fn view(v: &View) -> serde_json::Value {
    json!({ "name": v.name, "rate": v.rate, "include": v.include, "tick": v.tick })
}

impl From<Event<WebFrame>> for JsEvent {
    fn from(event: Event<WebFrame>) -> Self {
        match event {
            Event::Action(a) => JsEvent::Action(a.into()),
            Event::State(s) => JsEvent::State {
                group: s.group,
                values: values(s.values),
                timestamp_us: s.timestamp_us,
            },
            Event::Telemetry(t) => JsEvent::Telemetry {
                values: values(t.values),
                timestamp_us: t.timestamp_us,
                sender: t.sender,
            },
            Event::VideoFrame { track, frame } => {
                JsEvent::VideoFrame { track, frame: frame.into() }
            }
            Event::Observation(o) => JsEvent::Observation {
                view: o.view,
                timestamp_us: o.timestamp_us,
                groups: o.groups.into_iter().map(|(k, g)| (k, g.into())).collect(),
                frames: o.frames.into_iter().map(|(k, f)| (k, f.into())).collect(),
            },
            Event::ObservationDropped { view, timestamp_us, stream } => {
                JsEvent::ObservationDropped { view, timestamp_us, stream }
            }
            Event::Keypoint(k) => JsEvent::Keypoint {
                kind: k.kind,
                payload: k.payload,
                timestamp_us: k.timestamp_us,
                sender: k.sender,
            },
            Event::TimeSynced => JsEvent::TimeSynced,
            Event::OperatorJoined(identity) => JsEvent::OperatorJoined { identity },
            Event::OperatorLeft(identity) => JsEvent::OperatorLeft { identity },
            Event::ActiveOperatorChanged(identity) => JsEvent::ActiveOperatorChanged { identity },
            Event::RobotChanged(robot) => {
                JsEvent::RobotChanged { robot: robot.as_deref().map(JsRobot::from) }
            }
            Event::RobotRejected { identity, reason } => {
                JsEvent::RobotRejected { identity, reason }
            }
            Event::ParticipantChanged { identity, info } => JsEvent::ParticipantChanged {
                identity,
                participant: info.as_deref().map(JsParticipant::from),
            },
            Event::RpcResult { id, result } => {
                JsEvent::RpcResult { id: id.0, result: result.into() }
            }
        }
    }
}

pub fn metrics(m: PortalMetrics) -> serde_json::Value {
    let PortalMetrics { sync, transport, rtt, time_sync, policy } = m;
    let source = match time_sync.source {
        TimeSyncSource::Portal => "portal",
        TimeSyncSource::System => "system",
    };
    json!({
        "sync": {
            "observationsEmitted": sync.observations_emitted,
            "heldObservationsEmitted": sync.held_observations_emitted,
            "observationsDropped": sync.observations_dropped,
            "framesOmitted": sync.frames_omitted,
            "sampleAgeUsP50": sync.sample_age_us_p50,
            "sampleAgeUsP95": sync.sample_age_us_p95,
        },
        "transport": {
            "framesSent": transport.frames_sent,
            "framesReceived": transport.frames_received,
            "statesSent": transport.states_sent,
            "statesReceived": transport.states_received,
            "actionsSent": transport.actions_sent,
            "actionsReceived": transport.actions_received,
            "actionsDroppedStale": transport.actions_dropped_stale,
            "telemetrySent": transport.telemetry_sent,
            "telemetryReceived": transport.telemetry_received,
            "frameJitterUs": transport.frame_jitter_us,
            "stateJitterUs": transport.state_jitter_us,
            "actionJitterUs": transport.action_jitter_us,
        },
        "rtt": {
            "rttUsLast": rtt.rtt_us_last,
            "rttUsMean": rtt.rtt_us_mean,
            "rttUsP95": rtt.rtt_us_p95,
            "pingsSent": rtt.pings_sent,
            "pongsReceived": rtt.pongs_received,
        },
        "timeSync": {
            "source": source,
            "synced": time_sync.synced,
            "offsetUs": time_sync.offset_us,
            "uncertaintyUs": time_sync.uncertainty_us,
            "measuredOffsetUs": time_sync.measured_offset_us,
            "resyncs": time_sync.resyncs,
            "samplesRejected": time_sync.samples_rejected,
        },
        "policy": {
            "e2eUsP50": policy.e2e_us_p50,
            "e2eUsP95": policy.e2e_us_p95,
            "correlatedReceived": policy.correlated_received,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_values_keep_their_type() {
        assert_eq!(TypedValue::from(Value::Bool(true)), TypedValue::Bool(true));
        assert_eq!(TypedValue::from(Value::Num(3.0)), TypedValue::F64(3.0));
        assert!(matches!(Value::from(TypedValue::U8(7)), Value::Num(n) if n == 7.0));
    }

    #[test]
    fn rpc_results_round_trip() {
        let err: Result<String, RpcError> = Err(RpcError::new(1401, "nope", None));
        let back: Result<String, RpcError> = RpcResult::from(err).into();
        assert_eq!(back.unwrap_err().code, 1401);
        let back: Result<String, RpcError> = RpcResult::from(Ok("x".to_string())).into();
        assert_eq!(back.unwrap(), "x");
    }
}
