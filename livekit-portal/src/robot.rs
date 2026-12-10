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
    self as portal_core, PortalCore, RobotCore, RobotInit, RobotSchema, SetActiveOperator,
};

use crate::peer::Peer;
use crate::video::RgbFrame;

/// What `Robot::send_state` sends. A `&Values` alone converts into one.
pub struct SendState<'a> {
    /// May span several groups.
    pub values: &'a Values,
    /// Only this group, when given.
    pub group: Option<&'a str>,
    /// Defaults to `get_time_us()`.
    pub timestamp_us: Option<u64>,
}

impl<'a> From<&'a Values> for SendState<'a> {
    fn from(values: &'a Values) -> Self {
        Self { values, group: None, timestamp_us: None }
    }
}

/// One RGB24 frame of a video, for `Robot::send_video_frame`.
#[derive(Default)]
pub struct SendVideoFrame<'a> {
    pub video: &'a str,
    /// Packed R, G, B: `width * height * 3` bytes. Both dimensions even.
    pub rgb: &'a [u8],
    pub width: u32,
    pub height: u32,
    /// Defaults to `get_time_us()`.
    pub timestamp_us: Option<u64>,
}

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
        self.robot_core_mut(|robot, _| robot.schema().clone())
    }

    /// The schema as stored: as written, comments included, with the RPCs declared so far.
    pub fn get_raw_schema(&self) -> Arc<str> {
        self.robot_core_mut(|robot, _| robot.yaml().clone())
    }

    /// Each group whose fields are all present is sent, at most at its declared rate.
    pub fn send_state<'a>(&self, state: impl Into<SendState<'a>>) -> PortalResult<()> {
        let SendState { values, group, timestamp_us } = state.into();
        self.shared.send(|core, now_us| {
            let state = portal_core::SendState { values, group, timestamp_us, now_us };
            core.robot()?.send_state(state)
        })
    }

    /// Frames beyond the video's declared rate are skipped.
    pub fn send_video_frame(&self, frame: SendVideoFrame<'_>) -> PortalResult<()> {
        let SendVideoFrame { video, rgb, width, height, timestamp_us } = frame;
        let stamped = self.shared.with_core(|core, now_us| {
            let frame = portal_core::SendVideoFrame { video, timestamp_us, now_us };
            core.robot()?.send_video_frame(frame)
        })?;
        let Some(timestamp_us) = stamped else {
            return Ok(());
        };
        // Publishers exist only while connected.
        let publisher = self.shared.video_publishers.lock().get(video).cloned();
        let publisher = publisher.ok_or(PortalError::NotConnected)?;
        publisher.send_frame(RgbFrame { rgb, width, height, timestamp_us })
    }

    /// The newest action of `group` from the active operator. `None` once it is older than the
    /// group's `max_age`, which means stop.
    pub fn get_action(&self, group: &str) -> Option<Arc<Action>> {
        self.robot_core_mut(|robot, now_us| robot.action(group, now_us))
    }

    /// The newest action of each group from the active operator. A group older than its
    /// `max_age` is left out, so a missing key means stop.
    pub fn get_actions(&self) -> HashMap<String, Arc<Action>> {
        self.robot_core_mut(|robot, now_us| robot.actions(now_us))
    }

    fn robot_core_mut<T>(&self, f: impl FnOnce(&mut RobotCore<VideoFrameData>, u64) -> T) -> T {
        self.shared.with_core(|core, now_us| f(core.robot().expect("a robot's core"), now_us))
    }

    /// With `None` every action is dropped.
    pub async fn set_active_operator(&self, identity: Option<String>) -> PortalResult<()> {
        let call = self.shared.call(|core, now_us| {
            core.robot()?.set_active_operator(SetActiveOperator { identity, now_us })
        });
        call.await.map(|_| ())
    }
}
