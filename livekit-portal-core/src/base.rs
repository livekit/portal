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
use std::sync::Arc;
use std::time::Duration;

use livekit_portal_wire::{
    Field, ParticipantSchema, Rpc, SchemaError, TELEMETRY_TRACK, decode_group, schema_name,
};
use serde_json::{Map, Value};

use crate::clock::{ClockOptions, ClockPacket, ClockSync, EstimatorEvent, Exchange, Sample};
use crate::error::{PortalError, PortalResult};
use crate::groups::{GroupSender, Pack};
use crate::io::{
    Connect, Event, OpId, Output, Packet, ParticipantInfo, RPC_RECIPIENT_DISCONNECTED,
};
use crate::keypoint::{self, Keypoint};
use crate::metrics::{DataStream, MetricsRegistry, Received};
use crate::rpc::RpcError;
use crate::session::{PeerId, Presence, PresenceUpdate, Roster, RosterEvent};
use crate::types::{Options, Role, Telemetry, Values, to_values};

struct TelemetryLink {
    fields: Vec<Field>,
    sender: GroupSender,
    /// Fields left out of a send keep their last value.
    last: Values,
    /// Tagged on this peer's track, and expected on others'.
    schema: String,
}

/// The RPCs a peer declared in code, hidden ones included, with `rpc` added.
pub(crate) fn add_rpc(declared: &[Rpc], rpc: Rpc) -> PortalResult<Vec<Rpc>> {
    rpc.validate().map_err(|e| match e {
        SchemaError::Invalid(message) => PortalError::InvalidRpc(message),
        other => PortalError::Schema(other),
    })?;
    if declared.iter().any(|r| r.name == rpc.name) {
        return Err(PortalError::InvalidRpc(format!("RPC `{}` is declared twice", rpc.name)));
    }
    Ok(declared.iter().cloned().chain([rpc]).collect())
}

/// Those the stored schema lists.
pub(crate) fn listed(declared: &[Rpc]) -> Vec<Rpc> {
    declared.iter().filter(|r| !r.hidden).cloned().collect()
}

/// An RPC to a known peer.
pub(crate) struct Call {
    pub to: PeerId,
    pub method: String,
    pub payload: String,
    pub timeout: Option<Duration>,
}

pub(crate) struct Base<F> {
    pub role: Role,
    pub options: Options,
    pub metrics: Arc<MetricsRegistry>,
    pub clock: ClockSync,
    pub roster: Roster,
    pub local_peer: Option<PeerId>,
    /// The stored schema is written once, so RPCs are declared before the first connect.
    pub rpcs_sealed: bool,
    /// Hidden ones included.
    pub declared_rpcs: Vec<Rpc>,
    /// Per operator or observer: its role and the schema name it announces.
    announced: HashMap<PeerId, (Role, Option<String>)>,
    /// Per operator or observer: the fetch of its schema in flight. An answer to an
    /// earlier one, such as a failure from before it rejoined, is ignored.
    fetches: HashMap<PeerId, OpId>,
    /// Those ready to be read: the schema has arrived, or none was announced.
    participants: HashMap<PeerId, Arc<ParticipantInfo>>,
    /// The list changed in the step being handled.
    participants_changed: bool,
    /// Per peer: data track name to its schema name.
    published: HashMap<PeerId, HashMap<String, Option<String>>>,
    subscribed: HashSet<(PeerId, String)>,
    telemetry: Option<TelemetryLink>,
    keypoint_warned: HashSet<PeerId>,
    /// By who they went to.
    calls: HashSet<OpId>,
    next_op: u64,
    scheduled_wake_us: Option<u64>,
    /// Local time of the step being handled.
    pub now_us: u64,
    pub out: Vec<Output<F>>,
    /// Of the step being handled, for the role to act on.
    pub roster_events: Vec<RosterEvent>,
}

