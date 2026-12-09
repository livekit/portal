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

use livekit_portal_core::error::PortalError;
use livekit_portal_core::metrics::PortalMetrics;
use livekit_portal_core::rpc::RpcError;
use livekit_portal_core::types::{GroupSample, Source, TimeSyncSource, TypedValue};
use livekit_portal_core::{
    Action, Event, Keypoint, OpId, Output, ParticipantInfo, RobotInfo, Rpc, Values, View,
};
use serde::{Deserialize, Serialize, Serializer};
use serde_bytes::ByteBuf;
use serde_json::json;
use wasm_bindgen::prelude::*;

use crate::frame::WebFrame;

pub fn to_value<T: Serialize + ?Sized>(value: &T) -> Result<JsValue, JsValue> {
    // Maps become objects and `None` becomes `null`. Not `json_compatible()`,
    // which would turn byte buffers into number arrays instead of `Uint8Array`.
    let serializer = serde_wasm_bindgen::Serializer::new()
        .serialize_maps_as_objects(true)
        .serialize_missing_as_null(true);
    value.serialize(&serializer).map_err(|e| JsError::new(&e.to_string()).into())
}

pub fn from_value<T: for<'de> Deserialize<'de>>(value: JsValue) -> Result<T, JsValue> {
    serde_wasm_bindgen::from_value(value).map_err(|e| JsError::new(&e.to_string()).into())
}

/// `boolean` for `bool` fields, `number` otherwise.
#[derive(Serialize, Deserialize)]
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

/// The core casts `F64` to any numeric field, and to a `bool` field as 0 or 1.
impl From<Value> for TypedValue {
    fn from(v: Value) -> Self {
        match v {
            Value::Bool(b) => TypedValue::Bool(b),
            Value::Num(n) => TypedValue::F64(n),
        }
    }
}

pub type InValues = HashMap<String, Value>;

pub fn typed(values: InValues) -> Values {
    values.into_iter().map(|(k, v)| (k, v.into())).collect()
}

/// In the schema's field order.
fn ser_values<S: Serializer>(values: &Values, s: S) -> Result<S::Ok, S::Error> {
    s.collect_map(values.iter().map(|(k, v)| (k, Value::from(*v))))
}

#[derive(Serialize, Deserialize)]
pub struct RpcResult {
    pub ok: Option<String>,
    pub error: Option<JsRpcError>,
}

/// `kind` is the `PortalError` a failed call is: `NoRobot` for a `set_active_operator` that
/// found no robot to ask, `Rpc` otherwise. The driver leaves it out of what it hands in.
#[derive(Serialize, Deserialize)]
pub struct JsRpcError {
    pub code: u32,
    pub message: String,
    pub data: Option<String>,
    #[serde(default, skip_deserializing)]
    pub kind: &'static str,
}

impl From<Result<String, RpcError>> for RpcResult {
    fn from(result: Result<String, RpcError>) -> Self {
        let e = match result {
            Ok(ok) => return Self { ok: Some(ok), error: None },
            Err(e) => e,
        };
        let kind = kind(&PortalError::from(e.clone()));
        let RpcError { code, message, data } = e;
        Self { ok: None, error: Some(JsRpcError { code, message, data, kind }) }
    }
}

/// A JS `Error` named `PortalError`, with `kind` the name of the core's variant; an `Rpc` one
/// also has the `code` and `data` the call was answered with.
pub fn portal_error(e: PortalError) -> JsValue {
    let error = js_sys::Error::new(&e.to_string());
    error.set_name("PortalError");
    let set = |key: &str, value: JsValue| {
        // Never fails: `error` is a plain object.
        let _ = js_sys::Reflect::set(&error, &key.into(), &value);
    };
    set("kind", kind(&e).into());
    if let PortalError::Rpc(rpc) = &e {
        set("code", rpc.code.into());
        set("data", rpc.data.clone().into());
    }
    error.into()
}

