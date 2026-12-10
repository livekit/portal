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
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use livekit::options::{
    DegradationPreference, FrameMetadataFeatures, TrackPublishOptions, VideoCodec, VideoEncoding,
};
use livekit::prelude::*;
use livekit::webrtc::prelude::{
    I420Buffer, RtcVideoSource, VideoBuffer, VideoFrame, VideoResolution, VideoRotation,
};
use livekit::webrtc::video_frame::FrameMetadata;
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_stream::native::NativeVideoStream;
use tokio::sync::broadcast::{self, error::RecvError};

use livekit_portal_core::error::{PortalError, PortalResult};
use livekit_portal_core::metrics::TrackMetrics;
use livekit_portal_core::types::{Source, VideoFrameData};
use livekit_portal_core::{Codec, Input, Video};

use crate::AbortOnDrop;
use crate::clock::anchored_now_us;
use crate::peer::Shared;

const DEFAULT_MAX_BITRATE_KBPS: u32 = 10_000;

const DEFAULT_WIDTH: u32 = 640;
const DEFAULT_HEIGHT: u32 = 480;

pub(crate) struct VideoPublisher {
    source: NativeVideoSource,
    metrics: Arc<TrackMetrics>,
}

pub(crate) struct RgbFrame<'a> {
    pub rgb: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
}

pub(crate) struct VideoPublisherOptions<'a> {
    pub video: &'a Video,
    pub metrics: Arc<TrackMetrics>,
    pub local_participant: &'a LocalParticipant,
}

impl VideoPublisher {
    pub async fn publish(options: VideoPublisherOptions<'_>) -> PortalResult<Self> {
        let VideoPublisherOptions { video, metrics, local_participant } = options;
        let (width, height) = video.resolution.unwrap_or((DEFAULT_WIDTH, DEFAULT_HEIGHT));
        let resolution = VideoResolution { width, height };
        let source = NativeVideoSource::new(resolution, false);
        let rtc_source = RtcVideoSource::Native(source.clone());
        let track = LocalVideoTrack::create_video_track(&video.name, rtc_source);

        // The receive path aligns frames by `user_timestamp` and skips
        // frames without one.
        let mut features = FrameMetadataFeatures::default();
        features.user_timestamp = true;

        // Without `video_encoding`, libwebrtc picks conservative defaults and
        // drops frames to stay under its own rate target. Twice the capture
        // rate keeps adaptive framerate from throttling below our cadence;
        // the bitrate is a ceiling, not a target.
        let max_bitrate_kbps = video.max_bitrate_kbps.unwrap_or(DEFAULT_MAX_BITRATE_KBPS);
        let options = TrackPublishOptions {
            video_codec: match video.codec {
                Codec::H264 => VideoCodec::H264,
                Codec::Vp8 => VideoCodec::VP8,
                Codec::Vp9 => VideoCodec::VP9,
                Codec::Av1 => VideoCodec::AV1,
                Codec::H265 => VideoCodec::H265,
            },
            simulcast: video.simulcast,
            frame_metadata_features: features,
            video_encoding: Some(VideoEncoding {
                max_framerate: video.rate * 2.0,
                max_bitrate: (max_bitrate_kbps as u64) * 1_000,
            }),
            // Unset, the SDK picks `Balanced` for a source that isn't a camera or screen
            // share, which sheds frame rate as well as resolution.
            degradation_preference: Some(DegradationPreference::MaintainFramerate),
            ..Default::default()
        };
        local_participant
            .publish_track(LocalTrack::Video(track), options)
            .await
            .map_err(|e| PortalError::Room(e.to_string()))?;
        Ok(Self { source, metrics })
    }

