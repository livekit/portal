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

use std::collections::{BTreeMap, HashMap, HashSet};

use std::time::Duration;

use livekit_portal_core::wire::{GroupKind, TELEMETRY_TRACK, schema_name, track_name};
use livekit_portal_core::{
    ActionSubscription, Connect, DEFAULT_RPC_TIMEOUT, Event, FramePayload, Input, Meta, OpId,
    Options, Output, ParticipantInfo, ParticipantSchema, PerformRpc, PortalCore, PortalError,
    Presence, RemoteCore, RemoteInit, RobotCore, RobotInit, RobotSchema, Role, Rpc, RpcId,
    RpcRequest, SET_ACTIVE_OPERATOR_RPC, SendAction, SendKeypoint, SendState, SendTelemetry,
    SendVideoFrame, Source, Step, TypedValue, Values, View,
};

const MS: u64 = 1_000;
const EPOCH_US: u64 = 1_000_000_000_000;
const LATENCY_US: u64 = 5 * MS;
const VIDEO_LATENCY_US: u64 = 40 * MS;

const YAML: &str = r#"
version: 2
state:
  - group: arm
    rate: 30
    fields: [{ name: j1, dtype: f32 }, { name: j2, dtype: f32 }]
  - group: base
    rate: 10
    max_age_ms: 300
    stall_behavior: hold
    fields: [{ name: vx, dtype: f32 }]
action:
  - group: arm
    rate: 30
    max_age_ms: 100
    fields: [{ name: j1_cmd, dtype: f32 }, { name: j2_cmd, dtype: f32 }]
telemetry:
  - { name: volts, dtype: f32 }
videos:
  - { name: front, codec: h264, rate: 30 }
views:
  - { name: policy, rate: 10, include: [arm, front] }
  - { name: nav, rate: 10, include: [base] }
"#;

#[derive(Debug, Clone, PartialEq)]
struct Frame {
    timestamp_us: u64,
    source: Source,
}

impl FramePayload for Frame {
    fn timestamp_us(&self) -> u64 {
        self.timestamp_us
    }

    fn source(&self) -> Source {
        self.source
    }

    fn set_source(&mut self, source: Source) {
        self.source = source;
    }

    fn size_bytes(&self) -> usize {
        0
    }

    fn placeholder(&self, _track_name: &str, _cached: Option<&Self>) -> Self {
        Frame { timestamp_us: self.timestamp_us, source: Source::Omitted }
    }

    fn blank(_track_name: &str, _width: u32, _height: u32) -> Self {
        Frame { timestamp_us: 0, source: Source::Omitted }
    }
}

type Core = PortalCore<Frame>;

enum Delivery {
    Presence(String, Presence),
    PeerLeft(String),
    TrackPublished { peer: String, track: String, schema: Option<String> },
    TrackUnpublished { peer: String, track: String },
    Frame { peer: String, track: String, timestamp_us: u64, payload: Vec<u8> },
    Packet { kind: livekit_portal_core::Packet, from: String, payload: Vec<u8> },
    Schema { id: OpId, peer: String, name: String, result: Result<String, String> },
    Video { peer: String, track: String, frame: Frame },
    RpcRequest { id: RpcId, method: String, from: String, payload: String },
    RpcResponse { id: OpId, result: Result<String, livekit_portal_core::RpcError> },
    PresenceSet { id: OpId },
}

struct Peer {
    core: Core,
    events: Vec<Event<Frame>>,
    presence: Presence,
    open_tracks: HashMap<String, String>,
    subscriptions: HashSet<(String, String)>,
    wake_us: Option<u64>,
    /// Frames received per `(peer, track)`.
    frames_received: HashMap<(String, String), usize>,
}

#[derive(Default)]
struct Room {
    now_us: u64,
    peers: BTreeMap<String, Peer>,
    queue: Vec<(u64, u64, String, Delivery)>,
    seq: u64,
    blobs: HashMap<(String, String), String>,
    /// RPCs awaiting a reply: who called, their id for it, and who was called.
    rpcs: HashMap<RpcId, (String, OpId, String)>,
    next_rpc: u64,
    /// Random latency and loss, for `randomized_rooms_settle`.
    chaos: Option<Chaos>,
    /// The robot's active operator, as its `ActiveOperatorChanged` events tell it.
    robot_pointer: Option<String>,
    /// Calls to a declared RPC that reached its handler.
    handled: Vec<Handled>,
    /// Schema fetches asked for, per peer fetched.
    fetches: HashMap<String, usize>,
    /// Per peer, how far its clock runs ahead of the room's.
    skews: HashMap<String, i64>,
    /// Peers whose link is down: who joins and leaves, and schemas, are lost on the way to them.
    down: HashSet<String>,
}

struct Joining<'a> {
    id: &'a str,
    core: Core,
    /// The robot's pointer, as its token seeds it.
    active_operator: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq)]
struct Handled {
    callee: String,
    method: String,
    caller: String,
}

/// xorshift64*: deterministic, so a failing seed replays.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

struct Chaos {
    rng: Rng,
    /// Ordered channels deliver in order: the last arrival per receiver and channel.
    last_at: HashMap<(String, &'static str), u64>,
}

impl Room {
    fn new() -> Self {
        Self { now_us: EPOCH_US, ..Default::default() }
    }

    fn robot(&mut self, id: &str, yaml: &str) {
        let core = RobotCore::new(RobotInit { yaml: yaml.into(), options: Options::default() });
        self.join(id, Core::Robot(core.unwrap()));
    }

    fn remote(&mut self, id: &str, role: Role, options: Options) {
        self.remote_with_meta(id, role, Meta::new(), options);
    }

    fn remote_with_meta(&mut self, id: &str, role: Role, meta: Meta, options: Options) {
        let init = RemoteInit { role, options: Options { meta, ..options } };
        self.join(id, Core::Remote(RemoteCore::new(init).unwrap()));
    }

    fn join(&mut self, id: &str, core: Core) {
        self.enter(Joining { id, core, active_operator: None });
    }

    fn enter(&mut self, joining: Joining<'_>) {
        let Joining { id, mut core, active_operator } = joining;
        if matches!(core, Core::Robot(_)) {
            self.robot_pointer = None;
        }
        let peers = self.peers.iter().map(|(p, peer)| (p.clone(), peer.presence.clone())).collect();
        let connect = Connect {
            local_peer: id.into(),
            active_operator: active_operator.map(str::to_string),
            peers,
            now_us: self.local_us(id),
        };
        let out = core.connect(connect).unwrap();
        let presence = core.local_presence();
        let others: Vec<String> = self.peers.keys().cloned().collect();
        for other in &others {
            self.send(other, Delivery::Presence(id.into(), presence.clone()));
            let tracks: Vec<(String, String)> =
                self.peers[other].open_tracks.iter().map(|(t, s)| (t.clone(), s.clone())).collect();
            for (track, schema) in tracks {
                let published =
                    Delivery::TrackPublished { peer: other.clone(), track, schema: Some(schema) };
                self.send(id, published);
            }
        }
        self.peers.insert(
            id.into(),
            Peer {
                core,
                events: Vec::new(),
                presence,
                open_tracks: HashMap::new(),
                subscriptions: HashSet::new(),
                wake_us: None,
                frames_received: HashMap::new(),
            },
        );
        self.execute(id, out);
    }

    /// What was on its way to `id` about who is in the room is lost, until `restore_link`.
    fn drop_link(&mut self, id: &str) {
        self.down.insert(id.to_string());
        self.queue.retain(|(_, _, to, delivery)| to != id || !lost_while_down(delivery));
    }

    fn restore_link(&mut self, id: &str) {
        self.down.remove(id);
        let peers = self
            .peers
            .iter()
            .filter(|(p, _)| *p != id)
            .map(|(p, peer)| (p.clone(), peer.presence.clone()))
            .collect();
        self.step(id, Input::LinkRestored { peers });
    }

    fn leave(&mut self, id: &str) {
        self.down.remove(id);
        if matches!(self.peers.remove(id).map(|p| p.core), Some(Core::Robot(_))) {
            self.robot_pointer = None;
        }
        self.blobs.retain(|(peer, _), _| peer != id);
        self.queue.retain(|(_, _, to, _)| to != id);
        let pending: Vec<RpcId> = self.rpcs.keys().copied().collect();
        for rpc in pending {
            let (caller, op, callee) = self.rpcs[&rpc].clone();
            if caller == id {
                self.rpcs.remove(&rpc);
            } else if callee == id {
                self.rpcs.remove(&rpc);
                self.send(&caller, Delivery::RpcResponse { id: op, result: Err(recipient_gone()) });
            }
        }
        for other in self.peers.keys().cloned().collect::<Vec<_>>() {
            self.peers.get_mut(&other).unwrap().subscriptions.retain(|(peer, _)| peer != id);
            self.send(&other, Delivery::PeerLeft(id.into()));
        }
    }

    fn send(&mut self, to: &str, delivery: Delivery) {
        if self.down.contains(to) && lost_while_down(&delivery) {
            return;
        }
        let latency = match delivery {
            Delivery::Video { .. } => VIDEO_LATENCY_US,
            _ => LATENCY_US,
        };
        let mut at = self.now_us + latency;
        if let Some(chaos) = &mut self.chaos {
            // Media and lossy data may drop and reorder; signalling, packets and RPC arrive in
            // order on their own channel.
            let channel = match delivery {
                Delivery::Frame { .. } | Delivery::Video { .. } => None,
                Delivery::Packet { .. } => Some("packet"),
                Delivery::RpcRequest { .. } | Delivery::RpcResponse { .. } => Some("rpc"),
                Delivery::Schema { .. } => Some("schema"),
                _ => Some("signal"),
            };
            if channel.is_none() && chaos.rng.chance(5) {
                return;
            }
            at += chaos.rng.below(30 * MS);
            if let Some(channel) = channel {
                let last = chaos.last_at.entry((to.to_string(), channel)).or_default();
                at = at.max(*last);
                *last = at;
            }
        }
        self.seq += 1;
        self.queue.push((at, self.seq, to.into(), delivery));
    }

    /// Now on `id`'s own clock.
    fn local_us(&self, id: &str) -> u64 {
        self.now_us.saturating_add_signed(self.skews.get(id).copied().unwrap_or(0))
    }

    fn core(&mut self, id: &str) -> &mut Core {
        &mut self.peers.get_mut(id).unwrap().core
    }

    fn events(&mut self, id: &str) -> Vec<Event<Frame>> {
        std::mem::take(&mut self.peers.get_mut(id).unwrap().events)
    }

