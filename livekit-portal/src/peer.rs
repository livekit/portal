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

// Every decision lives in `PortalCore`; this module feeds it LiveKit events
// and carries out its outputs. The identities it is handed are LiveKit
// participant identities, which the server takes from each peer's token, so
// a peer cannot speak for another.
//
// The core's lock is taken only to step it; callbacks and I/O run after it
// is released, so a user callback may call back in. Steps run on several tasks
// at once, so what the next step must see (the wake time, sync, the robot, a
// call's result) is applied before the lock is released, in the core's order.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use livekit::prelude::*;
use livekit_portal_core::error::{PortalError, PortalResult};
use livekit_portal_core::io::{RPC_APPLICATION_ERROR, RPC_NO_ROBOT, RPC_NOT_CONNECTED};
use livekit_portal_core::keypoint::Keypoint;
use livekit_portal_core::metrics::{MetricsRegistry, PortalMetrics};
use livekit_portal_core::rpc::{RpcError, RpcHandler, RpcInvocationData};
use livekit_portal_core::types::*;
use livekit_portal_core::{
    Connect, Event, Input, OpId, Output, Packet, ParticipantInfo, ParticipantSchema, PerformRpc,
    PortalCore, Presence, Rpc, RpcId, RpcRequest, SET_ACTIVE_OPERATOR_RPC, SendKeypoint,
    SendTelemetry, Step,
};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};

use crate::AbortOnDrop;
use crate::clock::RawClock;
use crate::data::{DataIo, OutPacket, schema_id};
use crate::driver::EventLoop;
use crate::sinks::{RobotState, Sinks};
use crate::video::{VideoPublisher, VideoPublisherOptions, VideoReceiver};

// A robot announces its schema as soon as the blob is stored, but the two
// reach another participant on separate paths, so a fetch is retried.
const SCHEMA_FETCH_TRIES: u32 = 5;
const SCHEMA_FETCH_PAUSE: Duration = Duration::from_millis(200);

type Core = PortalCore<VideoFrameData>;
type Outputs = Vec<Output<VideoFrameData>>;
type RpcOutcome = Result<String, RpcError>;

pub(crate) struct Conn {
    pub room: Arc<Room>,
    pub io: Arc<DataIo>,
    // The send API is called from threads with no runtime (a binding's own
    // event loop), so what it starts is spawned on the one `connect` ran on.
    runtime: Handle,
}

pub(crate) struct Shared {
    core: Mutex<Core>,
    pub sinks: Sinks,
    pub metrics: Arc<MetricsRegistry>,
    clock: RawClock,
    conn: Mutex<Option<Arc<Conn>>>,
    // By `(publisher, track name)`.
    pub video_receivers: Mutex<HashMap<(String, String), VideoReceiver>>,
    pub wake: watch::Sender<Option<u64>>,
    synced: watch::Sender<bool>,
    // Incoming calls to Portal's own RPC methods, waiting on the core.
    rpc_waiters: Mutex<HashMap<RpcId, oneshot::Sender<RpcOutcome>>>,
    // Calls this peer made, waiting on `Event::RpcResult`.
    op_waiters: Mutex<HashMap<OpId, oneshot::Sender<RpcOutcome>>>,
    next_rpc: AtomicU64,
    this: Weak<Shared>,
}

impl Shared {
    pub fn now_us(&self) -> u64 {
        self.clock.now_us()
    }

    pub fn role(&self) -> Role {
        self.core.lock().role()
    }

    pub fn conn(&self) -> Option<Arc<Conn>> {
        self.conn.lock().clone()
    }

    pub fn step(&self, input: Input<'_, VideoFrameData>) {
        let session = self.sinks.session();
        let out = self.produce(|core, now_us| Ok(core.handle(Step { input, now_us })));
        self.execute_from(out.unwrap_or_default(), session);
    }

    /// For reads, and for calls that produce no outputs.
    pub fn with_core<T>(&self, f: impl FnOnce(&mut Core, u64) -> T) -> T {
        let now_us = self.now_us();
        f(&mut self.core.lock(), now_us)
    }

