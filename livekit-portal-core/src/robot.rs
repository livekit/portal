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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use livekit_portal_wire::{
    DeclaredRpcs, GroupKind, RobotSchema, Rpc, decode_action, parse_track_name, schema_name,
    track_name,
};

use crate::base::{Base, DataFrame, Published, ReceivedPacket, SchemaReply, add_rpc, listed};
use crate::error::{PortalError, PortalResult};
use crate::groups::{GroupSender, Pack};
use crate::io::{
    Connect, Event, Input, OpId, Output, PEER_WAIT_US, RPC_NOT_AUTHORIZED, RPC_NOT_CONNECTED,
    RPC_PRESENCE_FAILED, RpcId, RpcRequest, SetActiveOperator, Step,
};
use crate::metrics::{DataStream, Received};
use crate::rpc::RpcError;
use crate::session::{PeerId, Presence, RosterEvent};
use crate::sync::Thinning;
use crate::types::{Action, Options, Role, Values, to_values};

pub struct RobotInit {
    /// Stored for other peers as written, with the RPCs declared in code added.
    pub yaml: String,
    pub options: Options,
}

pub struct SendState<'a> {
    pub values: &'a Values,
    pub group: Option<&'a str>,
    pub timestamp_us: Option<u64>,
    pub now_us: u64,
}

pub struct SendVideoFrame<'a> {
    /// As the schema's `videos:` names it.
    pub video: &'a str,
    pub timestamp_us: Option<u64>,
    pub now_us: u64,
}

/// The outcome of a pointer write, for whoever asked.
struct Answer {
    id: OpId,
    /// `None` for the robot's own call.
    caller: Option<RpcId>,
    result: Result<String, RpcError>,
}

/// A write of the pointer to the room.
struct SetActive {
    id: OpId,
    identity: Option<PeerId>,
    caller: Option<RpcId>,
}

struct LatestAction {
    action: Arc<Action>,
    /// The earlier of its timestamp and its arrival, so one stamped ahead of this clock still
    /// ages out.
    fresh_from_us: u64,
}

impl LatestAction {
    fn is_fresh(&self, schema: &RobotSchema, group: &str, now_us: u64) -> bool {
        let max_age_us = schema.action_group(group).map_or(0, |g| g.max_age_us());
        now_us.saturating_sub(self.fresh_from_us) <= max_age_us
    }
}

/// From a caller not yet in the rosters.
struct WaitingRpc {
    id: RpcId,
    from: PeerId,
    payload: String,
    deadline_us: u64,
}

pub struct RobotCore<F> {
    pub(crate) base: Base<F>,
    written: String,
    /// As stored: `written` with the RPCs declared in code.
    yaml: Arc<str>,
    schema: Arc<RobotSchema>,
    schema_name: String,
    state: GroupSender,
    /// Per video, to thin to its rate.
    video_thinning: HashMap<String, Thinning>,
    /// Per group, from the active operator.
    latest_actions: HashMap<String, LatestAction>,
    /// Warned once about tagging another schema.
    schema_warned: HashSet<PeerId>,
    /// Oldest first. Only the first is in flight, so the room and this robot see them land in
    /// the same order.
    setting_active: VecDeque<SetActive>,
    waiting_rpcs: Vec<WaitingRpc>,
}

impl<F> RobotCore<F> {
    pub fn new(init: RobotInit) -> PortalResult<Self> {
        let RobotInit { yaml, options } = init;
        let schema = RobotSchema::parse_written(&yaml)?;
        for group in schema.state.iter().chain(&schema.action) {
            if group.payload_len() > 1200 {
                log::warn!(
                    "group '{}' is {} bytes per sample; above 1200 it is split across packets, \
                     and losing one loses the sample",
                    group.name,
                    group.payload_len()
                );
            }
        }
        Ok(Self {
            base: Base::new(Role::Robot, options),
            schema_name: schema_name(&yaml),
            state: GroupSender::new(GroupKind::State, &schema.state),
            yaml: yaml.as_str().into(),
            written: yaml,
            schema: Arc::new(schema),
            video_thinning: HashMap::new(),
            latest_actions: HashMap::new(),
            schema_warned: HashSet::new(),
            setting_active: VecDeque::new(),
            waiting_rpcs: Vec::new(),
        })
    }

    pub fn schema(&self) -> &Arc<RobotSchema> {
        &self.schema
    }

