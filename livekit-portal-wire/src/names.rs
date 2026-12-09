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

use sha2::{Digest, Sha256};

/// Peers only recognise each other when it matches.
pub const PROTOCOL_VERSION: &str = "4";

pub const SCHEMA_ENCODING: &str = "portal-yaml/2";

pub const FRAME_ENCODING: &str = "portal-packed/1";

pub const TELEMETRY_TRACK: &str = "portal.telemetry";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GroupKind {
    State,
    Action,
}

impl GroupKind {
    /// Its section in the yaml, and its segment of a track name.
    pub fn name(self) -> &'static str {
        match self {
            GroupKind::State => "state",
            GroupKind::Action => "action",
        }
    }
}

pub fn track_name(kind: GroupKind, group: &str) -> String {
    format!("portal.{}.{group}", kind.name())
}

pub fn parse_track_name(name: &str) -> Option<(GroupKind, &str)> {
    let (kind, group) = name.strip_prefix("portal.")?.split_once('.')?;
    [GroupKind::State, GroupKind::Action].into_iter().find(|k| k.name() == kind).map(|k| (k, group))
}

pub fn schema_name(yaml: &str) -> String {
    let digest = Sha256::digest(yaml.as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("portal/{hex}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_names_round_trip() {
        let name = track_name(GroupKind::State, "arm.left");
        assert_eq!(name, "portal.state.arm.left");
        assert_eq!(parse_track_name(&name), Some((GroupKind::State, "arm.left")));
        assert_eq!(parse_track_name("portal.action.base"), Some((GroupKind::Action, "base")));
        assert_eq!(parse_track_name("portal.video.front"), None);
    }

    #[test]
    fn schema_name_follows_the_text() {
        let a = schema_name("version: 2\n");
        assert_eq!(a, schema_name("version: 2\n"));
        assert_ne!(a, schema_name("version: 2\n# comment\n"));
        assert_eq!(a.len(), "portal/".len() + 16);
    }
}
