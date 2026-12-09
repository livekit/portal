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
use livekit_portal_core::{Event, ParticipantInfo, RobotInfo};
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

    pub fn fire(&self, arg: &A, what: &str) {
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

/// A record kept in a `Latest`, by the key it carries.
pub(crate) trait Keyed {
    fn key(&self) -> &str;
}

macro_rules! keyed {
    ($($record:ty => $field:ident),+) => {
        $(impl Keyed for $record {
            fn key(&self) -> &str {
                &self.$field
            }
        })+
    };
}

keyed!(Action => group, State => group, Telemetry => sender, Observation => view);

impl<R: Keyed> Keyed for Arc<R> {
    fn key(&self) -> &str {
        R::key(self)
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

impl<R: Keyed + Clone> Latest<R> {
    /// `current` is asked under the lock `clear` takes, so a record from before a clear is
    /// never stored after it.
    fn deliver(&self, record: R, what: &str, current: impl Fn() -> bool) {
        self.callback.fire(&record, what);
        let mut latest = self.latest.lock();
        if current() {
            replace(&mut latest, record);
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

/// Allocates the key only the first time it is seen.
fn replace<R: Keyed>(map: &mut HashMap<String, R>, record: R) {
    if let Some(slot) = map.get_mut(record.key()) {
        *slot = record;
        return;
    }
    map.insert(record.key().to_string(), record);
}

pub(crate) type Participants = Vec<Arc<ParticipantInfo>>;

#[derive(Default)]
pub(crate) struct Sinks {
    pub action_by_group: Latest<Arc<Action>>,
    pub state_by_group: Latest<State>,
    pub telemetry_by_sender: Latest<Telemetry>,
    pub observation_by_view: Latest<Observation>,
    pub view_callbacks: Mutex<HashMap<String, Shared<Observation>>>,
    // Filled on the receive task, ahead of the callback, so a slow callback
    // never ages `get_video_frame`.
    pub video_latest: Mutex<HashMap<String, VideoFrameData>>,
    pub video_callbacks: Mutex<HashMap<String, Shared<VideoFrameData>>>,
    pub keypoint: Callback<Keypoint>,
    pub active_operator_changed: Callback<Option<String>>,
    pub robot_changed: Callback<Option<Arc<RobotInfo>>>,
    pub participants_changed: Callback<Participants>,
    pub disconnected: Callback<str>,
    pub robot: watch::Sender<Option<Arc<RobotInfo>>>,
    pub participants: watch::Sender<Participants>,
    // Counts connections. What was received in an earlier one is delivered
    // to callbacks and never kept for a getter.
    session: AtomicU64,
}

impl Sinks {
    pub fn is_camera(&self, peer: &str, track: &str) -> bool {
        matches!(&*self.robot.borrow(), Some(robot)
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
        if self.session() != session {
            return;
        }
        match latest.get_mut(track) {
            Some(slot) => *slot = frame,
            None => {
                latest.insert(track.to_string(), frame);
            }
        }
    }

    /// What the robot and the participants are, as of `event`. Called under the core's
    /// lock, so it lands in the order the core produced it; `dispatch` fires the callbacks.
    pub fn settle(&self, event: &Event<VideoFrameData>) {
        match event {
            Event::RobotChanged(info) => {
                self.clear_latest();
                self.robot.send_replace(info.clone());
            }
            Event::ParticipantsChanged(list) => {
                self.participants.send_replace(list.clone());
            }
            _ => {}
        }
    }

    /// `session` is the one the event was received in.
    pub fn dispatch(&self, event: Event<VideoFrameData>, session: u64) {
        let current = || self.session() == session;
        match event {
            Event::Action(action) => self.action_by_group.deliver(action, "action", current),
            Event::State(state) => self.state_by_group.deliver(state, "state", current),
            Event::Telemetry(telemetry) => {
                self.telemetry_by_sender.deliver(telemetry, "telemetry", current)
            }
            Event::Observation(observation) => {
                let callback = self.view_callbacks.lock().get(&*observation.view).cloned();
                if let Some(callback) = callback {
                    fire(&callback, &observation, "observation");
                }
                self.observation_by_view.deliver(observation, "observation", current);
            }
            Event::VideoFrame { video, frame } => {
                let callback = self.video_callbacks.lock().get(&video).cloned();
                if let Some(callback) = callback {
                    fire(&callback, &frame, "video frame");
                }
            }
            Event::Keypoint(keypoint) => self.keypoint.fire(&keypoint, "keypoint"),
            Event::ActiveOperatorChanged(id) => {
                self.active_operator_changed.fire(&id, "active-operator-changed")
            }
            Event::RobotChanged(info) => self.robot_changed.fire(&info, "robot-changed"),
            Event::ParticipantsChanged(list) => {
                self.participants_changed.fire(&list, "participants-changed")
            }
            // Applied by `settle`.
            Event::TimeSynced | Event::RpcResult { .. } => {}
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
    fn a_record_delivered_across_a_disconnect_is_not_kept() {
        let sinks = Arc::new(Sinks::default());
        let inner = sinks.clone();
        // The disconnect finishes while the callback runs.
        sinks.state_by_group.callback.set(move |_| inner.end_session());
        sinks.dispatch(Event::State(state("arm", 1)), sinks.session());
        assert!(sinks.state_by_group.get("arm").is_none());
    }

    #[test]
    fn a_new_robot_clears_what_was_latest() {
        let sinks = Sinks::default();
        sinks.dispatch(Event::State(state("arm", 1)), sinks.session());
        sinks.settle(&Event::RobotChanged(None));
        assert!(sinks.state_by_group.get("arm").is_none());
    }
}
