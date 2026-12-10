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

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use livekit_portal_core::io::RPC_NOT_CONNECTED;
use livekit_portal_core::session::parse_role;
use livekit_portal_core::wire::Meta;
use livekit_portal_core::{
    ActionSubscription, Connect, DEFAULT_RPC_TIMEOUT, Input, OpId, Options, Packet, PerformRpc,
    PortalCore, PortalError, Presence, RemoteCore, RemoteInit, RobotCore, RobotInit, Role, Rpc,
    RpcId, RpcRequest, SET_ACTIVE_OPERATOR_RPC, SendAction, SendKeypoint, SendState, SendTelemetry,
    SetActiveOperator, Source, Step, TimeSyncSource, View,
};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use wasm_bindgen::prelude::*;

use crate::frame::{BrowserFrame, FrameHandle, Released, WebFrame};
use crate::js::{self, InValues, JsAction, RpcResult, outputs};

type Attributes = HashMap<String, String>;

#[wasm_bindgen]
pub struct Core {
    inner: PortalCore<WebFrame>,
    released: Released,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Init {
    role: String,
    /// The robot's yaml.
    schema: Option<String>,
    #[serde(default)]
    options: JsOptions,
}

// The E2EE key and clock skew are the driver's: the core does not read them.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JsOptions {
    time_sync_source: JsTimeSyncSource,
    action_subscription: JsActionSubscription,
    meta: Meta,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum JsTimeSyncSource {
    #[default]
    Portal,
    System,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum JsActionSubscription {
    #[default]
    None,
    Active,
    All,
}

impl From<JsOptions> for Options {
    fn from(o: JsOptions) -> Self {
        Options {
            time_sync_source: match o.time_sync_source {
                JsTimeSyncSource::Portal => TimeSyncSource::Portal,
                JsTimeSyncSource::System => TimeSyncSource::System,
            },
            action_subscription: match o.action_subscription {
                JsActionSubscription::None => ActionSubscription::None,
                JsActionSubscription::Active => ActionSubscription::Active,
                JsActionSubscription::All => ActionSubscription::All,
            },
            meta: o.meta,
            ..Options::default()
        }
    }
}

#[derive(Deserialize)]
struct Peer {
    identity: String,
    attributes: Attributes,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectInput {
    local_identity: String,
    local_attributes: Attributes,
    peers: Vec<Peer>,
    now_us: f64,
}

/// Presence comes as LiveKit attributes, a packet by its LiveKit topic.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum JsInput {
    PresenceChanged {
        peer: String,
        attributes: Attributes,
    },
    PeerLeft {
        peer: String,
    },
    TrackPublished {
        peer: String,
        track: String,
        schema: Option<String>,
    },
    TrackUnpublished {
        peer: String,
        track: String,
    },
    Frame {
        peer: String,
        track: String,
        timestamp_us: Option<f64>,
        payload: ByteBuf,
    },
    Packet {
        topic: String,
        from: String,
        payload: ByteBuf,
    },
    Schema {
        id: u64,
        peer: String,
        name: String,
        yaml: Option<String>,
        error: Option<String>,
    },
    /// A decoded frame the driver holds as `handle`.
    VideoFrame {
        peer: String,
        track: String,
        handle: u32,
        width: u32,
        height: u32,
        timestamp_us: f64,
    },
    /// A call to `set_active_operator`; a `method` field is ignored.
    RpcRequest {
        id: u64,
        from: String,
        payload: String,
    },
    RpcResponse {
        id: u64,
        result: RpcResult,
    },
    PresenceSet {
        id: u64,
        error: Option<String>,
    },
    /// `peers`: everyone in the room now. Without it, everyone counts as having left, and
    /// rejoins with the presences that follow.
    LinkRestored {
        #[serde(default)]
        peers: Vec<Peer>,
    },
    Wake,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendValuesInput {
    values: InValues,
    group: Option<String>,
    timestamp_us: Option<f64>,
    in_reply_to_ts_us: Option<f64>,
    now_us: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendKeypointInput {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    payload: serde_json::Map<String, serde_json::Value>,
    timestamp_us: Option<f64>,
    now_us: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetActiveOperatorInput {
    identity: Option<String>,
    now_us: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PerformRpcInput {
    to: Option<String>,
    method: String,
    payload: String,
    timeout_ms: Option<u32>,
    now_us: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcInput {
    name: String,
    description: String,
    params: serde_json::Value,
    timeout_ms: Option<f64>,
    #[serde(default)]
    hidden: bool,
}

#[derive(Serialize)]
struct OwnSchema {
    yaml: Arc<str>,
    schema: serde_json::Value,
}

fn us(t: f64) -> u64 {
    t as u64
}

fn err(e: impl std::fmt::Display) -> JsError {
    JsError::new(&e.to_string())
}

#[wasm_bindgen]
impl Core {
    #[wasm_bindgen(constructor)]
    pub fn new(init: JsValue) -> Result<Core, JsValue> {
        let Init { role: name, schema, options } = js::from_value(init)?;
        let role = parse_role(&name).ok_or_else(|| {
            err(format!("unknown role '{name}' (expected robot, operator or observer)"))
        })?;
        let options = options.into();
        let inner = match role {
            Role::Robot => {
                let yaml = schema.ok_or_else(|| err("a robot needs its schema"))?;
                PortalCore::Robot(
                    RobotCore::new(RobotInit { yaml, options }).map_err(js::portal_error)?,
                )
            }
            role => PortalCore::Remote(
                RemoteCore::new(RemoteInit { role, options }).map_err(js::portal_error)?,
            ),
        };
        Ok(Core { inner, released: Released::default() })
    }

    pub fn connect(&mut self, input: JsValue) -> Result<JsValue, JsValue> {
        let ConnectInput { local_identity, local_attributes, peers, now_us } =
            js::from_value(input)?;
        let peers =
            peers.into_iter().map(|p| (p.identity, Presence::from_attributes(&p.attributes)));
        let out = self
            .inner
            .connect(Connect {
                local_peer: local_identity,
                active_operator: Presence::from_attributes(&local_attributes).active_operator,
                peers: peers.collect(),
                now_us: us(now_us),
            })
            .map_err(js::portal_error)?;
        outputs(out)
    }

    pub fn disconnect(&mut self) -> Result<JsValue, JsValue> {
        outputs(self.inner.disconnect())
    }

    #[wasm_bindgen(js_name = connectAttributes)]
    pub fn connect_attributes(&self) -> Result<JsValue, JsValue> {
        js::to_value(&self.inner.local_presence().connect_attributes())
    }

    pub fn step(&mut self, input: JsValue, now_us: f64) -> Result<JsValue, JsValue> {
        let input: JsInput = js::from_value(input)?;
        let now_us = us(now_us);
        let step = |input| Step { input, now_us };
        let out = match input {
            JsInput::PresenceChanged { peer, attributes } => {
                let presence = Presence::from_attributes(&attributes);
                self.inner.handle(step(Input::PresenceChanged { peer: &peer, presence }))
            }
            JsInput::PeerLeft { peer } => self.inner.handle(step(Input::PeerLeft { peer: &peer })),
            JsInput::TrackPublished { peer, track, schema } => {
                self.inner.handle(step(Input::TrackPublished {
                    peer: &peer,
                    track: &track,
                    schema: schema.as_deref(),
                }))
            }
            JsInput::TrackUnpublished { peer, track } => {
                self.inner.handle(step(Input::TrackUnpublished { peer: &peer, track: &track }))
            }
            JsInput::Frame { peer, track, timestamp_us, payload } => {
                self.inner.handle(step(Input::Frame {
                    peer: &peer,
                    track: &track,
                    timestamp_us: timestamp_us.map(us),
                    payload: &payload,
                }))
            }
            JsInput::Packet { topic, from, payload } => {
                let Some(kind) = Packet::from_topic(&topic) else {
                    return outputs(Vec::new());
                };
                self.inner.handle(step(Input::Packet { kind, from: &from, payload: &payload }))
            }
            JsInput::Schema { id, peer, name, yaml, error } => {
                let result =
                    yaml.as_deref().ok_or_else(|| error.unwrap_or_else(|| "no schema".into()));
                self.inner.handle(step(Input::Schema {
                    id: OpId(id),
                    peer: &peer,
                    name: &name,
                    result,
                }))
            }
            JsInput::VideoFrame { peer, track, handle, width, height, timestamp_us } => {
                let timestamp_us = us(timestamp_us);
                self.inner.metrics_registry().track(&track).record_received(timestamp_us, now_us);
                let frame = BrowserFrame {
                    id: handle,
                    width,
                    height,
                    timestamp_us,
                    released: self.released.clone(),
                };
                let frame =
                    WebFrame::Handle(FrameHandle { frame: Rc::new(frame), source: Source::Live });
                self.inner.handle(step(Input::VideoFrame { peer: &peer, track: &track, frame }))
            }
            JsInput::RpcRequest { id, from, payload } => {
                let request = RpcRequest { id: RpcId(id), from: &from, payload: &payload };
                self.inner.handle(step(Input::RpcRequest(request)))
            }
            JsInput::RpcResponse { id, result } => {
                self.inner.handle(step(Input::RpcResponse { id: OpId(id), result: result.into() }))
            }
            JsInput::PresenceSet { id, error } => {
                let result = error.map_or(Ok(()), Err);
                self.inner.handle(step(Input::PresenceSet { id: OpId(id), result }))
            }
            JsInput::LinkRestored { peers } => {
                let peers = peers
                    .into_iter()
                    .map(|p| (p.identity, Presence::from_attributes(&p.attributes)))
                    .collect();
                self.inner.handle(step(Input::LinkRestored { peers }))
            }
            JsInput::Wake => self.inner.handle(step(Input::Wake)),
        };
        outputs(out)
    }

    #[wasm_bindgen(js_name = sendState)]
    pub fn send_state(&mut self, input: JsValue) -> Result<JsValue, JsValue> {
        let SendValuesInput { values, group, timestamp_us, now_us, .. } = js::from_value(input)?;
        let values = js::typed(values);
        let out = self
            .inner
            .robot()
            .and_then(|robot| {
                robot.send_state(SendState {
                    values: &values,
                    group: group.as_deref(),
                    timestamp_us: timestamp_us.map(us),
                    now_us: us(now_us),
                })
            })
            .map_err(js::portal_error)?;
        outputs(out)
    }

    #[wasm_bindgen(js_name = sendAction)]
    pub fn send_action(&mut self, input: JsValue) -> Result<JsValue, JsValue> {
        let SendValuesInput { values, group, timestamp_us, in_reply_to_ts_us, now_us } =
            js::from_value(input)?;
        let values = js::typed(values);
        let out = self
            .inner
            .remote()
            .and_then(|remote| {
                remote.send_action(SendAction {
                    values: &values,
                    group: group.as_deref(),
                    timestamp_us: timestamp_us.map(us),
                    in_reply_to_ts_us: in_reply_to_ts_us.map(us),
                    now_us: us(now_us),
                })
            })
            .map_err(js::portal_error)?;
        outputs(out)
    }

    #[wasm_bindgen(js_name = sendTelemetry)]
    pub fn send_telemetry(&mut self, input: JsValue) -> Result<JsValue, JsValue> {
        let SendValuesInput { values, timestamp_us, now_us, .. } = js::from_value(input)?;
        let values = js::typed(values);
        let out = self
            .inner
            .send_telemetry(SendTelemetry {
                values: &values,
                timestamp_us: timestamp_us.map(us),
                now_us: us(now_us),
            })
            .map_err(js::portal_error)?;
        outputs(out)
    }

    #[wasm_bindgen(js_name = sendKeypoint)]
    pub fn send_keypoint(&mut self, input: JsValue) -> Result<JsValue, JsValue> {
        let SendKeypointInput { kind, payload, timestamp_us, now_us } = js::from_value(input)?;
        let out = self
            .inner
            .send_keypoint(SendKeypoint {
                kind: &kind,
                payload,
                timestamp_us: timestamp_us.map(us),
                now_us: us(now_us),
            })
            .map_err(js::portal_error)?;
        outputs(out)
    }

    /// Returns `{ id, outputs }`; the outcome is the `rpcResult` event with that id.
    #[wasm_bindgen(js_name = setActiveOperator)]
    pub fn set_active_operator(&mut self, input: JsValue) -> Result<JsValue, JsValue> {
        let SetActiveOperatorInput { identity, now_us } = js::from_value(input)?;
        let input = SetActiveOperator { identity, now_us: us(now_us) };
        let (id, out) = match &mut self.inner {
            PortalCore::Robot(robot) => robot.set_active_operator(input),
            PortalCore::Remote(remote) => remote.set_active_operator(input),
        }
        .map_err(js::portal_error)?;
        js::call(id, out)
    }

    /// Returns `{ id, outputs }`; the outcome is the `rpcResult` event with that id.
    #[wasm_bindgen(js_name = performRpc)]
    pub fn perform_rpc(&mut self, input: JsValue) -> Result<JsValue, JsValue> {
        let PerformRpcInput { to, method, payload, timeout_ms, now_us } = js::from_value(input)?;
        let timeout = timeout_ms.map(|ms| Duration::from_millis(ms.into()));
        let input = PerformRpc { to, method, payload, timeout, now_us: us(now_us) };
        let (id, out) = self.inner.perform_rpc(input).map_err(js::portal_error)?;
        js::call(id, out)
    }

    #[wasm_bindgen(js_name = addView)]
    pub fn add_view(&mut self, view: JsValue) -> Result<JsValue, JsValue> {
        let view: View = js::from_value(view)?;
        outputs(
            self.inner
                .remote()
                .and_then(|remote| remote.add_view(view))
                .map_err(js::portal_error)?,
        )
    }

    #[wasm_bindgen(js_name = removeView)]
    pub fn remove_view(&mut self, name: &str) -> Result<JsValue, JsValue> {
        outputs(
            self.inner
                .remote()
                .and_then(|remote| remote.remove_view(name))
                .map_err(js::portal_error)?,
        )
    }

    #[wasm_bindgen(js_name = setRawState)]
    pub fn set_raw_state(&mut self, raw_state: bool) -> Result<JsValue, JsValue> {
        outputs(self.inner.remote().map_err(js::portal_error)?.set_raw_state(raw_state))
    }

    /// The robot's newest action of `group`, `null` once it is older than the group's `max_age`.
    #[wasm_bindgen(js_name = getAction)]
    pub fn get_action(&mut self, group: &str, now_us: f64) -> Result<JsValue, JsValue> {
        let action = self.inner.robot().map_err(js::portal_error)?.action(group, us(now_us));
        js::to_value(&action.as_deref().map(JsAction::from))
    }

    /// The robot's newest action of each group; a group older than its `max_age` is left out.
    #[wasm_bindgen(js_name = getActions)]
    pub fn get_actions(&mut self, now_us: f64) -> Result<JsValue, JsValue> {
        let actions = self.inner.robot().map_err(js::portal_error)?.actions(us(now_us));
        let actions: HashMap<&str, JsAction> =
            actions.iter().map(|(group, a)| (group.as_str(), JsAction::from(&**a))).collect();
        js::to_value(&actions)
    }

    #[wasm_bindgen(js_name = getViews)]
    pub fn get_views(&mut self) -> Result<JsValue, JsValue> {
        let views = self.inner.remote().map_err(js::portal_error)?.views();
        js::to_value(&views.iter().map(js::view).collect::<Vec<_>>())
    }

    #[wasm_bindgen(js_name = ownSchema)]
    pub fn own_schema(&self) -> Result<JsValue, JsValue> {
        let (yaml, schema) = match &self.inner {
            PortalCore::Robot(robot) => {
                let schema = robot.schema();
                (robot.yaml().clone(), js::schema(schema.to_json(), &schema.rpcs))
            }
            PortalCore::Remote(remote) => {
                let (yaml, schema) = remote.own_schema();
                (yaml, js::schema(schema.to_json(), &schema.rpcs))
            }
        };
        js::to_value(&OwnSchema { yaml, schema })
    }

    /// Before the first `connect`: unless hidden, the RPC is added to the schema this peer stores.
    #[wasm_bindgen(js_name = declareRpc)]
    pub fn declare_rpc(&mut self, rpc: JsValue) -> Result<(), JsValue> {
        let RpcInput { name, description, params, timeout_ms, hidden } = js::from_value(rpc)?;
        let timeout = match timeout_ms {
            Some(ms) => Duration::try_from_secs_f64(ms / 1000.0).map_err(|_| {
                let message = format!("RPC `{name}`: `timeoutMs` must be above 0");
                js::portal_error(PortalError::InvalidRpc(message))
            })?,
            None => DEFAULT_RPC_TIMEOUT,
        };
        self.inner
            .declare_rpc(Rpc { name, description, params, timeout, hidden })
            .map_err(js::portal_error)
    }

    /// The RPCs this peer declared, hidden ones included, each with its `timeoutMs`.
    #[wasm_bindgen(js_name = declaredRpcs)]
    pub fn declared_rpcs(&self) -> Result<JsValue, JsValue> {
        js::to_value(&self.inner.declared_rpcs().iter().map(js::rpc).collect::<Vec<_>>())
    }

    pub fn participants(&self) -> Result<JsValue, JsValue> {
        js::to_value(&js::participants(&self.inner.participants()))
    }

    pub fn identity(&self) -> Option<String> {
        self.inner.identity().map(str::to_string)
    }

    #[wasm_bindgen(js_name = activeOperator)]
    pub fn active_operator(&self) -> Option<String> {
        self.inner.active_operator()
    }

    pub fn observers(&self) -> Vec<String> {
        self.inner.observers()
    }

    #[wasm_bindgen(js_name = getTimeUs)]
    pub fn get_time_us(&mut self, raw_us: f64) -> f64 {
        self.inner.time_us(us(raw_us)) as f64
    }

    #[wasm_bindgen(js_name = isTimeSynced)]
    pub fn is_time_synced(&self) -> bool {
        self.inner.is_time_synced()
    }

    pub fn metrics(&self) -> Result<JsValue, JsValue> {
        js::to_value(&js::metrics(self.inner.metrics()))
    }

    /// The frame handles the core let go of since the last call: the driver may close them.
    #[wasm_bindgen(js_name = releasedFrames)]
    pub fn released_frames(&self) -> Vec<u32> {
        self.released.take()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireNames {
    set_active_operator_rpc: &'static str,
    rpc_not_connected: u32,
}

#[wasm_bindgen(js_name = wireNames)]
pub fn wire_names() -> Result<JsValue, JsValue> {
    js::to_value(&WireNames {
        set_active_operator_rpc: SET_ACTIVE_OPERATOR_RPC,
        rpc_not_connected: RPC_NOT_CONNECTED,
    })
}
