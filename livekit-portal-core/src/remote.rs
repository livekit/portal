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

use std::sync::Arc;

use livekit_portal_wire::{
    GroupKind, ParticipantSchema, RobotSchema, Rpc, SchemaError, View, decode_action, decode_group,
    parse_track_name, schema_name, track_name,
};

use crate::base::{
    Base, Call, DataFrame, Published, ReceivedPacket, SchemaReply, add_rpc, check_schema_name,
    listed,
};
use crate::error::{PortalError, PortalResult};
use crate::frame::FramePayload;
use crate::groups::{GroupSender, Pack};
use crate::io::{
    Connect, Event, Input, OpId, Output, PEER_WAIT_US, RPC_NO_ROBOT, RPC_RECIPIENT_DISCONNECTED,
    RobotInfo, RpcRequest, SET_ACTIVE_OPERATOR_RPC, SetActiveOperator, Step,
};
use crate::metrics::{DataStream, Received};
use crate::rpc::RpcError;
use crate::session::{PeerId, Presence};
use crate::sync::{
    PushFrame, PushValues, StreamKind, StreamSpec, Sync, SyncEvent, ViewObservation, ViewSpec,
};
use crate::types::{
    Action, ActionSubscription, GroupSample, Observation, Options, Role, Source, State, Values,
    to_values,
};

/// A `set_active_operator` waiting for the robot to appear.
struct WaitingForRobot {
    id: OpId,
    /// The identity, empty to clear.
    payload: String,
    deadline_us: u64,
}

pub struct RemoteInit {
    /// `Role::Operator` or `Role::Observer`.
    pub role: Role,
    pub options: Options,
}

pub struct SendAction<'a> {
    pub values: &'a Values,
    pub group: Option<&'a str>,
    pub timestamp_us: Option<u64>,
    /// Timestamp of the observation this action answers.
    pub in_reply_to_ts_us: Option<u64>,
    pub now_us: u64,
}

/// An operator's or observer's own schema, as Portal stores it.
pub(crate) struct OwnSchema {
    pub name: String,
    pub yaml: Arc<str>,
    pub schema: Arc<ParticipantSchema>,
}

impl TryFrom<ParticipantSchema> for OwnSchema {
    type Error = PortalError;

    fn try_from(schema: ParticipantSchema) -> PortalResult<Self> {
        let yaml = schema.stored_yaml();
        // Read back as every other peer will, which also checks its size.
        let schema = Arc::new(ParticipantSchema::parse(&yaml)?);
        Ok(Self { name: schema_name(&yaml), yaml: yaml.into(), schema })
    }
}

/// Goes when the robot does.
struct Live<F> {
    info: Arc<RobotInfo>,
    sync: Sync<F>,
    actions: GroupSender,
}

pub struct RemoteCore<F> {
    pub(crate) base: Base<F>,
    pub(crate) own: OwnSchema,
    live: Option<Live<F>>,
    /// The robot and the schema name it announces.
    announced: Option<(PeerId, String)>,
    /// The announcement last fetched, whether the fetch is in flight or failed: a failed one is
    /// fetched again only once the robot announces another.
    fetching: Option<(PeerId, String)>,
    /// The fetch in flight: the answer to an earlier one, such as one from before the robot
    /// rejoined with another schema, is ignored.
    fetch_id: Option<OpId>,
    /// One named like a robot view replaces it.
    local_views: Vec<View>,
    /// Subscribe to every state group, not only those a view reads.
    raw_state: bool,
    waiting_for_robot: Vec<WaitingForRobot>,
}

impl<F: FramePayload> RemoteCore<F> {
    pub fn new(init: RemoteInit) -> PortalResult<Self> {
        let RemoteInit { role, options } = init;
        if role == Role::Robot {
            return Err(PortalError::WrongRole(role));
        }
        Ok(Self {
            own: ParticipantSchema { meta: options.meta.clone(), rpcs: Vec::new() }.try_into()?,
            base: Base::new(role, options),
            live: None,
            announced: None,
            fetching: None,
            fetch_id: None,
            local_views: Vec::new(),
            raw_state: false,
            waiting_for_robot: Vec::new(),
        })
    }