    /// Runs `f` on the core and applies what other steps must see in order.
    pub fn produce(
        &self,
        f: impl FnOnce(&mut Core, u64) -> PortalResult<Outputs>,
    ) -> PortalResult<Outputs> {
        // Read before locking: a clock packet's arrival time must not
        // include the wait for the lock.
        let now_us = self.now_us();
        let mut core = self.core.lock();
        let out = f(&mut core, now_us)?;
        self.settle(&out);
        Ok(out)
    }

    fn settle(&self, out: &Outputs) {
        for output in out {
            match output {
                Output::ScheduleWake { at_us } => {
                    self.wake.send_replace(*at_us);
                }
                Output::Emit(Event::TimeSynced) => {
                    self.synced.send_replace(true);
                }
                Output::Emit(Event::RpcResult { id, result }) => {
                    if let Some(tx) = self.op_waiters.lock().remove(id) {
                        let _ = tx.send(result.clone());
                    }
                }
                Output::Emit(event) => self.sinks.settle(event),
                _ => {}
            }
        }
    }

    pub fn send(
        &self,
        f: impl FnOnce(&mut Core, u64) -> PortalResult<Outputs>,
    ) -> PortalResult<()> {
        let out = self.produce(f)?;
        self.execute(out);
        Ok(())
    }

    pub async fn call(
        &self,
        f: impl FnOnce(&mut Core, u64) -> PortalResult<(OpId, Outputs)>,
    ) -> PortalResult<String> {
        let (tx, rx) = oneshot::channel();
        // The waiter is in place before the result can be settled.
        let out = self.produce(|core, now_us| {
            let (id, out) = f(core, now_us)?;
            self.op_waiters.lock().insert(id, tx);
            Ok(out)
        })?;
        self.execute(out);
        let result = rx.await.map_err(|_| PortalError::NotConnected)?;
        result.map_err(|e| {
            if e.code == RPC_NO_ROBOT { PortalError::NoRobot } else { PortalError::Rpc(e) }
        })
    }

    pub fn execute(&self, out: Outputs) {
        self.execute_from(out, self.sinks.session());
    }

