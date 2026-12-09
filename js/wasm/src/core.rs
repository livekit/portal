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
use std::time::Duration;

use livekit_portal_core::io::{RPC_NO_ROBOT, RPC_NOT_CONNECTED};
use livekit_portal_core::session::parse_role;
use livekit_portal_core::{
    ActionSubscription, Connect, DEFAULT_RPC_TIMEOUT, Input, OpId, Options, Packet, PerformRpc,
    PortalCore, Presence, RemoteCore, RemoteInit, RobotCore, RobotInit, Role, Rpc, RpcId,
    RpcRequest, SET_ACTIVE_OPERATOR_RPC, SendAction, SendKeypoint, SendState, SendTelemetry,
    Source, Step, TimeSyncSource, View,
};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use wasm_bindgen::prelude::*;

use crate::frame::{FrameHandle, WebFrame};
use crate::js::{self, InValues, JsAction, JsParticipant, RpcResult, outputs};

type Attributes = HashMap<String, String>;

#[wasm_bindgen]
pub struct Core {
    inner: PortalCore<WebFrame>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Init {
    role: String,
    schema: Option<String>,
    robot_schema: Option<String>,
    #[serde(default)]
    options: JsOptions,
}

// The E2EE key and clock skew are the driver's: the core does not read them.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JsOptions {
    time_sync_source: Option<JsTimeSyncSource>,
    action_subscription: Option<JsActionSubscription>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum JsTimeSyncSource {
    Portal,
    System,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum JsActionSubscription {
    None,
    Active,
    All,
}

impl From<JsOptions> for Options {
    fn from(o: JsOptions) -> Self {
        Options {
            time_sync_source: match o.time_sync_source {
                Some(JsTimeSyncSource::System) => TimeSyncSource::System,
                Some(JsTimeSyncSource::Portal) | None => TimeSyncSource::Portal,
            },
            action_subscription: match o.action_subscription {
                Some(JsActionSubscription::Active) => ActionSubscription::Active,
                Some(JsActionSubscription::All) => ActionSubscription::All,
                Some(JsActionSubscription::None) | None => ActionSubscription::None,
            },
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
    RpcRequest {
        id: u64,
        method: String,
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
    LinkRestored,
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
}

#[derive(Serialize)]
struct OwnSchema {
    yaml: String,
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
    pub fn new(init: JsValue) -> Result<Core, JsError> {
        let Init { role: name, schema, robot_schema, options } = js::from_value(init)?;
        let role = parse_role(&name).ok_or_else(|| {
            err(format!("unknown role '{name}' (expected robot, operator or observer)"))
        })?;
        let options = options.into();
        let inner = match role {
            Role::Robot => {
                let yaml = schema.ok_or_else(|| err("a robot needs its schema"))?;
                PortalCore::Robot(RobotCore::new(RobotInit { yaml, options }).map_err(err)?)
            }
            role => {
                let init =
                    RemoteInit { role, expected_yaml: robot_schema, own_yaml: schema, options };
                PortalCore::Remote(RemoteCore::new(init).map_err(err)?)
            }
        };
        Ok(Core { inner })
    }

    pub fn connect(&mut self, input: JsValue) -> Result<JsValue, JsError> {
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
            .map_err(err)?;
        outputs(out)
    }

    pub fn disconnect(&mut self) -> Result<JsValue, JsError> {
        outputs(self.inner.disconnect())
    }

    #[wasm_bindgen(js_name = connectAttributes)]
    pub fn connect_attributes(&self) -> Result<JsValue, JsError> {
        js::to_value(&self.inner.local_presence().connect_attributes())
    }

    pub fn step(&mut self, input: JsValue, now_us: f64) -> Result<JsValue, JsError> {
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
                let frame = WebFrame::Handle(FrameHandle {
                    id: handle,
                    width,
                    height,
                    timestamp_us,
                    source: Source::Live,
                });
                self.inner.handle(step(Input::VideoFrame { peer: &peer, track: &track, frame }))
            }
            JsInput::RpcRequest { id, method, from, payload } => {
                let request =
                    RpcRequest { id: RpcId(id), method: &method, from: &from, payload: &payload };
                self.inner.handle(step(Input::RpcRequest(request)))
            }
            JsInput::RpcResponse { id, result } => {
                self.inner.handle(step(Input::RpcResponse { id: OpId(id), result: result.into() }))
            }
            JsInput::PresenceSet { id, error } => {
                let result = error.map_or(Ok(()), Err);
                self.inner.handle(step(Input::PresenceSet { id: OpId(id), result }))
            }
            JsInput::LinkRestored => self.inner.handle(step(Input::LinkRestored)),
            JsInput::Wake => self.inner.handle(step(Input::Wake)),
        };
        outputs(out)
    }

    #[wasm_bindgen(js_name = sendState)]
    pub fn send_state(&mut self, input: JsValue) -> Result<JsValue, JsError> {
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
            .map_err(err)?;
        outputs(out)
    }

    #[wasm_bindgen(js_name = sendAction)]
    pub fn send_action(&mut self, input: JsValue) -> Result<JsValue, JsError> {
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
            .map_err(err)?;
        outputs(out)
    }

    #[wasm_bindgen(js_name = sendTelemetry)]
    pub fn send_telemetry(&mut self, input: JsValue) -> Result<JsValue, JsError> {
        let SendValuesInput { values, timestamp_us, now_us, .. } = js::from_value(input)?;
        let values = js::typed(values);
        let out = self
            .inner
            .send_telemetry(SendTelemetry {
                values: &values,
                timestamp_us: timestamp_us.map(us),
                now_us: us(now_us),
            })
            .map_err(err)?;
        outputs(out)
    }

    #[wasm_bindgen(js_name = sendKeypoint)]
    pub fn send_keypoint(&mut self, input: JsValue) -> Result<JsValue, JsError> {
        let SendKeypointInput { kind, payload, timestamp_us, now_us } = js::from_value(input)?;
        let out = self
            .inner
            .send_keypoint(SendKeypoint {
                kind: &kind,
                payload,
                timestamp_us: timestamp_us.map(us),
                now_us: us(now_us),
            })
            .map_err(err)?;
        outputs(out)
    }

    /// Returns `{ id, outputs }`; the outcome is the `rpcResult` event with that id.
    #[wasm_bindgen(js_name = setActiveOperator)]
    pub fn set_active_operator(&mut self, input: JsValue) -> Result<JsValue, JsError> {
        let SetActiveOperatorInput { identity, now_us } = js::from_value(input)?;
        let now_us = us(now_us);
        let (id, out) = match &mut self.inner {
            PortalCore::Robot(robot) => robot.set_active_operator(identity, now_us),
            PortalCore::Remote(remote) => remote.set_active_operator(identity, now_us),
        }
        .map_err(err)?;
        js::call(id, out)
    }

    /// Returns `{ id, outputs }`; the outcome is the `rpcResult` event with that id.
    #[wasm_bindgen(js_name = performRpc)]
    pub fn perform_rpc(&mut self, input: JsValue) -> Result<JsValue, JsError> {
        let PerformRpcInput { to, method, payload, timeout_ms, now_us } = js::from_value(input)?;
        let input = PerformRpc { to, method, payload, timeout_ms, now_us: us(now_us) };
        let (id, out) = self.inner.perform_rpc(input).map_err(err)?;
        js::call(id, out)
    }

    #[wasm_bindgen(js_name = addView)]
    pub fn add_view(&mut self, view: JsValue) -> Result<JsValue, JsError> {
        let view: View = js::from_value(view)?;
        outputs(self.inner.remote().and_then(|remote| remote.add_view(view)).map_err(err)?)
    }

    #[wasm_bindgen(js_name = removeView)]
    pub fn remove_view(&mut self, name: &str) -> Result<JsValue, JsError> {
        outputs(self.inner.remote().and_then(|remote| remote.remove_view(name)).map_err(err)?)
    }

    #[wasm_bindgen(js_name = setRawState)]
    pub fn set_raw_state(&mut self, raw_state: bool) -> Result<JsValue, JsError> {
        outputs(self.inner.remote().map_err(err)?.set_raw_state(raw_state))
    }

    #[wasm_bindgen(js_name = getAction)]
    pub fn get_action(&mut self, now_us: f64) -> Result<JsValue, JsError> {
        let actions = self.inner.robot().map_err(err)?.get_action(us(now_us));
        let actions: HashMap<String, JsAction> =
            actions.into_iter().map(|(group, a)| (group, a.into())).collect();
        js::to_value(&actions)
    }

    #[wasm_bindgen(js_name = getViews)]
    pub fn get_views(&mut self) -> Result<JsValue, JsError> {
        let views = self.inner.remote().map_err(err)?.get_views();
        js::to_value(&views.iter().map(js::view).collect::<Vec<_>>())
    }

    /// `null` for an operator or observer built without one.
    #[wasm_bindgen(js_name = ownSchema)]
    pub fn own_schema(&self) -> Result<JsValue, JsError> {
        let own = match &self.inner {
            PortalCore::Robot(robot) => {
                Some(OwnSchema { yaml: robot.yaml().to_string(), schema: robot.schema().to_json() })
            }
            PortalCore::Remote(_) => self.inner.get_own_schema().map(|(yaml, schema)| OwnSchema {
                yaml: yaml.to_string(),
                schema: schema.to_json(),
            }),
        };
        js::to_value(&own)
    }

    /// Before the first `connect`: the RPC is added to the schema this peer stores.
    #[wasm_bindgen(js_name = declareRpc)]
    pub fn declare_rpc(&mut self, rpc: JsValue) -> Result<(), JsError> {
        let RpcInput { name, description, params, timeout_ms } = js::from_value(rpc)?;
        let timeout = match timeout_ms {
            Some(ms) => Duration::try_from_secs_f64(ms / 1000.0)
                .map_err(|_| err(format!("RPC `{name}`: `timeoutMs` must be above 0")))?,
            None => DEFAULT_RPC_TIMEOUT,
        };
        self.inner.declare_rpc(Rpc { name, description, params, timeout }).map_err(err)
    }

    /// The RPCs this peer declared, as its stored schema lists them.
    #[wasm_bindgen(js_name = declaredRpcs)]
    pub fn declared_rpcs(&self) -> Result<JsValue, JsError> {
        js::to_value(&self.inner.declared_rpcs().iter().map(Rpc::to_json).collect::<Vec<_>>())
    }

    pub fn participants(&self, role: &str) -> Result<JsValue, JsError> {
        let role = parse_role(role).ok_or_else(|| err(format!("unknown role '{role}'")))?;
        let found = self.inner.get_participants(role);
        js::to_value(&found.iter().map(|p| JsParticipant::from(p.as_ref())).collect::<Vec<_>>())
    }

    pub fn identity(&self) -> Option<String> {
        self.inner.identity().map(str::to_string)
    }

    #[wasm_bindgen(js_name = activeOperator)]
    pub fn active_operator(&self) -> Option<String> {
        self.inner.get_active_operator()
    }

    #[wasm_bindgen(js_name = robotIdentity)]
    pub fn robot_identity(&self) -> Option<String> {
        self.inner.robot_identity()
    }

    pub fn observers(&self) -> Vec<String> {
        self.inner.observers()
    }

    #[wasm_bindgen(js_name = getTimeUs)]
    pub fn get_time_us(&mut self, raw_us: f64) -> f64 {
        self.inner.get_time_us(us(raw_us)) as f64
    }

    #[wasm_bindgen(js_name = isTimeSynced)]
    pub fn is_time_synced(&self) -> bool {
        self.inner.is_time_synced()
    }

    pub fn metrics(&self) -> Result<JsValue, JsError> {
        js::to_value(&js::metrics(self.inner.get_metrics()))
    }

    #[wasm_bindgen(js_name = resetMetrics)]
    pub fn reset_metrics(&mut self) {
        self.inner.reset_metrics();
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireNames {
    set_active_operator_rpc: &'static str,
    rpc_no_robot: u32,
    rpc_not_connected: u32,
}

#[wasm_bindgen(js_name = wireNames)]
pub fn wire_names() -> Result<JsValue, JsError> {
    js::to_value(&WireNames {
        set_active_operator_rpc: SET_ACTIVE_OPERATOR_RPC,
        rpc_no_robot: RPC_NO_ROBOT,
        rpc_not_connected: RPC_NOT_CONNECTED,
    })
}