    pub fn local_presence(&self) -> Presence {
        Presence { schema: Some(self.own.name.clone()), ..Presence::local(self.base.role) }
    }

    /// This peer's own schema: its text and parsed form.
    pub fn own_schema(&self) -> (Arc<str>, Arc<ParticipantSchema>) {
        (self.own.yaml.clone(), self.own.schema.clone())
    }

    /// Before the first connect only: it is added to the schema this peer stores.
    pub fn declare_rpc(&mut self, rpc: Rpc) -> PortalResult<()> {
        if self.base.rpcs_sealed {
            return Err(PortalError::RpcAfterConnect);
        }
        let rpcs = add_rpc(&self.base.declared_rpcs, rpc)?;
        let meta = self.own.schema.meta.clone();
        self.own = ParticipantSchema { meta, rpcs: listed(&rpcs) }.try_into()?;
        self.base.declared_rpcs = rpcs;
        Ok(())
    }

    fn announce_own_schema(&mut self) {
        let (name, yaml) = (self.own.name.clone(), self.own.yaml.clone());
        self.base.out.push(Output::DefineSchema { name, yaml });
    }

    pub fn robot(&self) -> Option<&Arc<RobotInfo>> {
        self.live.as_ref().map(|live| &live.info)
    }

    /// The robot's, with this peer's own added or replacing them.
    pub fn views(&self) -> Vec<View> {
        let Some(live) = &self.live else {
            return self.local_views.clone();
        };
        let robot = live.info.schema.views.iter();
        let kept = robot.filter(|v| !self.local_views.iter().any(|l| l.name == v.name)).cloned();
        kept.chain(self.local_views.iter().cloned()).collect()
    }

    pub fn connect(&mut self, input: Connect) -> PortalResult<Vec<Output<F>>> {
        if self.base.local_peer.is_some() {
            return Err(PortalError::AlreadyConnected);
        }
        for (peer, presence) in input.peers.iter().filter(|(peer, _)| *peer != input.local_peer) {
            self.note_robot(peer, presence);
        }
        self.base.connect(input)?;
        self.announce_own_schema();
        Ok(self.finish())
    }

    fn note_robot(&mut self, peer: &str, presence: &Presence) {
        if presence.compatible_role() == Some(Role::Robot) {
            self.announced = presence.schema.clone().map(|name| (peer.to_string(), name));
        }
    }

    pub fn disconnect(&mut self) -> Vec<Output<F>> {
        self.drop_live();
        self.announced = None;
        self.fetching = None;
        for waiting in std::mem::take(&mut self.waiting_for_robot) {
            let result = Err(RpcError::new(RPC_RECIPIENT_DISCONNECTED, "disconnected"));
            self.base.emit(Event::RpcResult { id: waiting.id, result });
        }
        self.base.disconnect();
        self.finish()
    }

