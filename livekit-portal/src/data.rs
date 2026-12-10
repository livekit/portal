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
use std::sync::{Arc, Weak};

use futures_util::StreamExt;
use livekit::data_track::{DataTrackFrameEncoding, DataTrackSchemaEncoding, DataTrackSchemaId};
use livekit::prelude::*;
use livekit_portal_core::wire::{FRAME_ENCODING, SCHEMA_ENCODING};
use livekit_portal_core::{Input, Packet};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::AbortOnDrop;
use crate::peer::Shared;

// Clock packets queue on their own, so a slow publish cannot hold up time sync.
const CLOCK_QUEUE_CAP: usize = 64;

pub(crate) fn schema_id(name: &str) -> DataTrackSchemaId {
    DataTrackSchemaId::new(name, DataTrackSchemaEncoding::Custom(SCHEMA_ENCODING.into()))
}

pub(crate) struct OutPacket {
    pub kind: Packet,
    pub payload: Vec<u8>,
    pub reliable: bool,
    pub to: Option<String>,
}

impl From<OutPacket> for DataPacket {
    fn from(packet: OutPacket) -> Self {
        let OutPacket { kind, payload, reliable, to } = packet;
        DataPacket {
            payload,
            topic: Some(kind.topic().to_string()),
            reliable,
            destination_identities: to.into_iter().map(Into::into).collect(),
        }
    }
}

struct Remote {
    track: RemoteDataTrack,
    reader: Option<AbortOnDrop>,
}

/// This peer's tracks by name. At most one publish per name is in flight, so a publish that
/// completes after its track was closed, and maybe opened again, never fills the new slot.
struct LocalTracks<T> {
    slots: HashMap<String, Slot<T>>,
}

enum Slot<T> {
    /// `reopen` is the schema of an open that followed a close while the publish was in flight.
    Publishing {
        closed: bool,
        reopen: Option<String>,
    },
    Published(T),
}

impl<T> Default for LocalTracks<T> {
    fn default() -> Self {
        Self { slots: HashMap::new() }
    }
}

impl<T> LocalTracks<T> {
    /// The schema to publish with now, if a publish is to start.
    fn open(&mut self, track: &str, schema: String) -> Option<String> {
        match self.slots.get_mut(track) {
            None => {
                let slot = Slot::Publishing { closed: false, reopen: None };
                self.slots.insert(track.to_string(), slot);
                Some(schema)
            }
            Some(Slot::Publishing { closed, reopen }) if *closed => {
                *closed = false;
                *reopen = Some(schema);
                None
            }
            Some(_) => None,
        }
    }

    /// Dropping a track unpublishes it.
    fn close(&mut self, track: &str) {
        match self.slots.get_mut(track) {
            Some(Slot::Publishing { closed, reopen }) => {
                *closed = true;
                *reopen = None;
            }
            Some(Slot::Published(_)) => {
                self.slots.remove(track);
            }
            None => {}
        }
    }

    /// The schema to publish with again, if the track was reopened meanwhile.
    fn published(&mut self, track: &str, published: T) -> Option<String> {
        let slot = self.slots.get_mut(track)?;
        let Slot::Publishing { closed, reopen } = slot else {
            return None;
        };
        if *closed {
            self.slots.remove(track);
            return None;
        }
        let reopen = reopen.take();
        if reopen.is_none() {
            *slot = Slot::Published(published);
        }
        reopen
    }

    /// The schema to publish with again, if the track was reopened meanwhile.
    fn failed(&mut self, track: &str) -> Option<String> {
        let Some(Slot::Publishing { closed: false, reopen }) = self.slots.get_mut(track) else {
            self.slots.remove(track);
            return None;
        };
        let reopen = reopen.take();
        if reopen.is_none() {
            self.slots.remove(track);
        }
        reopen
    }

    fn get(&self, track: &str) -> Option<&T> {
        match self.slots.get(track)? {
            Slot::Published(published) => Some(published),
            Slot::Publishing { .. } => None,
        }
    }
}

/// Spawns on the current runtime: call it inside one.
pub(crate) struct DataIo {
    local_participant: LocalParticipant,
    clock: mpsc::Sender<DataPacket>,
    _clock_task: AbortOnDrop,
    local: Mutex<LocalTracks<LocalDataTrack>>,
    // By `(publisher, track name)`.
    remote: Mutex<HashMap<(String, String), Remote>>,
    shared: Weak<Shared>,
}

impl DataIo {
    pub fn new(local_participant: &LocalParticipant, shared: Weak<Shared>) -> Arc<Self> {
        let (clock, mut queued) = mpsc::channel::<DataPacket>(CLOCK_QUEUE_CAP);
        let publisher = local_participant.clone();
        let clock_task = tokio::spawn(async move {
            while let Some(packet) = queued.recv().await {
                if let Err(e) = publisher.publish_data(packet).await {
                    log::warn!("[publish-failed] data publish failed: {e}");
                }
            }
        });
        Arc::new(Self {
            local_participant: local_participant.clone(),
            clock,
            _clock_task: AbortOnDrop(clock_task),
            local: Mutex::default(),
            remote: Mutex::new(HashMap::new()),
            shared,
        })
    }

