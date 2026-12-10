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

    pub(crate) fn compatible_role(&self) -> Option<Role> {
        self.role.filter(|_| self.is_compatible())
    }

    fn is_compatible(&self) -> bool {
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
            attributes.insert(ROLE_ATTR_KEY.to_string(), role.name().to_string());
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
    [Role::Robot, Role::Operator, Role::Observer].into_iter().find(|role| role.name() == name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RosterEvent {
    /// Left, or stopped being an operator.
    OperatorLeft,
    ActiveOperatorChanged,
    /// Left, or stopped being the robot.
    RobotLeft,
}

#[derive(Debug, Default)]
pub(crate) struct Roster {
    /// On the robot: the source of truth. Elsewhere: a mirror of the robot's.
    pub active_operator: Option<PeerId>,
    /// Excluding self.
    pub operators: HashSet<PeerId>,
    /// Excluding self. Apart from `operators`, which holds only peers that can drive.
    pub observers: HashSet<PeerId>,
    pub robot: Option<PeerId>,
    /// So each mismatch is logged once per stay.
    version_mismatch_warned: HashSet<PeerId>,
}

pub(crate) struct PresenceUpdate<'a> {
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

    pub fn known_peers(&self) -> impl Iterator<Item = &PeerId> {
        self.robot.iter().chain(&self.operators).chain(&self.observers)
    }

    /// Idempotent: the same presence twice reports nothing new.
    pub fn update(&mut self, update: PresenceUpdate<'_>) -> Vec<RosterEvent> {
        let PresenceUpdate { self_role, peer, presence } = update;
        let role = presence.compatible_role();
        // A peer whose role changed, or is no longer visible, leaves its old set.
        let mut events = self.remove_except(peer, role);
        match role {
            Some(Role::Robot) => {
                if self.robot.as_deref() != Some(peer) {
                    self.robot = Some(peer.to_string());
                }
                // Operators and observers mirror the robot's pointer.
                if self_role != Role::Robot && self.active_operator != presence.active_operator {
                    self.active_operator = presence.active_operator.clone();
                    events.push(RosterEvent::ActiveOperatorChanged);
                }
            }
            Some(Role::Operator) => {
                self.operators.insert(peer.to_string());
            }
            Some(Role::Observer) => {
                self.observers.insert(peer.to_string());
            }
            // Role not visible yet, or another protocol version: stays out of the rosters.
            None => {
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
            }
        }
        events
    }

    /// The pointer stays: the same identity rejoining resumes control.
    pub fn remove(&mut self, peer: &str) -> Vec<RosterEvent> {
        self.version_mismatch_warned.remove(peer);
        self.remove_except(peer, None)
    }

    fn remove_except(&mut self, peer: &str, kept: Option<Role>) -> Vec<RosterEvent> {
        let mut events = Vec::new();
        if kept != Some(Role::Operator) && self.operators.remove(peer) {
            events.push(RosterEvent::OperatorLeft);
        }
        if kept != Some(Role::Observer) {
            self.observers.remove(peer);
        }
        if kept != Some(Role::Robot) && self.robot.as_deref() == Some(peer) {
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
    fn a_peer_is_in_the_set_of_its_current_role_only() {
        use RosterEvent::{OperatorLeft, RobotLeft};
        let other_version = presence(Role::Operator, Some("2"));
        // A peer's presences in turn, and what each reports, as the robot or an observer sees it.
        type Case = (Role, &'static [(Option<Role>, &'static [RosterEvent])]);
        let cases: [Case; 4] = [
            (Role::Robot, &[(Some(Role::Operator), &[]), (Some(Role::Observer), &[OperatorLeft])]),
            (Role::Robot, &[(Some(Role::Operator), &[]), (None, &[OperatorLeft])]),
            (Role::Observer, &[(Some(Role::Robot), &[]), (Some(Role::Operator), &[RobotLeft])]),
            (Role::Robot, &[(Some(Role::Observer), &[]), (Some(Role::Operator), &[])]),
        ];
        for (self_role, steps) in cases {
            let mut roster = Roster::default();
            for (role, want) in steps {
                let seen = match role {
                    Some(role) => Presence::local(*role),
                    None => other_version.clone(),
                };
                let events = roster.update(update(self_role, "peer", &seen));
                assert_eq!(events, *want, "{steps:?}");
                let sets = [
                    roster.robot.as_deref() == Some("peer"),
                    roster.operators.contains("peer"),
                    roster.observers.contains("peer"),
                ];
                let expected = [Some(Role::Robot), Some(Role::Operator), Some(Role::Observer)]
                    .map(|r| r == *role);
                assert_eq!(sets, expected, "{steps:?} at {role:?}");
            }
        }
    }

    #[test]
    fn a_version_mismatch_is_warned_about_once_per_stay() {
        let mut roster = Roster::default();
        let old = presence(Role::Operator, Some("2"));
        roster.update(update(Role::Robot, "old-operator", &old));
        assert!(roster.version_mismatch_warned.contains("old-operator"));
        roster.remove("old-operator");
        assert!(roster.version_mismatch_warned.is_empty());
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