    pub fn handle(&mut self, step: Step<'_, F>) -> Vec<Output<F>> {
        let Step { input, now_us } = step;
        self.base.now_us = now_us;
        match input {
            Input::PresenceChanged { peer, presence } => {
                self.base.presence_changed(peer, &presence);
                if !self.base.is_self(peer) {
                    self.note_robot(peer, &presence);
                }
            }
            Input::PeerLeft { peer } => self.base.peer_left(peer),
            Input::TrackPublished { peer, track, schema } => {
                self.base.track_published(Published { peer, track, schema })
            }
            Input::TrackUnpublished { peer, track } => self.base.track_unpublished(peer, track),
            Input::Frame { peer, track, timestamp_us: Some(timestamp_us), payload } => {
                self.on_frame(DataFrame { peer, track, timestamp_us, payload })
            }
            Input::Frame { timestamp_us: None, .. } => {}
            Input::Packet { kind, from, payload } => {
                self.base.on_packet(ReceivedPacket { kind, from, payload })
            }
            Input::Schema { id, peer, name, result } => {
                let reply = SchemaReply { id, peer, name, result };
                match self.base.is_participant_fetch(&reply) {
                    true => self.base.on_participant_schema(reply),
                    false => self.on_schema(reply),
                }
            }
            Input::VideoFrame { peer, track, frame } => {
                self.on_video_frame(ReceivedFrame { peer, track, frame })
            }
            Input::RpcRequest(RpcRequest { id, .. }) => {
                let result = Err(RpcError::unsupported_method());
                self.base.out.push(Output::RpcReply { id, result });
            }
            Input::RpcResponse { id, result } => self.base.rpc_response(id, result),
            Input::PresenceSet { .. } => {}
            Input::LinkRestored { peers } => {
                self.base.link_restored(&peers);
                // A fetch in flight may have been lost with the link: ask again.
                if self.fetch_id.take().is_some() {
                    self.fetching = None;
                }
                for (peer, presence) in &peers {
                    self.note_robot(peer, presence);
                }
                self.announce_own_schema();
                if let Some(live) = &mut self.live {
                    live.sync.clear();
                }
            }
            Input::Wake => {
                self.base.on_wake();
                if let Some(live) = &mut self.live {
                    let events = live.sync.on_wake(self.base.now_us);
                    self.emit_sync(events);
                }
            }
        }
        self.finish()
    }

    pub fn send_action(&mut self, input: SendAction<'_>) -> PortalResult<Vec<Output<F>>> {
        let SendAction { values, group, timestamp_us, in_reply_to_ts_us, now_us } = input;
        if self.base.role != Role::Operator {
            return Err(PortalError::WrongRole(self.base.role));
        }
        self.base.now_us = now_us;
        let timestamp_us = self.base.stamp(timestamp_us);
        let live = self.live.as_mut().ok_or(PortalError::NoRobot)?;
        let pack = Pack { values, only: group, timestamp_us, in_reply_to_ts_us };
        let packed = live.actions.pack(pack)?;
        // Echo what a subscriber would get from anyone else: the wire values.
        let active = self.base.local_peer.is_some()
            && self.base.local_peer == self.base.roster.active_operator;
        let echo = self.base.options.action_subscription.includes(active);
        let sender = self.base.local_peer.clone().filter(|_| echo);
        for packed in packed {
            self.base.metrics.bump_sent(DataStream::Action);
            if let Some(sender) = &sender {
                self.base.out.push(Output::Emit(Event::Action(Arc::new(Action {
                    group: packed.group.to_string(),
                    values: to_values(packed.fields, &packed.values),
                    timestamp_us,
                    in_reply_to_ts_us,
                    sender: sender.clone(),
                    active,
                }))));
            }
            let track = packed.track.to_string();
            self.base.out.push(Output::PushFrame { track, timestamp_us, payload: packed.payload });
        }
        Ok(std::mem::take(&mut self.base.out))
    }

    /// The outcome arrives as `Event::RpcResult` for the returned id.
    pub fn set_active_operator(
        &mut self,
        input: SetActiveOperator,
    ) -> PortalResult<(OpId, Vec<Output<F>>)> {
        let SetActiveOperator { identity, now_us } = input;
        self.base.now_us = now_us;
        if self.base.local_peer.is_none() {
            return Err(PortalError::NotConnected);
        }
        let id = self.base.next_op();
        let payload = identity.unwrap_or_default();
        let deadline_us = now_us.saturating_add(PEER_WAIT_US);
        self.waiting_for_robot.push(WaitingForRobot { id, payload, deadline_us });
        Ok((id, self.finish()))
    }

    /// Replaces one of the same name. `NoRobot` until the robot's schema is known: a view is
    /// checked against it.
    pub fn add_view(&mut self, view: View) -> PortalResult<Vec<Output<F>>> {
        let live = self.live.as_mut().ok_or(PortalError::NoRobot)?;
        let invalid = |e: SchemaError| PortalError::InvalidView(e.to_string());
        live.info.schema.validate_view(&view).map_err(invalid)?;
        add_view(&mut live.sync, &view);
        self.local_views.retain(|v| v.name != view.name);
        self.local_views.push(view);
        Ok(self.finish())
    }