    fn execute(&mut self, from: &str, out: Vec<Output<Frame>>) {
        for output in out {
            let others: Vec<String> = self.peers.keys().filter(|p| *p != from).cloned().collect();
            match output {
                Output::DefineSchema { name, yaml } => {
                    self.blobs.insert((from.into(), name), yaml.to_string());
                }
                Output::FetchSchema { id, peer, name } => {
                    *self.fetches.entry(peer.clone()).or_default() += 1;
                    let found = self.blobs.get(&(peer.clone(), name.clone())).cloned();
                    let result = found.ok_or_else(|| "no such blob".to_string());
                    self.send(from, Delivery::Schema { id, peer, name, result });
                }
                Output::OpenTrack { track, schema } => {
                    let peer = self.peers.get_mut(from).unwrap();
                    peer.open_tracks.insert(track.clone(), schema.clone());
                    for other in others {
                        let published = Delivery::TrackPublished {
                            peer: from.into(),
                            track: track.clone(),
                            schema: Some(schema.clone()),
                        };
                        self.send(&other, published);
                    }
                }
                Output::CloseTrack { track } => {
                    self.peers.get_mut(from).unwrap().open_tracks.remove(&track);
                    for other in others {
                        let key = (from.to_string(), track.clone());
                        self.peers.get_mut(&other).unwrap().subscriptions.remove(&key);
                        let unpublished =
                            Delivery::TrackUnpublished { peer: from.into(), track: track.clone() };
                        self.send(&other, unpublished);
                    }
                }
                Output::PushFrame { track, timestamp_us, payload } => {
                    if !self.peers[from].open_tracks.contains_key(&track) {
                        continue;
                    }
                    for other in others {
                        let key = (from.to_string(), track.clone());
                        if !self.peers[&other].subscriptions.contains(&key) {
                            continue;
                        }
                        let frame = Delivery::Frame {
                            peer: from.into(),
                            track: track.clone(),
                            timestamp_us,
                            payload: payload.clone(),
                        };
                        self.send(&other, frame);
                    }
                }
                Output::Subscribe { peer, track } => {
                    self.peers.get_mut(from).unwrap().subscriptions.insert((peer, track));
                }
                Output::Unsubscribe { peer, track } => {
                    self.peers.get_mut(from).unwrap().subscriptions.remove(&(peer, track));
                }
                Output::SendPacket { kind, payload, to, .. } => {
                    for other in others.into_iter().filter(|o| to.as_ref().is_none_or(|to| to == o))
                    {
                        let packet =
                            Delivery::Packet { kind, from: from.into(), payload: payload.clone() };
                        self.send(&other, packet);
                    }
                }
                Output::SetPresence { id, presence } => {
                    self.peers.get_mut(from).unwrap().presence = presence.clone();
                    for other in others {
                        self.send(&other, Delivery::Presence(from.into(), presence.clone()));
                    }
                    if let Some(id) = id {
                        self.send(from, Delivery::PresenceSet { id });
                    }
                }
                Output::Rpc { id, to, method, payload, .. } => {
                    if !self.peers.contains_key(&to) {
                        let gone = Delivery::RpcResponse { id, result: Err(recipient_gone()) };
                        self.send(from, gone);
                        continue;
                    }
                    let rpc = RpcId(self.next_rpc);
                    self.next_rpc += 1;
                    self.rpcs.insert(rpc, (from.into(), id, to.clone()));
                    let request =
                        Delivery::RpcRequest { id: rpc, method, from: from.into(), payload };
                    self.send(&to, request);
                }
                Output::RpcReply { id, result } => {
                    if let Some((caller, op, _)) = self.rpcs.remove(&id) {
                        self.send(&caller, Delivery::RpcResponse { id: op, result });
                    }
                }
                Output::Emit(event) => {
                    let peer = self.peers.get_mut(from).unwrap();
                    if let (Core::Robot(_), Event::ActiveOperatorChanged(pointer)) =
                        (&peer.core, &event)
                    {
                        self.robot_pointer = pointer.clone();
                    }
                    peer.events.push(event)
                }
                Output::ScheduleWake { at_us } => {
                    let skew = self.skews.get(from).copied().unwrap_or(0);
                    let at_us = at_us.map(|at| at.saturating_add_signed(-skew));
                    self.peers.get_mut(from).unwrap().wake_us = at_us;
                }
            }
        }
    }

    fn run_for(&mut self, duration_us: u64) {
        let end_us = self.now_us + duration_us;
        let (mut steps_at, mut last_us) = (0u32, self.now_us);
        loop {
            if self.now_us == last_us {
                steps_at += 1;
                assert!(steps_at < 100_000, "the room is stuck at {}", self.now_us);
            } else {
                (steps_at, last_us) = (0, self.now_us);
            }
            let next_delivery = self.queue.iter().map(|(at, seq, ..)| (*at, *seq)).min();
            let next_wake =
                self.peers.iter().filter_map(|(id, p)| p.wake_us.map(|at| (at, id.clone()))).min();
            let delivery_first = match (next_delivery, &next_wake) {
                (Some((at, _)), Some((wake, _))) => at <= *wake,
                (Some(_), None) => true,
                _ => false,
            };
            if delivery_first {
                let (at, seq) = next_delivery.unwrap();
                if at > end_us {
                    break;
                }
                let index = self.queue.iter().position(|(_, s, ..)| *s == seq).unwrap();
                let (_, _, to, delivery) = self.queue.swap_remove(index);
                self.now_us = self.now_us.max(at);
                self.deliver(&to, delivery);
            } else if let Some((at, id)) = next_wake.filter(|(at, _)| *at <= end_us) {
                self.now_us = self.now_us.max(at);
                self.peers.get_mut(&id).unwrap().wake_us = None;
                self.step(&id, Input::Wake);
            } else {
                break;
            }
        }
        self.now_us = end_us;
    }

    fn step(&mut self, id: &str, input: Input<'_, Frame>) {
        let now_us = self.local_us(id);
        let Some(peer) = self.peers.get_mut(id) else {
            return;
        };
        let out = peer.core.handle(Step { input, now_us });
        self.execute(id, out);
    }

    fn deliver(&mut self, to: &str, delivery: Delivery) {
        match delivery {
            Delivery::Presence(peer, presence) => {
                self.step(to, Input::PresenceChanged { peer: &peer, presence })
            }
            Delivery::PeerLeft(peer) => self.step(to, Input::PeerLeft { peer: &peer }),
            Delivery::TrackPublished { peer, track, schema } => {
                let input =
                    Input::TrackPublished { peer: &peer, track: &track, schema: schema.as_deref() };
                self.step(to, input)
            }
            Delivery::TrackUnpublished { peer, track } => {
                self.step(to, Input::TrackUnpublished { peer: &peer, track: &track })
            }
            Delivery::Frame { peer, track, timestamp_us, payload } => {
                if let Some(receiver) = self.peers.get_mut(to) {
                    *receiver.frames_received.entry((peer.clone(), track.clone())).or_default() +=
                        1;
                }
                let input = Input::Frame {
                    peer: &peer,
                    track: &track,
                    timestamp_us: Some(timestamp_us),
                    payload: &payload,
                };
                self.step(to, input)
            }
            Delivery::Packet { kind, from, payload } => {
                self.step(to, Input::Packet { kind, from: &from, payload: &payload })
            }
            Delivery::Schema { id, peer, name, result } => {
                let result = result.as_deref().map_err(|e| e.clone());
                self.step(to, Input::Schema { id, peer: &peer, name: &name, result })
            }
            Delivery::Video { peer, track, frame } => {
                self.step(to, Input::VideoFrame { peer: &peer, track: &track, frame })
            }
            Delivery::RpcRequest { id, method, from, payload } => {
                let Some(callee) = self.peers.get(to) else {
                    return;
                };
                // A declared RPC is the driver's: it runs the handler.
                if callee.core.declared_rpcs().iter().any(|rpc| rpc.name == method) {
                    self.handled.push(Handled {
                        callee: to.into(),
                        method: method.clone(),
                        caller: from.clone(),
                    });
                    let result = Ok(format!("{method} done"));
                    self.execute(to, vec![Output::RpcReply { id, result }]);
                    return;
                }
                let request = RpcRequest { id, method: &method, from: &from, payload: &payload };
                self.step(to, Input::RpcRequest(request))
            }
            Delivery::RpcResponse { id, result } => {
                self.step(to, Input::RpcResponse { id, result })
            }
            Delivery::PresenceSet { id } => {
                self.step(to, Input::PresenceSet { id, result: Ok(()) })
            }
        }
    }

    fn send_state(&mut self, robot: &str, values: &Values) {
        let now_us = self.local_us(robot);
        let input = SendState { values, group: None, timestamp_us: None, now_us };
        let out = self.core(robot).robot().unwrap().send_state(input).unwrap();
        self.execute(robot, out);
    }

    fn send_video(&mut self, robot: &str, track: &str) {
        let now_us = self.local_us(robot);
        let input = SendVideoFrame { track, timestamp_us: None, now_us };
        let Some(timestamp_us) = self.core(robot).robot().unwrap().send_video_frame(input).unwrap()
        else {
            return;
        };
        for other in self.peers.keys().filter(|p| *p != robot).cloned().collect::<Vec<_>>() {
            let frame = Frame { timestamp_us, source: Source::Live };
            let video = Delivery::Video { peer: robot.into(), track: track.into(), frame };
            self.send(&other, video);
        }
    }

    fn send_action(&mut self, operator: &str, values: &Values) -> Result<(), PortalError> {
        let now_us = self.local_us(operator);
        let input =
            SendAction { values, group: None, timestamp_us: None, in_reply_to_ts_us: None, now_us };
        let out = self.core(operator).remote().unwrap().send_action(input)?;
        self.execute(operator, out);
        Ok(())
    }

    fn set_active_operator(&mut self, from: &str, identity: &str) {
        self.point(from, Some(identity));
    }

    /// `from` moves the robot's pointer to `identity`.
    fn point(&mut self, from: &str, identity: Option<&str>) {
        let now_us = self.local_us(from);
        let identity = identity.map(str::to_string);
        let out = match self.core(from) {
            Core::Robot(robot) => robot.set_active_operator(identity, now_us).unwrap().1,
            Core::Remote(remote) => remote.set_active_operator(identity, now_us).unwrap().1,
        };
        self.execute(from, out);
    }

    fn stream(&mut self, robot: &str, duration_us: u64) {
        let end_us = self.now_us + duration_us;
        let mut tick = 0u64;
        while self.now_us < end_us {
            let t = (self.now_us - EPOCH_US) as f32 / 1e6;
            self.send_state(robot, &state(t));
            if tick.is_multiple_of(3) {
                self.send_video(robot, "front");
            }
            tick += 1;
            self.run_for(10 * MS);
        }
    }
}

/// Who joined or left, and schema fetches.
fn lost_while_down(delivery: &Delivery) -> bool {
    matches!(delivery, Delivery::Presence(..) | Delivery::PeerLeft(_) | Delivery::Schema { .. })
}

fn recipient_gone() -> livekit_portal_core::RpcError {
    livekit_portal_core::RpcError::new(1503, "recipient disconnected", None)
}

fn values(pairs: &[(&str, f32)]) -> Values {
    pairs.iter().map(|(k, v)| (k.to_string(), TypedValue::F32(*v))).collect()
}

fn state(t: f32) -> Values {
    values(&[("j1", t), ("j2", -t), ("vx", 2.0 * t)])
}

fn action(v: f32) -> Values {
    values(&[("j1_cmd", v), ("j2_cmd", v)])
}

fn observations(
    events: &[Event<Frame>],
    view: &str,
) -> Vec<livekit_portal_core::Observation<Frame>> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Observation(o) if &*o.view == view => Some(o.clone()),
            _ => None,
        })
        .collect()
}

fn actions(events: &[Event<Frame>]) -> Vec<livekit_portal_core::Action> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Action(a) => Some(a.clone()),
            _ => None,
        })
        .collect()
}

fn pair(options: Options) -> Room {
    let mut room = Room::new();
    room.robot("robot", YAML);
    room.remote("op", Role::Operator, options);
    room.run_for(100 * MS);
    room
}

