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

use std::collections::HashMap;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

use livekit_portal_core::error::{PortalError, PortalResult};
use livekit_portal_core::types::{Action, Options, Values, VideoFrameData};
use livekit_portal_core::{
    PortalCore, RobotCore, RobotInit, RobotSchema, SendState, SendVideoFrame,
};

use crate::peer::Peer;

pub struct Robot {
    peer: Peer,
}

impl Deref for Robot {
    type Target = Peer;

    fn deref(&self) -> &Peer {
        &self.peer
    }
}

impl Robot {
    /// `yaml` is the robot's schema, stored in the room at connect.
    pub fn new(yaml: impl Into<String>, options: Options) -> PortalResult<Self> {
        let core = RobotCore::new(RobotInit { yaml: yaml.into(), options })?;
        Ok(Self { peer: Peer::new(PortalCore::Robot(core)) })
    }

    pub fn from_file(path: impl AsRef<Path>, options: Options) -> PortalResult<Self> {
        let path = path.as_ref();
        let yaml = std::fs::read_to_string(path).map_err(|source| PortalError::SchemaFile {
            path: path.display().to_string(),
            source,
        })?;
        Self::new(yaml, options)
    }

    /// With the RPCs declared so far.
    pub fn get_schema(&self) -> Arc<RobotSchema> {
        self.robot_core(|robot| robot.schema().clone())
    }

    /// The schema as stored: as written, comments included, with the RPCs declared so far.
    pub fn get_raw_schema(&self) -> Arc<str> {
        self.robot_core(|robot| robot.yaml().clone())
    }

    fn robot_core<T>(&self, f: impl FnOnce(&RobotCore<VideoFrameData>) -> T) -> T {
        self.shared.with_core(|core, _| f(core.robot().expect("a robot's core")))
    }

    /// `values` may span several groups; each group whose fields are all
    /// present is sent, or only `group` when given, at most at its declared
    /// rate. `timestamp_us` defaults to `get_time_us()`.
    pub fn send_state(
        &self,
        values: &Values,
        group: Option<&str>,
        timestamp_us: Option<u64>,
    ) -> PortalResult<()> {
        self.shared.send(|core, now_us| {
            core.robot()?.send_state(SendState { values, group, timestamp_us, now_us })
        })
    }

    /// One RGB24 frame. Frames beyond the camera's declared rate are skipped.
    pub fn send_video_frame(
        &self,
        track: &str,
        rgb_data: &[u8],
        width: u32,
        height: u32,
        timestamp_us: Option<u64>,
    ) -> PortalResult<()> {
        let stamped = self.shared.with_core(|core, now_us| {
            core.robot()?.send_video_frame(SendVideoFrame { track, timestamp_us, now_us })
        })?;
        let Some(timestamp_us) = stamped else {
            return Ok(());
        };
        // Publishers exist only while connected.
        let publisher =
            self.video_publishers.lock().get(track).cloned().ok_or(PortalError::NotConnected)?;
        publisher.send_frame(rgb_data, width, height, timestamp_us)
    }

    /// The newest action of each group from the active operator. A group
    /// older than its `max_age` is left out, so a missing key means stop.
    pub fn get_action(&self) -> HashMap<String, Action> {
        self.shared
            .with_core(|core, now_us| core.robot().map(|robot| robot.get_action(now_us)))
            .unwrap_or_default()
    }

    /// Fires only for the active operator's actions.
    pub fn on_action(&self, callback: impl Fn(&Action) + Send + Sync + 'static) {
        self.shared.sinks.action_by_group.callback.set(callback);
    }

    /// With `None` every action is dropped.
    pub async fn set_active_operator(&self, identity: Option<String>) -> PortalResult<()> {
        let call =
            self.shared.call(|core, now_us| core.robot()?.set_active_operator(identity, now_us));
        call.await.map(|_| ())
    }
}
