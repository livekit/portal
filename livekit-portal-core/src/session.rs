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

use livekit_portal_wire::PROTOCOL_VERSION;

use crate::types::Role;

/// As LiveKit authenticated it from the token: the active-operator gate rests on that.
pub type PeerId = String;

pub const ROLE_ATTR_KEY: &str = "lk.portal.role";
pub const PROTOCOL_VERSION_ATTR_KEY: &str = "lk.portal.version";
pub const ACTIVE_OPERATOR_ATTR_KEY: &str = "lk.portal.active_operator";
/// The name half of the peer's schema ID, so another peer can fetch the schema.
pub const SCHEMA_ATTR_KEY: &str = "lk.portal.schema";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Presence {
    /// `None` until seen, or for a value this build does not recognise.
    pub role: Option<Role>,
    pub protocol_version: Option<String>,
    /// Robot only.
    pub active_operator: Option<PeerId>,
    /// The name of the schema describing this peer.
    pub schema: Option<String>,
}

impl Presence {
    pub fn local(role: Role) -> Self {
        Self {
            role: Some(role),
            protocol_version: Some(PROTOCOL_VERSION.to_string()),
            active_operator: None,
            schema: None,
        }
    }

    pub fn compatible_role(&self) -> Option<Role> {
        self.role.filter(|_| self.is_compatible())
    }

    pub fn is_compatible(&self) -> bool {
        self.protocol_version.as_deref() == Some(PROTOCOL_VERSION)
    }

    pub fn from_attributes(attributes: &HashMap<String, String>) -> Self {
        let non_empty = |key: &str| attributes.get(key).filter(|v| !v.is_empty()).cloned();
        Self {
            role: attributes.get(ROLE_ATTR_KEY).and_then(|r| parse_role(r)),
            protocol_version: attributes.get(PROTOCOL_VERSION_ATTR_KEY).cloned(),
            active_operator: non_empty(ACTIVE_OPERATOR_ATTR_KEY),
            schema: non_empty(SCHEMA_ATTR_KEY),
        }
    }

    /// Leaves out the active-operator pointer: the token may have seeded it.
    pub fn connect_attributes(&self) -> HashMap<String, String> {
        let mut attributes = HashMap::new();
        if let Some(role) = self.role {
            let name = match role {
                Role::Robot => "robot",
                Role::Operator => "operator",
                Role::Observer => "observer",
            };
            attributes.insert(ROLE_ATTR_KEY.to_string(), name.to_string());
        }
        if let Some(version) = &self.protocol_version {
            attributes.insert(PROTOCOL_VERSION_ATTR_KEY.to_string(), version.clone());
        }
        if let Some(schema) = &self.schema {
            attributes.insert(SCHEMA_ATTR_KEY.to_string(), schema.clone());
        }
        attributes
    }

    /// Empty clears the pointer.
    pub fn active_operator_attributes(&self) -> HashMap<String, String> {
        let value = self.active_operator.clone().unwrap_or_default();
        HashMap::from([(ACTIVE_OPERATOR_ATTR_KEY.to_string(), value)])
    }
}