#[test]
fn an_operator_fetches_the_schema_and_gets_the_robots_views() {
    let mut room = pair(Options::default());
    let events = room.events("op");
    let Some(Event::RobotChanged(Some(info))) =
        events.iter().find(|e| matches!(e, Event::RobotChanged(_)))
    else {
        panic!("no robot: {events:?}");
    };
    assert_eq!(info.identity, "robot");
    assert_eq!(info.schema_name, schema_name(YAML));
    assert_eq!(&*info.yaml, YAML, "the yaml arrives as written");
    assert_eq!(info.schema.state.len(), 2);

    room.stream("robot", 1_000 * MS);
    let events = room.events("op");
    let policy = observations(&events, "policy");
    let nav = observations(&events, "nav");
    // Thinning keeps samples at least 80% of a period apart, so a 100 Hz loop feeds a 10 Hz group
    // every 80 ms: up to 12.5 Hz.
    assert!((8..=13).contains(&policy.len()), "policy is a 10 Hz view, got {}", policy.len());
    assert!((8..=13).contains(&nav.len()), "nav is a 10 Hz view, got {}", nav.len());

    for o in &policy {
        let arm = &o.groups["arm"];
        assert_eq!(arm.timestamp_us, o.timestamp_us, "the view ticks on arm");
        assert_eq!(arm.source, Source::Live);
        let frame = &o.frames["front"];
        assert!(frame.timestamp_us <= o.timestamp_us, "newest frame at or before T");
        assert!(o.timestamp_us - frame.timestamp_us < 40 * MS);
        assert!(!o.groups.contains_key("base"));
    }
    let TypedValue::F32(j1) = policy[3].groups["arm"].values["j1"] else {
        panic!("j1 keeps its dtype");
    };
    assert!(j1 > 0.0);
}

#[test]
fn a_peer_subscribes_only_to_the_groups_its_views_read() {
    let mut room = Room::new();
    room.robot("robot", YAML);
    room.remote("op", Role::Operator, Options::default());
    room.run_for(100 * MS);
    let view = View { name: "nav".into(), rate: 10.0, include: vec!["base".into()], tick: None };
    let out = room.core("op").remote().unwrap().add_view(view).unwrap();
    room.execute("op", out);
    let view =
        View { name: "policy".into(), rate: 10.0, include: vec!["front".into()], tick: None };
    let out = room.core("op").remote().unwrap().add_view(view).unwrap();
    room.execute("op", out);
    room.run_for(20 * MS);
    room.peers.get_mut("op").unwrap().frames_received.clear();

    room.stream("robot", 500 * MS);
    let received = &room.peers["op"].frames_received;
    let arm = ("robot".to_string(), track_name(GroupKind::State, "arm"));
    let base = ("robot".to_string(), track_name(GroupKind::State, "base"));
    assert!(!received.contains_key(&arm), "nothing reads arm: {received:?}");
    assert!(received[&base] >= 4);

    let out = room.core("op").remote().unwrap().set_raw_state(true);
    room.execute("op", out);
    room.stream("robot", 300 * MS);
    assert!(room.peers["op"].frames_received.contains_key(&arm), "raw state reads every group");
}

#[test]
fn a_track_published_again_is_subscribed_again() {
    let mut room = Room::new();
    room.robot("robot", YAML);
    room.remote("op", Role::Operator, Options::default());
    room.run_for(100 * MS);
    let track = track_name(GroupKind::State, "arm");
    let key = ("robot".to_string(), track.clone());
    assert!(room.peers["op"].subscriptions.contains(&key));

    // The driver drops its reader when a track is announced again; the core must ask once more.
    let schema = room.peers["robot"].open_tracks[&track].clone();
    let now_us = room.now_us;
    let input = Input::TrackPublished { peer: "robot", track: &track, schema: Some(&schema) };
    let out = room.core("op").handle(Step { input, now_us });
    let again = |o: &Output<Frame>| matches!(o, Output::Subscribe { track: t, .. } if *t == track);
    assert!(out.iter().any(again), "{out:?}");
}

#[test]
fn a_quiet_group_is_held_then_marked() {
    let mut room = pair(Options::default());
    let view = View {
        name: "both".into(),
        rate: 30.0,
        include: vec!["arm".into(), "base".into()],
        tick: None,
    };
    let out = room.core("op").remote().unwrap().add_view(view).unwrap();
    room.execute("op", out);
    room.stream("robot", 300 * MS);
    room.events("op");

    // Only arm keeps flowing; base has max_age 300 ms and `hold`.
    let arm_only = |t: f32| values(&[("j1", t), ("j2", t)]);
    for i in 0..80 {
        room.send_state("robot", &arm_only(i as f32));
        room.run_for(10 * MS);
    }
    let both = observations(&room.events("op"), "both");
    let sources: Vec<Source> = both.iter().map(|o| o.groups["base"].source).collect();
    assert_eq!(sources.first(), Some(&Source::Live));
    assert_eq!(sources.last(), Some(&Source::Held));
    let held = both.iter().find(|o| o.groups["base"].source == Source::Held).unwrap();
    assert!(held.timestamp_us - held.groups["base"].timestamp_us > 300 * MS);
    assert!(room.core("op").get_metrics().sync.held_observations_emitted > 0);
}

#[test]
fn the_robot_executes_only_the_active_operator() {
    let mut room = pair(Options::default());
    room.remote("shadow", Role::Operator, Options::default());
    room.run_for(100 * MS);

    room.send_action("op", &action(1.0)).unwrap();
    room.run_for(20 * MS);
    assert!(actions(&room.events("robot")).is_empty(), "nobody is active yet");

    room.set_active_operator("robot", "op");
    room.run_for(20 * MS);
    assert_eq!(room.core("shadow").get_active_operator().as_deref(), Some("op"));
    room.run_for(40 * MS);
    room.send_action("op", &action(2.0)).unwrap();
    room.send_action("shadow", &action(9.0)).unwrap();
    room.run_for(20 * MS);
    let got = actions(&room.events("robot"));
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].sender.as_str(), got[0].group.as_str(), got[0].active), ("op", "arm", true));
    assert_eq!(got[0].values["j1_cmd"], TypedValue::F32(2.0));
}

#[test]
fn get_action_is_a_deadman_per_group() {
    let mut room = pair(Options::default());
    room.set_active_operator("robot", "op");
    room.run_for(20 * MS);
    room.send_action("op", &action(1.0)).unwrap();
    room.run_for(20 * MS);
    let now_us = room.now_us;
    let latest = room.core("robot").robot().unwrap().get_action(now_us);
    assert_eq!(latest["arm"].values["j2_cmd"], TypedValue::F32(1.0));
    // arm's max_age is 100 ms.
    room.run_for(100 * MS);
    let now_us = room.now_us;
    assert!(room.core("robot").robot().unwrap().get_action(now_us).is_empty());
}

#[test]
fn an_action_stamped_in_the_future_still_ages_out() {
    let mut room = pair(Options::default());
    room.set_active_operator("robot", "op");
    room.run_for(20 * MS);
    // An operator whose clock runs ahead, sending before its first sync.
    let (now_us, values) = (room.now_us, action(1.0));
    let input = SendAction {
        values: &values,
        group: None,
        timestamp_us: Some(now_us + 3_600_000 * MS),
        in_reply_to_ts_us: None,
        now_us,
    };
    let out = room.core("op").remote().unwrap().send_action(input).unwrap();
    room.execute("op", out);
    room.run_for(20 * MS);
    let now_us = room.now_us;
    assert_eq!(room.core("robot").robot().unwrap().get_action(now_us).len(), 1);
    room.run_for(100 * MS);
    let now_us = room.now_us;
    assert!(room.core("robot").robot().unwrap().get_action(now_us).is_empty());
}