    /// `session` is the one the outputs were produced in. After a disconnect, a
    /// call's output has nowhere to go: the disconnect already failed the call.
    fn execute_from(&self, out: Outputs, session: u64) {
        if out.is_empty() {
            return;
        }
        let conn = self.conn();
        let _runtime = conn.as_ref().map(|conn| conn.runtime.enter());
        let this = &self.this;
        for output in out {
            let lp = || conn.as_ref().map(|conn| conn.room.local_participant());
            match (output, &conn) {
                (Output::Emit(event), _) => self.sinks.dispatch(event, session),
                (Output::RpcReply { id, result }, _) => {
                    if let Some(tx) = self.rpc_waiters.lock().remove(&id) {
                        let _ = tx.send(result);
                    }
                }
                (Output::ScheduleWake { .. }, _) | (_, None) => {}
                (Output::PushFrame { track, timestamp_us, payload }, Some(conn)) => {
                    conn.io.push(&track, timestamp_us, payload)
                }
                (Output::SendPacket { kind, payload, reliable, to }, Some(conn)) => {
                    conn.io.send_packet(OutPacket { kind, payload, reliable, to })
                }
                (Output::OpenTrack { track, schema }, Some(conn)) => conn.io.open(track, schema),
                (Output::CloseTrack { track }, Some(conn)) => conn.io.close(&track),
                (Output::Subscribe { peer, track }, Some(conn)) => conn.io.subscribe(peer, track),
                (Output::Unsubscribe { peer, track }, Some(conn)) => {
                    conn.io.unsubscribe(&peer, &track)
                }
                (Output::DefineSchema { name, yaml }, Some(_)) => {
                    let lp = lp().expect("connected");
                    tokio::spawn(async move {
                        if let Err(e) = lp.define_schema(schema_id(&name), yaml.to_string()).await {
                            log::warn!("[schema] storing schema '{name}' again failed: {e}");
                        }
                    });
                }
                (Output::FetchSchema { id, peer, name }, Some(_)) => {
                    let (lp, this) = (lp().expect("connected"), this.clone());
                    tokio::spawn(async move {
                        let mut result = Err(String::new());
                        for attempt in 0..SCHEMA_FETCH_TRIES {
                            if attempt > 0 {
                                tokio::time::sleep(SCHEMA_FETCH_PAUSE).await;
                            }
                            let fetched = lp.get_schema(schema_id(&name), peer.clone().into());
                            result = fetched.await.map_err(|e| e.to_string());
                            if result.is_ok() {
                                break;
                            }
                        }
                        if let Some(shared) = this.upgrade() {
                            let result = result.as_deref().map_err(Clone::clone);
                            shared.step(Input::Schema { id, peer: &peer, name: &name, result });
                        }
                    });
                }
                (Output::SetPresence { id, presence }, Some(_)) => {
                    let (lp, this) = (lp().expect("connected"), this.clone());
                    tokio::spawn(async move {
                        let attributes = presence.active_operator_attributes();
                        let result = set_attributes(&lp, attributes).await;
                        if let Err(e) = &result {
                            log::warn!("[presence] the active operator was not announced: {e}");
                        }
                        if let (Some(id), Some(shared)) = (id, this.upgrade()) {
                            shared.step(Input::PresenceSet { id, result });
                        }
                    });
                }
                (Output::Rpc { id, to, method, payload, timeout_ms }, Some(_)) => {
                    let (lp, this) = (lp().expect("connected"), this.clone());
                    tokio::spawn(async move {
                        let mut data = PerformRpcData {
                            destination_identity: to,
                            method,
                            payload,
                            ..Default::default()
                        };
                        if let Some(ms) = timeout_ms {
                            data.response_timeout = Duration::from_millis(ms.into());
                        }
                        let result = lp.perform_rpc(data).await.map_err(|e| RpcError {
                            code: e.code,
                            message: e.message,
                            data: e.data,
                        });
                        if let Some(shared) = this.upgrade() {
                            shared.step(Input::RpcResponse { id, result });
                        }
                    });
                }
            }
        }
    }
}

// The SDK starts listening for the server's reply only after sending, so a
// fast reply can be missed and the call times out although it applied: the
// attributes themselves say.
async fn set_attributes(
    lp: &LocalParticipant,
    attributes: HashMap<String, String>,
) -> Result<(), String> {
    let Err(e) = lp.set_attributes(attributes.clone()).await else {
        return Ok(());
    };
    let current = lp.attributes();
    if attributes.iter().all(|(k, v)| current.get(k) == Some(v)) {
        return Ok(());
    }
    Err(e.to_string())
}

fn register_handler(lp: &LocalParticipant, method: String, handler: RpcHandler) {
    lp.register_rpc_method(method, move |data| {
        let handler = handler.clone();
        Box::pin(async move {
            let data = RpcInvocationData {
                request_id: data.request_id,
                caller_identity: data.caller_identity.as_str().to_string(),
                payload: data.payload,
                response_timeout: data.response_timeout,
            };
            let result = handler(data).await;
            result.map_err(|e| livekit::prelude::RpcError::new(e.code, e.message, e.data))
        })
    });
}

/// An RPC this peer offers, declared before `connect`. Every one is listed in the schema it
/// stores, so other peers and agents can call it.
pub struct RpcMethod {
    /// Letters, digits, `_` and `-`, at most 64.
    pub name: String,
    pub description: String,
    /// JSON Schema of the payload, a JSON object of the arguments.
    pub params: serde_json::Value,
    /// How long a caller waits; `DEFAULT_RPC_TIMEOUT` is usual.
    pub timeout: Duration,
    /// Gets the payload as sent, and the caller's identity to check who may call.
    pub handler: RpcHandler,
}