fn kind(e: &PortalError) -> &'static str {
    use PortalError as E;
    match e {
        E::Room(_) => "Room",
        E::AlreadyConnected => "AlreadyConnected",
        E::NotConnected => "NotConnected",
        E::NoRobot => "NoRobot",
        E::NoPeer => "NoPeer",
        E::NoParticipant(_) => "NoParticipant",
        E::AmbiguousPeer => "AmbiguousPeer",
        E::Schema(_) => "Schema",
        E::SchemaFile { .. } => "SchemaFile",
        E::NoTelemetrySchema => "NoTelemetrySchema",
        E::UnknownGroup { .. } => "UnknownGroup",
        E::UnknownField { .. } => "UnknownField",
        E::MissingFields { .. } => "MissingFields",
        E::UnknownView { .. } => "UnknownView",
        E::InvalidView(_) => "InvalidView",
        E::UnknownVideo { .. } => "UnknownVideo",
        E::WrongFrameSize { .. } => "WrongFrameSize",
        E::InvalidFrameDimensions { .. } => "InvalidFrameDimensions",
        E::WrongRole(_) => "WrongRole",
        E::DtypeMismatch { .. } => "DtypeMismatch",
        E::InvalidKeypoint(_) => "InvalidKeypoint",
        E::RpcAfterConnect => "RpcAfterConnect",
        E::InvalidRpc(_) => "InvalidRpc",
        E::Rpc(_) => "Rpc",
        E::TimeSyncTimeout(_) => "TimeSyncTimeout",
    }
}