impl<F> Base<F> {
    pub fn new(role: Role, options: Options) -> Self {
        let clock = ClockSync::new(ClockOptions {
            is_reference: role == Role::Robot,
            source: options.time_sync_source,
        });
        Self {
            role,
            options,
            metrics: Arc::default(),
            clock,
            roster: Roster::default(),
            local_peer: None,
            rpcs_sealed: false,
            declared_rpcs: Vec::new(),
            announced: HashMap::new(),
            fetches: HashMap::new(),
            participants: HashMap::new(),
            participants_changed: false,
            published: HashMap::new(),
            subscribed: HashSet::new(),
            telemetry: None,
            keypoint_warned: HashSet::new(),
            calls: HashSet::new(),
            next_op: 0,
            scheduled_wake_us: None,
            now_us: 0,
            out: Vec::new(),
            roster_events: Vec::new(),
        }
    }

    pub fn connect(&mut self, input: Connect) -> PortalResult<()> {
        let Connect { local_peer, active_operator, peers, now_us } = input;
        if self.local_peer.is_some() {
            return Err(PortalError::AlreadyConnected);
        }
        self.now_us = now_us;
        self.local_peer = Some(local_peer);
        self.rpcs_sealed = true;
        if self.role == Role::Robot && active_operator.is_some() {
            self.roster.active_operator = active_operator;
        }
        for (peer, presence) in peers {
            self.presence_changed(&peer, &presence);
        }
        self.clock.start_pinging(now_us);
        Ok(())
    }

    pub fn disconnect(&mut self) {
        self.local_peer = None;
        if self.roster.active_operator.take().is_some() {
            self.emit(Event::ActiveOperatorChanged(None));
        }
        self.roster = Roster::default();
        self.announced.clear();
        self.fetches.clear();
        self.participants_changed |= !self.participants.is_empty();
        self.participants.clear();
        self.published.clear();
        self.subscribed.clear();
        self.telemetry = None;
        self.clock.stop_pinging();
        for id in std::mem::take(&mut self.calls) {
            let result = Err(RpcError::new(RPC_RECIPIENT_DISCONNECTED, "disconnected"));
            self.emit(Event::RpcResult { id, result });
        }
    }

    pub fn emit(&mut self, event: Event<F>) {
        self.out.push(Output::Emit(event));
    }

    /// `role_wake_us` is the role's own next deadline.
    pub fn finish(&mut self, role_wake_us: Option<u64>) -> Vec<Output<F>> {
        self.roster_events.clear();
        if std::mem::take(&mut self.participants_changed) {
            self.emit(Event::ParticipantsChanged(self.participants()));
        }
        let next = [self.clock.next_ping_us(), role_wake_us].into_iter().flatten().min();
        if next != self.scheduled_wake_us {
            self.scheduled_wake_us = next;
            self.out.push(Output::ScheduleWake { at_us: next });
        }
        std::mem::take(&mut self.out)
    }

    /// The timestamp given, else the robot's clock at `now_us`.
    pub fn stamp(&mut self, timestamp_us: Option<u64>) -> u64 {
        timestamp_us.unwrap_or_else(|| self.clock.now(self.now_us))
    }

    pub fn is_self(&self, peer: &str) -> bool {
        self.local_peer.as_deref() == Some(peer)
    }

    pub fn presence_changed(&mut self, peer: &str, presence: &Presence) {
        if self.is_self(peer) {
            return;
        }
        let update = PresenceUpdate { self_role: self.role, peer, presence };
        for event in self.roster.update(update) {
            self.roster_event(event);
        }
        self.note_participant(peer, presence);
    }

    fn note_participant(&mut self, peer: &str, presence: &Presence) {
        let Some(role @ (Role::Operator | Role::Observer)) = presence.compatible_role() else {
            // It may have been one before.
            self.forget_participant(peer);
            return;
        };
        let announced = (role, presence.schema.clone());
        if self.announced.get(peer) == Some(&announced) {
            return;
        }
        self.announced.insert(peer.to_string(), announced);
        match &presence.schema {
            Some(name) => {
                let id = self.next_op();
                self.fetches.insert(peer.to_string(), id);
                let (peer, name) = (peer.to_string(), name.clone());
                self.out.push(Output::FetchSchema { id, peer, name })
            }
            None => self.set_participant(empty_participant(peer, role)),
        }
    }