    /// A robot view it replaced comes back.
    pub fn remove_view(&mut self, name: &str) -> PortalResult<Vec<Output<F>>> {
        let before = self.local_views.len();
        self.local_views.retain(|v| v.name != name);
        if self.local_views.len() == before {
            return Err(PortalError::UnknownView { name: name.to_string() });
        }
        if let Some(live) = &mut self.live {
            live.sync.remove_view(name);
            if let Some(view) = live.info.schema.view(name) {
                add_view(&mut live.sync, view);
            }
        }
        Ok(self.finish())
    }

    pub fn set_raw_state(&mut self, raw_state: bool) -> Vec<Output<F>> {
        self.raw_state = raw_state;
        self.finish()
    }

    fn finish(&mut self) -> Vec<Output<F>> {
        // Whatever this step saw, the announcement is the robot's in the roster.
        let robot = self.base.roster.robot.as_deref();
        if self.announced.as_ref().is_some_and(|(peer, _)| robot != Some(peer.as_str())) {
            self.announced = None;
        }
        let current = self.live.as_ref().map(|l| (&l.info.identity, &l.info.schema_name));
        let announced = self.announced.as_ref().map(|(peer, name)| (peer, name));
        if current == announced {
            self.fetching = None;
        } else {
            if current.is_some() {
                self.drop_live();
            }
            if self.fetching != self.announced {
                self.fetching = self.announced.clone();
                self.fetch_id = None;
                if let Some((peer, name)) = self.announced.clone() {
                    let id = self.base.next_op();
                    self.fetch_id = Some(id);
                    self.base.out.push(Output::FetchSchema { id, peer, name });
                }
            }
        }
        let (live, raw_state) = (&self.live, self.raw_state);
        let subscription = self.base.options.action_subscription;
        self.base.reconcile(|roster, wanted| {
            let Some(live) = live else {
                return false;
            };
            if wanted.schema != Some(live.info.schema_name.as_str()) {
                return false;
            }
            match parse_track_name(wanted.track) {
                Some((GroupKind::State, group)) => {
                    wanted.peer == live.info.identity && (raw_state || live.sync.wants(group))
                }
                Some((GroupKind::Action, _)) => {
                    subscription != ActionSubscription::None
                        && roster.operators.contains(wanted.peer)
                }
                None => false,
            }
        });
        for waiting in std::mem::take(&mut self.waiting_for_robot) {
            if let Some(to) = self.base.roster.robot.clone() {
                let method = SET_ACTIVE_OPERATOR_RPC.to_string();
                let call = Call { to, method, payload: waiting.payload, timeout: None };
                self.base.send_rpc(waiting.id, call);
            } else if self.base.now_us >= waiting.deadline_us {
                let result = Err(RpcError::new(RPC_NO_ROBOT, "no robot in the room"));
                self.base.emit(Event::RpcResult { id: waiting.id, result });
            } else {
                self.waiting_for_robot.push(waiting);
            }
        }
        let sync_deadline_us = self.live.as_ref().and_then(|live| live.sync.next_deadline_us());
        let robot_deadline_us = self.waiting_for_robot.iter().map(|w| w.deadline_us).min();
        self.base.finish([sync_deadline_us, robot_deadline_us].into_iter().flatten().min())
    }

    fn drop_live(&mut self) {
        let Some(live) = self.live.take() else {
            return;
        };
        if self.base.role == Role::Operator {
            for group in &live.info.schema.action {
                let track = track_name(GroupKind::Action, &group.name);
                self.base.out.push(Output::CloseTrack { track });
            }
        }
        self.base.set_telemetry(None);
        self.base.emit(Event::RobotChanged(None));
    }

