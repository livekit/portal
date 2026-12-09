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

use crate::rpc::{RpcError, RpcHandler, RpcInvocationData};
use livekit::prelude::*;
use livekit_portal_core::error::{PortalError, PortalResult};
use livekit_portal_core::io::{RPC_APPLICATION_ERROR, RPC_NOT_CONNECTED};
use livekit_portal_core::keypoint::Keypoint;
use livekit_portal_core::metrics::{MetricsRegistry, PortalMetrics};
use livekit_portal_core::types::*;
use livekit_portal_core::{
    self as portal_core, Connect, Event, Input, OpId, Output, Packet, ParticipantInfo,
    ParticipantSchema, PortalCore, Presence, Rpc, RpcId, RpcRequest, SET_ACTIVE_OPERATOR_RPC, Step,
};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};

use crate::AbortOnDrop;
use crate::clock::RawClock;
use crate::data::{DataIo, OutPacket, schema_id};
use crate::driver::EventLoop;
use crate::sinks::Sinks;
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

/// Serializes `connect` and every disconnect, so one waiting on the room cannot be overtaken
/// by a connect whose state it would tear down. Holds the event loop.
pub(crate) type Lifecycle = tokio::sync::Mutex<Option<AbortOnDrop>>;

pub(crate) struct Shared {
    core: Mutex<Core>,
    pub sinks: Sinks,
    pub metrics: Arc<MetricsRegistry>,
    clock: RawClock,
    conn: Mutex<Option<Arc<Conn>>>,
    // Whether `conn` is set, for the waits a disconnect ends.
    connected: watch::Sender<bool>,
    pub video_publishers: Mutex<HashMap<String, Arc<VideoPublisher>>>,
    // By `(publisher, track name)`.
    pub video_receivers: Mutex<HashMap<(String, String), VideoReceiver>>,
    pub wake: watch::Sender<Option<u64>>,
    pub synced: watch::Sender<bool>,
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
        result.map_err(PortalError::from)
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
        for output in out {
            match output {
                Output::Emit(event) => self.sinks.dispatch(event, session),
                Output::RpcReply { id, result } => {
                    if let Some(tx) = self.rpc_waiters.lock().remove(&id) {
                        let _ = tx.send(result);
                    }
                }
                Output::ScheduleWake { .. } => {}
                output => {
                    if let Some(conn) = &conn {
                        self.perform(conn, output);
                    }
                }
            }
        }
    }

    fn perform(&self, conn: &Conn, output: Output<VideoFrameData>) {
        let io = &conn.io;
        let lp = || conn.room.local_participant();
        match output {
            Output::PushFrame { track, timestamp_us, payload } => {
                io.push(&track, timestamp_us, payload)
            }
            Output::SendPacket { kind, payload, reliable, to } => {
                io.send_packet(OutPacket { kind, payload, reliable, to })
            }
            Output::OpenTrack { track, schema } => io.open(track, schema),
            Output::CloseTrack { track } => io.close(&track),
            Output::Subscribe { peer, track } => io.subscribe(peer, track),
            Output::Unsubscribe { peer, track } => io.unsubscribe(&peer, &track),
            Output::DefineSchema { name, yaml } => {
                let lp = lp();
                tokio::spawn(async move {
                    if let Err(e) = lp.define_schema(schema_id(&name), yaml.to_string()).await {
                        log::warn!("[schema] storing schema '{name}' again failed: {e}");
                    }
                });
            }
            Output::FetchSchema { id, peer, name } => {
                let (lp, this) = (lp(), self.this.clone());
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
            Output::SetPresence { id, presence } => {
                let (lp, this) = (lp(), self.this.clone());
                tokio::spawn(async move {
                    let result = set_attributes(&lp, presence.active_operator_attributes()).await;
                    if let Err(e) = &result {
                        log::warn!("[presence] the active operator was not announced: {e}");
                    }
                    if let Some(shared) = this.upgrade() {
                        shared.step(Input::PresenceSet { id, result });
                    }
                });
            }
            Output::Rpc { id, to, method, payload, timeout } => {
                let mut data = PerformRpcData {
                    destination_identity: to,
                    method,
                    payload,
                    ..Default::default()
                };
                if let Some(timeout) = timeout {
                    data.response_timeout = timeout;
                }
                let (lp, this) = (lp(), self.this.clone());
                tokio::spawn(async move {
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
            _ => {}
        }
    }

    /// Steps the core on an incoming call to one of Portal's own RPC methods.
    async fn serve_rpc(this: Weak<Self>, data: RpcInvocationData) -> RpcOutcome {
        let not_connected = || RpcError::new(RPC_NOT_CONNECTED, "robot not connected");
        let rx = {
            let shared = this.upgrade().ok_or_else(not_connected)?;
            let id = RpcId(shared.next_rpc.fetch_add(1, Ordering::Relaxed));
            let (tx, rx) = oneshot::channel();
            shared.rpc_waiters.lock().insert(id, tx);
            shared.step(Input::RpcRequest(RpcRequest {
                id,
                from: &data.caller_identity,
                payload: &data.payload,
            }));
            rx
        };
        rx.await.unwrap_or_else(|_| Err(not_connected()))
    }

    pub fn presence_changed(
        &self,
        peer: &ParticipantIdentity,
        attributes: &HashMap<String, String>,
    ) {
        let presence = Presence::from_attributes(attributes);
        self.step(Input::PresenceChanged { peer: peer.as_str(), presence });
    }

    fn set_conn(&self, conn: Option<Arc<Conn>>) {
        self.connected.send_replace(conn.is_some());
        *self.conn.lock() = conn;
    }

    /// Ends with `NotConnected` when this peer is not, or stops being, connected.
    pub async fn while_connected<T>(&self, wait: impl Future<Output = T>) -> PortalResult<T> {
        let mut connected = self.connected.subscribe();
        tokio::select! {
            biased;
            // Never an error: `self` owns the sender.
            _ = connected.wait_for(|connected| !connected) => Err(PortalError::NotConnected),
            out = wait => Ok(out),
        }
    }

    /// The server or the network ended the connection: torn down as `disconnect` would, so the
    /// peer can connect again.
    pub async fn connection_lost(&self, lost: ConnectionLost) {
        let ConnectionLost { conn, lifecycle, reason } = lost;
        let Some(lifecycle) = lifecycle.upgrade() else {
            return;
        };
        let mut event_task = lifecycle.lock().await;
        if !self.conn().is_some_and(|current| Arc::ptr_eq(&current, &conn)) {
            return;
        }
        log::warn!("[disconnected] the connection to the room ended: {reason}");
        // The SDK closes the room on its own; this waits for it to finish.
        let _ = conn.room.close().await;
        self.teardown(&mut event_task);
        self.sinks.disconnected.fire(reason, "disconnected");
    }

    fn teardown(&self, event_task: &mut Option<AbortOnDrop>) {
        *event_task = None;
        self.set_conn(None);
        let out = self.produce(|core, _| Ok(core.disconnect()));
        self.execute(out.unwrap_or_default());
        self.video_receivers.lock().clear();
        self.video_publishers.lock().clear();
        self.op_waiters.lock().clear();
        self.rpc_waiters.lock().clear();
        self.synced.send_replace(false);
        self.wake.send_replace(None);
        self.sinks.robot.send_replace(None);
        self.sinks.end_session();
    }
}

pub(crate) struct ConnectionLost {
    pub conn: Arc<Conn>,
    pub lifecycle: Weak<Lifecycle>,
    /// LiveKit's name for it, such as `PARTICIPANT_REMOVED`.
    pub reason: &'static str,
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

/// An RPC this peer offers, declared before `connect`. Unless hidden, it is listed in the schema
/// it stores, so other peers and agents can call it.
pub struct RpcMethod {
    /// Letters, digits, `_` and `-`, at most 64.
    pub name: String,
    pub description: String,
    /// JSON Schema of the payload, a JSON object of the arguments.
    pub params: serde_json::Value,
    /// How long a caller waits; `DEFAULT_RPC_TIMEOUT` is usual.
    pub timeout: Duration,
    /// Left out of the stored schema: it answers a call by name, but no peer sees it.
    pub hidden: bool,
    /// Gets the payload as sent, and the caller's identity to check who may call.
    pub handler: RpcHandler,
}

/// What `Peer::send_telemetry` sends. A `&Values` alone converts into one.
pub struct SendTelemetry<'a> {
    pub values: &'a Values,
    /// Defaults to `get_time_us()`.
    pub timestamp_us: Option<u64>,
}

impl<'a> From<&'a Values> for SendTelemetry<'a> {
    fn from(values: &'a Values) -> Self {
        Self { values, timestamp_us: None }
    }
}

/// A keypoint for `Peer::send_keypoint`.
#[derive(Default)]
pub struct SendKeypoint<'a> {
    pub kind: &'a str,
    pub payload: serde_json::Map<String, Value>,
    /// Where the mark belongs. Defaults to `get_time_us()`.
    pub timestamp_us: Option<u64>,
}

/// A call for `Peer::perform_rpc`.
#[derive(Default)]
pub struct PerformRpc<'a> {
    /// `None` is the robot for an operator or observer, the active operator for the robot,
    /// else the only other Portal peer.
    pub destination: Option<&'a str>,
    pub method: &'a str,
    pub payload: String,
    /// `None` waits the timeout the destination declared for `method`.
    pub timeout: Option<Duration>,
}