#[test]
fn pointer_writes_land_one_at_a_time_in_the_order_asked() {
    let mut room = pair(Options::default());
    let now_us = room.now_us;
    let writes = |out: &[Output<Frame>]| {
        out.iter().filter(|o| matches!(o, Output::SetPresence { .. })).count()
    };
    let robot = room.core("robot").robot().unwrap();
    let (_, claim) = robot.set_active_operator(Some("op".into()), now_us).unwrap();
    let (_, clear) = robot.set_active_operator(None, now_us).unwrap();
    assert_eq!((writes(&claim), writes(&clear)), (1, 0), "the second waits for the first");
    room.execute("robot", claim);
    room.execute("robot", clear);
    room.run_for(40 * MS);

    assert_eq!(room.core("robot").get_active_operator(), None);
    assert_eq!(room.core("op").get_active_operator(), None);
    let changes: Vec<_> = room
        .events("robot")
        .into_iter()
        .filter_map(|e| match e {
            Event::ActiveOperatorChanged(id) => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(changes, [Some("op".to_string()), None]);
}

#[test]
fn a_camera_is_only_the_robots() {
    let mut room = pair(Options::default());
    room.run_for(100 * MS);
    room.events("op");
    let frames = |room: &mut Room| {
        let events = room.events("op");
        events.iter().filter(|e| matches!(e, Event::VideoFrame { .. })).count()
    };
    let frame = Frame { timestamp_us: room.now_us, source: Source::Live };
    for peer in ["intruder", "robot"] {
        let video =
            Delivery::Video { peer: peer.into(), track: "front".into(), frame: frame.clone() };
        room.send("op", video);
        room.run_for(50 * MS);
        assert_eq!(frames(&mut room), usize::from(peer == "robot"), "from {peer}");
    }
}

#[test]
fn a_pointer_asked_for_before_the_robot_arrives_waits_for_it() {
    let mut room = Room::new();
    room.remote("op", Role::Operator, Options::default());
    room.remote("recorder", Role::Observer, Options::default());
    room.run_for(10 * MS);
    room.set_active_operator("recorder", "op");
    room.run_for(500 * MS);
    room.robot("robot", YAML);
    room.run_for(200 * MS);
    assert_eq!(room.core("robot").get_active_operator().as_deref(), Some("op"));
    assert!(
        room.events("recorder").iter().any(|e| matches!(e, Event::RpcResult { result: Ok(_), .. }))
    );
}

#[test]
fn a_pointer_with_no_robot_to_ask_fails_after_a_while() {
    let mut room = Room::new();
    room.remote("recorder", Role::Observer, Options::default());
    room.run_for(10 * MS);
    room.set_active_operator("recorder", "op");
    room.run_for(1000 * MS);
    assert!(room.events("recorder").iter().all(|e| !matches!(e, Event::RpcResult { .. })));
    room.run_for(1000 * MS);
    let failed = room.events("recorder").into_iter().find_map(|e| match e {
        Event::RpcResult { result: Err(e), .. } => Some(PortalError::from(e)),
        _ => None,
    });
    assert!(matches!(failed, Some(PortalError::NoRobot)), "{failed:?}");
}

#[test]
fn an_observer_hands_control_over_and_sees_every_action() {
    let options = Options { action_subscription: ActionSubscription::All, ..Options::default() };
    let mut room = pair(Options::default());
    room.remote("shadow", Role::Operator, Options::default());
    room.remote("recorder", Role::Observer, options);
    room.run_for(100 * MS);

    room.set_active_operator("recorder", "op");
    room.run_for(50 * MS);
    assert_eq!(room.core("robot").get_active_operator().as_deref(), Some("op"));
    assert!(
        room.events("recorder").iter().any(|e| matches!(e, Event::RpcResult { result: Ok(_), .. }))
    );

    room.send_action("op", &action(1.0)).unwrap();
    room.send_action("shadow", &action(2.0)).unwrap();
    room.run_for(20 * MS);
    let mut seen: Vec<(String, bool)> =
        actions(&room.events("recorder")).into_iter().map(|a| (a.sender, a.active)).collect();
    seen.sort();
    assert_eq!(seen, [("op".to_string(), true), ("shadow".to_string(), false)]);

    let observer_sends = room.send_action("recorder", &action(1.0));
    assert!(matches!(observer_sends, Err(PortalError::WrongRole(Role::Observer))));
}

#[test]
fn a_non_portal_peer_cannot_steer() {
    let mut room = pair(Options::default());
    let rpc = RpcId(999);
    room.rpcs.insert(rpc, ("op".into(), OpId(7), "robot".into()));
    let request =
        RpcRequest { id: rpc, method: SET_ACTIVE_OPERATOR_RPC, from: "stranger", payload: "op" };
    room.step("robot", Input::RpcRequest(request));
    room.run_for(2_000 * MS);
    assert_eq!(room.core("robot").get_active_operator(), None);
}

#[test]
fn a_disconnect_clears_the_pointer_and_says_so() {
    for id in ["robot", "op"] {
        let mut room = pair(Options::default());
        room.set_active_operator("robot", "op");
        room.run_for(50 * MS);
        let core = room.core(id);
        let cleared = core
            .disconnect()
            .into_iter()
            .any(|o| matches!(o, Output::Emit(Event::ActiveOperatorChanged(None))));
        assert!(cleared, "{id}");
        assert_eq!(core.get_active_operator(), None, "{id}");
    }
}

#[test]
fn a_late_joiner_and_a_restarted_robot() {
    let mut room = pair(Options::default());
    room.stream("robot", 200 * MS);
    room.remote("late", Role::Observer, Options::default());
    room.stream("robot", 500 * MS);
    assert!(observations(&room.events("late"), "policy").len() >= 3);

    room.leave("robot");
    room.run_for(50 * MS);
    let events = room.events("op");
    assert!(events.iter().any(|e| matches!(e, Event::RobotChanged(None))), "{events:?}");
    assert!(matches!(room.send_action("op", &action(1.0)), Err(PortalError::NoRobot)));

    let other =
        "version: 2\nstate:\n  - { group: leg, rate: 20, fields: [{ name: knee, dtype: f32 }] }\n";
    room.robot("robot", other);
    room.run_for(100 * MS);
    let events = room.events("op");
    let Some(Event::RobotChanged(Some(info))) =
        events.iter().find(|e| matches!(e, Event::RobotChanged(Some(_))))
    else {
        panic!("the new schema did not arrive: {events:?}");
    };
    assert_eq!(info.schema_name, schema_name(other));
    for i in 0..20 {
        room.send_state("robot", &values(&[("knee", i as f32)]));
        room.run_for(50 * MS);
    }
    let default_view = observations(&room.events("op"), "default");
    assert!(default_view.len() >= 15, "{}", default_view.len());
    assert!(default_view[0].groups.contains_key("leg"));
}

fn policy_meta() -> Meta {
    let meta = serde_json::json!({ "description": "A pick and place policy.", "arms": 2 });
    meta.as_object().unwrap().clone()
}

fn rpc(name: &str) -> Rpc {
    Rpc {
        name: name.into(),
        description: format!("Run {name}."),
        params: serde_json::json!({
            "type": "object",
            "properties": { "x": { "type": "number" } },
            "required": ["x"],
        }),
        timeout: DEFAULT_RPC_TIMEOUT,
        hidden: false,
    }
}

fn remote_core(role: Role, meta: Meta) -> Core {
    let init = RemoteInit { role, options: Options { meta, ..Options::default() } };
    Core::Remote(RemoteCore::new(init).unwrap())
}

fn robot_core(yaml: &str) -> Core {
    Core::Robot(
        RobotCore::new(RobotInit { yaml: yaml.into(), options: Options::default() }).unwrap(),
    )
}

/// The policy, with `run_task` declared in code.
fn policy_core(role: Role) -> Core {
    let mut core = remote_core(role, policy_meta());
    core.declare_rpc(rpc("run_task")).unwrap();
    core
}

fn own_yaml(core: &mut Core) -> String {
    core.remote().unwrap().own_schema().0.to_string()
}

/// Each participant `id` lists: identity, role and declared RPCs.
fn listed(room: &mut Room, id: &str) -> Vec<(String, Role, Vec<String>)> {
    let participants = room.core(id).get_participants();
    let rpcs = |p: &ParticipantInfo| p.schema.rpcs.iter().map(|r| r.name.clone()).collect();
    participants.iter().map(|p| (p.identity.clone(), p.role, rpcs(p))).collect()
}

fn participants_changed(events: &[Event<Frame>]) -> Vec<Vec<String>> {
    let identities = |list: &[std::sync::Arc<ParticipantInfo>]| {
        list.iter().map(|p| p.identity.clone()).collect::<Vec<_>>()
    };
    events
        .iter()
        .filter_map(|e| match e {
            Event::ParticipantsChanged(list) => Some(identities(list)),
            _ => None,
        })
        .collect()
}

#[test]
fn operators_and_observers_describe_themselves_to_every_peer() {
    let mut room = Room::new();
    room.robot("robot", YAML);
    room.remote("human", Role::Operator, Options::default());
    let mut policy = policy_core(Role::Operator);
    assert_eq!(policy.declared_rpcs(), [rpc("run_task")]);
    let stored = own_yaml(&mut policy);
    room.join("policy", policy);
    room.remote("recorder", Role::Observer, Options::default());
    room.run_for(100 * MS);

    let everyone = [
        ("human".to_string(), Role::Operator, vec![]),
        ("policy".to_string(), Role::Operator, vec!["run_task".to_string()]),
        ("recorder".to_string(), Role::Observer, vec![]),
    ];
    for reader in ["robot", "human", "policy", "recorder"] {
        let expected: Vec<_> = everyone.iter().filter(|(id, ..)| id != reader).cloned().collect();
        assert_eq!(listed(&mut room, reader), expected, "as {reader} sees the room");
    }
    let policy = room.core("human").get_participants()[0].clone();
    assert_eq!(policy.schema.meta, policy_meta());
    assert_eq!(&*policy.yaml, stored);
    assert_eq!(policy.schema.rpcs, [rpc("run_task")]);

    room.events("human");
    room.leave("policy");
    room.run_for(100 * MS);
    assert_eq!(listed(&mut room, "human").len(), 1);
    assert_eq!(participants_changed(&room.events("human")), [["recorder"]]);
}

#[test]
fn meta_is_stored_on_one_line_and_a_bare_peer_has_an_empty_schema() {
    let mut policy = policy_core(Role::Observer);
    let stored = own_yaml(&mut policy);
    let meta = r#"meta: {"description":"A pick and place policy.","arms":2}"#;
    let head = format!("# Written by Portal\nversion: 2\n{meta}\nrpcs:\n  - {{");
    assert!(stored.starts_with(&head), "{stored}");
    assert!(!stored.contains("role"), "{stored}");

    let mut bare = remote_core(Role::Operator, Meta::new());
    let stored = own_yaml(&mut bare);
    assert_eq!(stored, "# Written by Portal\nversion: 2\nmeta: {}\n");
    assert_eq!(bare.local_presence().schema, Some(schema_name(&stored)));

    let mut room = Room::new();
    room.join("bare", bare);
    room.remote("reader", Role::Observer, Options::default());
    room.run_for(100 * MS);
    let seen = room.core("reader").get_participants()[0].clone();
    assert_eq!(
        (seen.identity.as_str(), seen.role, &*seen.yaml),
        ("bare", Role::Operator, &*stored)
    );
    assert_eq!(*seen.schema, ParticipantSchema::default());

    let huge = serde_json::json!({ "notes": "x".repeat(60_000) });
    let meta = huge.as_object().unwrap().clone();
    let init = RemoteInit { role: Role::Operator, options: Options { meta, ..Options::default() } };
    let error = RemoteCore::<Frame>::new(init).err().unwrap().to_string();
    assert!(error.contains("over the 50000 byte limit"), "{error}");
}

/// The list changes when a participant's schema arrives, not when its presence does; when it
/// rejoins with another schema; and when it leaves.
#[test]
fn the_participant_list_changes_on_schema_arrival_and_leave() {
    let mut first = policy_core(Role::Operator);
    let mut second = remote_core(Role::Operator, Meta::new());
    let (first_yaml, second_yaml) = (own_yaml(&mut first), own_yaml(&mut second));
    let (first, second) = (first.local_presence(), second.local_presence());

    let mut obs = remote_core(Role::Observer, Meta::new());
    let now_us = EPOCH_US;
    let connect =
        Connect { local_peer: "obs".into(), active_operator: None, peers: vec![], now_us };
    obs.connect(connect).unwrap();
    let step = |obs: &mut Core, input: Input<'_, Frame>| {
        let (mut fetch, mut events) = (None, Vec::new());
        for output in obs.handle(Step { input, now_us }) {
            match output {
                Output::FetchSchema { id, .. } => fetch = Some(id),
                Output::Emit(event) => events.push(event),
                _ => {}
            }
        }
        (fetch, participants_changed(&events))
    };

    let mut lists = Vec::new();
    for (presence, yaml) in [(first, first_yaml), (second, second_yaml)] {
        let name = presence.schema.clone().unwrap();
        let (fetch, changed) = step(&mut obs, Input::PresenceChanged { peer: "policy", presence });
        assert!(changed.is_empty(), "listed before its schema arrived");
        let id = fetch.expect("a fetch");
        let answer = Input::Schema { id, peer: "policy", name: &name, result: Ok(&yaml) };
        assert_eq!(step(&mut obs, answer).1, [["policy"]]);
        lists.push(obs.get_participants()[0].clone());
    }
    assert_eq!(lists[0].schema.meta, policy_meta());
    assert_eq!(*lists[1].schema, ParticipantSchema::default());
    assert_eq!(step(&mut obs, Input::PeerLeft { peer: "policy" }).1, [Vec::<String>::new()]);
    assert!(obs.get_participants().is_empty());
}

/// A fetch the driver retried until the peer left can fail after the peer rejoined and was
/// fetched again; the stale failure must not stand for the new fetch.
#[test]
fn a_failure_from_before_a_rejoin_does_not_stand() {
    let robot_presence = robot_core(YAML).local_presence();
    let mut policy = policy_core(Role::Observer);
    let observer_yaml = own_yaml(&mut policy);
    let policy_presence = policy.local_presence();
    let policy_name = policy_presence.schema.clone().unwrap();

    let mut obs = remote_core(Role::Observer, Meta::new());
    let now_us = EPOCH_US;
    let connect =
        Connect { local_peer: "obs".into(), active_operator: None, peers: vec![], now_us };
    obs.connect(connect).unwrap();
    let mut events = Vec::new();
    let mut step = |obs: &mut Core, input: Input<'_, Frame>| -> HashMap<String, OpId> {
        let mut fetches = HashMap::new();
        for output in obs.handle(Step { input, now_us }) {
            match output {
                Output::FetchSchema { id, peer, .. } => {
                    fetches.insert(peer, id);
                }
                Output::Emit(event) => events.push(event),
                _ => {}
            }
        }
        fetches
    };
    let joins = [("robot", robot_presence.clone()), ("policy", policy_presence.clone())];
    let mut before = HashMap::new();
    for (peer, presence) in joins.clone() {
        before.extend(step(&mut obs, Input::PresenceChanged { peer, presence }));
    }
    step(&mut obs, Input::PeerLeft { peer: "robot" });
    step(&mut obs, Input::PeerLeft { peer: "policy" });
    let mut after = HashMap::new();
    for (peer, presence) in joins {
        after.extend(step(&mut obs, Input::PresenceChanged { peer, presence }));
    }
    let robot_name = schema_name(YAML);
    let gone = || Err("no such blob".to_string());
    let answers = [
        (before["robot"], "robot", &robot_name, gone()),
        (before["policy"], "policy", &policy_name, gone()),
        (after["robot"], "robot", &robot_name, Ok(YAML.to_string())),
        (after["policy"], "policy", &policy_name, Ok(observer_yaml)),
    ];
    for (id, peer, name, result) in &answers {
        let result = result.as_deref().map_err(Clone::clone);
        step(&mut obs, Input::Schema { id: *id, peer, name, result });
    }
    assert!(events.iter().any(|e| matches!(e, Event::RobotChanged(Some(_)))));
    let listed = obs.get_participants();
    assert_eq!(listed[0].schema.rpcs, [rpc("run_task")], "listed without its schema");
}

