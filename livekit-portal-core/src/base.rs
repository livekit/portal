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

use livekit_portal_wire::{Field, TELEMETRY_TRACK, decode_group};
use serde_json::{Map, Value};

use crate::clock::{ClockOptions, ClockPacket, ClockSync, EstimatorEvent, Exchange, Sample};
use crate::error::{PortalError, PortalResult};
use crate::groups::{GroupSender, Pack};
use crate::io::{Connect, Event, OpId, Output, Packet, RPC_RECIPIENT_DISCONNECTED};
use crate::keypoint::{self, Keypoint};
use crate::metrics::{DataStream, MetricsRegistry};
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

pub(crate) struct PerformRpc {
    /// `None` picks `default`, or the only other peer in the room.
    pub to: Option<PeerId>,
    pub default: Option<PeerId>,
    pub method: String,
    pub payload: String,
    pub timeout_ms: Option<u32>,
}

pub(crate) struct Base<F> {
    pub role: Role,
    pub options: Options,
    pub metrics: Arc<MetricsRegistry>,
    pub clock: ClockSync,
    pub roster: Roster,
    pub local_peer: Option<PeerId>,
    /// Everyone else in the room, Portal peer or not.
    pub peers: HashSet<PeerId>,
    /// Per peer: data track name to its schema name.
    published: HashMap<PeerId, HashMap<String, Option<String>>>,
    subscribed: HashSet<(PeerId, String)>,
    telemetry: Option<TelemetryLink>,
    keypoint_warned: HashSet<PeerId>,
    /// By who they went to.
    calls: HashMap<OpId, PeerId>,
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
            metrics: Arc::new(MetricsRegistry::new()),
            clock,
            roster: Roster::default(),
            local_peer: None,
            peers: HashSet::new(),
            published: HashMap::new(),
            subscribed: HashSet::new(),
            telemetry: None,
            keypoint_warned: HashSet::new(),
            calls: HashMap::new(),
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
        self.roster.active_operator = None;
        self.roster.clear_for_reconnect();
        self.peers.clear();
        self.published.clear();
        self.subscribed.clear();
        self.telemetry = None;
        self.clock.stop_pinging();
        for (id, _) in std::mem::take(&mut self.calls) {
            let result = Err(RpcError::new(RPC_RECIPIENT_DISCONNECTED, "disconnected", None));
            self.emit(Event::RpcResult { id, result });
        }
    }

    pub fn emit(&mut self, event: Event<F>) {
        self.out.push(Output::Emit(event));
    }

    /// `role_wake_us` is the role's own next deadline.
    pub fn finish(&mut self, role_wake_us: Option<u64>) -> Vec<Output<F>> {
        self.roster_events.clear();
        let next = [self.clock.next_ping_us(), role_wake_us].into_iter().flatten().min();
        if next != self.scheduled_wake_us {
            self.scheduled_wake_us = next;
            self.out.push(Output::ScheduleWake { at_us: next });
        }
        std::mem::take(&mut self.out)
    }

    pub fn stamp(&mut self, timestamp_us: Option<u64>, now_us: u64) -> u64 {
        timestamp_us.unwrap_or_else(|| self.clock.now(now_us))
    }

    pub fn is_self(&self, peer: &str) -> bool {
        self.local_peer.as_deref() == Some(peer)
    }

    pub fn peer_joined(&mut self, peer: &str) {
        if !self.is_self(peer) {
            self.peers.insert(peer.to_string());
        }
    }

    pub fn presence_changed(&mut self, peer: &str, presence: &Presence) {
        if self.is_self(peer) {
            return;
        }
        self.peers.insert(peer.to_string());
        let update = PresenceUpdate { self_role: self.role, peer, presence };
        if let Some(event) = self.roster.update(update) {
            self.roster_event(event);
        }
    }

    pub fn peer_left(&mut self, peer: &str) {
        self.peers.remove(peer);
        self.published.remove(peer);
        self.subscribed.retain(|(p, _)| p != peer);
        for event in self.roster.remove(peer) {
            self.roster_event(event);
        }
    }

    fn roster_event(&mut self, event: RosterEvent) {
        match &event {
            RosterEvent::OperatorJoined(id) => self.emit(Event::OperatorJoined(id.clone())),
            RosterEvent::OperatorLeft(id) => self.emit(Event::OperatorLeft(id.clone())),
            RosterEvent::ActiveOperatorChanged(id) => {
                self.emit(Event::ActiveOperatorChanged(id.clone()))
            }
            // Whoever answers next may be a restarted robot with a new clock.
            RosterEvent::RobotLeft => self.clock.restart(),
        }
        self.roster_events.push(event);
    }

    pub fn link_restored(&mut self) {
        self.roster.clear_for_reconnect();
    }

    pub fn track_published(&mut self, peer: &str, track: &str, schema: Option<&str>) {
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
            sender: GroupSender::unthinned("telemetry", fields),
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
        let timestamp_us = self.stamp(timestamp_us, now_us);
        let link = self.telemetry.as_mut().ok_or(PortalError::NoTelemetrySchema)?;
        // Until every field has been sent once, the sample is incomplete and refused.
        let mut merged = link.last.clone();
        merged.extend(values.iter().map(|(name, value)| (name.clone(), *value)));
        let pack = Pack { values: &merged, only: None, timestamp_us, in_reply_to_us: None };
        let packed = link.sender.pack(pack)?;
        link.last = merged;
        for packed in packed {
            self.metrics.bump_sent(DataStream::Telemetry);
            self.out.push(Output::PushFrame {
                track: TELEMETRY_TRACK.to_string(),
                timestamp_us,
                payload: packed.payload,
            });
        }
        Ok(())
    }

    pub fn on_telemetry_frame(&mut self, peer: &str, timestamp_us: Option<u64>, payload: &[u8]) {
        let (Some(link), Some(timestamp_us)) = (&self.telemetry, timestamp_us) else {
            return;
        };
        if !self.roster.is_known_peer(peer) {
            return;
        }
        let Ok(values) = decode_group(&link.fields, payload) else {
            log::warn!("[bad-payload] telemetry from '{peer}' does not fit the schema");
            return;
        };
        let values = to_values(&link.fields, &values);
        self.metrics.record_received(DataStream::Telemetry, timestamp_us, self.now_us);
        self.emit(Event::Telemetry(Telemetry { values, timestamp_us, sender: peer.to_string() }));
    }

    pub fn send_keypoint(&mut self, input: SendKeypoint<'_>) -> PortalResult<()> {
        let SendKeypoint { kind, payload, timestamp_us, now_us } = input;
        let sender = self.local_peer.clone().ok_or(PortalError::NotConnected)?;
        let timestamp_us = self.stamp(timestamp_us, now_us);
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

    pub fn on_packet(&mut self, kind: Packet, from: &str, payload: &[u8]) {
        if self.is_self(from) {
            return;
        }
        match kind {
            Packet::Clock => {
                let Some(packet) = ClockPacket::decode(payload) else {
                    return;
                };
                match (self.role, packet) {
                    (Role::Robot, ClockPacket::Ping { seq, t1 }) => {
                        let pong = ClockPacket::Pong { seq, t1, t2: self.now_us, t3: self.now_us };
                        self.send_clock(pong, from.to_string());
                    }
                    (Role::Operator | Role::Observer, ClockPacket::Pong { seq, t1, t2, t3 }) => {
                        if self.local_peer.is_none()
                            || self.roster.robot.as_deref() != Some(from)
                            || !self.clock.claim_pong(seq, t1)
                        {
                            return;
                        }
                        let exchange = Exchange { t1, t2, t3, t4: self.now_us };
                        let Ok(sample) = Sample::try_from(exchange) else {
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
            Packet::Keypoint => {
                if !self.roster.is_known_peer(from) {
                    return;
                }
                match keypoint::decode(payload, from.to_string()) {
                    Ok(keypoint) => self.emit(Event::Keypoint(keypoint)),
                    Err(e) => {
                        if self.keypoint_warned.insert(from.to_string()) {
                            log::warn!("[bad-payload] keypoint from '{from}' is not valid: {e}");
                        }
                    }
                }
            }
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

    pub fn perform_rpc(&mut self, input: PerformRpc) -> PortalResult<OpId> {
        let PerformRpc { to, default, method, payload, timeout_ms } = input;
        if self.local_peer.is_none() {
            return Err(PortalError::NotConnected);
        }
        let to = match to.or(default) {
            Some(to) => to,
            None => {
                // Participants without a Portal role, such as agents, do not count.
                let mut portal_peers = self.peers.iter().filter(|p| self.roster.is_known_peer(p));
                match (portal_peers.next(), portal_peers.next()) {
                    (None, _) => return Err(PortalError::NoPeer),
                    (Some(peer), None) => peer.clone(),
                    (Some(_), Some(_)) => return Err(PortalError::AmbiguousPeer),
                }
            }
        };
        let id = self.next_op();
        self.calls.insert(id, to.clone());
        self.out.push(Output::Rpc { id, to, method, payload, timeout_ms });
        Ok(id)
    }

    pub fn rpc_response(&mut self, id: OpId, result: Result<String, RpcError>) {
        if self.calls.remove(&id).is_some() {
            self.emit(Event::RpcResult { id, result });
        }
    }

    pub fn next_op(&mut self) -> OpId {
        let id = OpId(self.next_op);
        self.next_op += 1;
        id
    }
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

pub(crate) fn sorted(set: &HashSet<String>) -> Vec<String> {
    let mut v: Vec<String> = set.iter().cloned().collect();
    v.sort();
    v
}