    pub fn send_frame(&self, frame: RgbFrame<'_>) -> PortalResult<()> {
        let RgbFrame { rgb, width, height, timestamp_us } = frame;
        // I420 halves chroma in each axis, so odd dimensions would
        // desynchronize the plane sizes.
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(PortalError::InvalidFrameDimensions { width, height });
        }
        let expected_size = width as usize * height as usize * 3;
        if rgb.len() != expected_size {
            return Err(PortalError::WrongFrameSize { expected: expected_size, got: rgb.len() });
        }
        let mut buffer = I420Buffer::new(width, height);
        rgb_to_i420(RgbFrame { rgb, width, height, timestamp_us }, &mut buffer);
        let mut frame = VideoFrame::new(VideoRotation::VideoRotation0, buffer);
        frame.frame_metadata = Some(FrameMetadata {
            user_timestamp: Some(timestamp_us),
            frame_id: None,
            user_data: None,
        });
        self.source.capture_frame(&frame);
        self.metrics.record_sent();
        Ok(())
    }
}

// About 130 ms of slack at 60 fps. Small, so a slow consumer sheds load
// promptly instead of growing memory or delivery latency.
const RECV_CHANNEL_CAPACITY: usize = 8;

const RECV_DROP_WARN_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) struct VideoReceiverOptions {
    /// Who publishes it.
    pub peer: String,
    pub name: String,
    pub stream: NativeVideoStream,
    pub shared: Arc<Shared>,
    pub metrics: Arc<TrackMetrics>,
}

pub(crate) struct VideoReceiver {
    _drain: AbortOnDrop,
    _process: AbortOnDrop,
}

impl VideoReceiver {
    // The drain task must never block on downstream work (user callbacks, the core), or
    // libwebrtc's native receive queue overflows and drops frames in bulk. A broadcast
    // channel never blocks the sender: a lagging receiver loses the oldest frames.
    pub fn spawn(options: VideoReceiverOptions) -> Self {
        let VideoReceiverOptions { peer, name, stream, shared, metrics } = options;
        let (frames, mut queued) = broadcast::channel(RECV_CHANNEL_CAPACITY);
        let drain = Drain {
            session: shared.sinks.session(),
            stream,
            frames,
            shared: shared.clone(),
            peer: peer.clone(),
            name: name.clone(),
            metrics,
            untimed: Tally::default(),
            unconverted: Tally::default(),
        };
        let process = tokio::spawn(async move {
            let mut dropped = Tally::default();
            loop {
                let frame = match queued.recv().await {
                    Ok(frame) => frame,
                    Err(RecvError::Lagged(skipped)) => {
                        if let Some(total) = dropped.count(skipped) {
                            log::warn!(
                                "[recv-overflow] '{name}' frame processing is behind; dropped \
                                 {total} frame(s) so far to keep the receive loop draining. A \
                                 slow on-frame or on-observation callback is the usual cause."
                            );
                        }
                        continue;
                    }
                    Err(RecvError::Closed) => return,
                };
                shared.step(Input::VideoFrame { peer: &peer, track: &name, frame });
            }
        });
        Self { _drain: AbortOnDrop(tokio::spawn(drain.run())), _process: AbortOnDrop(process) }
    }
}

/// Counts skipped frames, and says when to warn: at most every `RECV_DROP_WARN_INTERVAL`.
#[derive(Default)]
struct Tally {
    total: u64,
    warned_at: Option<Instant>,
}

impl Tally {
    fn count(&mut self, skipped: u64) -> Option<u64> {
        self.total += skipped;
        let now = Instant::now();
        if self.warned_at.is_some_and(|t| now.duration_since(t) < RECV_DROP_WARN_INTERVAL) {
            return None;
        }
        self.warned_at = Some(now);
        Some(self.total)
    }
}

struct Drain {
    session: u64,
    stream: NativeVideoStream,
    frames: broadcast::Sender<VideoFrameData>,
    shared: Arc<Shared>,
    peer: String,
    name: String,
    metrics: Arc<TrackMetrics>,
    untimed: Tally,
    unconverted: Tally,
}

