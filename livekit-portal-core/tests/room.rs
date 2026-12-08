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

use std::collections::{HashMap, HashSet};

use livekit_portal_core::wire::{GroupKind, TELEMETRY_TRACK, schema_name, track_name};
use livekit_portal_core::{
    ActionSubscription, Connect, Event, FramePayload, Input, OpId, Options, Output, PerformRpc,
    PortalCore, PortalError, Presence, RPC_NO_ROBOT, RemoteCore, RemoteInit, RobotCore, RobotInit,
    Role, RpcId, RpcRequest, SET_ACTIVE_OPERATOR_RPC, SendAction, SendKeypoint, SendState,
    SendTelemetry, SendVideoFrame, Source, Step, TypedValue, Values, View,
};

const MS: u64 = 1_000;
const EPOCH_US: u64 = 1_000_000_000_000;
const LATENCY_US: u64 = 5 * MS;
const VIDEO_LATENCY_US: u64 = 40 * MS;

const YAML: &str = r#"
version: 2
role: robot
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
    Schema { peer: String, name: String, result: Result<String, String> },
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
    peers: HashMap<String, Peer>,
    queue: Vec<(u64, u64, String, Delivery)>,
    seq: u64,
    blobs: HashMap<(String, String), String>,
    /// Inbound RPCs awaiting a reply: who called, and their id for it.
    rpcs: HashMap<RpcId, (String, OpId)>,
    next_rpc: u64,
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
        let init = RemoteInit { role, expected_yaml: None, own_yaml: None, options };
        self.join(id, Core::Remote(RemoteCore::new(init).unwrap()));
    }

    fn join(&mut self, id: &str, mut core: Core) {
        let presence = core.local_presence();
        let peers = self.peers.iter().map(|(p, peer)| (p.clone(), peer.presence.clone())).collect();
        let connect =
            Connect { local_peer: id.into(), active_operator: None, peers, now_us: self.now_us };
        let out = core.connect(connect).unwrap();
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

    fn leave(&mut self, id: &str) {
        self.peers.remove(id);
        self.blobs.retain(|(peer, _), _| peer != id);
        self.queue.retain(|(_, _, to, _)| to != id);
        for other in self.peers.keys().cloned().collect::<Vec<_>>() {
            self.peers.get_mut(&other).unwrap().subscriptions.retain(|(peer, _)| peer != id);
            self.send(&other, Delivery::PeerLeft(id.into()));
        }
    }

    fn send(&mut self, to: &str, delivery: Delivery) {
        let latency = match delivery {
            Delivery::Video { .. } => VIDEO_LATENCY_US,
            _ => LATENCY_US,
        };
        self.seq += 1;
        self.queue.push((self.now_us + latency, self.seq, to.into(), delivery));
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
                Output::FetchSchema { peer, name } => {
                    let found = self.blobs.get(&(peer.clone(), name.clone())).cloned();
                    let result = found.ok_or_else(|| "no such blob".to_string());
                    self.send(from, Delivery::Schema { peer, name, result });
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
                    let rpc = RpcId(self.next_rpc);
                    self.next_rpc += 1;
                    self.rpcs.insert(rpc, (from.into(), id));
                    let request =
                        Delivery::RpcRequest { id: rpc, method, from: from.into(), payload };
                    self.send(&to, request);
                }
                Output::RpcReply { id, result } => {
                    if let Some((caller, op)) = self.rpcs.remove(&id) {
                        self.send(&caller, Delivery::RpcResponse { id: op, result });
                    }
                }
                Output::Emit(event) => self.peers.get_mut(from).unwrap().events.push(event),
                Output::ScheduleWake { at_us } => self.peers.get_mut(from).unwrap().wake_us = at_us,
            }
        }
    }

    fn run_for(&mut self, duration_us: u64) {
        let end_us = self.now_us + duration_us;
        loop {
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
        let now_us = self.now_us;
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
            Delivery::Schema { peer, name, result } => {
                let result = result.as_deref().map_err(|e| e.clone());
                self.step(to, Input::Schema { peer: &peer, name: &name, result })
            }
            Delivery::Video { peer, track, frame } => {
                self.step(to, Input::VideoFrame { peer: &peer, track: &track, frame })
            }
            Delivery::RpcRequest { id, method, from, payload } => {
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
        let now_us = self.now_us;
        let input = SendState { values, group: None, timestamp_us: None, now_us };
        let out = self.core(robot).robot().unwrap().send_state(input).unwrap();
        self.execute(robot, out);
    }

    fn send_video(&mut self, robot: &str, track: &str) {
        let now_us = self.now_us;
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
        let now_us = self.now_us;
        let input =
            SendAction { values, group: None, timestamp_us: None, in_reply_to_ts_us: None, now_us };
        let out = self.core(operator).remote().unwrap().send_action(input)?;
        self.execute(operator, out);
        Ok(())
    }

    fn set_active_operator(&mut self, from: &str, identity: &str) {
        let now_us = self.now_us;
        let identity = Some(identity.to_string());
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
            Event::Observation(o) if o.view == view => Some(o.clone()),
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
        Event::RpcResult { result: Err(e), .. } => Some(e.code),
        _ => None,
    });
    assert_eq!(failed, Some(RPC_NO_ROBOT));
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
    room.rpcs.insert(rpc, ("op".into(), OpId(7)));
    let request =
        RpcRequest { id: rpc, method: SET_ACTIVE_OPERATOR_RPC, from: "stranger", payload: "op" };
    room.step("robot", Input::RpcRequest(request));
    room.run_for(2_000 * MS);
    assert_eq!(room.core("robot").get_active_operator(), None);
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

    let other = "version: 2\nrole: robot\nstate:\n  - { group: leg, rate: 20, fields: [{ name: knee, dtype: f32 }] }\n";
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

const POLICY_YAML: &str = r#"
version: 2
role: operator
meta: { description: "A pick and place policy." }
rpcs:
  - name: run_task
    meta: { description: "Run the policy on a task." }
"#;

fn identities(room: &mut Room, id: &str, role: Role) -> Vec<(String, Vec<String>)> {
    let participants = room.core(id).get_participants(role);
    participants
        .iter()
        .map(|p| {
            let rpcs = p.schema.iter().flat_map(|s| s.rpcs.iter().map(|r| r.name.clone()));
            (p.identity.clone(), rpcs.collect())
        })
        .collect()
}

#[test]
fn operators_and_observers_describe_themselves_to_every_peer() {
    let mut room = Room::new();
    room.robot("robot", YAML);
    room.remote("human", Role::Operator, Options::default());
    let init = RemoteInit {
        role: Role::Operator,
        expected_yaml: None,
        own_yaml: Some(POLICY_YAML.into()),
        options: Options::default(),
    };
    let policy = RemoteCore::new(init).unwrap();
    assert_eq!(Core::Remote(policy).declared_rpcs(), ["run_task"]);
    let init = RemoteInit {
        role: Role::Operator,
        expected_yaml: None,
        own_yaml: Some(POLICY_YAML.into()),
        options: Options::default(),
    };
    room.join("policy", Core::Remote(RemoteCore::new(init).unwrap()));
    room.remote("recorder", Role::Observer, Options::default());
    room.run_for(100 * MS);

    let with_rpc = ("policy".to_string(), vec!["run_task".to_string()]);
    let human = ("human".to_string(), Vec::new());
    for reader in ["robot", "human", "recorder"] {
        let operators = identities(&mut room, reader, Role::Operator);
        let expected: Vec<_> =
            [human.clone(), with_rpc.clone()].into_iter().filter(|(id, _)| id != reader).collect();
        assert_eq!(operators, expected, "as {reader} sees the operators");
    }
    assert_eq!(identities(&mut room, "human", Role::Observer), [("recorder".into(), vec![])]);
    let policy = &room.core("human").get_participants(Role::Operator)[0];
    assert_eq!(policy.schema.as_ref().unwrap().meta["description"], "A pick and place policy.");
    assert_eq!(policy.yaml.as_deref(), Some(POLICY_YAML));

    room.events("human");
    room.leave("policy");
    room.run_for(100 * MS);
    assert!(identities(&mut room, "human", Role::Operator).is_empty());
    assert!(room.events("human").iter().any(|e| matches!(
        e,
        Event::ParticipantChanged { identity, info: None } if identity == "policy"
    )));
}

#[test]
fn a_robot_schema_is_not_an_operators_schema() {
    let init = RemoteInit {
        role: Role::Operator,
        expected_yaml: None,
        own_yaml: Some(YAML.into()),
        options: Options::default(),
    };
    let error = RemoteCore::<Frame>::new(init).err().unwrap().to_string();
    assert!(error.contains("a robot's schema (`role: robot`)"), "{error}");
    assert!(error.contains("pass the file as the robot schema instead"), "{error}");

    let init = RemoteInit {
        role: Role::Observer,
        expected_yaml: None,
        own_yaml: Some(POLICY_YAML.into()),
        options: Options::default(),
    };
    let error = RemoteCore::<Frame>::new(init).err().unwrap().to_string();
    assert!(
        error.contains("an operator's schema (`role: operator`), and this peer is an observer")
    );

    let init = RemoteInit {
        role: Role::Operator,
        expected_yaml: Some(POLICY_YAML.into()),
        own_yaml: None,
        options: Options::default(),
    };
    let error = RemoteCore::<Frame>::new(init).err().unwrap().to_string();
    assert!(error.contains("an operator's schema (`role: operator`), and `role: robot` is needed"));
}

#[test]
fn an_unexpected_schema_is_rejected() {
    let mut room = Room::new();
    room.robot("robot", YAML);
    let expected = YAML.replace("{ name: vx, dtype: f32 }", "{ name: vx, dtype: f64 }");
    let init = RemoteInit {
        role: Role::Operator,
        expected_yaml: Some(expected),
        own_yaml: None,
        options: Options::default(),
    };
    room.join("op", Core::Remote(RemoteCore::new(init).unwrap()));
    room.run_for(100 * MS);
    let events = room.events("op");
    let Some(Event::RobotRejected { identity, reason }) =
        events.iter().find(|e| matches!(e, Event::RobotRejected { .. }))
    else {
        panic!("not rejected: {events:?}");
    };
    assert_eq!(identity, "robot");
    assert!(reason.contains("state group 'base': fields differ"), "{reason}");
    assert!(room.core("op").remote().unwrap().robot().is_none());

    room.leave("robot");
    room.run_for(20 * MS);
    let events = room.events("op");
    assert!(
        events.iter().any(|e| matches!(e, Event::RobotChanged(None))),
        "the rejection ends with the robot: {events:?}"
    );
}

#[test]
fn a_rejected_robot_is_not_fetched_again_until_it_announces_another_schema() {
    let mut room = Room::new();
    room.robot("robot", YAML);
    let expected = YAML.replace("{ name: vx, dtype: f32 }", "{ name: vx, dtype: f64 }");
    let init = RemoteInit {
        role: Role::Operator,
        expected_yaml: Some(expected),
        own_yaml: None,
        options: Options::default(),
    };
    room.join("op", Core::Remote(RemoteCore::new(init).unwrap()));
    room.run_for(100 * MS);
    let rejected = |events: &[Event<Frame>]| {
        events.iter().filter(|e| matches!(e, Event::RobotRejected { .. })).count()
    };
    assert_eq!(rejected(&room.events("op")), 1);

    // The robot's presence changes, its schema does not.
    room.set_active_operator("robot", "op");
    room.run_for(100 * MS);
    assert_eq!(room.core("op").get_active_operator().as_deref(), Some("op"));
    assert_eq!(rejected(&room.events("op")), 0);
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
fn a_blob_that_does_not_hash_to_its_name_is_rejected() {
    let mut room = Room::new();
    room.robot("robot", YAML);
    let key = ("robot".to_string(), schema_name(YAML));
    room.blobs.insert(key, "version: 2\nrole: robot\n".to_string());
    room.remote("op", Role::Operator, Options::default());
    room.run_for(100 * MS);
    let events = room.events("op");
    assert!(
        events.iter().any(|e| matches!(e, Event::RobotRejected { reason, .. } if reason.contains("does not match its name"))),
        "{events:?}"
    );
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
