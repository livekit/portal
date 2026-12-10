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
    self as portal_core, ParticipantSchema, PortalCore, RemoteCore, RemoteInit, RobotInfo,
    RobotSchema, SetActiveOperator, View,
};

use serde_json::Value;

use crate::peer::{CallPeer, Peer, Shared, call_peer, millis, rpc_tool_schemas};

/// The robot as an operator or observer sees it.
#[derive(Clone)]
pub struct RobotParticipant {
    info: Arc<RobotInfo>,
    peer: Weak<Shared>,
}

impl std::fmt::Debug for RobotParticipant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.info.fmt(f)
    }
}

impl RobotParticipant {
    pub fn identity(&self) -> &str {
        &self.info.identity
    }

    pub fn get_schema(&self) -> &Arc<RobotSchema> {
        &self.info.schema
    }

    /// The schema as the robot wrote it, comments included, with its RPCs.
    pub fn get_raw_schema(&self) -> &str {
        &self.info.yaml
    }

    /// Calls one of its RPCs with a JSON object of arguments; returns the reply parsed from
    /// JSON. Waits the RPC's declared timeout.
    pub async fn call(&self, method: &str, arguments: Value) -> PortalResult<Value> {
        call_peer(&self.peer, CallPeer { to: &self.info.identity, method, arguments }).await
    }

    /// Every RPC it declared as a `{name, description, parameters}` tool definition, each name
    /// after `prefix`.
    pub fn get_rpc_tool_schemas(&self, prefix: &str) -> Vec<Value> {
        rpc_tool_schemas(&self.info.schema.rpcs, prefix)
    }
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
    /// `options.meta` describes this peer: it is stored at connect as its schema, with the RPCs
    /// declared in code, for every other peer to read.
    fn new(role: Role, options: Options) -> PortalResult<Self> {
        let core = RemoteCore::new(RemoteInit { role, options })?;
        Ok(Self { peer: Peer::new(PortalCore::Remote(core)) })
    }

    /// This peer's own schema: its `meta` and the RPCs declared so far.
    pub fn get_schema(&self) -> Arc<ParticipantSchema> {
        self.own_schema().1
    }

    /// This peer's own schema as Portal stores it.
    pub fn get_raw_schema(&self) -> Arc<str> {
        self.own_schema().0
    }

    fn own_schema(&self) -> (Arc<str>, Arc<ParticipantSchema>) {
        self.shared.with_core(|core, _| core.remote().expect("a remote's core").own_schema())
    }

    /// `None` until the robot is in the room and its schema has arrived.
    pub fn get_robot_participant(&self) -> Option<RobotParticipant> {
        let info = self.shared.sinks.robot.borrow().clone()?;
        Some(self.robot_participant(info))
    }

    /// Fires when the robot's schema arrives or changes, and when the robot
    /// leaves (`None`).
    pub fn on_robot_changed(
        &self,
        callback: impl Fn(Option<&RobotParticipant>) + Send + Sync + 'static,
    ) {
        let peer = Arc::downgrade(&self.shared);
        self.shared.sinks.robot_changed.set(move |info| {
            let robot = info.clone().map(|info| RobotParticipant { info, peer: peer.clone() });
            callback(robot.as_ref());
        });
    }