/// One participant of a Portal session. `Robot`, `Operator` and `Observer`
/// each wrap one and add what only their role does.
pub struct Peer {
    pub(crate) shared: Arc<Shared>,
    lifecycle: Arc<Lifecycle>,
    // Registered with the room on each connect.
    rpc_handlers: Mutex<HashMap<String, RpcHandler>>,
}

/// An operator or observer, as any other peer sees it. The robot is a `RobotParticipant`.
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

    /// Its `meta` and the RPCs it declared. Empty if its schema could not be read.
    pub fn get_schema(&self) -> &Arc<ParticipantSchema> {
        &self.info.schema
    }

    /// The schema as Portal stored it for the participant.
    pub fn get_raw_schema(&self) -> &str {
        &self.info.yaml
    }

    /// Calls one of its RPCs with a JSON object of arguments; returns the reply parsed from
    /// JSON. Waits the RPC's declared timeout.
    pub async fn call(&self, method: &str, arguments: Value) -> PortalResult<Value> {
        call_peer(&self.peer, CallPeer { to: &self.info.identity, method, arguments }).await
    }

    /// Every RPC it declared as a `{name, description, parameters}` tool definition, each name
    /// after `prefix`.
    pub fn get_rpc_tool_schemas(&self, prefix: &str) -> Vec<Value> {
        rpc_tool_schemas(&self.info.schema.rpcs, prefix)
    }
}