    pub fn declare_rpc(&mut self, rpc: Rpc) -> PortalResult<()> {
        if self.base.rpcs_sealed {
            return Err(PortalError::RpcAfterConnect);
        }
        let rpcs = add_rpc(&self.base.declared_rpcs, rpc)?;
        let yaml = DeclaredRpcs { written: &self.written, rpcs: &listed(&rpcs) };
        let yaml = yaml.stored_yaml();
        self.schema = Arc::new(RobotSchema::parse(&yaml)?);
        self.schema_name = schema_name(&yaml);
        self.yaml = yaml.into();
        self.base.declared_rpcs = rpcs;
        Ok(())
    }

    pub fn yaml(&self) -> &Arc<str> {
        &self.yaml
    }

    pub fn local_presence(&self) -> Presence {
        Presence {
            active_operator: self.base.roster.active_operator.clone(),
            schema: Some(self.schema_name.clone()),
            ..Presence::local(Role::Robot)
        }
    }

    pub fn connect(&mut self, input: Connect) -> PortalResult<Vec<Output<F>>> {
        self.base.connect(input)?;
        self.announce_schema();
        for group in &self.schema.state {
            self.base.out.push(Output::OpenTrack {
                track: track_name(GroupKind::State, &group.name),
                schema: self.schema_name.clone(),
            });
        }
        self.base.set_telemetry(Some((&self.schema.telemetry, &self.schema_name)));
        Ok(self.finish())
    }

    pub fn disconnect(&mut self) -> Vec<Output<F>> {
        self.base.disconnect();
        self.latest_actions.clear();
        let not_connected = || Err(RpcError::new(RPC_NOT_CONNECTED, "robot not connected"));
        for SetActive { id, caller, .. } in std::mem::take(&mut self.setting_active) {
            self.answer(Answer { id, caller, result: not_connected() });
        }
        for waiting in std::mem::take(&mut self.waiting_rpcs) {
            self.base.out.push(Output::RpcReply { id: waiting.id, result: not_connected() });
        }
        self.finish()
    }

    pub fn handle(&mut self, step: Step<'_, F>) -> Vec<Output<F>> {
        let Step { input, now_us } = step;
        self.base.now_us = now_us;
        match input {
            Input::PresenceChanged { peer, presence } => {
                self.base.presence_changed(peer, &presence)
            }
            Input::PeerLeft { peer } => {
                self.base.peer_left(peer);
                self.schema_warned.remove(peer);
            }
            Input::TrackPublished { peer, track, schema } => {
                let published = Published { peer, track, schema };
                self.warn_other_schema(published);
                self.base.track_published(published);
            }
            Input::TrackUnpublished { peer, track } => self.base.track_unpublished(peer, track),
            Input::Frame { peer, track, timestamp_us: Some(timestamp_us), payload } => {
                self.on_frame(DataFrame { peer, track, timestamp_us, payload })
            }
            Input::Frame { timestamp_us: None, .. } => {}
            Input::Packet { kind, from, payload } => {
                self.base.on_packet(ReceivedPacket { kind, from, payload })
            }
            Input::RpcRequest(request) => self.on_rpc_request(request),
            Input::RpcResponse { id, result } => self.base.rpc_response(id, result),
            Input::PresenceSet { id, result } => self.on_presence_set(id, result),
            Input::LinkRestored { peers } => {
                self.base.link_restored(&peers);
                self.schema_warned.retain(|peer| self.base.roster.is_known_peer(peer));
                // A blob does not outlive its participant, so store it again.
                self.announce_schema();
            }
            Input::Wake => self.base.on_wake(),
            Input::Schema { id, peer, name, result } => {
                self.base.on_participant_schema(SchemaReply { id, peer, name, result });
            }
            // The robot receives no video.
            Input::VideoFrame { .. } => {}
        }
        self.finish()
    }

    pub fn send_state(&mut self, input: SendState<'_>) -> PortalResult<Vec<Output<F>>> {
        let SendState { values, group, timestamp_us, now_us } = input;
        if self.base.local_peer.is_none() {
            return Err(PortalError::NotConnected);
        }
        self.base.now_us = now_us;
        let timestamp_us = self.base.stamp(timestamp_us);
        let pack = Pack { values, only: group, timestamp_us, in_reply_to_ts_us: None };
        for packed in self.state.pack(pack)? {
            self.base.metrics.bump_sent(DataStream::State);
            let track = packed.track.to_string();
            self.base.out.push(Output::PushFrame { track, timestamp_us, payload: packed.payload });
        }
        Ok(std::mem::take(&mut self.base.out))
    }