/// No expected schema: one operator takes each robot in turn, whatever its groups.
#[test]
fn an_operator_takes_robots_with_different_schemas() {
    let mut room = Room::new();
    room.remote("op", Role::Operator, Options::default());
    let other = YAML.replace("{ name: vx, dtype: f32 }", "{ name: vx, dtype: f64 }");
    let legs = "version: 2\naction:\n  - { group: leg, fields: [{ name: knee, dtype: f32 }] }\n";
    for yaml in [YAML, other.as_str(), legs] {
        room.robot("robot", yaml);
        room.run_for(100 * MS);
        let events = room.events("op");
        let Some(Event::RobotChanged(Some(info))) =
            events.iter().find(|e| matches!(e, Event::RobotChanged(Some(_))))
        else {
            panic!("not taken: {events:?}");
        };
        assert_eq!(&*info.yaml, yaml);
        let fields = &info.schema.action[0].fields;
        let action: Vec<_> = fields.iter().map(|f| (f.name.as_str(), 1.0)).collect();
        room.send_action("op", &values(&action)).unwrap();
        room.leave("robot");
        room.run_for(100 * MS);
        assert!(room.events("op").iter().any(|e| matches!(e, Event::RobotChanged(None))));
    }
}

/// A robot whose schema cannot be used is reported nowhere and fetched once per announcement.
#[test]
fn an_unusable_robot_schema_is_fetched_once_per_announcement() {
    let mut room = Room::new();
    room.robot("robot", YAML);
    let key = ("robot".to_string(), schema_name(YAML));
    room.blobs.insert(key, "version: 2\n".to_string());
    room.remote("op", Role::Operator, Options::default());
    room.run_for(100 * MS);
    assert!(!room.events("op").iter().any(|e| matches!(e, Event::RobotChanged(_))));
    assert!(room.core("op").remote().unwrap().robot().is_none());
    assert_eq!(room.fetches["robot"], 1);

    // The robot's presence changes, its schema does not.
    room.set_active_operator("robot", "op");
    room.run_for(100 * MS);
    assert_eq!(room.core("op").get_active_operator().as_deref(), Some("op"));
    assert_eq!(room.fetches["robot"], 1);

    room.leave("robot");
    room.robot("robot", YAML);
    room.run_for(100 * MS);
    assert!(room.events("op").iter().any(|e| matches!(e, Event::RobotChanged(Some(_)))));
    assert_eq!(room.fetches["robot"], 2);
}

#[test]
fn a_robot_that_leaves_before_its_schema_arrives_was_never_reported() {
    let mut room = Room::new();
    room.robot("robot", YAML);
    room.remote("op", Role::Operator, Options::default());
    // The schema fetch is still in flight.
    room.leave("robot");
    room.step("op", Input::PeerLeft { peer: "robot" });
    room.run_for(100 * MS);
    let events = room.events("op");
    assert!(!events.iter().any(|e| matches!(e, Event::RobotChanged(_))), "{events:?}");
}

#[test]
fn a_pointer_write_pending_at_disconnect_is_answered() {
    let mut room = pair(Options::default());
    let now_us = room.now_us;
    let robot = room.core("robot").robot().unwrap();
    let (claim, _) = robot.set_active_operator(Some("op".into()), now_us).unwrap();
    let (clear, _) = robot.set_active_operator(None, now_us).unwrap();
    let results: Vec<_> = robot
        .disconnect()
        .into_iter()
        .filter_map(|o| match o {
            Output::Emit(Event::RpcResult { id, result: Err(e) }) => Some((id, e.code)),
            _ => None,
        })
        .collect();
    assert_eq!(results, [(claim, 2001), (clear, 2001)]);
}

#[test]
fn timestamps_at_the_end_of_time_do_not_overflow() {
    let mut room = pair(Options::default());
    let now_us = room.now_us;
    let robot = room.core("robot").robot().unwrap();
    let values = state(1.0);
    for _ in 0..2 {
        let input =
            SendState { values: &values, group: None, timestamp_us: Some(u64::MAX), now_us };
        robot.send_state(input).unwrap();
        let input = SendVideoFrame { track: "front", timestamp_us: Some(u64::MAX), now_us };
        robot.send_video_frame(input).unwrap();
    }
}

#[test]
fn telemetry_flows_between_every_peer() {
    let mut room = pair(Options::default());
    room.remote("recorder", Role::Observer, Options::default());
    room.run_for(100 * MS);
    for (from, volts) in [("robot", 12.0), ("op", 5.0)] {
        let now_us = room.now_us;
        let values = values(&[("volts", volts)]);
        let input = SendTelemetry { values: &values, timestamp_us: None, now_us };
        let out = room.core(from).send_telemetry(input).unwrap();
        room.execute(from, out);
    }
    room.run_for(20 * MS);
    let mut seen: Vec<(String, TypedValue)> = room
        .events("recorder")
        .into_iter()
        .filter_map(|e| match e {
            Event::Telemetry(t) => Some((t.sender, t.values["volts"])),
            _ => None,
        })
        .collect();
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        seen,
        [("op".to_string(), TypedValue::F32(5.0)), ("robot".to_string(), TypedValue::F32(12.0))]
    );
    assert!(room.peers["recorder"].subscriptions.contains(&("op".into(), TELEMETRY_TRACK.into())));
}

#[test]
fn keypoints_and_rpc_reach_the_obvious_peer() {
    let mut room = pair(Options::default());
    let now_us = room.now_us;
    let keypoint =
        SendKeypoint { kind: "grasp", payload: Default::default(), timestamp_us: None, now_us };
    let out = room.core("op").send_keypoint(keypoint).unwrap();
    room.execute("op", out);

    let rpc = PerformRpc {
        to: None,
        method: "estop".into(),
        payload: "".into(),
        timeout_ms: None,
        now_us,
    };
    let (id, out) = room.core("op").perform_rpc(rpc).unwrap();
    room.execute("op", out);
    room.run_for(30 * MS);

    assert!(
        room.events("robot")
            .iter()
            .any(|e| matches!(e, Event::Keypoint(k) if k.kind == "grasp" && k.sender == "op"))
    );
    // The core answers only Portal's own methods; an app method is the driver's.
    let events = room.events("op");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::RpcResult { id: got, result: Err(_) } if *got == id)),
        "{events:?}"
    );
}

#[test]
fn clocks_sync_to_the_robot() {
    let mut room = pair(Options::default());
    room.run_for(3_000 * MS);
    assert!(room.core("op").is_time_synced());
    assert!(room.core("op").get_metrics().rtt.pongs_received > 0);
}