fn participants(shared: &Arc<Shared>, list: &[Arc<ParticipantInfo>]) -> Vec<Participant> {
    let peer = Arc::downgrade(shared);
    list.iter().map(|info| Participant { info: info.clone(), peer: peer.clone() }).collect()
}

pub(crate) struct CallPeer<'a> {
    pub to: &'a str,
    pub method: &'a str,
    pub arguments: Value,
}

pub(crate) async fn call_peer(peer: &Weak<Shared>, call: CallPeer<'_>) -> PortalResult<Value> {
    let CallPeer { to, method, arguments } = call;
    let shared = peer.upgrade().ok_or(PortalError::NotConnected)?;
    let input = |now_us| portal_core::PerformRpc {
        to: Some(to.to_string()),
        method: method.to_string(),
        payload: arguments.to_string(),
        timeout: None,
        now_us,
    };
    let reply = shared.call(|core, now_us| core.perform_rpc(input(now_us))).await?;
    if reply.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&reply).map_err(|e| {
        let message = format!("the reply of {method} is not JSON: {e}");
        PortalError::Rpc(RpcError::new(RPC_APPLICATION_ERROR, message))
    })
}

pub(crate) fn millis(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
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
            conn: Mutex::default(),
            connected: watch::Sender::default(),
            video_publishers: Mutex::default(),
            video_receivers: Mutex::default(),
            wake: watch::Sender::default(),
            synced: watch::Sender::default(),
            rpc_waiters: Mutex::default(),
            op_waiters: Mutex::default(),
            next_rpc: AtomicU64::default(),
            this: this.clone(),
        });
        let mut rpc_handlers = HashMap::new();
        if shared.role() == Role::Robot {
            // The core may hold the call while an unknown caller's role attribute catches up.
            let this = Arc::downgrade(&shared);
            let handler: RpcHandler =
                Arc::new(move |data| Box::pin(Shared::serve_rpc(this.clone(), data)));
            rpc_handlers.insert(SET_ACTIVE_OPERATOR_RPC.to_string(), handler);
        }
        Self { shared, lifecycle: Arc::default(), rpc_handlers: Mutex::new(rpc_handlers) }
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
        self.shared.set_conn(Some(Arc::new(Conn {
            room: room.clone(),
            io: DataIo::new(&lp, Arc::downgrade(&self.shared)),
            runtime: Handle::current(),
        })));

        let shared = &self.shared;
        let joined: PortalResult<()> = async {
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
                shared.video_publishers.lock().insert(video.name.clone(), Arc::new(publisher));
            }
            let synced = shared.with_core(|core, _| core.is_time_synced());
            shared.synced.send_replace(synced);
            Ok(())
        }
        .await;
        if let Err(e) = joined {
            self.shared.teardown(&mut event_task);
            let _ = room.close().await;
            return Err(e);
        }

        let event_loop = EventLoop {
            shared: self.shared.clone(),
            lifecycle: Arc::downgrade(&self.lifecycle),
            events,
            wake: self.shared.wake.subscribe(),
        };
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
        self.shared.teardown(&mut event_task);
        closed
    }

    /// Fires when the server or the network ends the connection, with LiveKit's name for the
    /// reason, such as `PARTICIPANT_REMOVED`. The peer is then disconnected, as after
    /// `disconnect`, and can connect again. Not fired by `disconnect`.
    pub fn on_disconnected(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        self.shared.sinks.disconnected.set(callback);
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
        self.shared.with_core(|core, raw_us| core.time_us(raw_us))
    }

    pub fn is_time_synced(&self) -> bool {
        *self.shared.synced.borrow()
    }

    /// Lossy, and never part of an observation. Fields left out carry
    /// forward their last sent value.
    pub fn send_telemetry<'a>(&self, telemetry: impl Into<SendTelemetry<'a>>) -> PortalResult<()> {
        let SendTelemetry { values, timestamp_us } = telemetry.into();
        self.shared.send(|core, now_us| {
            core.send_telemetry(portal_core::SendTelemetry { values, timestamp_us, now_us })
        })
    }

    pub fn get_telemetry(&self, sender: &str) -> Option<Telemetry> {
        self.shared.sinks.telemetry_by_sender.get(sender)
    }

    pub fn on_telemetry(&self, callback: impl Fn(&Telemetry) + Send + Sync + 'static) {
        self.shared.sinks.telemetry_by_sender.callback.set(callback);
    }

    /// The robot hears only the active operator's actions; an operator or observer what
    /// `Options::action_subscription` selects.
    pub fn on_action(&self, callback: impl Fn(&Action) + Send + Sync + 'static) {
        self.shared
            .sinks
            .action_by_group
            .callback
            .set(move |action: &Arc<Action>| callback(action));
    }

    /// Sends a keypoint to everyone in the room, this peer's own `on_keypoint` included.
    ///
    /// Returns the observers that were present: an empty list means no one
    /// recorded the mark. The encoded keypoint must fit in one data packet
    /// (about 64 KB on a default server).
    pub async fn send_keypoint(&self, keypoint: SendKeypoint<'_>) -> PortalResult<Vec<String>> {
        let SendKeypoint { kind, payload, timestamp_us } = keypoint;
        let conn = self.shared.conn().ok_or(PortalError::NotConnected)?;
        let out = self.shared.produce(|core, now_us| {
            core.send_keypoint(portal_core::SendKeypoint { kind, payload, timestamp_us, now_us })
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
        self.shared.with_core(|core, _| core.active_operator())
    }

    /// Every operator and observer in the room, sorted by identity, each listed once its
    /// schema has arrived. This peer and the robot excluded.
    pub fn get_participants(&self) -> Vec<Participant> {
        participants(&self.shared, &self.shared.sinks.participants.borrow())
    }

    /// Waits for the operator or observer `identity` to join and for its schema.
    /// `NoParticipant` on timeout, `NotConnected` if this peer is not or stops being connected.
    pub async fn find_participant(
        &self,
        identity: &str,
        timeout: Duration,
    ) -> PortalResult<Participant> {
        let mut list = self.shared.sinks.participants.subscribe();
        let found = async {
            // Never an error: `shared` owns the sender.
            let list = list.wait_for(|list| list.iter().any(|p| p.identity == identity)).await;
            list.ok()?.iter().find(|p| p.identity == identity).cloned()
        };
        let found = tokio::time::timeout(timeout, found);
        let info = self.shared.while_connected(found).await?.ok().flatten();
        let info = info.ok_or_else(|| PortalError::NoParticipant(identity.to_string()))?;
        Ok(Participant { info, peer: Arc::downgrade(&self.shared) })
    }

    /// Fires with `get_participants()` when an operator or observer joins (once its schema has
    /// arrived), leaves, or comes back with another schema.
    pub fn on_participants_changed(
        &self,
        callback: impl Fn(&[Participant]) + Send + Sync + 'static,
    ) {
        let peer = Arc::downgrade(&self.shared);
        self.shared.sinks.participants_changed.set(move |list| {
            let Some(shared) = peer.upgrade() else {
                return;
            };
            callback(&participants(&shared, list));
        });
    }

    /// The active operator is not cleared when it leaves, so the same identity resumes control
    /// when it comes back.
    pub fn on_active_operator_changed(
        &self,
        callback: impl Fn(Option<&str>) + Send + Sync + 'static,
    ) {
        self.shared.sinks.active_operator_changed.set(move |id| callback(id.as_deref()));
    }

    /// Before the first `connect`: unless hidden, the RPC is added to the schema this peer stores.
    pub fn register_rpc(&self, method: RpcMethod) -> PortalResult<()> {
        let RpcMethod { name, description, params, timeout, hidden, handler } = method;
        let mut handlers = self.rpc_handlers.lock();
        let rpc = Rpc { name: name.clone(), description, params, timeout, hidden };
        self.shared.with_core(|core, _| core.declare_rpc(rpc))?;
        handlers.insert(name, handler);
        Ok(())
    }

    /// The RPCs this peer declared, hidden ones included.
    pub fn get_rpcs(&self) -> Vec<Rpc> {
        self.shared.with_core(|core, _| core.declared_rpcs().to_vec())
    }

    pub async fn perform_rpc(&self, call: PerformRpc<'_>) -> PortalResult<String> {
        let PerformRpc { destination, method, payload, timeout } = call;
        let input = |now_us| portal_core::PerformRpc {
            to: destination.map(str::to_string),
            method: method.to_string(),
            payload,
            timeout,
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

    /// Since construction.
    pub fn get_metrics(&self) -> PortalMetrics {
        self.shared.with_core(|core, _| core.metrics())
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        // The video receive tasks hold the shared state, so without this a peer
        // dropped while connected would never be freed. The event loop stops
        // with `lifecycle`.
        self.shared.video_receivers.lock().clear();
        let Some(conn) = self.shared.conn.lock().take() else {
            return;
        };
        // Left open, the room would keep this peer in it.
        conn.runtime.clone().spawn(async move {
            let _ = conn.room.close().await;
        });
    }
}