/// One participant of a Portal session. `Robot`, `Operator` and `Observer`
/// each wrap one and add what only their role does.
pub struct Peer {
    pub(crate) shared: Arc<Shared>,
    // Serializes `connect` and `disconnect`, so a disconnect waiting on the
    // room cannot be overtaken by a connect whose state it would tear down.
    // Holds the event loop.
    lifecycle: tokio::sync::Mutex<Option<AbortOnDrop>>,
    pub(crate) video_publishers: Mutex<HashMap<String, Arc<VideoPublisher>>>,
    // Registered with the room on each connect.
    rpc_handlers: Mutex<HashMap<String, RpcHandler>>,
}

/// An operator or observer, as any other peer sees it.
#[derive(Clone)]
pub struct Participant {
    info: Arc<ParticipantInfo>,
    peer: Weak<Shared>,
}

impl PartialEq for Participant {
    fn eq(&self, other: &Self) -> bool {
        self.info == other.info
    }
}

impl std::fmt::Debug for Participant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.info.fmt(f)
    }
}

impl Participant {
    pub fn identity(&self) -> &str {
        &self.info.identity
    }

    pub fn role(&self) -> Role {
        self.info.role
    }

    /// `None` when it declared no schema.
    pub fn get_schema(&self) -> Option<&Arc<ParticipantSchema>> {
        self.info.schema.as_ref()
    }

    /// The schema as the participant wrote it, comments included, with its RPCs.
    pub fn get_raw_schema(&self) -> Option<&str> {
        self.info.yaml.as_deref()
    }

    /// Calls one of its RPCs with a JSON object of arguments; returns the reply parsed from
    /// JSON. Waits the RPC's declared timeout.
    pub async fn call(&self, method: &str, arguments: Value) -> PortalResult<Value> {
        call_peer(&self.peer, CallPeer { to: &self.info.identity, method, arguments }).await
    }

    /// Every RPC it declared as a `{name, description, parameters}` tool definition, each name
    /// after `prefix`.
    pub fn get_rpc_tool_schemas(&self, prefix: &str) -> Vec<Value> {
        let rpcs = self.info.schema.as_ref().map_or(&[][..], |schema| &schema.rpcs);
        rpc_tool_schemas(rpcs, prefix)
    }
}

pub(crate) struct CallPeer<'a> {
    pub to: &'a str,
    pub method: &'a str,
    pub arguments: Value,
}

pub(crate) async fn call_peer(peer: &Weak<Shared>, call: CallPeer<'_>) -> PortalResult<Value> {
    let CallPeer { to, method, arguments } = call;
    let shared = peer.upgrade().ok_or(PortalError::NotConnected)?;
    let input = |now_us| PerformRpc {
        to: Some(to.to_string()),
        method: method.to_string(),
        payload: arguments.to_string(),
        timeout_ms: None,
        now_us,
    };
    let reply = shared.call(|core, now_us| core.perform_rpc(input(now_us))).await?;
    if reply.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&reply).map_err(|e| {
        let message = format!("the reply of {method} is not JSON: {e}");
        PortalError::Rpc(RpcError::new(RPC_APPLICATION_ERROR, message, None))
    })
}

pub(crate) fn rpc_tool_schemas(rpcs: &[Rpc], prefix: &str) -> Vec<Value> {
    let tool = |rpc: &Rpc| {
        serde_json::json!({
            "name": format!("{prefix}{}", rpc.name),
            "description": rpc.description,
            "parameters": rpc.params,
        })
    };
    rpcs.iter().map(tool).collect()
}

impl Peer {
    pub(crate) fn new(core: Core) -> Self {
        let options = core.options();
        let clock = RawClock { source: options.time_sync_source, skew_us: options.clock_skew_us };
        let shared = Arc::new_cyclic(|this| Shared {
            sinks: Sinks::default(),
            metrics: core.metrics_registry().clone(),
            clock,
            core: Mutex::new(core),
            conn: Mutex::new(None),
            video_receivers: Mutex::new(HashMap::new()),
            wake: watch::channel(None).0,
            synced: watch::channel(false).0,
            rpc_waiters: Mutex::new(HashMap::new()),
            op_waiters: Mutex::new(HashMap::new()),
            next_rpc: AtomicU64::new(0),
            this: this.clone(),
        });
        Self {
            shared,
            lifecycle: tokio::sync::Mutex::new(None),
            video_publishers: Mutex::new(HashMap::new()),
            rpc_handlers: Mutex::new(HashMap::new()),
        }
    }