pub fn parse_role(name: &str) -> Option<Role> {
    match name {
        "robot" => Some(Role::Robot),
        "operator" => Some(Role::Operator),
        "observer" => Some(Role::Observer),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterEvent {
    OperatorJoined(PeerId),
    OperatorLeft(PeerId),
    ActiveOperatorChanged(Option<PeerId>),
    RobotLeft,
}

#[derive(Debug, Default)]
pub struct Roster {
    /// On the robot: the source of truth. Elsewhere: a mirror of the robot's.
    pub active_operator: Option<PeerId>,
    /// Excluding self.
    pub operators: HashSet<PeerId>,
    /// Excluding self. Apart from `operators`, which holds only peers that can drive.
    pub observers: HashSet<PeerId>,
    pub robot: Option<PeerId>,
    /// So each mismatch is logged once.
    version_mismatch_warned: HashSet<PeerId>,
}

pub struct PresenceUpdate<'a> {
    pub self_role: Role,
    pub peer: &'a str,
    pub presence: &'a Presence,
}

impl Roster {
    pub fn is_known_peer(&self, id: &str) -> bool {
        self.robot.as_deref() == Some(id)
            || self.operators.contains(id)
            || self.observers.contains(id)
    }

    /// Keeps `active_operator`. On the robot it is the source of truth and nothing reports its own
    /// presence back, so clearing would halt control across an outage. Elsewhere the robot's next
    /// presence reseeds it, and keeping it avoids a spurious change event.
    pub fn clear_for_reconnect(&mut self) {
        self.operators.clear();
        self.observers.clear();
        self.robot = None;
    }

    /// Idempotent: the same presence twice reports nothing new.
    pub fn update(&mut self, update: PresenceUpdate<'_>) -> Option<RosterEvent> {
        let PresenceUpdate { self_role, peer, presence } = update;
        match presence.compatible_role() {
            Some(Role::Robot) => {
                if self.robot.as_deref() != Some(peer) {
                    self.robot = Some(peer.to_string());
                }
                // Operators and observers mirror the robot's pointer.
                if self_role == Role::Robot || self.active_operator == presence.active_operator {
                    return None;
                }
                self.active_operator = presence.active_operator.clone();
                Some(RosterEvent::ActiveOperatorChanged(presence.active_operator.clone()))
            }
            Some(Role::Operator) => self
                .operators
                .insert(peer.to_string())
                .then(|| RosterEvent::OperatorJoined(peer.to_string())),
            Some(Role::Observer) => {
                self.observers.insert(peer.to_string());
                None
            }
            None => {
                // Role not visible yet, or another protocol version: stays out of the rosters.
                if presence.role.is_some()
                    && !presence.is_compatible()
                    && self.version_mismatch_warned.insert(peer.to_string())
                {
                    log::warn!(
                        "[version-mismatch] ignoring '{peer}': it speaks Portal protocol {:?}, this \
                         peer speaks {PROTOCOL_VERSION:?}; upgrade both sides to the same release",
                        presence.protocol_version.as_deref().unwrap_or("<none>"),
                    );
                }
                None
            }
        }
    }

    /// The pointer stays: the same identity rejoining resumes control.
    pub fn remove(&mut self, peer: &str) -> Vec<RosterEvent> {
        let mut events = Vec::new();
        if self.operators.remove(peer) {
            events.push(RosterEvent::OperatorLeft(peer.to_string()));
        }
        self.observers.remove(peer);
        if self.robot.as_deref() == Some(peer) {
            self.robot = None;
            events.push(RosterEvent::RobotLeft);
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presence(role: Role, version: Option<&str>) -> Presence {
        Presence { protocol_version: version.map(String::from), ..Presence::local(role) }
    }

    fn update<'a>(self_role: Role, peer: &'a str, presence: &'a Presence) -> PresenceUpdate<'a> {
        PresenceUpdate { self_role, peer, presence }
    }

    #[test]
    fn missing_or_other_version_is_ignored() {
        assert_eq!(presence(Role::Operator, None).compatible_role(), None);
        assert_eq!(presence(Role::Operator, Some("2")).compatible_role(), None);
        assert_eq!(presence(Role::Robot, Some("")).compatible_role(), None);
        assert_eq!(Presence::default().compatible_role(), None);
    }

    #[test]
    fn local_presence_classifies_as_its_role() {
        for role in [Role::Robot, Role::Operator, Role::Observer] {
            assert_eq!(Presence::local(role).compatible_role(), Some(role));
        }
    }

    #[test]
    fn mismatched_peer_stays_out_of_rosters() {
        let mut roster = Roster::default();
        roster.update(update(Role::Robot, "old-operator", &presence(Role::Operator, None)));
        roster.update(update(Role::Robot, "old-operator", &presence(Role::Operator, Some("2"))));
        assert!(roster.operators.is_empty());
        assert!(roster.version_mismatch_warned.contains("old-operator"));

        roster.update(update(Role::Operator, "old-robot", &presence(Role::Robot, Some("2"))));
        assert!(roster.robot.is_none());
    }

    #[test]
    fn observers_have_their_own_roster() {
        let mut roster = Roster::default();
        let observer = Presence::local(Role::Observer);
        let operator = Presence::local(Role::Operator);
        let joined: Vec<_> = [
            roster.update(update(Role::Robot, "recorder", &observer)),
            roster.update(update(Role::Robot, "teleop", &operator)),
        ]
        .into_iter()
        .flatten()
        .collect();

        assert!(roster.observers.contains("recorder"));
        assert!(!roster.operators.contains("recorder"));
        assert_eq!(
            joined,
            vec![RosterEvent::OperatorJoined("teleop".into())],
            "observers are not operators"
        );
    }

    #[test]
    fn observers_mirror_the_active_operator() {
        let mut roster = Roster::default();
        let robot =
            Presence { active_operator: Some("teleop".into()), ..Presence::local(Role::Robot) };
        let event = roster.update(update(Role::Observer, "robot", &robot));
        assert_eq!(roster.active_operator.as_deref(), Some("teleop"));
        assert_eq!(event, Some(RosterEvent::ActiveOperatorChanged(Some("teleop".into()))));
        assert_eq!(roster.update(update(Role::Observer, "robot", &robot)), None);
    }

    #[test]
    fn rejoining_operator_is_reported_once() {
        let mut roster = Roster::default();
        let op = Presence::local(Role::Operator);
        assert!(roster.update(update(Role::Robot, "teleop", &op)).is_some());
        assert!(roster.update(update(Role::Robot, "teleop", &op)).is_none());
        assert_eq!(roster.remove("teleop"), vec![RosterEvent::OperatorLeft("teleop".into())]);
        assert!(roster.remove("teleop").is_empty());
    }

    #[test]
    fn attributes_round_trip() {
        let robot = Presence {
            schema: Some("portal/0011223344556677".into()),
            ..Presence::local(Role::Robot)
        };
        let mut attributes = robot.connect_attributes();
        assert_eq!(attributes[ROLE_ATTR_KEY], "robot");
        assert_eq!(attributes[PROTOCOL_VERSION_ATTR_KEY], PROTOCOL_VERSION);
        assert!(!attributes.contains_key(ACTIVE_OPERATOR_ATTR_KEY));
        assert_eq!(Presence::from_attributes(&attributes), robot);

        let active = Presence { active_operator: Some("teleop".into()), ..robot.clone() };
        attributes.extend(active.active_operator_attributes());
        assert_eq!(Presence::from_attributes(&attributes), active);
        attributes.extend(robot.active_operator_attributes());
        assert_eq!(Presence::from_attributes(&attributes).active_operator, None);
        assert_eq!(parse_role("pilot"), None);
    }
}