    /// Whether the answer is to the fetch of an operator's or observer's schema.
    pub fn is_participant_fetch(&self, reply: &SchemaReply<'_>) -> bool {
        self.fetches.get(reply.peer) == Some(&reply.id)
    }

    pub fn on_participant_schema(&mut self, reply: SchemaReply<'_>) {
        let SchemaReply { id, peer, name, result } = reply;
        if self.fetches.get(peer) != Some(&id) {
            return;
        }
        self.fetches.remove(peer);
        // The current fetch, so the announcement it was made for still stands.
        let Some(role) = self.announced.get(peer).map(|(role, _)| *role) else {
            return;
        };
        let parsed = result.and_then(|yaml| {
            check_schema_name(name, yaml)?;
            ParticipantSchema::parse(yaml).map(|schema| (yaml, schema)).map_err(|e| e.to_string())
        });
        let info = match parsed {
            Ok((yaml, schema)) => ParticipantInfo {
                identity: peer.to_string(),
                role,
                yaml: yaml.into(),
                schema: Arc::new(schema),
            },
            Err(e) => {
                log::error!(
                    "[schema] cannot read the schema of '{peer}', listing it with an empty one: {e}"
                );
                empty_participant(peer, role)
            }
        };
        self.set_participant(info);
    }

    fn set_participant(&mut self, info: ParticipantInfo) {
        if self.participants.get(&info.identity).is_some_and(|known| **known == info) {
            return;
        }
        self.participants.insert(info.identity.clone(), Arc::new(info));
        self.participants_changed = true;
    }

    fn forget_participant(&mut self, peer: &str) {
        self.announced.remove(peer);
        self.fetches.remove(peer);
        if self.participants.remove(peer).is_some() {
            self.participants_changed = true;
        }
    }

    /// Every operator and observer, sorted by identity.
    pub fn participants(&self) -> Vec<Arc<ParticipantInfo>> {
        let mut found: Vec<_> = self.participants.values().cloned().collect();
        found.sort_by(|a, b| a.identity.cmp(&b.identity));
        found
    }

    pub fn peer_left(&mut self, peer: &str) {
        self.forget_participant(peer);
        self.published.remove(peer);
        self.subscribed.retain(|(p, _)| p != peer);
        self.keypoint_warned.remove(peer);
        self.metrics.forget_sender(peer);
        for event in self.roster.remove(peer) {
            self.roster_event(event);
        }
    }

    fn roster_event(&mut self, event: RosterEvent) {
        match event {
            RosterEvent::OperatorLeft => {}
            RosterEvent::ActiveOperatorChanged => {
                self.emit(Event::ActiveOperatorChanged(self.roster.active_operator.clone()))
            }
            // Whoever answers next may be a restarted robot with a new clock.
            RosterEvent::RobotLeft => self.clock.restart(),
        }
        self.roster_events.push(event);
    }

    /// `peers` is the room as it is now: whoever is not in it left during the outage.
    pub fn link_restored(&mut self, peers: &[(PeerId, Presence)]) {
        let present = |peer: &PeerId| peers.iter().any(|(p, _)| p == peer);
        let mut gone: HashSet<PeerId> = self.roster.known_peers().cloned().collect();
        gone.extend(self.announced.keys().cloned());
        gone.extend(self.published.keys().cloned());
        gone.retain(|peer| !present(peer));
        for peer in gone {
            self.peer_left(&peer);
        }
        // A fetch in flight may have been lost with the link: ask again.
        for (peer, _) in self.fetches.drain() {
            self.announced.remove(&peer);
        }
        for (peer, presence) in peers {
            self.presence_changed(peer, presence);
        }
        // A subscription may not have survived: ask again, which a live one ignores.
        self.subscribed.clear();
    }