    /// Clock packets only: a keypoint is published by `Peer::send_keypoint`, which awaits
    /// it. A full queue drops the packet; the next ping replaces it.
    pub fn send_packet(&self, packet: OutPacket) {
        let _ = self.clock.try_send(packet.into());
    }

    // Frames pushed before the track is up are dropped.
    pub fn open(self: &Arc<Self>, track: String, schema: String) {
        if let Some(schema) = self.local.lock().open(&track, schema) {
            self.publish(track, schema);
        }
    }

    fn publish(self: &Arc<Self>, track: String, schema: String) {
        let io = self.clone();
        tokio::spawn(async move {
            let options = DataTrackOptions::new(track.clone())
                .with_schema(schema_id(&schema))
                .with_frame_encoding(DataTrackFrameEncoding::Custom(FRAME_ENCODING.into()));
            let again = match io.local_participant.publish_data_track(options).await {
                Ok(published) => io.local.lock().published(&track, published),
                Err(e) => {
                    log::error!("[publish-failed] data track '{track}' was not published: {e}");
                    io.local.lock().failed(&track)
                }
            };
            if let Some(schema) = again {
                io.publish(track, schema);
            }
        });
    }

    pub fn close(&self, track: &str) {
        self.local.lock().close(track);
    }

    pub fn push(&self, track: &str, timestamp_us: u64, payload: Vec<u8>) {
        let local = self.local.lock();
        let Some(published) = local.get(track) else {
            return;
        };
        let frame = DataTrackFrame::new(payload).with_user_timestamp(timestamp_us);
        if let Err(e) = published.try_push(frame) {
            log::debug!("[push-failed] frame on '{track}' was dropped: {e}");
        }
    }

    pub fn published(&self, track: RemoteDataTrack) -> (String, String, Option<String>) {
        let info = track.info();
        let peer = track.publisher_identity().to_string();
        let name = info.name().to_string();
        let schema = info.schema().map(|id| id.name().to_string());
        let key = (peer.clone(), name.clone());
        self.remote.lock().insert(key, Remote { track, reader: None });
        (peer, name, schema)
    }

    pub fn unpublished(&self, sid: &DataTrackSid) -> Option<(String, String)> {
        let mut remote = self.remote.lock();
        let key = remote.iter().find(|(_, entry)| entry.track.info().sid() == *sid)?.0.clone();
        remote.remove(&key);
        Some(key)
    }

    pub fn peer_left(&self, peer: &str) {
        self.remote.lock().retain(|(publisher, _), _| publisher != peer);
    }

    pub fn subscribe(&self, peer: String, track: String) {
        let key = (peer, track);
        let mut remote = self.remote.lock();
        let Some(entry) = remote.get_mut(&key) else {
            return;
        };
        let (peer, track) = key;
        if entry.reader.as_ref().is_some_and(|reader| !reader.0.is_finished()) {
            return;
        }
        let (remote_track, shared) = (entry.track.clone(), self.shared.clone());
        entry.reader = Some(AbortOnDrop(tokio::spawn(async move {
            let mut stream = match remote_track.subscribe().await {
                Ok(stream) => stream,
                Err(e) => {
                    log::error!("[subscribe-failed] data track '{track}' of '{peer}': {e}");
                    return;
                }
            };
            while let Some(frame) = stream.next().await {
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                shared.step(Input::Frame {
                    peer: &peer,
                    track: &track,
                    timestamp_us: frame.user_timestamp(),
                    payload: &frame.payload(),
                });
            }
        })));
    }

    pub fn unsubscribe(&self, peer: &str, track: &str) {
        if let Some(entry) = self.remote.lock().get_mut(&(peer.to_string(), track.to_string())) {
            entry.reader = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    enum Op {
        Open(&'static str),
        Close,
        Published(u32),
        Failed,
    }

    #[test]
    fn a_publish_fills_only_the_open_it_answers() {
        use Op::*;
        // Each case: the ops on one track, the schemas publishes start with, the track at the end.
        let cases: [(&[Op], &[&str], Option<u32>); 6] = [
            (&[Open("a"), Published(1)], &["a"], Some(1)),
            (&[Open("a"), Open("b"), Published(1)], &["a"], Some(1)),
            (&[Open("a"), Close, Published(1)], &["a"], None),
            (&[Open("a"), Close, Open("b"), Published(1), Published(2)], &["a", "b"], Some(2)),
            (&[Open("a"), Close, Open("b"), Failed, Published(2)], &["a", "b"], Some(2)),
            (&[Open("a"), Published(1), Close, Open("b"), Published(2)], &["a", "b"], Some(2)),
        ];
        for (ops, publishes, end) in cases {
            let mut tracks = LocalTracks::default();
            let mut started = Vec::new();
            for op in ops {
                let start = match op {
                    Open(schema) => tracks.open("t", schema.to_string()),
                    Close => {
                        tracks.close("t");
                        None
                    }
                    Published(id) => tracks.published("t", *id),
                    Failed => tracks.failed("t"),
                };
                started.extend(start);
            }
            assert_eq!(started, publishes);
            assert_eq!(tracks.get("t").copied(), end);
        }
    }
}