    /// `None`: skip this frame, the video's rate does not call for one yet.
    pub fn send_video_frame(&mut self, input: SendVideoFrame<'_>) -> PortalResult<Option<u64>> {
        let SendVideoFrame { video, timestamp_us, now_us } = input;
        let unknown = || PortalError::UnknownVideo { name: video.to_string() };
        let declared = self.schema.video(video).ok_or_else(unknown)?;
        self.base.now_us = now_us;
        let timestamp_us = self.base.stamp(timestamp_us);
        if !self.video_thinning.contains_key(video) {
            self.video_thinning.insert(video.to_string(), Thinning::new(declared.period_us()));
        }
        let admitted = self.video_thinning.get_mut(video).is_some_and(|t| t.admit(timestamp_us));
        Ok(admitted.then_some(timestamp_us))
    }

    /// The newest action of each group, leaving out groups older than their `max_age`: the
    /// per-group deadman.
    pub fn actions(&mut self, now_us: u64) -> HashMap<String, Arc<Action>> {
        let now_us = self.base.clock.now(now_us);
        let schema = &self.schema;
        self.latest_actions
            .iter()
            .filter(|(group, latest)| latest.is_fresh(schema, group, now_us))
            .map(|(group, latest)| (group.clone(), latest.action.clone()))
            .collect()
    }

    /// The newest action of `group`, unless older than its `max_age`.
    pub fn action(&mut self, group: &str, now_us: u64) -> Option<Arc<Action>> {
        let now_us = self.base.clock.now(now_us);
        let latest = self.latest_actions.get(group)?;
        latest.is_fresh(&self.schema, group, now_us).then(|| latest.action.clone())
    }

    /// The pointer changes once the room has it; the outcome arrives as `Event::RpcResult`.
    pub fn set_active_operator(
        &mut self,
        input: SetActiveOperator,
    ) -> PortalResult<(OpId, Vec<Output<F>>)> {
        let SetActiveOperator { identity, now_us } = input;
        self.base.now_us = now_us;
        if self.base.local_peer.is_none() {
            return Err(PortalError::NotConnected);
        }
        let id = self.change_active_operator(identity, None);
        Ok((id, self.finish()))
    }

    fn announce_schema(&mut self) {
        self.base
            .out
            .push(Output::DefineSchema { name: self.schema_name.clone(), yaml: self.yaml.clone() });
    }

    fn finish(&mut self) -> Vec<Output<F>> {
        // A caller's role attribute may land after its RPC, so a call waits briefly for it.
        for waiting in std::mem::take(&mut self.waiting_rpcs) {
            let roster = &self.base.roster;
            if roster.operators.contains(&waiting.from) || roster.observers.contains(&waiting.from)
            {
                let identity = (!waiting.payload.is_empty()).then_some(waiting.payload);
                self.change_active_operator(identity, Some(waiting.id));
            } else if self.base.now_us >= waiting.deadline_us {
                let error = RpcError::new(
                    RPC_NOT_AUTHORIZED,
                    "only operators and observers may set the active operator",
                );
                self.base.out.push(Output::RpcReply { id: waiting.id, result: Err(error) });
            } else {
                self.waiting_rpcs.push(waiting);
            }
        }
        if self.base.roster_events.contains(&RosterEvent::OperatorLeft) {
            let roster = &self.base.roster;
            self.latest_actions
                .retain(|_, latest| roster.operators.contains(&latest.action.sender));
        }
        let (schema, name) = (&self.schema, self.schema_name.as_str());
        self.base.reconcile(|roster, wanted| {
            let Some((GroupKind::Action, group)) = parse_track_name(wanted.track) else {
                return false;
            };
            wanted.schema == Some(name)
                && schema.action_group(group).is_some()
                && roster.operators.contains(wanted.peer)
        });
        let rpc_deadline_us = self.waiting_rpcs.iter().map(|w| w.deadline_us).min();
        self.base.finish(rpc_deadline_us)
    }

    fn warn_other_schema(&mut self, published: Published<'_>) {
        let Published { peer, track, schema } = published;
        let is_action = matches!(parse_track_name(track), Some((GroupKind::Action, _)));
        if !is_action || schema == Some(self.schema_name.as_str()) {
            return;
        }
        if !self.schema_warned.insert(peer.to_string()) {
            return;
        }
        log::warn!(
            "[schema-mismatch] ignoring actions from '{peer}': its track '{track}' is tagged \
             with schema {schema:?}, this robot's is '{}'",
            self.schema_name
        );
    }

