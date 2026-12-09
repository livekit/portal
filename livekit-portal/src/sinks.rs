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
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use livekit_portal_core::keypoint::Keypoint;
use livekit_portal_core::types::{Action, Observation, State, Telemetry, VideoFrameData};
use livekit_portal_core::{Event, RobotInfo};
use parking_lot::Mutex;
use tokio::sync::watch;

pub(crate) type Shared<A> = Arc<dyn Fn(&A) + Send + Sync>;

pub(crate) struct Callback<A: ?Sized>(Mutex<Option<Shared<A>>>);

impl<A: ?Sized> Default for Callback<A> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<A: ?Sized> Callback<A> {
    pub fn set(&self, callback: impl Fn(&A) + Send + Sync + 'static) {
        *self.0.lock() = Some(Arc::new(callback));
    }

    fn fire(&self, arg: &A, what: &str) {
        // Called outside the lock: a callback may set a callback on this slot.
        let callback = self.0.lock().clone();
        if let Some(callback) = callback {
            fire(&callback, arg, what);
        }
    }
}

// A panic in user code would kill the task delivering events.
fn fire<A: ?Sized>(callback: &Shared<A>, arg: &A, what: &str) {
    if catch_unwind(AssertUnwindSafe(|| callback(arg))).is_err() {
        log::error!("[callback-panic] the {what} callback panicked; delivery continues");
    }
}

pub(crate) struct Latest<R> {
    pub callback: Callback<R>,
    latest: Mutex<HashMap<String, R>>,
}

impl<R> Default for Latest<R> {
    fn default() -> Self {
        Self { callback: Callback::default(), latest: Mutex::new(HashMap::new()) }
    }
}

impl<R: Clone> Latest<R> {
    /// `current` is asked under the lock `clear` takes, so a record from before a clear is
    /// never stored after it.
    fn deliver(&self, key: &str, record: R, what: &str, current: impl Fn() -> bool) {
        self.callback.fire(&record, what);
        let mut latest = self.latest.lock();
        if current() {
            latest.insert(key.to_string(), record);
        }
    }

    pub fn get(&self, key: &str) -> Option<R> {
        self.latest.lock().get(key).cloned()
    }

    pub fn all(&self) -> HashMap<String, R> {
        self.latest.lock().clone()
    }

    fn clear(&self) {
        self.latest.lock().clear();
    }
}

/// A skipped observation: the view, its tick, and the stale stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationDrop {
    pub view: String,
    pub timestamp_us: u64,
    pub stream: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) enum RobotState {
    #[default]
    Unknown,
    Ready(Arc<RobotInfo>),
    Rejected(String),
}

pub(crate) struct Sinks {
    pub action_by_group: Latest<Action>,
    pub state_by_group: Latest<State>,
    pub telemetry_by_sender: Latest<Telemetry>,
    pub observation_by_view: Latest<Observation>,
    pub view_callbacks: Mutex<HashMap<String, Shared<Observation>>>,
    pub observation_dropped: Callback<ObservationDrop>,
    // Filled on the receive task, ahead of the callback, so a slow callback
    // never ages `get_video_frame`.
    pub video_latest: Mutex<HashMap<String, VideoFrameData>>,
    pub video_callbacks: Mutex<HashMap<String, Shared<VideoFrameData>>>,
    pub keypoint: Callback<Keypoint>,
    pub time_synced: Callback<()>,
    pub operator_joined: Callback<str>,
    pub operator_left: Callback<str>,
    pub active_operator_changed: Callback<Option<String>>,
    pub robot_changed: Callback<Option<Arc<RobotInfo>>>,
    pub robot: watch::Sender<RobotState>,
    // Bumped whenever an operator or observer becomes readable or leaves.
    pub participants: watch::Sender<u64>,
    // Counts connections. What was received in an earlier one is delivered
    // to callbacks and never kept for a getter.
    session: AtomicU64,
}

impl Default for Sinks {
    fn default() -> Self {
        Self {
            action_by_group: Latest::default(),
            state_by_group: Latest::default(),
            telemetry_by_sender: Latest::default(),
            observation_by_view: Latest::default(),
            view_callbacks: Mutex::new(HashMap::new()),
            observation_dropped: Callback::default(),
            video_latest: Mutex::new(HashMap::new()),
            video_callbacks: Mutex::new(HashMap::new()),
            keypoint: Callback::default(),
            time_synced: Callback::default(),
            operator_joined: Callback::default(),
            operator_left: Callback::default(),
            active_operator_changed: Callback::default(),
            robot_changed: Callback::default(),
            robot: watch::channel(RobotState::Unknown).0,
            participants: watch::channel(0).0,
            session: AtomicU64::new(0),
        }
    }
}

impl Sinks {
    pub fn is_camera(&self, peer: &str, track: &str) -> bool {
        matches!(&*self.robot.borrow(), RobotState::Ready(robot)
            if robot.identity == peer && robot.schema.video(track).is_some())
    }

    pub fn session(&self) -> u64 {
        self.session.load(Ordering::SeqCst)
    }

    /// Forgets what the getters hold, and refuses what is still on its way.
    pub fn end_session(&self) {
        self.session.fetch_add(1, Ordering::SeqCst);
        self.clear_latest();
    }

