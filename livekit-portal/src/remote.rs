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

use serde_json::Value;

use crate::peer::{CallPeer, Peer, Shared, call_peer, rpc_tool_schemas};

/// The robot as an operator or observer sees it.
#[derive(Clone)]
pub struct RobotParticipant {
    info: Arc<RobotInfo>,
    peer: Weak<Shared>,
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
    /// version, or whose schema cannot be used, counts as absent.
    pub async fn find_robot_participant(
        &self,
        timeout: Duration,
    ) -> PortalResult<RobotParticipant> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut robot = self.shared.sinks.robot.subscribe();
        let known = robot.wait_for(Option::is_some);
        let Ok(state) = tokio::time::timeout_at(deadline, known).await else {
            return Err(PortalError::NoRobot);
        };
        let info =
            state.map_err(|_| PortalError::NotConnected)?.clone().ok_or(PortalError::NoRobot)?;
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        self.wait_time_synced(left).await.map_err(|_| {
            PortalError::TimeSyncTimeout(u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX))
        })?;
        Ok(self.robot_participant(info))
    }

    fn robot_participant(&self, info: Arc<RobotInfo>) -> RobotParticipant {
        RobotParticipant { info, peer: Arc::downgrade(&self.shared) }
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
        self.shared.sinks.video_callbacks.lock().insert(track.to_string(), Arc::new(callback));
    }

    /// Asks the robot to execute `identity`'s actions. With `None` the robot
    /// drops every action. Waits up to 1.5 s for a robot to ask, else `NoRobot`.
    pub async fn set_active_operator(&self, identity: Option<String>) -> PortalResult<()> {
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
    /// Takes any robot. `options.meta` describes this operator to the other peers.
    pub fn new(options: Options) -> PortalResult<Self> {
        Ok(Self { remote: Remote::new(Role::Operator, options)? })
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
    /// `options.meta` describes this observer to the other peers.
    pub fn new(options: Options) -> PortalResult<Self> {
        Ok(Self { remote: Remote::new(Role::Observer, options)? })
    }
}
