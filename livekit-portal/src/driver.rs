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

use std::sync::Arc;
use std::time::Duration;

use livekit::prelude::*;
use livekit::webrtc::video_stream::native::NativeVideoStream;
use livekit_portal_core::types::Role;
use livekit_portal_core::{Input, Packet, Presence};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::peer::Shared;
use crate::video::{VideoReceiver, VideoReceiverOptions};

// The core's times are on the raw local clock and the timer on tokio's;
// the floor keeps a rounding gap between the two from spinning the loop.
const MIN_WAKE_DELAY: Duration = Duration::from_millis(1);

pub(crate) struct EventLoop {
    pub shared: Arc<Shared>,
    pub events: mpsc::UnboundedReceiver<RoomEvent>,
    pub wake: watch::Receiver<Option<u64>>,
}

impl EventLoop {
    pub async fn run(mut self) {
        let mut deadline = self.deadline();
        loop {
            tokio::select! {
                event = self.events.recv() => {
                    let Some(event) = event else { break };
                    self.handle(event);
                }
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    // The core asks again if it still needs waking.
                    self.wake.borrow_and_update();
                    self.shared.step(Input::Wake);
                    deadline = self.deadline();
                    continue;
                }
                changed = self.wake.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
            deadline = self.deadline();
        }
    }

    fn deadline(&mut self) -> Option<Instant> {
        let at_us = (*self.wake.borrow_and_update())?;
        let delay = Duration::from_micros(at_us.saturating_sub(self.shared.now_us()));
        Some(Instant::now() + delay.max(MIN_WAKE_DELAY))
    }

    fn handle(&self, event: RoomEvent) {
        let shared = &self.shared;
        match event {
            // Every video track is received; the core keeps the ones the
            // robot's schema declares.
            RoomEvent::TrackSubscribed {
                track: RemoteTrack::Video(track),
                publication,
                participant,
            } if shared.role() != Role::Robot => {
                let (peer, name) = (participant.identity().to_string(), publication.name());
                log::info!("subscribed to video track '{name}' of '{peer}'");
                let receiver = VideoReceiver::spawn(VideoReceiverOptions {
                    peer: peer.clone(),
                    name: name.to_string(),
                    stream: NativeVideoStream::new(track.rtc_track()),
                    shared: shared.clone(),
                    metrics: shared.metrics.track(&name),
                });
                let key = (peer, name.to_string());
                if let Some(old) = shared.video_receivers.lock().insert(key, receiver) {
                    old.abort();
                }
            }
            RoomEvent::DataTrackPublished(track) => {
                let Some(conn) = shared.conn() else {
                    return;
                };
                let (peer, track, schema) = conn.io.published(track);
                shared.step(Input::TrackPublished {
                    peer: &peer,
                    track: &track,
                    schema: schema.as_deref(),
                });
            }
            RoomEvent::DataTrackUnpublished(sid) => {
                let unpublished = shared.conn().and_then(|conn| conn.io.unpublished(&sid));
                if let Some((peer, track)) = unpublished {
                    shared.step(Input::TrackUnpublished { peer: &peer, track: &track });
                }
            }
            RoomEvent::DataReceived {
                payload,
                topic: Some(topic),
                participant: Some(from),
                ..
            } => {
                let Some(kind) = Packet::from_topic(&topic) else {
                    return;
                };
                let from = from.identity();
                shared.step(Input::Packet { kind, from: from.as_str(), payload: &payload });
            }
            // The attributes may still be empty here; the attributes event
            // that follows reclassifies the peer.
            RoomEvent::ParticipantConnected(participant) => {
                let identity = participant.identity();
                let peer = identity.as_str();
                shared.step(Input::PeerJoined { peer });
                let presence = Presence::from_attributes(&participant.attributes());
                shared.step(Input::PresenceChanged { peer, presence });
            }
            // Includes this peer's own updates, which the core ignores.
            RoomEvent::ParticipantAttributesChanged { participant, .. } => {
                let identity = participant.identity();
                let presence = Presence::from_attributes(&participant.attributes());
                shared.step(Input::PresenceChanged { peer: identity.as_str(), presence });
            }
            RoomEvent::ParticipantDisconnected(participant) => {
                let identity = participant.identity();
                if let Some(conn) = shared.conn() {
                    conn.io.peer_left(identity.as_str());
                }
                shared.video_receivers.lock().retain(|(peer, _), receiver| {
                    let gone = peer == identity.as_str();
                    if gone {
                        receiver.abort();
                    }
                    !gone
                });
                shared.step(Input::PeerLeft { peer: identity.as_str() });
            }
            RoomEvent::Reconnected => {
                // What arrived before the outage is stale: getters read
                // `None` until fresh data arrives.
                shared.sinks.clear_latest();
                shared.step(Input::LinkRestored);
                // The core forgets who is in the room, and the SDK reports
                // only what changed during the outage.
                let Some(conn) = shared.conn() else {
                    return;
                };
                for participant in conn.room.remote_participants().into_values() {
                    let identity = participant.identity();
                    let presence = Presence::from_attributes(&participant.attributes());
                    shared.step(Input::PresenceChanged { peer: identity.as_str(), presence });
                }
            }
            _ => {}
        }
    }
}