    /// Waits for the robot, its schema, and the first sync with its clock.
    /// On timeout, `NoRobot` if no robot showed up and `TimeSyncTimeout` if
    /// one did but its clock never answered. A robot on another protocol
    /// version, or whose schema cannot be used, counts as absent. `NotConnected`
    /// if this peer is not, or stops being, connected.
    pub async fn find_robot_participant(
        &self,
        timeout: Duration,
    ) -> PortalResult<RobotParticipant> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut robot = self.shared.sinks.robot.subscribe();
        let mut synced = self.shared.synced.subscribe();
        let found = async {
            // Never an error: `shared` owns the senders.
            let known = robot.wait_for(Option::is_some);
            let info = tokio::time::timeout_at(deadline, known)
                .await
                .ok()
                .and_then(|info| info.ok()?.clone());
            let info = info.ok_or(PortalError::NoRobot)?;
            let synced = tokio::time::timeout_at(deadline, synced.wait_for(|synced| *synced));
            if synced.await.is_err() {
                return Err(PortalError::TimeSyncTimeout(millis(timeout)));
            }
            Ok(info)
        };
        let info = self.shared.while_connected(found).await??;
        Ok(self.robot_participant(info))
    }

    fn robot_participant(&self, info: Arc<RobotInfo>) -> RobotParticipant {
        RobotParticipant { info, peer: Arc::downgrade(&self.shared) }
    }

    /// The robot's views, with this peer's own added or replacing them.
    pub fn get_views(&self) -> Vec<View> {
        self.shared
            .with_core(|core, _| core.remote().map(|remote| remote.views()))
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
                sinks.view_callbacks.lock().insert(view.to_string(), Arc::new(callback));
            }
        }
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

    /// Fires for the groups a view reads, or for every group with `set_raw_state`.
    pub fn on_state(&self, callback: impl Fn(&State) + Send + Sync + 'static) {
        self.shared.sinks.state_by_group.callback.set(callback);
    }

    /// Limited to what `Options::action_subscription` selects.
    pub fn get_action(&self, group: &str) -> Option<Arc<Action>> {
        self.shared.sinks.action_by_group.get(group)
    }

    pub fn get_actions(&self) -> HashMap<String, Arc<Action>> {
        self.shared.sinks.action_by_group.all()
    }

    pub fn get_video_frame(&self, video: &str) -> Option<VideoFrameData> {
        self.shared.sinks.video_latest.lock().get(video).cloned()
    }

    pub fn on_video_frame(
        &self,
        video: &str,
        callback: impl Fn(&VideoFrameData) + Send + Sync + 'static,
    ) {
        self.shared.sinks.video_callbacks.lock().insert(video.to_string(), Arc::new(callback));
    }

    /// Removes the callback `on_video_frame` set for `video`.
    pub fn off_video_frame(&self, video: &str) {
        self.shared.sinks.video_callbacks.lock().remove(video);
    }

    /// Asks the robot to execute `identity`'s actions. With `None` the robot
    /// drops every action. Waits up to 1.5 s for a robot to ask, else `NoRobot`.
    pub async fn set_active_operator(&self, identity: Option<String>) -> PortalResult<()> {
        let call = self.shared.call(|core, now_us| {
            core.remote()?.set_active_operator(SetActiveOperator { identity, now_us })
        });
        call.await.map(|_| ())
    }
}

/// What `Operator::send_action` sends. A `&Values` alone converts into one.
pub struct SendAction<'a> {
    /// May span several groups.
    pub values: &'a Values,
    /// Only this group, when given.
    pub group: Option<&'a str>,
    /// Defaults to `get_time_us()`.
    pub timestamp_us: Option<u64>,
    /// The timestamp of the observation the action answers; the robot measures policy latency
    /// from it.
    pub in_reply_to_ts_us: Option<u64>,
}

impl<'a> From<&'a Values> for SendAction<'a> {
    fn from(values: &'a Values) -> Self {
        Self { values, group: None, timestamp_us: None, in_reply_to_ts_us: None }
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
    /// Takes any robot. `options.meta` describes this operator to the other peers.
    pub fn new(options: Options) -> PortalResult<Self> {
        Ok(Self { remote: Remote::new(Role::Operator, options)? })
    }

    /// Each group whose fields are all present is sent. A group is sent at most at its declared
    /// `rate`, spaced by `in_reply_to_ts_us` when given and by the action's own timestamp
    /// otherwise.
    pub fn send_action<'a>(&self, action: impl Into<SendAction<'a>>) -> PortalResult<()> {
        let SendAction { values, group, timestamp_us, in_reply_to_ts_us } = action.into();
        self.shared.send(|core, now_us| {
            let action =
                portal_core::SendAction { values, group, timestamp_us, in_reply_to_ts_us, now_us };
            core.remote()?.send_action(action)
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
    /// `options.meta` describes this observer to the other peers.
    pub fn new(options: Options) -> PortalResult<Self> {
        Ok(Self { remote: Remote::new(Role::Observer, options)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_fail_at_once_before_connect() {
        let op = Operator::new(Options::default()).unwrap();
        let wait = Duration::from_secs(10);
        let robot = op.find_robot_participant(wait).await;
        assert!(matches!(robot, Err(PortalError::NotConnected)), "{robot:?}");
        let participant = op.find_participant("observer", wait).await;
        assert!(matches!(participant, Err(PortalError::NotConnected)), "{participant:?}");
    }
}