    fn on_frame(&mut self, frame: DataFrame<'_>) {
        let DataFrame { peer, track, timestamp_us, payload } = frame;
        let Some((GroupKind::Action, group)) = parse_track_name(track) else {
            self.base.on_telemetry_frame(frame);
            return;
        };
        if self.base.roster.active_operator.as_deref() != Some(peer) {
            return;
        }
        let Some(group) = self.schema.action_group(group) else {
            return;
        };
        let Ok((in_reply_to_ts_us, values)) = decode_action(&group.fields, payload) else {
            log::warn!(
                "[bad-payload] action '{}' from '{peer}' does not fit the schema",
                group.name
            );
            return;
        };
        let received_at_us = self.base.clock.now(self.base.now_us);
        if received_at_us.saturating_sub(timestamp_us) > group.max_age_us() {
            self.base.metrics.record_stale_action();
            return;
        }
        self.base.metrics.record_received(Received {
            stream: DataStream::Action,
            sender: peer,
            group: &group.name,
            timestamp_us,
            now_us: self.base.now_us,
        });
        self.base.metrics.record_e2e(in_reply_to_ts_us, received_at_us);
        let action = Arc::new(Action {
            group: group.name.clone(),
            values: to_values(&group.fields, &values),
            timestamp_us,
            in_reply_to_ts_us,
            sender: peer.to_string(),
            active: true,
        });
        let fresh_from_us = timestamp_us.min(received_at_us);
        let latest = LatestAction { action: action.clone(), fresh_from_us };
        self.latest_actions.insert(group.name.clone(), latest);
        self.base.emit(Event::Action(action));
    }

    fn on_rpc_request(&mut self, request: RpcRequest<'_>) {
        let RpcRequest { id, from, payload } = request;
        self.waiting_rpcs.push(WaitingRpc {
            id,
            from: from.to_string(),
            payload: payload.to_string(),
            deadline_us: self.base.now_us.saturating_add(PEER_WAIT_US),
        });
    }

    /// The pointer moves once the attribute write lands, so every peer sees the value the robot
    /// acts on.
    fn change_active_operator(&mut self, identity: Option<PeerId>, caller: Option<RpcId>) -> OpId {
        let id = self.base.next_op();
        self.setting_active.push_back(SetActive { id, identity, caller });
        if self.setting_active.len() == 1 {
            self.write_active_operator();
        }
        id
    }

    fn write_active_operator(&mut self) {
        let Some(SetActive { id, identity, .. }) = self.setting_active.front() else {
            return;
        };
        let presence = Presence { active_operator: identity.clone(), ..self.local_presence() };
        self.base.out.push(Output::SetPresence { id: *id, presence });
    }

    fn on_presence_set(&mut self, id: OpId, result: Result<(), String>) {
        let Some(SetActive { identity, caller, .. }) =
            self.setting_active.pop_front_if(|write| write.id == id)
        else {
            return;
        };
        let reply = match result {
            Ok(()) => {
                if self.base.roster.active_operator != identity {
                    self.base.roster.active_operator = identity.clone();
                    self.latest_actions.clear();
                    self.base.emit(Event::ActiveOperatorChanged(identity));
                }
                Ok(String::new())
            }
            Err(e) => {
                let message = format!("presence update failed: {e}");
                Err(RpcError::new(RPC_PRESENCE_FAILED, message))
            }
        };
        self.answer(Answer { id, caller, result: reply });
        self.write_active_operator();
    }

    fn answer(&mut self, answer: Answer) {
        let Answer { id, caller, result } = answer;
        match caller {
            Some(caller) => self.base.out.push(Output::RpcReply { id: caller, result }),
            None => self.base.emit(Event::RpcResult { id, result }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VideoFrameData;

    #[test]
    fn a_peer_that_left_is_warned_about_again() {
        let yaml = "version: 2\naction:\n  - { group: arm, fields: [{ name: j1, dtype: f32 }] }\n";
        let init = RobotInit { yaml: yaml.into(), options: Options::default() };
        let mut robot = RobotCore::<VideoFrameData>::new(init).unwrap();
        let track = "portal.action.arm";
        let input = Input::TrackPublished { peer: "op", track, schema: Some("portal/other") };
        robot.handle(Step { input, now_us: 0 });
        assert!(robot.schema_warned.contains("op"));
        robot.handle(Step { input: Input::PeerLeft { peer: "op" }, now_us: 0 });
        assert!(robot.schema_warned.is_empty());
    }
}