    pub fn keep_video_frame(&self, session: u64, track: &str, frame: VideoFrameData) {
        let mut latest = self.video_latest.lock();
        if self.session() == session {
            latest.insert(track.to_string(), frame);
        }
    }

    /// What the robot and the participants are, as of `event`. Called under the core's
    /// lock, so it lands in the order the core produced it; `dispatch` fires the callbacks.
    pub fn settle(&self, event: &Event<VideoFrameData>) {
        match event {
            Event::RobotChanged(info) => {
                self.clear_latest();
                self.robot.send_replace(match info {
                    Some(info) => RobotState::Ready(info.clone()),
                    None => RobotState::Unknown,
                });
            }
            Event::RobotRejected { reason, .. } => {
                self.robot.send_replace(RobotState::Rejected(reason.clone()));
            }
            Event::ParticipantChanged { .. } => self.participants.send_modify(|n| *n += 1),
            _ => {}
        }
    }

    /// `session` is the one the event was received in.
    pub fn dispatch(&self, event: Event<VideoFrameData>, session: u64) {
        let current = || self.session() == session;
        match event {
            Event::Action(action) => {
                let group = action.group.clone();
                self.action_by_group.deliver(&group, action, "action", current);
            }
            Event::State(state) => {
                let group = state.group.clone();
                self.state_by_group.deliver(&group, state, "state", current);
            }
            Event::Telemetry(telemetry) => {
                let sender = telemetry.sender.clone();
                self.telemetry_by_sender.deliver(&sender, telemetry, "telemetry", current);
            }
            Event::Observation(observation) => {
                let view = observation.view.clone();
                let callback = self.view_callbacks.lock().get(&view).cloned();
                if let Some(callback) = callback {
                    fire(&callback, &observation, "observation");
                }
                self.observation_by_view.deliver(&view, observation, "observation", current);
            }
            Event::ObservationDropped { view, timestamp_us, stream } => {
                let drop = ObservationDrop { view, timestamp_us, stream };
                self.observation_dropped.fire(&drop, "observation-dropped");
            }
            Event::VideoFrame { track, frame } => {
                let callback = self.video_callbacks.lock().get(&track).cloned();
                if let Some(callback) = callback {
                    fire(&callback, &frame, "video frame");
                }
            }
            Event::Keypoint(keypoint) => self.keypoint.fire(&keypoint, "keypoint"),
            Event::TimeSynced => self.time_synced.fire(&(), "time-synced"),
            Event::OperatorJoined(id) => self.operator_joined.fire(&id, "operator-joined"),
            Event::OperatorLeft(id) => self.operator_left.fire(&id, "operator-left"),
            Event::ActiveOperatorChanged(id) => {
                self.active_operator_changed.fire(&id, "active-operator-changed")
            }
            Event::RobotChanged(info) => self.robot_changed.fire(&info, "robot-changed"),
            // Applied by `settle`.
            Event::RobotRejected { .. }
            | Event::ParticipantChanged { .. }
            | Event::RpcResult { .. } => {}
        }
    }

    pub fn clear_latest(&self) {
        self.observation_by_view.clear();
        self.action_by_group.clear();
        self.state_by_group.clear();
        self.telemetry_by_sender.clear();
        self.video_latest.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::*;

    fn state(group: &str, timestamp_us: u64) -> State {
        State { group: group.into(), values: Default::default(), timestamp_us }
    }

    #[test]
    fn a_callback_can_replace_itself() {
        let sinks = Arc::new(Sinks::default());
        let inner = sinks.clone();
        sinks.keypoint.set(move |_| inner.keypoint.set(|_| {}));
        let keypoint = Keypoint {
            kind: "idle".into(),
            payload: Map::new(),
            timestamp_us: 1,
            sender: "op".into(),
        };
        sinks.dispatch(Event::Keypoint(keypoint), sinks.session());
    }

    #[test]
    fn the_latest_slot_updates_even_if_the_callback_panics() {
        let sinks = Sinks::default();
        sinks.state_by_group.callback.set(|_| panic!("boom"));
        sinks.dispatch(Event::State(state("arm", 7)), sinks.session());
        assert_eq!(sinks.state_by_group.get("arm").map(|s| s.timestamp_us), Some(7));
        sinks.end_session();
        assert!(sinks.state_by_group.get("arm").is_none());
    }

    #[test]
    fn latest_is_kept_per_key() {
        let sinks = Sinks::default();
        sinks.dispatch(Event::State(state("arm", 1)), sinks.session());
        sinks.dispatch(Event::State(state("base", 2)), sinks.session());
        sinks.dispatch(Event::State(state("arm", 3)), sinks.session());
        assert_eq!(sinks.state_by_group.get("arm").map(|s| s.timestamp_us), Some(3));
        assert_eq!(sinks.state_by_group.all().len(), 2);
    }

    #[test]
    fn a_new_robot_clears_what_was_latest() {
        let sinks = Sinks::default();
        sinks.dispatch(Event::State(state("arm", 1)), sinks.session());
        sinks.settle(&Event::RobotChanged(None));
        assert!(sinks.state_by_group.get("arm").is_none());
        sinks.settle(&Event::RobotRejected { identity: "robot".into(), reason: "no".into() });
        assert!(matches!(&*sinks.robot.borrow(), RobotState::Rejected(reason) if reason == "no"));
    }
}