    /// The token needs `canUpdateOwnMetadata`: a peer announces its role as
    /// participant attributes.
    pub async fn connect(&self, url: &str, token: &str) -> PortalResult<()> {
        let mut event_task = self.lifecycle.lock().await;
        if self.shared.conn().is_some() {
            return Err(PortalError::AlreadyConnected);
        }
        let role = self.shared.role();

        static OTHER_SDKS_VALUE: &str = concat!("portal:", env!("CARGO_PKG_VERSION"));
        let mut options = RoomOptions::default();
        options.sdk_options.other_sdks = Some(OTHER_SDKS_VALUE.to_string());
        options.auto_subscribe = true;
        if let Some(key) = self.shared.with_core(|core, _| core.options().e2ee_key.clone()) {
            use livekit::E2eeOptions;
            use livekit::e2ee::EncryptionType;
            use livekit::e2ee::key_provider::{KeyProvider, KeyProviderOptions};
            let key_provider = KeyProvider::with_shared_key(KeyProviderOptions::default(), key);
            options.encryption =
                Some(E2eeOptions { key_provider, encryption_type: EncryptionType::Gcm });
        }

        // Decoded frames are handed over as soon as they are ready instead
        // of held for smooth playback. Process-wide, and only possible
        // before the first WebRTC runtime starts.
        if let Err(e) = livekit::webrtc::enable_zero_playout_delay() {
            log::debug!("[playout-delay] zero playout delay not enabled: {e}");
        }

        log::info!("connecting as {role:?} to {url}");
        let (room, events) = Room::connect(url, token, options)
            .await
            .map_err(|e| PortalError::Room(e.to_string()))?;
        let room = Arc::new(room);
        let lp = room.local_participant();
        *self.shared.conn.lock() = Some(Arc::new(Conn {
            room: room.clone(),
            io: DataIo::new(&lp, Arc::downgrade(&self.shared)),
            runtime: Handle::current(),
        }));

        let shared = &self.shared;
        let joined: PortalResult<()> = async {
            if role == Role::Robot {
                // The core may hold the call while an unknown caller's role
                // attribute catches up with it.
                let weak = Arc::downgrade(shared);
                let handler: RpcHandler = Arc::new(move |data: RpcInvocationData| {
                    let weak = weak.clone();
                    Box::pin(async move {
                        let not_connected =
                            || RpcError::new(RPC_NOT_CONNECTED, "robot not connected", None);
                        let rx = {
                            let shared = weak.upgrade().ok_or_else(not_connected)?;
                            let id = RpcId(shared.next_rpc.fetch_add(1, Ordering::Relaxed));
                            let (tx, rx) = oneshot::channel();
                            shared.rpc_waiters.lock().insert(id, tx);
                            shared.step(Input::RpcRequest(RpcRequest {
                                id,
                                method: SET_ACTIVE_OPERATOR_RPC,
                                from: &data.caller_identity,
                                payload: &data.payload,
                            }));
                            rx
                        };
                        rx.await.unwrap_or_else(|_| Err(not_connected()))
                    })
                });
                self.rpc_handlers.lock().insert(SET_ACTIVE_OPERATOR_RPC.to_string(), handler);
            }

            let peers = room
                .remote_participants()
                .into_values()
                .map(|p| (p.identity().to_string(), Presence::from_attributes(&p.attributes())))
                .collect();
            let out = shared.produce(|core, now_us| {
                core.connect(Connect {
                    local_peer: lp.identity().to_string(),
                    // A token can seed the pointer, so the gate holds before
                    // anyone calls `set_active_operator`.
                    active_operator: Presence::from_attributes(&lp.attributes()).active_operator,
                    peers,
                    now_us,
                })
            })?;
            // After the core's connect, which ends declaring: `register_rpc` declares under this
            // lock, so every RPC declared is here.
            for (method, handler) in self.rpc_handlers.lock().iter() {
                register_handler(&lp, method.clone(), handler.clone());
            }

            // The schema is stored before the robot announces its name, so
            // whoever reads the name can fetch it.
            let mut rest = Vec::with_capacity(out.len());
            for output in out {
                match output {
                    Output::DefineSchema { name, yaml } => {
                        lp.define_schema(schema_id(&name), yaml.to_string()).await.map_err(|e| {
                            PortalError::Room(format!("the schema was not stored: {e}"))
                        })?
                    }
                    other => rest.push(other),
                }
            }
            shared.execute(rest);

            let presence = shared.with_core(|core, _| core.local_presence());
            set_attributes(&lp, presence.connect_attributes()).await.map_err(|e| {
                PortalError::Room(format!(
                    "the role attribute was not set (the token may be missing \
                     canUpdateOwnMetadata): {e}"
                ))
            })?;

            let schema = shared.with_core(|core, _| core.robot().ok().map(|r| r.schema().clone()));
            for video in schema.iter().flat_map(|schema| &schema.videos) {
                let metrics = shared.metrics.track(&video.name);
                let options = VideoPublisherOptions { video, metrics, local_participant: &lp };
                let publisher = VideoPublisher::publish(options).await?;
                log::info!("published video track '{}'", video.name);
                self.video_publishers.lock().insert(video.name.clone(), Arc::new(publisher));
            }
            let synced = shared.with_core(|core, _| core.is_time_synced());
            shared.synced.send_replace(synced);
            Ok(())
        }
        .await;
        if let Err(e) = joined {
            self.teardown(&mut event_task);
            let _ = room.close().await;
            return Err(e);
        }

        let event_loop =
            EventLoop { shared: self.shared.clone(), events, wake: self.shared.wake.subscribe() };
        *event_task = Some(AbortOnDrop(tokio::spawn(event_loop.run())));
        log::info!("connected as {role:?}");
        Ok(())
    }

