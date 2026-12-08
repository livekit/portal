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
use std::sync::{Arc, Weak};
use std::time::Duration;

use livekit_portal_core::error::{PortalError, PortalResult};
use livekit_portal_core::types::{
    Action, Observation, Options, Role, State, Values, VideoFrameData,
};
use livekit_portal_core::{
    ParticipantSchema, PortalCore, RemoteCore, RemoteInit, RobotInfo, RobotSchema, SendAction, View,
};

use crate::peer::{Peer, Shared};
use crate::sinks::{Callback, ObservationDrop, RobotState};

// `set_active_operator` right after `connect` is common, and the robot's
// attributes may not have arrived yet.
const ROBOT_WAIT: Duration = Duration::from_millis(1500);

/// The robot as an operator or observer sees it.
#[derive(Clone)]
pub struct RobotParticipant {
    info: Arc<RobotInfo>,
    shared: Weak<Shared>,
}

impl RobotParticipant {
    pub fn identity(&self) -> &str {
        &self.info.identity
    }

    /// `portal/` and a hash of the schema's text.
    pub fn schema_name(&self) -> &str {
        &self.info.schema_name
    }

    pub fn get_schema(&self) -> &Arc<RobotSchema> {
        &self.info.schema
    }

    /// The schema as the robot wrote it, comments included.
    pub fn get_raw_schema(&self) -> &str {
        &self.info.yaml
    }

    /// Fires when the robot's schema changes or the robot leaves (`None`).
    /// `self` keeps describing the old robot.
    pub fn on_change(&self, callback: impl Fn(Option<&RobotParticipant>) + Send + Sync + 'static) {
        if let Some(shared) = self.shared.upgrade() {
            on_robot_changed(&shared, callback);
        }
    }
}

fn on_robot_changed(
    shared: &Arc<Shared>,
    callback: impl Fn(Option<&RobotParticipant>) + Send + Sync + 'static,
) {
    let weak = Arc::downgrade(shared);
    shared.sinks.robot_changed.set(move |info| {
        let robot = info.clone().map(|info| RobotParticipant { info, shared: weak.clone() });
        callback(robot.as_ref());
    });
}

/// The schemas an operator or observer is built with. Both are yaml text.
#[derive(Debug, Clone, Default)]
pub struct Schemas {
    /// The schema describing this peer: `meta` and `rpcs`. Stored in the room
    /// at connect, for every other peer to read.
    pub schema: Option<String>,
    /// The robot this peer expects. A robot whose schema differs on the wire
    /// is rejected, with the differences listed.
    pub robot_schema: Option<String>,
}

/// What operators and observers share.
pub struct Remote {
    peer: Peer,
}

impl Deref for Remote {
    type Target = Peer;

    fn deref(&self) -> &Peer {
        &self.peer
    }
}

impl Remote {
    fn new(role: Role, schemas: Schemas, options: Options) -> PortalResult<Self> {
        let Schemas { schema: own_yaml, robot_schema: expected_yaml } = schemas;
        let core = RemoteCore::new(RemoteInit { role, expected_yaml, own_yaml, options })?;
        Ok(Self { peer: Peer::new(PortalCore::Remote(core)) })
    }

    /// This peer's own schema, `None` if it was built without one.
    pub fn get_schema(&self) -> Option<Arc<ParticipantSchema>> {
        self.shared.with_core(|core, _| core.get_own_schema()).map(|(_, schema)| schema)
    }

    /// This peer's own schema as it was written.
    pub fn get_raw_schema(&self) -> Option<Arc<str>> {
        self.shared.with_core(|core, _| core.get_own_schema()).map(|(yaml, _)| yaml)
    }

    fn participant(&self, info: Arc<RobotInfo>) -> RobotParticipant {
        RobotParticipant { info, shared: Arc::downgrade(&self.shared) }
    }

    /// `None` until the robot is in the room and its schema has arrived.
    pub fn get_robot_participant(&self) -> Option<RobotParticipant> {
        match &*self.shared.sinks.robot.borrow() {
            RobotState::Ready(info) => Some(self.participant(info.clone())),
            _ => None,
        }
    }

    /// Fires when the robot's schema arrives or changes, and when the robot
    /// leaves (`None`). Shares its slot with `RobotParticipant::on_change`.
    pub fn on_robot_changed(
        &self,
        callback: impl Fn(Option<&RobotParticipant>) + Send + Sync + 'static,
    ) {
        on_robot_changed(&self.shared, callback);
    }