impl Drain {
    async fn run(mut self) {
        while let Some(frame) = self.stream.next().await {
            // Frames decoded before the SDK attaches its trailer handler, or from a publisher
            // that never enables it, have no user_timestamp; they are skipped, not stamped.
            let Some(timestamp_us) = frame.frame_metadata.as_ref().and_then(|m| m.user_timestamp)
            else {
                self.skip_untimed();
                continue;
            };
            // Off the tokio workers: a 1080p conversion takes milliseconds. The decoded buffer
            // goes back to the decoder's pool once converted.
            let buffer = frame.buffer;
            let (width, height, data) =
                match tokio::task::spawn_blocking(move || to_rgb(&*buffer)).await {
                    Ok(converted) => converted,
                    // A frame that fails to convert is skipped, not the rest of the video.
                    Err(e) if e.is_panic() => {
                        self.skip_unconverted();
                        continue;
                    }
                    // The runtime is shutting down.
                    Err(_) => return,
                };
            let frame = VideoFrameData { width, height, data, timestamp_us, source: Source::Live };
            self.metrics.record_received(timestamp_us, anchored_now_us());
            // Ahead of the core, which may be behind on callbacks, so the same check
            // as the core's: a camera is the robot's track, not one named like it.
            let sinks = &self.shared.sinks;
            if sinks.is_camera(&self.peer, &self.name) {
                sinks.keep_video_frame(self.session, &self.name, frame.clone());
            }
            // Fails only once the receiving task is gone.
            let _ = self.frames.send(frame);
        }
    }

    fn skip_unconverted(&mut self) {
        let Some(total) = self.unconverted.count(1) else {
            return;
        };
        let name = &self.name;
        log::error!(
            "[convert-failed] '{name}' skipped {total} frame(s) that failed to convert to RGB"
        );
    }

    fn skip_untimed(&mut self) {
        let name = &self.name;
        // The first frame routinely races the trailer handler; only repeated skips point at
        // the sender.
        if self.untimed.total == 0 {
            self.untimed.total = 1;
            log::debug!("[missing-timestamp] '{name}' skipped first frame");
            return;
        }
        let Some(total) = self.untimed.count(1) else {
            return;
        };
        log::warn!(
            "[missing-timestamp] '{name}' skipped {total} frame(s) with no user_timestamp; \
             the sender must enable FrameMetadataFeatures.user_timestamp"
        );
    }
}

/// To packed RGB24 (R,G,B byte order), what the publisher accepted on the other end.
fn to_rgb(buffer: &dyn VideoBuffer) -> (u32, u32, Bytes) {
    let i420 = buffer.to_i420();
    let (sy, su, sv) = i420.strides();
    let (y, u, v) = i420.data();
    let (width, height) = (i420.width(), i420.height());
    let total = width as usize * height as usize * 3;
    // No zero-init: zeroing a 1080p buffer would cost ~6 MB of writes per frame for nothing.
    let mut buf: Vec<u8> = Vec::with_capacity(total);
    // SAFETY: the source planes are sized by libwebrtc for `width` x `height`; libyuv writes
    // exactly `total` bytes within `width * 3` row strides, inside the capacity reserved above,
    // so `set_len(total)` exposes initialized bytes.
    unsafe {
        yuv_sys::rs_I420ToRAW(
            y.as_ptr(),
            sy as i32,
            u.as_ptr(),
            su as i32,
            v.as_ptr(),
            sv as i32,
            buf.as_mut_ptr(),
            (width * 3) as i32,
            width as i32,
            height as i32,
        );
        buf.set_len(total);
    }
    (width, height, Bytes::from(buf))
}

// libyuv's `RAW` is R,G,B and its `RGB24` is B,G,R. Portal takes R,G,B.
fn rgb_to_i420(frame: RgbFrame<'_>, buffer: &mut I420Buffer) {
    let RgbFrame { rgb: src, width, height, .. } = frame;
    let (sy, su, sv) = buffer.strides();
    let (y_dst, u_dst, v_dst) = buffer.data_mut();
    // SAFETY: `src` has width*height*3 bytes (checked by the caller); the
    // destination planes and strides come from `buffer`, sized for the same
    // dimensions. libyuv reads and writes only within these bounds.
    unsafe {
        yuv_sys::rs_RAWToI420(
            src.as_ptr(),
            (width * 3) as i32,
            y_dst.as_mut_ptr(),
            sy as i32,
            u_dst.as_mut_ptr(),
            su as i32,
            v_dst.as_mut_ptr(),
            sv as i32,
            width as i32,
            height as i32,
        );
    }
}