    pub async fn disconnect(&self) -> PortalResult<()> {
        let mut event_task = self.lifecycle.lock().await;
        let Some(conn) = self.shared.conn() else {
            return Ok(());
        };
        log::info!("disconnecting");
        // The cleanup happens even if closing fails, or the next connect
        // would find this one half torn down.
        let closed = conn.room.close().await.map_err(|e| PortalError::Room(e.to_string()));
        self.teardown(&mut event_task);
        closed
    }

    fn teardown(&self, event_task: &mut Option<AbortOnDrop>) {
        *event_task = None;
        *self.shared.conn.lock() = None;
        let out = self.shared.produce(|core, _| Ok(core.disconnect()));
        self.shared.execute(out.unwrap_or_default());
        self.shared.video_receivers.lock().clear();
        self.video_publishers.lock().clear();
        self.shared.op_waiters.lock().clear();
        self.shared.rpc_waiters.lock().clear();
        self.shared.synced.send_replace(false);
        self.shared.wake.send_replace(None);
        self.shared.sinks.robot.send_replace(RobotState::Unknown);
        self.shared.sinks.end_session();
    }

    pub fn role(&self) -> Role {
        self.shared.role()
    }

    /// `None` until connected.
    pub fn identity(&self) -> Option<String> {
        self.shared.with_core(|core, _| core.identity().map(str::to_string))
    }

    /// `None` until connected.
    pub fn room_name(&self) -> Option<String> {
        self.shared.conn().map(|conn| conn.room.name())
    }

    /// Microseconds on the robot's clock. Before the first sync it is local
    /// time, and at the first sync it switches to the robot's clock in one
    /// step, possibly backwards. After that it never repeats, and goes back only
    /// if the robot's clock turns out more than 1 s behind (a restarted robot).
    pub fn get_time_us(&self) -> u64 {
        self.shared.with_core(|core, raw_us| core.get_time_us(raw_us))
    }

    pub fn is_time_synced(&self) -> bool {
        *self.shared.synced.borrow()
    }