    fn on_schema(&mut self, reply: SchemaReply<'_>) {
        let SchemaReply { id, peer, name, result } = reply;
        let wanted = self.fetching.as_ref().is_some_and(|(p, n)| p == peer && n == name)
            && self.fetch_id == Some(id);
        if !wanted {
            return;
        }
        self.fetch_id = None;
        match result.and_then(|yaml| self.build_live(FetchedSchema { peer, name, yaml })) {
            Ok(live) => {
                let info = live.info.clone();
                if self.base.role == Role::Operator {
                    for group in &info.schema.action {
                        self.base.out.push(Output::OpenTrack {
                            track: track_name(GroupKind::Action, &group.name),
                            schema: info.schema_name.clone(),
                        });
                    }
                }
                self.base.set_telemetry(Some((&info.schema.telemetry, &info.schema_name)));
                self.fetching = None;
                self.live = Some(live);
                self.base.emit(Event::RobotChanged(Some(info)));
            }
            Err(e) => log::error!("[schema] cannot use the schema of robot '{peer}': {e}"),
        }
    }

    fn build_live(&mut self, fetched: FetchedSchema<'_>) -> Result<Live<F>, String> {
        let FetchedSchema { peer, name, yaml } = fetched;
        check_schema_name(name, yaml)?;
        let schema = RobotSchema::parse(yaml).map_err(|e| e.to_string())?;
        let groups = schema.state.iter().map(|g| StreamSpec {
            name: g.name.as_str().into(),
            kind: StreamKind::Group { fields: g.fields.len() },
            period_us: g.period_us(),
            max_age_us: g.max_age_us(),
            stall_behavior: g.stall_behavior,
        });
        let videos = schema.videos.iter().map(|v| StreamSpec {
            name: v.name.as_str().into(),
            kind: StreamKind::Video { size: v.resolution },
            period_us: v.period_us(),
            max_age_us: v.max_age_us(),
            stall_behavior: v.stall_behavior,
        });
        let mut sync = Sync::new(groups.chain(videos).collect());
        for view in &schema.views {
            add_view(&mut sync, view);
        }
        // Views this peer added for the robot's previous schema.
        self.local_views.retain(|view| {
            if let Err(e) = schema.validate_view(view) {
                log::error!("[view] '{}' does not fit robot '{peer}', removed: {e}", view.name);
                return false;
            }
            add_view(&mut sync, view);
            true
        });
        let actions = GroupSender::new(GroupKind::Action, &schema.action);
        let info = Arc::new(RobotInfo {
            identity: peer.to_string(),
            schema_name: name.to_string(),
            yaml: yaml.into(),
            schema: Arc::new(schema),
        });
        Ok(Live { info, sync, actions })
    }

    fn on_frame(&mut self, frame: DataFrame<'_>) {
        let DataFrame { peer, track, timestamp_us, payload } = frame;
        let Some((kind, group)) = parse_track_name(track) else {
            self.base.on_telemetry_frame(frame);
            return;
        };
        let Some(live) = &mut self.live else {
            return;
        };
        let schema = live.info.schema.clone();
        match kind {
            GroupKind::State => {
                let Some(group) = schema.state_group(group).filter(|_| peer == live.info.identity)
                else {
                    return;
                };
                let Ok(values) = decode_group(&group.fields, payload) else {
                    log::warn!("[bad-payload] state '{}' does not fit the schema", group.name);
                    return;
                };
                self.base.metrics.record_received(Received {
                    stream: DataStream::State,
                    sender: peer,
                    group: &group.name,
                    timestamp_us,
                    now_us: self.base.now_us,
                });
                self.base.out.push(Output::Emit(Event::State(State {
                    group: group.name.clone(),
                    values: to_values(&group.fields, &values),
                    timestamp_us,
                })));
                let events = live.sync.push_values(PushValues {
                    group: &group.name,
                    timestamp_us,
                    values: values.into(),
                    now_us: self.base.now_us,
                });
                self.emit_sync(events);
            }
            GroupKind::Action => {
                let active = self.base.roster.active_operator.as_deref() == Some(peer);
                let wanted = self.base.options.action_subscription.includes(active);
                let Some(group) = schema
                    .action_group(group)
                    .filter(|_| wanted && self.base.roster.operators.contains(peer))
                else {
                    return;
                };
                let Ok((in_reply_to_ts_us, values)) = decode_action(&group.fields, payload) else {
                    log::warn!(
                        "[bad-payload] action '{}' from '{peer}' does not fit the schema",
                        group.name
                    );
                    return;
                };
                self.base.metrics.record_received(Received {
                    stream: DataStream::Action,
                    sender: peer,
                    group: &group.name,
                    timestamp_us,
                    now_us: self.base.now_us,
                });
                self.base.emit(Event::Action(Arc::new(Action {
                    group: group.name.clone(),
                    values: to_values(&group.fields, &values),
                    timestamp_us,
                    in_reply_to_ts_us,
                    sender: peer.to_string(),
                    active,
                })));
            }
        }
    }

