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
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::peer::Shared;

// Each packet topic has its own bounded queue, so a backlog on one cannot
// delay the other.
const KEYPOINT_QUEUE_CAP: usize = 1024;
const CLOCK_QUEUE_CAP: usize = 64;

pub(crate) fn schema_id(name: &str) -> DataTrackSchemaId {
    DataTrackSchemaId::new(name, DataTrackSchemaEncoding::Custom(SCHEMA_ENCODING.into()))
}

struct Lane {
    tx: mpsc::Sender<DataPacket>,
    task: JoinHandle<()>,
}

impl Lane {
    fn spawn(local_participant: LocalParticipant, capacity: usize) -> Self {
        let (tx, mut rx) = mpsc::channel::<DataPacket>(capacity);
        let task = tokio::spawn(async move {
            while let Some(packet) = rx.recv().await {
                if let Err(e) = local_participant.publish_data(packet).await {
                    log::warn!("[publish-failed] data publish failed: {e}");
                }
            }
        });
        Self { tx, task }
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.task.abort();
    }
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
    reader: Option<JoinHandle<()>>,
}

pub(crate) struct DataIo {
    local_participant: LocalParticipant,
    clock: Lane,
    keypoint: Lane,
    // `None` while the publish is in flight.
    local: Mutex<HashMap<String, Option<LocalDataTrack>>>,
    // By `(publisher, track name)`.
    remote: Mutex<HashMap<(String, String), Remote>>,
    sids: Mutex<HashMap<DataTrackSid, (String, String)>>,
    shared: Weak<Shared>,
    // Sends come from threads outside the runtime, so tasks are spawned
    // on the one `connect` ran on.
    runtime: Handle,
}

impl DataIo {
    pub fn new(local_participant: &LocalParticipant, shared: Weak<Shared>) -> Arc<Self> {
        Arc::new(Self {
            local_participant: local_participant.clone(),
            clock: Lane::spawn(local_participant.clone(), CLOCK_QUEUE_CAP),
            keypoint: Lane::spawn(local_participant.clone(), KEYPOINT_QUEUE_CAP),
            local: Mutex::new(HashMap::new()),
            remote: Mutex::new(HashMap::new()),
            sids: Mutex::new(HashMap::new()),
            shared,
            runtime: Handle::current(),
        })
    }

    pub fn send_packet(&self, packet: OutPacket) {
        let lane = match packet.kind {
            Packet::Clock => &self.clock,
            Packet::Keypoint => &self.keypoint,
        };
        let kind = packet.kind;
        // A full clock queue is dropped quietly: the next ping replaces it.
        if let Err(mpsc::error::TrySendError::Full(_)) = lane.tx.try_send(packet.into())
            && kind != Packet::Clock
        {
            log::warn!("[publish-full] the keypoint queue is full, dropping one");
        }
    }

    // Frames pushed before the track is up are dropped.
    pub fn open(self: &Arc<Self>, track: String, schema: String) {
        if self.local.lock().insert(track.clone(), None).is_some() {
            return;
        }
        let io = self.clone();
        self.runtime.spawn(async move {
            let options = DataTrackOptions::new(track.clone())
                .with_schema(schema_id(&schema))
                .with_frame_encoding(DataTrackFrameEncoding::Custom(FRAME_ENCODING.into()));
            match io.local_participant.publish_data_track(options).await {
                Ok(published) => match io.local.lock().get_mut(&track) {
                    Some(slot) => *slot = Some(published),
                    // Closed while the publish was in flight.
                    None => published.unpublish(),
                },
                Err(e) => {
                    log::error!("[publish-failed] data track '{track}' was not published: {e}");
                    io.local.lock().remove(&track);
                }
            }
        });
    }

    pub fn close(&self, track: &str) {
        if let Some(Some(published)) = self.local.lock().remove(track) {
            published.unpublish();
        }
    }

    pub fn push(&self, track: &str, timestamp_us: u64, payload: Vec<u8>) {
        let local = self.local.lock();
        let Some(Some(published)) = local.get(track) else {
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
        self.sids.lock().insert(info.sid(), (peer.clone(), name.clone()));
        let key = (peer.clone(), name.clone());
        if let Some(Remote { reader: Some(reader), .. }) =
            self.remote.lock().insert(key, Remote { track, reader: None })
        {
            reader.abort();
        }
        (peer, name, schema)
    }

    pub fn unpublished(&self, sid: &DataTrackSid) -> Option<(String, String)> {
        let key = self.sids.lock().remove(sid)?;
        if let Some(Remote { reader: Some(reader), .. }) = self.remote.lock().remove(&key) {
            reader.abort();
        }
        Some(key)
    }

    pub fn peer_left(&self, peer: &str) {
        self.sids.lock().retain(|_, (publisher, _)| publisher != peer);
        self.remote.lock().retain(|(publisher, _), entry| {
            if publisher == peer
                && let Some(reader) = &entry.reader
            {
                reader.abort();
            }
            publisher != peer
        });
    }

    pub fn subscribe(&self, peer: String, track: String) {
        let mut remote = self.remote.lock();
        let Some(entry) = remote.get_mut(&(peer.clone(), track.clone())) else {
            return;
        };
        if entry.reader.as_ref().is_some_and(|reader| !reader.is_finished()) {
            return;
        }
        let (remote_track, shared) = (entry.track.clone(), self.shared.clone());
        entry.reader = Some(self.runtime.spawn(async move {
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
        }));
    }

    pub fn unsubscribe(&self, peer: &str, track: &str) {
        let mut remote = self.remote.lock();
        let reader = remote
            .get_mut(&(peer.to_string(), track.to_string()))
            .and_then(|entry| entry.reader.take());
        if let Some(reader) = reader {
            reader.abort();
        }
    }
}

impl Drop for DataIo {
    fn drop(&mut self) {
        for entry in self.remote.get_mut().values() {
            if let Some(reader) = &entry.reader {
                reader.abort();
            }
        }
    }
}