    /// Waits until `get_time_us` is on the robot's clock.
    pub async fn wait_time_synced(&self, timeout: Duration) -> PortalResult<()> {
        let mut synced = self.shared.synced.subscribe();
        match tokio::time::timeout(timeout, synced.wait_for(|synced| *synced)).await {
            Ok(Ok(_)) => Ok(()),
            _ => Err(PortalError::TimeSyncTimeout(
                u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX),
            )),
        }
    }

    /// Fires on the first sync with the robot's clock, and after each resync.
    pub fn on_time_synced(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.shared.sinks.time_synced.set(move |_| callback());
    }

    /// Lossy, and never part of an observation. Fields left out carry
    /// forward their last sent value. `timestamp_us` defaults to `get_time_us()`.
    pub fn send_telemetry(&self, values: &Values, timestamp_us: Option<u64>) -> PortalResult<()> {
        self.shared.send(|core, now_us| {
            core.send_telemetry(SendTelemetry { values, timestamp_us, now_us })
        })
    }

    pub fn get_telemetry(&self, sender: &str) -> Option<Telemetry> {
        self.shared.sinks.telemetry_by_sender.get(sender)
    }

    pub fn on_telemetry(&self, callback: impl Fn(&Telemetry) + Send + Sync + 'static) {
        self.shared.sinks.telemetry_by_sender.callback.set(callback);
    }

    /// Sends an annotation to everyone in the room, this peer's own
    /// `on_keypoint` included. `timestamp_us` is where the mark belongs and
    /// defaults to `get_time_us()`.
    ///
    /// Returns the observers that were present: an empty list means no one
    /// recorded the mark. The encoded keypoint must fit in one data packet
    /// (about 64 KB on a default server).
    pub async fn send_keypoint(
        &self,
        kind: &str,
        payload: serde_json::Map<String, serde_json::Value>,
        timestamp_us: Option<u64>,
    ) -> PortalResult<Vec<String>> {
        let conn = self.shared.conn().ok_or(PortalError::NotConnected)?;
        let out = self.shared.produce(|core, now_us| {
            core.send_keypoint(SendKeypoint { kind, payload, timestamp_us, now_us })
        })?;
        let mut rest = Vec::new();
        for output in out {
            match output {
                // Awaited here, not queued, so a failure reaches the caller.
                Output::SendPacket { kind: kind @ Packet::Keypoint, payload, reliable, to } => {
                    let packet = OutPacket { kind, payload, reliable, to };
                    conn.room
                        .local_participant()
                        .publish_data(packet.into())
                        .await
                        .map_err(|e| PortalError::Room(e.to_string()))?;
                }
                other => rest.push(other),
            }
        }
        self.shared.execute(rest);
        Ok(self.shared.with_core(|core, _| core.observers()))
    }

    /// Fires on every keypoint in the room, this peer's own included.
    pub fn on_keypoint(&self, callback: impl Fn(&Keypoint) + Send + Sync + 'static) {
        self.shared.sinks.keypoint.set(callback);
    }

    /// The operator whose actions the robot executes.
    pub fn get_active_operator(&self) -> Option<String> {
        self.shared.with_core(|core, _| core.get_active_operator())
    }

    /// The operators in the room, each with its schema if it declared one. An
    /// operator that announced a schema is listed once the schema has arrived.
    /// This peer excluded.
    pub fn get_operator_participants(&self) -> Vec<Participant> {
        self.participants(Role::Operator)
    }

    /// The observers in the room, as `get_operator_participants`.
    pub fn get_observer_participants(&self) -> Vec<Participant> {
        self.participants(Role::Observer)
    }

    /// Waits for the operator `identity` to join and for its schema, if it
    /// announced one. `NoParticipant` on timeout.
    pub async fn find_operator_participant(
        &self,
        identity: &str,
        timeout: Duration,
    ) -> PortalResult<Participant> {
        self.find_participant(Role::Operator, identity, timeout).await
    }

    /// As `find_operator_participant`, for an observer.
    pub async fn find_observer_participant(
        &self,
        identity: &str,
        timeout: Duration,
    ) -> PortalResult<Participant> {
        self.find_participant(Role::Observer, identity, timeout).await
    }

    fn participants(&self, role: Role) -> Vec<Participant> {
        let found = self.shared.with_core(|core, _| core.get_participants(role));
        let peer = Arc::downgrade(&self.shared);
        found.into_iter().map(|info| Participant { info, peer: peer.clone() }).collect()
    }

    async fn find_participant(
        &self,
        role: Role,
        identity: &str,
        timeout: Duration,
    ) -> PortalResult<Participant> {
        let mut changed = self.shared.sinks.participants.subscribe();
        let found = async {
            loop {
                let present =
                    self.participants(role).into_iter().find(|p| p.identity() == identity);
                if let Some(participant) = present {
                    return participant;
                }
                // Never an error: `shared` owns the sender.
                let _ = changed.changed().await;
            }
        };
        let role = if role == Role::Operator { "operator" } else { "observer" };
        let missing = PortalError::NoParticipant { role, identity: identity.to_string() };
        tokio::time::timeout(timeout, found).await.map_err(|_| missing)
    }

    pub fn on_operator_joined(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        self.shared.sinks.operator_joined.set(callback);
    }

    /// The active operator is not cleared when it leaves, so the same
    /// identity resumes control when it comes back.
    pub fn on_operator_left(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        self.shared.sinks.operator_left.set(callback);
    }

    pub fn on_active_operator_changed(
        &self,
        callback: impl Fn(Option<&str>) + Send + Sync + 'static,
    ) {
        self.shared.sinks.active_operator_changed.set(move |id| callback(id.as_deref()));
    }

    /// Before the first `connect`: the RPC is added to the schema this peer stores.
    pub fn register_rpc(&self, method: RpcMethod) -> PortalResult<()> {
        let RpcMethod { name, description, params, timeout, handler } = method;
        let mut handlers = self.rpc_handlers.lock();
        let rpc = Rpc { name: name.clone(), description, params, timeout };
        self.shared.with_core(|core, _| core.declare_rpc(rpc))?;
        handlers.insert(name, handler);
        Ok(())
    }

    /// The RPCs this peer declared, as listed in the schema it stores.
    pub fn get_rpcs(&self) -> Vec<Rpc> {
        self.shared.with_core(|core, _| core.declared_rpcs().to_vec())
    }

    /// With no destination the call goes to the robot for an operator or
    /// observer, the active operator for the robot, else the only other
    /// Portal peer.
    pub async fn perform_rpc(
        &self,
        destination: Option<&str>,
        method: &str,
        payload: String,
        response_timeout: Option<Duration>,
    ) -> PortalResult<String> {
        let input = |now_us| PerformRpc {
            to: destination.map(str::to_string),
            method: method.to_string(),
            payload,
            timeout_ms: response_timeout.map(|t| u32::try_from(t.as_millis()).unwrap_or(u32::MAX)),
            now_us,
        };
        self.shared.call(|core, now_us| core.perform_rpc(input(now_us))).await
    }

    /// For tests: drops the signal connection (resumed) or the whole session
    /// (`full`), as a network outage would.
    #[doc(hidden)]
    pub async fn simulate_reconnect(&self, full: bool) -> PortalResult<()> {
        use livekit::SimulateScenario::{FullReconnect, SignalReconnect};
        let conn = self.shared.conn().ok_or(PortalError::NotConnected)?;
        let scenario = if full { FullReconnect } else { SignalReconnect };
        conn.room.simulate_scenario(scenario).await.map_err(|e| PortalError::Room(e.to_string()))
    }

    /// Since construction or the last `reset_metrics`.
    pub fn get_metrics(&self) -> PortalMetrics {
        self.shared.with_core(|core, _| core.get_metrics())
    }

    /// Time sync state is kept.
    pub fn reset_metrics(&self) {
        self.shared.with_core(|core, _| core.reset_metrics())
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        // The video receive tasks hold the shared state, so without this a peer
        // dropped while connected would never be freed. The event loop stops
        // with `lifecycle`.
        self.shared.video_receivers.lock().clear();
        *self.shared.conn.lock() = None;
    }
}