impl From<RpcResult> for Result<String, RpcError> {
    fn from(result: RpcResult) -> Self {
        match result.error {
            Some(JsRpcError { code, message, data, .. }) => Err(RpcError { code, message, data }),
            None => Ok(result.ok.unwrap_or_default()),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum JsOutput {
    DefineSchema { name: String, yaml: Arc<str> },
    FetchSchema { id: u64, peer: String, name: String },
    OpenTrack { track: String, schema: String },
    CloseTrack { track: String },
    PushFrame { track: String, timestamp_us: u64, payload: ByteBuf },
    Subscribe { peer: String, track: String },
    Unsubscribe { peer: String, track: String },
    SendPacket { topic: &'static str, payload: ByteBuf, reliable: bool, to: Option<String> },
    SetAttributes { id: Option<u64>, attributes: HashMap<String, String> },
    Rpc { id: u64, to: String, method: String, payload: String, timeout_ms: Option<u32> },
    RpcReply { id: u64, result: RpcResult },
    Event { event: JsEvent },
    ScheduleWake { at_us: Option<u64> },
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
                id: Some(id.0),
                attributes: presence.active_operator_attributes(),
            },
            Output::Rpc { id, to, method, payload, timeout } => {
                let timeout_ms = timeout.map(|t| u32::try_from(t.as_millis()).unwrap_or(u32::MAX));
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

pub fn outputs(out: Vec<Output<WebFrame>>) -> Result<JsValue, JsValue> {
    let out: Vec<JsOutput> = out.into_iter().map(JsOutput::from).collect();
    to_value(&out)
}

#[derive(Serialize)]
struct Call {
    id: u64,
    outputs: Vec<JsOutput>,
}

pub fn call(id: OpId, out: Vec<Output<WebFrame>>) -> Result<JsValue, JsValue> {
    to_value(&Call { id: id.0, outputs: out.into_iter().map(JsOutput::from).collect() })
}

/// Adjacently tagged, so the driver hands `data` on without copying it.
#[derive(Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum JsEvent {
    Action(#[serde(serialize_with = "ser_action")] Arc<Action>),
    State {
        group: String,
        #[serde(serialize_with = "ser_values")]
        values: Values,
        timestamp_us: u64,
    },
    Telemetry {
        #[serde(serialize_with = "ser_values")]
        values: Values,
        timestamp_us: u64,
        sender: String,
    },
    VideoFrame {
        track: String,
        #[serde(serialize_with = "ser_frame")]
        frame: WebFrame,
    },
    Observation {
        view: Arc<str>,
        timestamp_us: u64,
        #[serde(serialize_with = "ser_groups")]
        groups: HashMap<Arc<str>, GroupSample>,
        #[serde(serialize_with = "ser_frames")]
        frames: HashMap<Arc<str>, WebFrame>,
    },
    Keypoint {
        #[serde(rename = "type")]
        kind: String,
        payload: serde_json::Map<String, serde_json::Value>,
        timestamp_us: u64,
        sender: String,
    },
    TimeSynced,
    ActiveOperatorChanged(Option<String>),
    RobotChanged(Option<JsPeer>),
    ParticipantsChanged(Vec<JsPeer>),
    RpcResult {
        id: u64,
        result: RpcResult,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsAction<'a> {
    group: &'a str,
    #[serde(serialize_with = "ser_values")]
    values: &'a Values,
    timestamp_us: u64,
    in_reply_to_ts_us: Option<u64>,
    sender: &'a str,
    active: bool,
}

impl<'a> From<&'a Action> for JsAction<'a> {
    fn from(a: &'a Action) -> Self {
        let Action { group, values, timestamp_us, in_reply_to_ts_us, sender, active } = a;
        let (timestamp_us, in_reply_to_ts_us, active) =
            (*timestamp_us, *in_reply_to_ts_us, *active);
        Self { group, values, timestamp_us, in_reply_to_ts_us, sender, active }
    }
}

fn ser_action<S: Serializer>(action: &Arc<Action>, s: S) -> Result<S::Ok, S::Error> {
    JsAction::from(&**action).serialize(s)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsGroupSample<'a> {
    #[serde(serialize_with = "ser_values")]
    values: &'a Values,
    timestamp_us: u64,
    source: &'static str,
}

fn ser_groups<S: Serializer>(
    groups: &HashMap<Arc<str>, GroupSample>,
    s: S,
) -> Result<S::Ok, S::Error> {
    s.collect_map(groups.iter().map(|(name, g)| {
        let sample = JsGroupSample {
            values: &g.values,
            timestamp_us: g.timestamp_us,
            source: source_name(g.source),
        };
        (name, sample)
    }))
}

/// A `handle` to a browser `VideoFrame` the driver holds, or rendered RGB24 `data`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsFrame<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    handle: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<&'a serde_bytes::Bytes>,
    width: u32,
    height: u32,
    timestamp_us: u64,
    source: &'static str,
}

impl<'a> From<&'a WebFrame> for JsFrame<'a> {
    fn from(frame: &'a WebFrame) -> Self {
        match frame {
            WebFrame::Pixels(f) => Self {
                handle: None,
                data: Some(serde_bytes::Bytes::new(f.pixels.rgb())),
                width: f.width,
                height: f.height,
                timestamp_us: f.timestamp_us,
                source: source_name(f.source),
            },
            WebFrame::Handle(h) => Self {
                handle: Some(h.frame.id),
                data: None,
                width: h.frame.width,
                height: h.frame.height,
                timestamp_us: h.frame.timestamp_us,
                source: source_name(h.source),
            },
        }
    }
}

fn ser_frame<S: Serializer>(frame: &WebFrame, s: S) -> Result<S::Ok, S::Error> {
    JsFrame::from(frame).serialize(s)
}

fn ser_frames<S: Serializer>(
    frames: &HashMap<Arc<str>, WebFrame>,
    s: S,
) -> Result<S::Ok, S::Error> {
    s.collect_map(frames.iter().map(|(name, f)| (name, JsFrame::from(f))))
}

fn source_name(source: Source) -> &'static str {
    match source {
        Source::Live => "live",
        Source::Held => "held",
        Source::Omitted => "omitted",
    }
}

/// The robot, or an operator or observer with its `role`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsPeer {
    identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    yaml: Arc<str>,
    schema: serde_json::Value,
    /// Its RPCs as `{name, description, parameters}` tool definitions.
    rpc_tools: serde_json::Value,
}

impl From<&RobotInfo> for JsPeer {
    fn from(r: &RobotInfo) -> Self {
        Self {
            identity: r.identity.clone(),
            role: None,
            yaml: r.yaml.clone(),
            schema: schema(r.schema.to_json(), &r.schema.rpcs),
            rpc_tools: r.schema.rpc_tools(),
        }
    }
}

impl From<&ParticipantInfo> for JsPeer {
    fn from(p: &ParticipantInfo) -> Self {
        Self {
            identity: p.identity.clone(),
            role: Some(p.role.name()),
            yaml: p.yaml.clone(),
            schema: schema(p.schema.to_json(), &p.schema.rpcs),
            rpc_tools: p.schema.rpc_tools(),
        }
    }
}

pub fn participants(list: &[Arc<ParticipantInfo>]) -> Vec<JsPeer> {
    list.iter().map(|p| JsPeer::from(p.as_ref())).collect()
}

/// An RPC as JS reads it: `timeoutMs` in place of the schema's `timeout` in seconds.
pub fn rpc(rpc: &Rpc) -> serde_json::Value {
    let mut json = rpc.to_json();
    if let Some(fields) = json.as_object_mut() {
        fields.remove("timeout");
        let ms = u64::try_from(rpc.timeout.as_millis()).unwrap_or(u64::MAX);
        fields.insert("timeoutMs".into(), ms.into());
    }
    json
}

/// A schema as JS reads it: its RPCs as `rpc` writes them.
pub fn schema(mut json: serde_json::Value, rpcs: &[Rpc]) -> serde_json::Value {
    if let Some(fields) = json.as_object_mut() {
        fields.insert("rpcs".into(), rpcs.iter().map(rpc).collect());
    }
    json
}

pub fn view(v: &View) -> serde_json::Value {
    json!({ "name": v.name, "rate": v.rate, "include": v.include, "tick": v.tick })
}

impl From<Event<WebFrame>> for JsEvent {
    fn from(event: Event<WebFrame>) -> Self {
        match event {
            Event::Action(a) => JsEvent::Action(a),
            Event::State(s) => {
                JsEvent::State { group: s.group, values: s.values, timestamp_us: s.timestamp_us }
            }
            Event::Telemetry(t) => JsEvent::Telemetry {
                values: t.values,
                timestamp_us: t.timestamp_us,
                sender: t.sender,
            },
            Event::VideoFrame { video, frame } => JsEvent::VideoFrame { track: video, frame },
            Event::Observation(o) => JsEvent::Observation {
                view: o.view,
                timestamp_us: o.timestamp_us,
                groups: o.groups,
                frames: o.frames,
            },
            Event::Keypoint(Keypoint { kind, payload, timestamp_us, sender }) => {
                JsEvent::Keypoint { kind, payload, timestamp_us, sender }
            }
            Event::TimeSynced => JsEvent::TimeSynced,
            Event::ActiveOperatorChanged(identity) => JsEvent::ActiveOperatorChanged(identity),
            Event::RobotChanged(robot) => JsEvent::RobotChanged(robot.as_deref().map(JsPeer::from)),
            Event::ParticipantsChanged(list) => JsEvent::ParticipantsChanged(participants(&list)),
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
            "framesEvicted": sync.frames_evicted,
            "streamsRestarted": sync.streams_restarted,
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
        let err: Result<String, RpcError> = Err(RpcError::new(1401, "nope"));
        let back: Result<String, RpcError> = RpcResult::from(err).into();
        assert_eq!(back.unwrap_err().code, 1401);
        let back: Result<String, RpcError> = RpcResult::from(Ok("x".to_string())).into();
        assert_eq!(back.unwrap(), "x");
    }
}