    pub fn track_published(&mut self, published: Published<'_>) {
        let Published { peer, track, schema } = published;
        if self.is_self(peer) {
            return;
        }
        let tracks = self.published.entry(peer.to_string()).or_default();
        tracks.insert(track.to_string(), schema.map(String::from));
        // A track published again is a new track to the driver: subscribe afresh.
        self.subscribed.remove(&(peer.to_string(), track.to_string()));
    }

    pub fn track_unpublished(&mut self, peer: &str, track: &str) {
        if let Some(tracks) = self.published.get_mut(peer) {
            tracks.remove(track);
        }
        self.subscribed.remove(&(peer.to_string(), track.to_string()));
    }

    /// Telemetry is decided here: every Portal peer on the same schema.
    pub fn reconcile(&mut self, wants: impl Fn(&Roster, &Wanted<'_>) -> bool) {
        let telemetry_schema = self.telemetry.as_ref().map(|link| link.schema.as_str());
        for (peer, tracks) in &self.published {
            for (track, schema) in tracks {
                let wanted = Wanted { peer, track, schema: schema.as_deref() };
                let wanted = if track == TELEMETRY_TRACK {
                    telemetry_schema.is_some()
                        && wanted.schema == telemetry_schema
                        && self.roster.is_known_peer(peer)
                } else {
                    wants(&self.roster, &wanted)
                };
                let key = (peer.clone(), track.clone());
                match (wanted, self.subscribed.contains(&key)) {
                    (true, false) => {
                        self.subscribed.insert(key);
                        self.out
                            .push(Output::Subscribe { peer: peer.clone(), track: track.clone() });
                    }
                    (false, true) => {
                        self.subscribed.remove(&key);
                        self.out
                            .push(Output::Unsubscribe { peer: peer.clone(), track: track.clone() });
                    }
                    (true, true) | (false, false) => {}
                }
            }
        }
    }

    /// Empty fields mean no telemetry.
    pub fn set_telemetry(&mut self, link: Option<(&[Field], &str)>) {
        if self.telemetry.take().is_some() {
            self.out.push(Output::CloseTrack { track: TELEMETRY_TRACK.to_string() });
        }
        let Some((fields, schema)) = link.filter(|(fields, _)| !fields.is_empty()) else {
            return;
        };
        self.telemetry = Some(TelemetryLink {
            fields: fields.to_vec(),
            sender: GroupSender::telemetry(fields),
            last: Values::new(),
            schema: schema.to_string(),
        });
        self.out.push(Output::OpenTrack {
            track: TELEMETRY_TRACK.to_string(),
            schema: schema.to_string(),
        });
    }

    pub fn send_telemetry(&mut self, input: SendTelemetry<'_>) -> PortalResult<()> {
        let SendTelemetry { values, timestamp_us, now_us } = input;
        if self.local_peer.is_none() {
            return Err(PortalError::NotConnected);
        }
        self.now_us = now_us;
        let timestamp_us = self.stamp(timestamp_us);
        let link = self.telemetry.as_mut().ok_or(PortalError::NoTelemetrySchema)?;
        // Fields left out keep their last value. Until every field has been sent once, the
        // sample is incomplete and refused, and a refused sample changes nothing.
        let previous: Vec<_> = values
            .iter()
            .map(|(name, value)| (name, link.last.insert(name.clone(), *value)))
            .collect();
        let pack = Pack { values: &link.last, only: None, timestamp_us, in_reply_to_ts_us: None };
        let packed = match link.sender.pack(pack) {
            Ok(packed) => packed,
            Err(e) => {
                for (name, value) in previous {
                    match value {
                        Some(value) => link.last.insert(name.clone(), value),
                        None => link.last.shift_remove(name),
                    };
                }
                return Err(e);
            }
        };
        for packed in packed {
            self.metrics.bump_sent(DataStream::Telemetry);
            let track = packed.track.to_string();
            self.out.push(Output::PushFrame { track, timestamp_us, payload: packed.payload });
        }
        Ok(())
    }

    pub fn on_telemetry_frame(&mut self, frame: DataFrame<'_>) {
        let DataFrame { peer, timestamp_us, payload, .. } = frame;
        let Some(link) = self.telemetry.as_ref().filter(|_| self.roster.is_known_peer(peer)) else {
            return;
        };
        let Ok(values) = decode_group(&link.fields, payload) else {
            log::warn!("[bad-payload] telemetry from '{peer}' does not fit the schema");
            return;
        };
        let values = to_values(&link.fields, &values);
        let now_us = self.now_us;
        let stream = DataStream::Telemetry;
        let received = Received { stream, sender: peer, group: "", timestamp_us, now_us };
        self.metrics.record_received(received);
        self.emit(Event::Telemetry(Telemetry { values, timestamp_us, sender: peer.to_string() }));
    }

    pub fn send_keypoint(&mut self, input: SendKeypoint<'_>) -> PortalResult<()> {
        let SendKeypoint { kind, payload, timestamp_us, now_us } = input;
        let sender = self.local_peer.clone().ok_or(PortalError::NotConnected)?;
        self.now_us = now_us;
        let timestamp_us = self.stamp(timestamp_us);
        self.out.push(Output::SendPacket {
            kind: Packet::Keypoint,
            payload: keypoint::encode(kind, &payload, timestamp_us),
            reliable: true,
            to: None,
        });
        self.emit(Event::Keypoint(Keypoint {
            kind: kind.to_string(),
            payload,
            timestamp_us,
            sender,
        }));
        Ok(())
    }

    pub fn on_packet(&mut self, packet: ReceivedPacket<'_>) {
        let ReceivedPacket { kind, from, payload } = packet;
        if self.is_self(from) {
            return;
        }
        match kind {
            Packet::Clock => self.on_clock(from, payload),
            Packet::Keypoint => self.on_keypoint(from, payload),
        }
    }

    fn on_clock(&mut self, from: &str, payload: &[u8]) {
        match (self.role, ClockPacket::decode(payload)) {
            (Role::Robot, Some(ClockPacket::Ping { seq, t1 })) => {
                let pong = ClockPacket::Pong { seq, t1, t2: self.now_us, t3: self.now_us };
                self.send_clock(pong, from.to_string());
            }
            (Role::Operator | Role::Observer, Some(ClockPacket::Pong { seq, t1, t2, t3 })) => {
                if self.local_peer.is_none()
                    || self.roster.robot.as_deref() != Some(from)
                    || !self.clock.claim_pong(seq, t1)
                {
                    return;
                }
                let Ok(sample) = Sample::try_from(Exchange { t1, t2, t3, t4: self.now_us }) else {
                    return;
                };
                self.metrics.record_rtt(sample.rtt_us);
                let event = self.clock.record(from, sample);
                if matches!(event, EstimatorEvent::Synced | EstimatorEvent::Resynced)
                    && self.clock.announces_sync()
                {
                    self.emit(Event::TimeSynced);
                }
            }
            _ => {}
        }
    }

    fn on_keypoint(&mut self, from: &str, payload: &[u8]) {
        if !self.roster.is_known_peer(from) {
            return;
        }
        match keypoint::decode(payload, from.to_string()) {
            Ok(keypoint) => self.emit(Event::Keypoint(keypoint)),
            Err(e) if self.keypoint_warned.insert(from.to_string()) => {
                log::warn!("[bad-payload] keypoint from '{from}' is not valid: {e}");
            }
            Err(_) => {}
        }
    }

    fn send_clock(&mut self, packet: ClockPacket, to: PeerId) {
        self.out.push(Output::SendPacket {
            kind: Packet::Clock,
            payload: packet.encode(),
            reliable: false,
            to: Some(to),
        });
    }

    pub fn on_wake(&mut self) {
        let robot = self.roster.robot.clone();
        if let Some((ping, robot)) = self.clock.poll_ping(self.now_us, robot.as_deref()) {
            self.metrics.record_ping_sent();
            self.send_clock(ping, robot);
        }
    }

    /// Where a call goes: `to`, else the only other Portal peer in the room.
    pub fn rpc_destination(&self, to: Option<PeerId>) -> PortalResult<PeerId> {
        if self.local_peer.is_none() {
            return Err(PortalError::NotConnected);
        }
        if let Some(to) = to {
            return Ok(to);
        }
        // Participants without a Portal role, such as agents, do not count.
        let roster = &self.roster;
        let mut known = roster.robot.iter().chain(&roster.operators).chain(&roster.observers);
        let Some(peer) = known.next() else {
            return Err(PortalError::NoPeer);
        };
        if known.any(|other| other != peer) {
            return Err(PortalError::AmbiguousPeer);
        }
        Ok(peer.clone())
    }

    pub fn participant(&self, peer: &str) -> Option<&Arc<ParticipantInfo>> {
        self.participants.get(peer)
    }

    pub fn send_rpc(&mut self, id: OpId, call: Call) {
        let Call { to, method, payload, timeout } = call;
        self.calls.insert(id);
        self.out.push(Output::Rpc { id, to, method, payload, timeout });
    }

    pub fn rpc_response(&mut self, id: OpId, result: Result<String, RpcError>) {
        if self.calls.remove(&id) {
            self.emit(Event::RpcResult { id, result });
        }
    }

    pub fn next_op(&mut self) -> OpId {
        let id = OpId(self.next_op);
        self.next_op += 1;
        id
    }
}

fn empty_participant(peer: &str, role: Role) -> ParticipantInfo {
    let schema = Arc::default();
    ParticipantInfo { identity: peer.to_string(), role, yaml: "".into(), schema }
}

/// The server lets a blob be overwritten, so a name is trusted only once the text hashes to it.
pub(crate) fn check_schema_name(name: &str, yaml: &str) -> Result<(), String> {
    if schema_name(yaml) != name {
        return Err(format!("the stored text does not match its name '{name}'"));
    }
    Ok(())
}

/// A data track another peer published, with the schema it is tagged with.
#[derive(Clone, Copy)]
pub(crate) struct Published<'a> {
    pub peer: &'a str,
    pub track: &'a str,
    pub schema: Option<&'a str>,
}