/// Random joins, leaves, sends, pointer changes, RPCs and views, over random latency and
/// loss. Once the room goes quiet, every peer agrees on who is there and every call is
/// answered once. `PORTAL_RANDOM_SEEDS` runs more seeds.
#[test]
fn randomized_rooms_settle() {
    let seeds: u64 =
        std::env::var("PORTAL_RANDOM_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(200);
    let mut handled = 0;
    for seed in 0..seeds {
        eprintln!("seed {seed}");
        let room = random_room(seed);
        handled += room.handled.iter().filter(|h| h.method == "drive").count();
    }
    eprintln!("`drive`: {handled} calls handled");
    assert!(handled > 0, "no call reached `drive`");
}

/// The robot of `random_room`, with an RPC declared in code.
fn driving_robot() -> Core {
    let mut robot = robot_core(YAML);
    robot.declare_rpc(rpc("drive")).unwrap();
    robot
}

fn random_room(seed: u64) -> Room {
    const REMOTES: [(&str, Role); 3] =
        [("op1", Role::Operator), ("op2", Role::Operator), ("obs", Role::Observer)];
    let mut rng = Rng::new(seed);
    let mut room = Room::new();
    room.chaos = Some(Chaos { rng: Rng::new(seed ^ 0xABCD), last_at: HashMap::new() });
    // The calls each peer made, by the core it made them on.
    let mut calls: HashMap<String, Vec<OpId>> = HashMap::new();
    let mut observed: HashMap<(String, String), u64> = HashMap::new();
    // The meta each remote joined with last: a rejoin may bring another schema.
    let mut metas: HashMap<String, Meta> = HashMap::new();

    for _ in 0..150 {
        let present: Vec<String> = room.peers.keys().cloned().collect();
        let pick =
            |rng: &mut Rng, from: &[String]| from[rng.below(from.len() as u64) as usize].clone();
        let now_us = room.now_us;
        match rng.below(10) {
            0 => {
                if room.peers.contains_key("robot") {
                    room.leave("robot");
                } else {
                    room.join("robot", driving_robot());
                }
                calls.remove("robot");
            }
            1 => {
                let (id, role) = REMOTES[rng.below(3) as usize];
                if room.peers.contains_key(id) {
                    room.leave(id);
                } else {
                    let all = ActionSubscription::All;
                    let subscription = if rng.chance(50) { all } else { ActionSubscription::None };
                    let mut meta = Meta::new();
                    if rng.chance(50) {
                        meta.insert("generation".into(), rng.below(3).into());
                    }
                    metas.insert(id.to_string(), meta.clone());
                    room.remote_with_meta(
                        id,
                        role,
                        meta,
                        Options { action_subscription: subscription, ..Options::default() },
                    );
                }
                calls.remove(id);
            }
            2 if room.peers.contains_key("robot") => {
                let t = (now_us - EPOCH_US) as f32 / 1e6;
                room.send_state("robot", &state(t));
                if rng.chance(50) {
                    room.send_video("robot", "front");
                }
            }
            3 => {
                for op in ["op1", "op2"] {
                    if room.peers.contains_key(op) {
                        let _ = room.send_action(op, &action(rng.below(100) as f32));
                    }
                }
            }
            4 if !present.is_empty() => {
                let from = pick(&mut rng, &present);
                let identity = ["op1", "op2", ""][rng.below(3) as usize];
                let identity = (!identity.is_empty()).then(|| identity.to_string());
                let made = match room.core(&from) {
                    Core::Robot(robot) => robot.set_active_operator(identity, now_us),
                    Core::Remote(remote) => remote.set_active_operator(identity, now_us),
                };
                if let Ok((id, out)) = made {
                    calls.entry(from.clone()).or_default().push(id);
                    room.execute(&from, out);
                }
            }
            5 if !present.is_empty() => {
                let from = pick(&mut rng, &present);
                let to = if rng.chance(50) { None } else { Some(pick(&mut rng, &present)) };
                let methods = ["estop", "portal.set_active_operator", "ping", "drive", "drive"];
                let method = methods[rng.below(5) as usize];
                let rpc = PerformRpc {
                    to,
                    method: method.into(),
                    payload: String::new(),
                    timeout_ms: None,
                    now_us,
                };
                if let Ok((id, out)) = room.core(&from).perform_rpc(rpc) {
                    calls.entry(from.clone()).or_default().push(id);
                    room.execute(&from, out);
                }
            }
            6 if !present.is_empty() => {
                let from = pick(&mut rng, &present);
                let Ok(remote) = room.core(&from).remote() else { continue };
                let name = if rng.chance(50) { "probe" } else { "policy" };
                let made = if rng.chance(50) {
                    let include = vec![["arm", "base", "front"][rng.below(3) as usize].to_string()];
                    let view = View {
                        name: name.into(),
                        rate: [5.0, 30.0, 0.5][rng.below(3) as usize],
                        include,
                        tick: None,
                    };
                    remote.add_view(view)
                } else {
                    remote.remove_view(name)
                };
                if let Ok(out) = made {
                    // A replaced view is a new one: its first observation may be older.
                    observed.remove(&(from.clone(), name.to_string()));
                    room.execute(&from, out);
                }
            }
            7 if !present.is_empty() => {
                let id = pick(&mut rng, &present);
                match room.down.contains(&id) {
                    true => room.restore_link(&id),
                    false => room.drop_link(&id),
                }
            }
            _ => room.run_for(rng.below(60 * MS)),
        }
        for (id, peer) in &mut room.peers {
            for event in &peer.events {
                if let Event::Observation(o) = event {
                    let last = observed.entry((id.clone(), o.view.to_string())).or_default();
                    assert!(
                        o.timestamp_us > *last,
                        "seed {seed}: {id}'s view {} went back",
                        o.view
                    );
                    *last = o.timestamp_us;
                }
            }
            peer.events.retain(|e| {
                matches!(
                    e,
                    Event::RpcResult { .. }
                        | Event::RobotChanged(_)
                        | Event::ParticipantsChanged(_)
                        | Event::ActiveOperatorChanged(_)
                )
            });
        }
        observed.retain(|(id, _), _| room.peers.contains_key(id));
        // The robot a remote works with is the robot in its roster.
        for (id, peer) in &mut room.peers {
            let roster = peer.core.robot_identity();
            let Ok(remote) = peer.core.remote() else { continue };
            if let Some(robot) = remote.robot() {
                assert_eq!(roster.as_ref(), Some(&robot.identity), "seed {seed}: {id}");
            }
        }
    }

    for id in room.down.clone() {
        room.restore_link(&id);
    }
    room.run_for(5_000 * MS);

    let robot = room.peers.contains_key("robot");
    let pointer = robot.then(|| room.peers["robot"].core.get_active_operator()).flatten();
    // Every peer lists every operator and observer but itself, with the meta it joined with.
    let mut remotes: Vec<_> =
        REMOTES.iter().filter(|(id, _)| room.peers.contains_key(*id)).collect();
    remotes.sort_by_key(|(id, _)| *id);
    for (id, peer) in &room.peers {
        let expected: Vec<_> = remotes
            .iter()
            .filter(|(other, _)| other != id)
            .map(|(other, role)| (other.to_string(), *role, metas[*other].clone()))
            .collect();
        let listed: Vec<_> = peer
            .core
            .get_participants()
            .iter()
            .map(|p| (p.identity.clone(), p.role, p.schema.meta.clone()))
            .collect();
        assert_eq!(listed, expected, "seed {seed}: {id} lists the wrong participants");
        let last = peer.events.iter().rev().find_map(|e| match e {
            Event::ParticipantsChanged(list) => Some(list.clone()),
            _ => None,
        });
        assert_eq!(
            last.unwrap_or_default(),
            peer.core.get_participants(),
            "seed {seed}: {id} was last told of another list"
        );
    }
    // The pointer may name an operator who left: it resumes on reconnect.
    for (id, peer) in &room.peers {
        let answered: Vec<OpId> = peer
            .events
            .iter()
            .filter_map(|e| match e {
                Event::RpcResult { id, .. } => Some(*id),
                _ => None,
            })
            .collect();
        for call in calls.get(id).into_iter().flatten() {
            let times = answered.iter().filter(|a| *a == call).count();
            assert_eq!(times, 1, "seed {seed}: {id}'s call {call:?} was answered {times} times");
        }
        if id == "robot" {
            continue;
        }
        let expected = robot.then(|| "robot".to_string());
        assert_eq!(peer.core.robot_identity(), expected, "seed {seed}: {id} sees the wrong robot");
        let last_robot = peer.events.iter().rev().find_map(|e| match e {
            Event::RobotChanged(info) => Some(info.as_ref().map(|i| i.identity.clone())),
            _ => None,
        });
        assert_eq!(
            last_robot.flatten(),
            expected,
            "seed {seed}: {id} was last told of the wrong robot: {:?}",
            peer.events.iter().filter(|e| matches!(e, Event::RobotChanged(_))).collect::<Vec<_>>()
        );
        if robot {
            assert_eq!(
                peer.core.get_active_operator(),
                pointer,
                "seed {seed}: {id} disagrees on the pointer"
            );
        }
    }
    room
}

#[test]
fn rpcs_declared_in_code_are_added_to_the_stored_schema() {
    // No trailing newline, and a comment last.
    let written = "version: 2\n# the arm\nstate:\n  - { name: j1, dtype: f32 } # rad";
    let mut robot = robot_core(written);
    let Core::Robot(core) = &robot else { unreachable!() };
    assert_eq!((&**core.yaml(), core.schema_name()), (written, schema_name(written).as_str()));

    robot.declare_rpc(rpc("move_to")).unwrap();
    let Core::Robot(core) = &robot else { unreachable!() };
    let stored = core.yaml().to_string();
    let entry = r#"{"name":"move_to","description":"Run move_to.","params":{"type":"object","properties":{"x":{"type":"number"}},"required":["x"]},"timeout":10}"#;
    assert_eq!(
        stored,
        format!("{written}\n\n# Added by Portal from the robot's code.\nrpcs:\n  - {entry}\n")
    );
    assert_eq!(core.schema_name(), schema_name(&stored));
    assert_ne!(core.schema_name(), schema_name(written));
    assert_eq!(RobotSchema::parse(&stored).unwrap().rpcs, [rpc("move_to")]);
    assert_eq!(core.schema().rpcs, [rpc("move_to")]);
    assert_eq!(core.schema().state[0].fields[0].name, "j1");

    // Any change to an RPC is a new schema.
    for changed in [
        Rpc { timeout: Duration::from_secs(2), ..rpc("move_to") },
        Rpc { description: "Other.".into(), ..rpc("move_to") },
        rpc("move_by"),
    ] {
        let mut other = robot_core(written);
        other.declare_rpc(changed).unwrap();
        let Core::Robot(other) = &other else { unreachable!() };
        assert_ne!(other.schema_name(), schema_name(&stored));
    }

    let error = robot.declare_rpc(Rpc { description: "Again.".into(), ..rpc("move_to") });
    assert_eq!(error.unwrap_err().to_string(), "RPC `move_to` is declared twice");
    let Core::Robot(core) = &robot else { unreachable!() };
    assert_eq!(&**core.yaml(), stored, "a refused RPC changes nothing");

    robot.declare_rpc(rpc("stop")).unwrap();
    let Core::Robot(core) = &robot else { unreachable!() };
    let stored = core.yaml().to_string();
    let names: Vec<_> = core.schema().rpcs.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["move_to", "stop"]);
    assert_eq!(stored.matches("# Added by Portal").count(), 1);

    // The final text is what is stored and announced.
    let connect = Connect {
        local_peer: "robot".into(),
        active_operator: None,
        peers: vec![],
        now_us: EPOCH_US,
    };
    let out = robot.connect(connect).unwrap();
    let defined = out.iter().find_map(|o| match o {
        Output::DefineSchema { name, yaml } => Some((name.clone(), yaml.to_string())),
        _ => None,
    });
    assert_eq!(defined, Some((schema_name(&stored), stored.clone())));
    assert_eq!(robot.local_presence().schema, Some(schema_name(&stored)));
    let tagged = out.iter().find_map(|o| match o {
        Output::OpenTrack { schema, .. } => Some(schema.clone()),
        _ => None,
    });
    assert_eq!(tagged, Some(schema_name(&stored)));
}

#[test]
fn rpc_names_are_checked_when_declared() {
    // The rule itself is the wire's: `rpc_names_are_tool_names`.
    let mut robot = robot_core(YAML);
    let error = robot.declare_rpc(rpc("arm.move_to")).unwrap_err().to_string();
    assert_eq!(error, "RPC name `arm.move_to`: use letters, digits, `_` and `-`, at most 64");
    robot.declare_rpc(rpc(&"x".repeat(64))).unwrap();
    robot.declare_rpc(rpc("A-b_9")).unwrap();
    let error = robot.declare_rpc(Rpc { params: serde_json::json!([]), ..rpc("go") });
    assert!(error.unwrap_err().to_string().contains("JSON Schema object"));
    assert_eq!(robot.declared_rpcs().len(), 2);
}

#[test]
fn rpcs_are_declared_before_connect_and_never_in_the_yaml() {
    let refused = "`rpcs` is not a schema section: declare RPCs in code";
    let with_rpcs = format!("{YAML}rpcs:\n  - {{ name: go }}\n");
    let error = RobotCore::<Frame>::new(RobotInit { yaml: with_rpcs, options: Options::default() });
    assert!(error.err().unwrap().to_string().contains(refused));

    for mut core in [robot_core(YAML), remote_core(Role::Operator, Meta::new())] {
        let connect = Connect {
            local_peer: "me".into(),
            active_operator: None,
            peers: vec![],
            now_us: EPOCH_US,
        };
        core.connect(connect).unwrap();
        let error = core.declare_rpc(rpc("late")).unwrap_err();
        assert_eq!(error.to_string(), "RPCs are declared before connect");
        core.disconnect();
        assert!(matches!(core.declare_rpc(rpc("late")), Err(PortalError::RpcAfterConnect)));
        assert!(core.declared_rpcs().is_empty());
    }
}

#[test]
fn rpcs_declared_in_code_are_added_to_an_operators_schema() {
    for role in [Role::Operator, Role::Observer] {
        let mut room = Room::new();
        room.robot("robot", YAML);
        let mut policy = remote_core(role, Meta::new());
        let bare = own_yaml(&mut policy);
        policy.declare_rpc(rpc("run_task")).unwrap();
        let (yaml, schema) = policy.remote().unwrap().own_schema();
        assert!(yaml.starts_with(&format!("{bare}rpcs:\n  - {{\"name\":\"run_task\"")), "{yaml}");
        assert_eq!(schema.rpcs, [rpc("run_task")]);
        assert_eq!(ParticipantSchema::parse(&yaml).unwrap(), *schema);
        assert_eq!(policy.local_presence().schema, Some(schema_name(&yaml)));
        room.join("policy", policy);
        room.remote("reader", Role::Observer, Options::default());
        room.run_for(100 * MS);

        let seen = &room.core("reader").get_participants()[0];
        assert_eq!((seen.identity.as_str(), seen.role, &*seen.yaml), ("policy", role, &*yaml));
        assert_eq!(seen.schema.rpc_tools()[0]["name"], "run_task");
    }
}