    /// Waits for the robot, its schema, and the first sync with its clock.
    /// `RobotRejected` if the schema cannot be used. On timeout, `NoRobot`
    /// if no robot showed up and `TimeSyncTimeout` if one did but its clock
    /// never answered. A robot on another protocol version counts as absent.
    pub async fn find_robot_participant(
        &self,
        timeout: Duration,
    ) -> PortalResult<RobotParticipant> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut robot = self.shared.sinks.robot.subscribe();
        let known = robot.wait_for(|state| !matches!(state, RobotState::Unknown));
        let Ok(state) = tokio::time::timeout_at(deadline, known).await else {
            return Err(PortalError::NoRobot);
        };
        let info = match state.map_err(|_| PortalError::NotConnected)?.clone() {
            RobotState::Ready(info) => info,
            RobotState::Rejected(reason) => return Err(PortalError::RobotRejected(reason)),
            RobotState::Unknown => return Err(PortalError::NoRobot),
        };
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        self.wait_time_synced(left).await.map_err(|_| {
            PortalError::TimeSyncTimeout(u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX))
        })?;
        Ok(self.participant(info))
    }

    /// The robot's views, with this peer's own added or replacing them.
    pub fn get_views(&self) -> Vec<View> {
        self.shared
            .with_core(|core, _| core.remote().map(|remote| remote.get_views()))
            .unwrap_or_default()
    }

    /// Replaces a view of the same name. `NoRobot` before the robot is
    /// found, `InvalidView` if the view does not fit the robot's schema.
    pub fn add_view(&self, view: View) -> PortalResult<()> {
        self.shared.send(|core, _| core.remote()?.add_view(view))
    }

    /// A robot view the removed one replaced comes back.
    pub fn remove_view(&self, name: &str) -> PortalResult<()> {
        self.shared.send(|core, _| core.remote()?.remove_view(name))
    }

    /// `None` as the view means the first one.
    pub fn get_observation(&self, view: Option<&str>) -> Option<Observation> {
        match view {
            Some(view) => self.shared.sinks.observation_by_view.get(view),
            None => self.shared.sinks.observation_by_view.get(&self.get_views().first()?.name),
        }
    }

    /// `None` as the view fires on every view.
    pub fn on_observation(
        &self,
        view: Option<&str>,
        callback: impl Fn(&Observation) + Send + Sync + 'static,
    ) {
        let sinks = &self.shared.sinks;
        match view {
            None => sinks.observation_by_view.callback.set(callback),
            Some(view) => {
                let slot = Arc::new(Callback::default());
                slot.set(callback);
                sinks.view_callbacks.lock().insert(view.to_string(), slot);
            }
        }
    }

    /// Fires when a view skips a tick because a stream set to `drop` was stale.
    pub fn on_observation_dropped(
        &self,
        callback: impl Fn(&ObservationDrop) + Send + Sync + 'static,
    ) {
        self.shared.sinks.observation_dropped.set(callback);
    }

    /// Receive every state group, not only the groups a view reads.
    pub fn set_raw_state(&self, raw_state: bool) {
        let out =
            self.shared.with_core(|core, _| core.remote().map(|r| r.set_raw_state(raw_state)));
        self.shared.execute(out.unwrap_or_default());
    }

    pub fn get_state(&self, group: &str) -> Option<State> {
        self.shared.sinks.state_by_group.get(group)
    }

    /// Turns on `set_raw_state`.
    pub fn on_state(&self, callback: impl Fn(&State) + Send + Sync + 'static) {
        self.shared.sinks.state_by_group.callback.set(callback);
        self.set_raw_state(true);
    }

    /// Limited to what `Options::action_subscription` selects.
    pub fn get_action(&self, group: &str) -> Option<Action> {
        self.shared.sinks.action_by_group.get(group)
    }

    pub fn get_actions(&self) -> HashMap<String, Action> {
        self.shared.sinks.action_by_group.all()
    }

    /// Limited to what `Options::action_subscription` selects.
    pub fn on_action(&self, callback: impl Fn(&Action) + Send + Sync + 'static) {
        self.shared.sinks.action_by_group.callback.set(callback);
    }

    pub fn get_video_frame(&self, track: &str) -> Option<VideoFrameData> {
        self.shared.sinks.video_latest.lock().get(track).cloned()
    }

    pub fn on_video_frame(
        &self,
        track: &str,
        callback: impl Fn(&VideoFrameData) + Send + Sync + 'static,
    ) {
        let slot = Arc::new(Callback::default());
        slot.set(callback);
        self.shared.sinks.video_callbacks.lock().insert(track.to_string(), slot);
    }

    /// Asks the robot to execute `identity`'s actions. With `None` the robot
    /// drops every action.
    pub async fn set_active_operator(&self, identity: Option<String>) -> PortalResult<()> {
        let deadline = tokio::time::Instant::now() + ROBOT_WAIT;
        while self.shared.with_core(|core, _| core.robot_identity()).is_none()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let call =
            self.shared.call(|core, now_us| core.remote()?.set_active_operator(identity, now_us));
        call.await.map(|_| ())
    }
}

/// Drives the robot: sends actions, and reads what the robot sends.
pub struct Operator {
    remote: Remote,
}

impl Deref for Operator {
    type Target = Remote;

    fn deref(&self) -> &Remote {
        &self.remote
    }
}

impl Operator {
    /// Describes nothing about itself and takes whatever schema the robot stored.
    pub fn new(options: Options) -> PortalResult<Self> {
        Self::with_schemas(Schemas::default(), options)
    }

    pub fn with_schemas(schemas: Schemas, options: Options) -> PortalResult<Self> {
        Ok(Self { remote: Remote::new(Role::Operator, schemas, options)? })
    }

    /// `values` may span several groups; each group whose fields are all
    /// present is sent, or only `group` when given. A group is sent at most
    /// at its declared `rate`, spaced by `in_reply_to_ts_us` when given and
    /// by the action's own timestamp otherwise.
    ///
    /// `in_reply_to_ts_us` is the timestamp of the observation the action
    /// answers; the robot measures policy latency from it.
    pub fn send_action(
        &self,
        values: &Values,
        group: Option<&str>,
        timestamp_us: Option<u64>,
        in_reply_to_ts_us: Option<u64>,
    ) -> PortalResult<()> {
        self.shared.send(|core, now_us| {
            core.remote()?.send_action(SendAction {
                values,
                group,
                timestamp_us,
                in_reply_to_ts_us,
                now_us,
            })
        })
    }
}

/// Sees everything in the room and never drives.
pub struct Observer {
    remote: Remote,
}

impl Deref for Observer {
    type Target = Remote;

    fn deref(&self) -> &Remote {
        &self.remote
    }
}

impl Observer {
    pub fn new(options: Options) -> PortalResult<Self> {
        Self::with_schemas(Schemas::default(), options)
    }

    pub fn with_schemas(schemas: Schemas, options: Options) -> PortalResult<Self> {
        Ok(Self { remote: Remote::new(Role::Observer, schemas, options)? })
    }
}