pub(crate) struct ReceivedPacket<'a> {
    pub kind: Packet,
    pub from: &'a str,
    pub payload: &'a [u8],
}

/// A data track frame with its timestamp.
pub(crate) struct DataFrame<'a> {
    pub peer: &'a str,
    pub track: &'a str,
    pub timestamp_us: u64,
    pub payload: &'a [u8],
}

/// Answers `Output::FetchSchema`.
pub(crate) struct SchemaReply<'a> {
    pub id: OpId,
    pub peer: &'a str,
    pub name: &'a str,
    pub result: Result<&'a str, String>,
}

pub(crate) struct Wanted<'a> {
    pub peer: &'a str,
    pub track: &'a str,
    pub schema: Option<&'a str>,
}

pub struct SendTelemetry<'a> {
    pub values: &'a Values,
    pub timestamp_us: Option<u64>,
    pub now_us: u64,
}

pub struct SendKeypoint<'a> {
    pub kind: &'a str,
    pub payload: Map<String, Value>,
    pub timestamp_us: Option<u64>,
    pub now_us: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_that_left_is_warned_about_again() {
        let mut base = Base::<()>::new(Role::Robot, Options::default());
        base.presence_changed("op", &Presence::local(Role::Operator));
        base.on_packet(ReceivedPacket { kind: Packet::Keypoint, from: "op", payload: b"not json" });
        assert!(base.keypoint_warned.contains("op"));
        base.peer_left("op");
        assert!(base.keypoint_warned.is_empty());
    }
}