#[test]
fn hidden_rpcs_are_declared_but_left_out_of_the_stored_schema() {
    let stored = |core: &Core| match core {
        Core::Robot(robot) => robot.yaml().to_string(),
        Core::Remote(remote) => remote.own_schema().0.to_string(),
    };
    let cores = || [robot_core(YAML), remote_core(Role::Operator, Meta::new())];
    for (mut core, mut listed_only) in cores().into_iter().zip(cores()) {
        let hidden = Rpc { hidden: true, ..rpc("secret") };
        core.declare_rpc(rpc("go")).unwrap();
        core.declare_rpc(hidden.clone()).unwrap();
        listed_only.declare_rpc(rpc("go")).unwrap();
        assert_eq!(stored(&core), stored(&listed_only));
        assert_eq!(core.local_presence().schema, listed_only.local_presence().schema);
        assert_eq!(core.declared_rpcs(), [rpc("go"), hidden]);

        // Hidden and listed share one set of names.
        for clash in [rpc("secret"), Rpc { hidden: true, ..rpc("go") }] {
            let error = core.declare_rpc(clash).unwrap_err().to_string();
            assert!(error.ends_with("is declared twice"), "{error}");
        }
    }
}

#[test]
fn a_call_waits_the_timeout_its_destination_declared() {
    let mut room = Room::new();
    let mut robot = robot_core(YAML);
    robot.declare_rpc(Rpc { timeout: Duration::from_millis(2500), ..rpc("home") }).unwrap();
    room.join("robot", robot);
    room.join("policy", policy_core(Role::Operator));
    room.remote("op", Role::Operator, Options::default());
    room.run_for(100 * MS);

    let mut timeout_of = |from: &str, to: Option<&str>, method: &str, timeout_ms| {
        let now_us = room.now_us;
        let to = to.map(str::to_string);
        let rpc =
            PerformRpc { to, method: method.into(), payload: "{}".into(), timeout_ms, now_us };
        let (_, out) = room.core(from).perform_rpc(rpc).unwrap();
        out.iter()
            .find_map(|o| match o {
                Output::Rpc { timeout_ms, .. } => Some(*timeout_ms),
                _ => None,
            })
            .expect("an rpc")
    };
    assert_eq!(timeout_of("op", None, "home", None), Some(2500));
    assert_eq!(timeout_of("op", None, "home", Some(40)), Some(40));
    assert_eq!(timeout_of("op", None, "undeclared", None), None);
    assert_eq!(timeout_of("op", Some("policy"), "run_task", None), Some(10_000));
    assert_eq!(timeout_of("robot", Some("policy"), "run_task", None), Some(10_000));
}

fn active_changes(events: &[Event<Frame>]) -> Vec<Option<String>> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::ActiveOperatorChanged(id) => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// The robot, two operators and an observer.
fn full_room() -> Room {
    let mut room = pair(Options::default());
    room.remote("shadow", Role::Operator, Options::default());
    room.remote("recorder", Role::Observer, Options::default());
    room.run_for(100 * MS);
    room
}

#[test]
fn any_peer_with_a_role_moves_the_pointer() {
    let everyone = ["robot", "op", "shadow", "recorder"];
    for mover in everyone {
        let mut room = full_room();
        for target in [Some("shadow"), None] {
            room.point(mover, target);
            room.run_for(100 * MS);
            for peer in everyone {
                let seen = room.core(peer).get_active_operator();
                assert_eq!(seen.as_deref(), target, "{mover} moved it, {peer} disagrees");
            }
        }
    }
}

#[test]
fn a_pointer_change_is_announced_once_to_every_peer() {
    let mut room = full_room();
    for peer in ["robot", "op", "recorder"] {
        room.events(peer);
    }
    room.point("recorder", Some("op"));
    room.run_for(100 * MS);
    for _ in 0..2 {
        room.point("robot", None);
        room.run_for(100 * MS);
    }
    for peer in ["robot", "op", "recorder"] {
        let changes = active_changes(&room.events(peer));
        assert_eq!(changes, [Some("op".to_string()), None], "as {peer} heard it");
    }
}

#[test]
fn the_pointer_survives_its_operator_leaving() {
    let mut room = pair(Options::default());
    room.set_active_operator("robot", "op");
    room.run_for(50 * MS);
    room.leave("op");
    room.run_for(100 * MS);
    assert_eq!(room.core("robot").get_active_operator().as_deref(), Some("op"));

    room.remote("op", Role::Operator, Options::default());
    room.run_for(100 * MS);
    assert_eq!(room.core("op").get_active_operator().as_deref(), Some("op"));
    room.events("robot");
    room.send_action("op", &action(7.0)).unwrap();
    room.run_for(20 * MS);
    let got = actions(&room.events("robot"));
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].values["j1_cmd"], TypedValue::F32(7.0));
}

#[test]
fn a_token_seeds_the_robots_pointer() {
    let mut room = Room::new();
    room.enter(Joining { id: "robot", core: robot_core(YAML), active_operator: Some("op") });
    assert_eq!(room.core("robot").get_active_operator().as_deref(), Some("op"));
    room.remote("op", Role::Operator, Options::default());
    room.run_for(100 * MS);
    assert_eq!(room.core("op").get_active_operator().as_deref(), Some("op"));
    room.send_action("op", &action(1.0)).unwrap();
    room.run_for(20 * MS);
    assert_eq!(actions(&room.events("robot")).len(), 1);
}

/// Before its `max_age`: the action goes because of who sent it, not because it aged.
#[test]
fn an_action_goes_when_its_sender_leaves_or_loses_control() {
    for leaves in [true, false] {
        let mut room = full_room();
        room.set_active_operator("robot", "op");
        room.run_for(20 * MS);
        room.send_action("op", &action(1.0)).unwrap();
        room.run_for(20 * MS);
        let now_us = room.now_us;
        assert!(!room.core("robot").robot().unwrap().get_action(now_us).is_empty());
        match leaves {
            true => room.leave("op"),
            false => room.set_active_operator("robot", "shadow"),
        }
        room.run_for(20 * MS);
        let now_us = room.now_us;
        let left = room.core("robot").robot().unwrap().get_action(now_us);
        assert!(left.is_empty(), "the sender left: {leaves}");
    }
}

#[test]
fn an_action_already_too_old_on_arrival_is_dropped() {
    let mut room = pair(Options::default());
    room.set_active_operator("robot", "op");
    room.run_for(20 * MS);
    room.events("robot");
    let (now_us, values) = (room.now_us, action(1.0));
    let input = SendAction {
        values: &values,
        group: None,
        // arm's max_age is 100 ms.
        timestamp_us: Some(now_us - 200 * MS),
        in_reply_to_ts_us: None,
        now_us,
    };
    let out = room.core("op").remote().unwrap().send_action(input).unwrap();
    room.execute("op", out);
    room.run_for(20 * MS);
    assert!(actions(&room.events("robot")).is_empty());
    let now_us = room.now_us;
    assert!(room.core("robot").robot().unwrap().get_action(now_us).is_empty());
    assert_eq!(room.core("robot").get_metrics().transport.actions_dropped_stale, 1);
}

/// From the robot: to `to`, else the active operator, else the only other peer.
#[test]
fn a_call_without_a_destination_goes_to_the_obvious_peer() {
    /// Operators in the room, the pointer, and where the call goes or why it cannot.
    type Case<'a> = (&'a [&'a str], Option<&'a str>, Result<&'a str, &'a str>);
    let cases: [Case; 4] = [
        (&[], None, Err("NoPeer")),
        (&["op1"], None, Ok("op1")),
        (&["op1", "op2"], None, Err("AmbiguousPeer")),
        (&["op1", "op2"], Some("op2"), Ok("op2")),
    ];
    for (operators, pointer, expected) in cases {
        let mut room = Room::new();
        room.robot("robot", YAML);
        for op in operators {
            room.remote(op, Role::Operator, Options::default());
        }
        room.run_for(100 * MS);
        if let Some(pointer) = pointer {
            room.set_active_operator("robot", pointer);
            room.run_for(20 * MS);
        }
        let now_us = room.now_us;
        let rpc = PerformRpc {
            to: None,
            method: "go".into(),
            payload: "".into(),
            timeout_ms: None,
            now_us,
        };
        let to = room.core("robot").perform_rpc(rpc).map(|(_, out)| {
            out.into_iter()
                .find_map(|o| match o {
                    Output::Rpc { to, .. } => Some(to),
                    _ => None,
                })
                .expect("an rpc")
        });
        let to = to.map_err(|e| format!("{e:?}"));
        let expected = expected.map(str::to_string).map_err(str::to_string);
        assert_eq!(to, expected, "with {operators:?} and the pointer on {pointer:?}");
    }
}