    fn on_video_frame(&mut self, received: ReceivedFrame<'_, F>) {
        let ReceivedFrame { peer, track: video, frame } = received;
        // Anyone can publish a track named like a video: only the robot's counts.
        let is_robots =
            |l: &&mut Live<F>| l.info.identity == peer && l.info.schema.video(video).is_some();
        let Some(live) = self.live.as_mut().filter(is_robots) else {
            return;
        };
        self.base.out.push(Output::Emit(Event::VideoFrame {
            video: video.to_string(),
            frame: frame.clone(),
        }));
        let events = live.sync.push_frame(PushFrame { video, frame, now_us: self.base.now_us });
        self.emit_sync(events);
    }

    fn emit_sync(&mut self, events: Vec<SyncEvent<F>>) {
        let Some(live) = &self.live else {
            return;
        };
        for event in events {
            let observation = match event {
                SyncEvent::Observation(observation) => observation,
                SyncEvent::Dropped => {
                    self.base.metrics.record_observation_dropped();
                    continue;
                }
                SyncEvent::FrameEvicted { video } => {
                    self.base.metrics.track(&video).record_frame_evicted();
                    continue;
                }
                SyncEvent::Restarted => {
                    self.base.metrics.record_stream_restarted();
                    continue;
                }
            };
            let ViewObservation { view, timestamp_us, groups, frames } = observation;
            let mut oldest_age_us = 0;
            let mut held = false;
            let mut note = |source: Source, sample_us: u64| match source {
                Source::Live => {
                    oldest_age_us = oldest_age_us.max(timestamp_us.saturating_sub(sample_us))
                }
                Source::Held => held = true,
                Source::Omitted => {}
            };
            let groups = groups
                .into_iter()
                .map(|(name, sample)| {
                    note(sample.source, sample.timestamp_us);
                    let fields = live.info.schema.state_group(&name).map_or(&[][..], |g| &g.fields);
                    let sample = GroupSample {
                        values: to_values(fields, &sample.values),
                        timestamp_us: sample.timestamp_us,
                        source: sample.source,
                    };
                    (name, sample)
                })
                .collect();
            for (name, frame) in &frames {
                note(frame.source(), frame.timestamp_us());
                if frame.source() == Source::Omitted {
                    self.base.metrics.track(name).record_frame_omitted();
                }
            }
            self.base.metrics.record_observation(oldest_age_us);
            if held {
                self.base.metrics.record_held_observation();
            }
            let frames = frames.into_iter().collect();
            let observation = Observation { view, timestamp_us, groups, frames };
            self.base.out.push(Output::Emit(Event::Observation(observation)));
        }
    }
}

/// `view` has passed `RobotSchema::validate_view`, which refuses whatever `Sync::add_view` would.
fn add_view<F: FramePayload>(sync: &mut Sync<F>, view: &View) {
    let _ = sync.add_view(ViewSpec {
        name: view.name.as_str().into(),
        period_us: view.period_us(),
        include: view.include.clone(),
        tick: view.tick.clone(),
    });
}

struct FetchedSchema<'a> {
    peer: &'a str,
    name: &'a str,
    yaml: &'a str,
}

struct ReceivedFrame<'a, F> {
    peer: &'a str,
    track: &'a str,
    frame: F,
}