fn keypoints(events: &[Event<Frame>]) -> Vec<livekit_portal_core::Keypoint> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Keypoint(k) => Some(k.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_keypoint_reaches_every_peer_and_its_sender() {
    let mut room = full_room();
    let everyone = ["robot", "op", "shadow", "recorder"];
    for peer in everyone {
        room.events(peer);
    }
    assert_eq!(room.core("op").observers(), ["recorder"]);
    let payload = serde_json::json!({ "task": "pick" }).as_object().unwrap().clone();
    let now_us = room.now_us;
    let mark = SendKeypoint {
        kind: "recording",
        payload: payload.clone(),
        timestamp_us: Some(1234),
        now_us,
    };
    let out = room.core("op").send_keypoint(mark).unwrap();
    room.execute("op", out);
    room.run_for(20 * MS);
    for peer in everyone {
        let heard: Vec<_> = keypoints(&room.events(peer))
            .into_iter()
            .map(|k| (k.kind, k.payload, k.timestamp_us, k.sender))
            .collect();
        let sent = ("recording".to_string(), payload.clone(), 1234, "op".to_string());
        assert_eq!(heard, [sent], "as {peer} heard it");
    }
}

#[test]
fn a_keypoint_or_telemetry_from_a_stranger_is_ignored() {
    let mut room = pair(Options::default());
    room.events("robot");
    room.events("op");
    for peer in ["stranger", "robot"] {
        let (track, payload) = (TELEMETRY_TRACK.to_string(), 1.0f32.to_le_bytes().to_vec());
        let frame = Delivery::Frame { peer: peer.into(), track, timestamp_us: 1, payload };
        room.send("op", frame);
    }
    room.run_for(20 * MS);
    let telemetry: Vec<_> = room
        .events("op")
        .into_iter()
        .filter_map(|e| match e {
            Event::Telemetry(t) => Some(t.sender),
            _ => None,
        })
        .collect();
    assert_eq!(telemetry, ["robot"]);

    let payload = livekit_portal_core::keypoint::encode("idle", &Default::default(), 1);
    for from in ["stranger", "op"] {
        let kind = livekit_portal_core::Packet::Keypoint;
        let packet = Delivery::Packet { kind, from: from.into(), payload: payload.clone() };
        room.send("robot", packet);
    }
    room.run_for(20 * MS);
    let senders: Vec<_> = keypoints(&room.events("robot")).into_iter().map(|k| k.sender).collect();
    assert_eq!(senders, ["op"]);
}

#[test]
fn telemetry_fields_left_out_keep_their_last_value() {
    let two = "{ name: volts, dtype: f32 }\n  - { name: amps, dtype: f32 }";
    let yaml = YAML.replace("{ name: volts, dtype: f32 }", two);
    let mut room = Room::new();
    room.robot("robot", &yaml);
    room.remote("op", Role::Operator, Options::default());
    room.run_for(100 * MS);
    let send = |room: &mut Room, pairs: &[(&str, f32)]| {
        let (now_us, values) = (room.now_us, values(pairs));
        let input = SendTelemetry { values: &values, timestamp_us: None, now_us };
        let out = room.core("robot").send_telemetry(input)?;
        room.execute("robot", out);
        room.run_for(20 * MS);
        Ok::<_, PortalError>(())
    };
    let first = send(&mut room, &[("volts", 12.0)]);
    assert!(matches!(first, Err(PortalError::MissingFields { .. })), "{first:?}");
    send(&mut room, &[("volts", 12.0), ("amps", 2.0)]).unwrap();
    send(&mut room, &[("volts", 11.0)]).unwrap();
    let heard: Vec<Values> = room
        .events("op")
        .into_iter()
        .filter_map(|e| match e {
            Event::Telemetry(t) => Some(t.values),
            _ => None,
        })
        .collect();
    assert_eq!(
        heard,
        [values(&[("volts", 12.0), ("amps", 2.0)]), values(&[("volts", 11.0), ("amps", 2.0)])]
    );
}

/// Each listener hears what its subscription asks for, its own actions included.
#[test]
fn each_action_subscription_hears_its_share() {
    use ActionSubscription::{Active, All, None as Nothing};
    let mut room = full_room();
    let modes = [("none", Nothing), ("active", Active), ("all", All)];
    for (name, mode) in modes {
        let options = || Options { action_subscription: mode, ..Options::default() };
        room.remote(&format!("obs-{name}"), Role::Observer, options());
        room.remote(&format!("op-{name}"), Role::Operator, options());
    }
    room.run_for(100 * MS);
    room.set_active_operator("robot", "op");
    room.run_for(50 * MS);
    let listeners: Vec<String> = room.peers.keys().cloned().collect();
    for peer in &listeners {
        room.events(peer);
    }
    let senders = ["op", "shadow", "op-none", "op-active", "op-all"];
    for sender in senders {
        room.send_action(sender, &action(1.0)).unwrap();
    }
    room.run_for(20 * MS);

    let everything: Vec<(String, bool)> =
        senders.iter().map(|s| (s.to_string(), *s == "op")).collect();
    for (name, _) in modes {
        let expected = match name {
            "none" => vec![],
            "active" => vec![("op".to_string(), true)],
            _ => everything.clone(),
        };
        for listener in [format!("obs-{name}"), format!("op-{name}")] {
            let mut heard: Vec<(String, bool)> = actions(&room.events(&listener))
                .into_iter()
                .map(|a| (a.sender, a.active))
                .collect();
            heard.sort();
            let mut expected = expected.clone();
            expected.sort();
            assert_eq!(heard, expected, "as {listener} heard it");
        }
    }
}

#[test]
fn an_echo_carries_what_went_on_the_wire() {
    let yaml =
        "version: 2\naction:\n  - { group: io, rate: 100, fields: [{ name: led, dtype: u8 }] }\n";
    let mut room = Room::new();
    room.robot("robot", yaml);
    let options = Options { action_subscription: ActionSubscription::All, ..Options::default() };
    room.remote("op", Role::Operator, options);
    room.run_for(100 * MS);
    room.set_active_operator("robot", "op");
    room.run_for(50 * MS);
    room.events("op");
    let (now_us, led) = (room.now_us, [("led".to_string(), TypedValue::F64(300.0))].into());
    let input = SendAction {
        values: &led,
        group: None,
        timestamp_us: Some(now_us),
        in_reply_to_ts_us: Some(now_us - 5),
        now_us,
    };
    let out = room.core("op").remote().unwrap().send_action(input).unwrap();
    room.execute("op", out);
    let echo = actions(&room.events("op"));
    assert_eq!(echo.len(), 1);
    let echo = &echo[0];
    assert_eq!(echo.values["led"], TypedValue::U8(255));
    assert_eq!((echo.timestamp_us, echo.in_reply_to_ts_us), (now_us, Some(now_us - 5)));
    assert_eq!((echo.group.as_str(), echo.sender.as_str(), echo.active), ("io", "op", true));
}

#[test]
fn a_peers_own_views_are_checked_and_replace_the_robots_until_removed() {
    let mut room = Room::new();
    room.remote("op", Role::Operator, Options::default());
    room.run_for(10 * MS);
    let view = |name: &str, include: &str| View {
        name: name.into(),
        rate: 5.0,
        include: vec![include.into()],
        tick: None,
    };
    let early = room.core("op").remote().unwrap().add_view(view("mine", "base"));
    assert!(matches!(early, Err(PortalError::NoRobot)));
    room.robot("robot", YAML);
    room.run_for(100 * MS);
    let names = |room: &mut Room| -> Vec<(String, Vec<String>)> {
        let views = room.core("op").remote().unwrap().get_views();
        views.into_iter().map(|v| (v.name, v.include)).collect()
    };
    let mut robots = names(&mut room);
    robots.sort();

    let op = room.core("op").remote().unwrap();
    assert!(matches!(op.add_view(view("bad", "leg")), Err(PortalError::InvalidView(_))));
    op.add_view(view("policy", "base")).unwrap();
    let replaced =
        [("nav".to_string(), vec!["base".to_string()]), ("policy".into(), vec!["base".into()])];
    assert_eq!(names(&mut room), replaced);
    let op = room.core("op").remote().unwrap();
    op.remove_view("policy").unwrap();
    assert!(matches!(op.remove_view("nav"), Err(PortalError::UnknownView { .. })));
    let mut back = names(&mut room);
    back.sort();
    assert_eq!(back, robots, "the robot's own views are back");
}

#[test]
fn frames_beyond_a_cameras_rate_are_skipped() {
    let mut room = pair(Options::default());
    let mut sent = Vec::new();
    for _ in 0..100 {
        let now_us = room.now_us;
        let input = SendVideoFrame { track: "front", timestamp_us: None, now_us };
        sent.extend(room.core("robot").robot().unwrap().send_video_frame(input).unwrap());
        room.run_for(10 * MS);
    }
    // 30 Hz, thinned to at least 80% of a period apart.
    assert!((30..=38).contains(&sent.len()), "{}", sent.len());
    assert!(sent.windows(2).all(|w| w[1] - w[0] >= 26_666), "{sent:?}");
}

/// The robot's clock runs `ROBOT_SKEW_US` ahead of the operator's.
const ROBOT_SKEW_US: i64 = 5_000_000;

fn skewed_pair() -> Room {
    let mut room = Room::new();
    room.skews.insert("robot".into(), ROBOT_SKEW_US);
    room.robot("robot", YAML);
    room.remote("op", Role::Operator, Options::default());
    room.run_for(3_000 * MS);
    assert!(room.core("op").is_time_synced());
    room.set_active_operator("robot", "op");
    room.run_for(50 * MS);
    for peer in ["robot", "op"] {
        room.events(peer);
    }
    room
}

#[test]
fn a_default_timestamp_is_the_robots_clock_now() {
    let mut room = skewed_pair();
    let robot_now = room.local_us("robot");
    room.send_state("robot", &state(1.0));
    room.send_action("op", &action(1.0)).unwrap();
    let op_now = room.local_us("op");
    let mark = SendKeypoint {
        kind: "mark",
        payload: Default::default(),
        timestamp_us: None,
        now_us: op_now,
    };
    let out = room.core("op").send_keypoint(mark).unwrap();
    room.execute("op", out);
    room.run_for(20 * MS);

    let states: Vec<u64> = room
        .events("op")
        .into_iter()
        .filter_map(|e| match e {
            Event::State(s) => Some(s.timestamp_us),
            _ => None,
        })
        .collect();
    let events = room.events("robot");
    let stamps = [
        ("state", states[0]),
        ("action", actions(&events)[0].timestamp_us),
        ("keypoint", keypoints(&events)[0].timestamp_us),
    ];
    for (what, stamp) in stamps {
        assert!(stamp.abs_diff(robot_now) < MS, "{what} at {stamp}, the robot at {robot_now}");
    }
}

#[test]
fn an_explicit_timestamp_is_the_samples_own() {
    let mut room = skewed_pair();
    let at = EPOCH_US + 42;
    let now_us = room.local_us("robot");
    let state = state(1.0);
    let input = SendState { values: &state, group: None, timestamp_us: Some(at), now_us };
    let out = room.core("robot").robot().unwrap().send_state(input).unwrap();
    room.execute("robot", out);
    let now_us = room.local_us("op");
    let action = action(1.0);
    let input = SendAction {
        values: &action,
        group: None,
        timestamp_us: Some(at),
        in_reply_to_ts_us: None,
        now_us,
    };
    let out = room.core("op").remote().unwrap().send_action(input).unwrap();
    room.execute("op", out);
    room.run_for(20 * MS);
    let state_at = room.events("op").into_iter().find_map(|e| match e {
        Event::State(s) => Some(s.timestamp_us),
        _ => None,
    });
    assert_eq!(state_at, Some(at));
    // Too old to execute: the metric says it arrived with its own timestamp.
    assert_eq!(room.core("robot").get_metrics().transport.actions_dropped_stale, 1);
}

#[test]
fn a_clock_correction_is_not_jitter() {
    let mut room = Room::new();
    room.skews.insert("robot".into(), -ROBOT_SKEW_US);
    room.robot("robot", YAML);
    room.remote("op", Role::Operator, Options::default());
    room.stream("robot", 3_000 * MS);
    let metrics = room.core("op").get_metrics();
    assert!(room.core("op").is_time_synced());
    assert!(metrics.transport.states_received > 100);
    assert!(metrics.transport.state_jitter_us < MS, "{}", metrics.transport.state_jitter_us);
}

#[test]
fn an_answer_to_an_observation_measures_the_policys_latency() {
    let mut room = pair(Options::default());
    room.set_active_operator("robot", "op");
    room.run_for(50 * MS);
    for _ in 0..50 {
        let t = (room.now_us - EPOCH_US) as f32 / 1e6;
        room.send_state("robot", &state(t));
        room.run_for(10 * MS);
        for o in observations(&room.events("op"), "nav") {
            let (now_us, values) = (room.now_us, action(1.0));
            let input = SendAction {
                values: &values,
                group: None,
                timestamp_us: None,
                in_reply_to_ts_us: Some(o.timestamp_us),
                now_us,
            };
            let out = room.core("op").remote().unwrap().send_action(input).unwrap();
            room.execute("op", out);
        }
    }
    let policy = room.core("robot").get_metrics().policy;
    assert!(policy.correlated_received > 0);
    let p50 = policy.e2e_us_p50.expect("a latency");
    // A state's trip, the wait for the view's tick, an action's trip.
    assert!((2 * LATENCY_US..200 * MS).contains(&p50), "{p50}");
}

/// A peer announcing no schema is listed at once, with an empty one.
#[test]
fn a_peer_with_no_schema_is_listed_at_once() {
    let mut room = Room::new();
    room.remote("reader", Role::Observer, Options::default());
    room.run_for(10 * MS);
    room.events("reader");
    let bare = Presence { schema: None, ..Presence::local(Role::Observer) };
    room.step("reader", Input::PresenceChanged { peer: "bare", presence: bare });
    assert_eq!(participants_changed(&room.events("reader")), [["bare"]]);
    let listed = room.core("reader").get_participants()[0].clone();
    assert_eq!((listed.role, &*listed.yaml), (Role::Observer, ""));
    assert_eq!(*listed.schema, ParticipantSchema::default());
}
