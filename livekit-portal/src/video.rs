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

use std::collections::VecDeque;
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
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use livekit_portal_core::error::{PortalError, PortalResult};
use livekit_portal_core::metrics::TrackMetrics;
use livekit_portal_core::types::{Source, VideoFrameData};
use livekit_portal_core::{Codec, Input, Video};

use crate::clock::anchored_now_us;
use crate::peer::Shared;

const DEFAULT_MAX_BITRATE_KBPS: u32 = 10_000;

const DEFAULT_WIDTH: u32 = 640;
const DEFAULT_HEIGHT: u32 = 480;

pub(crate) struct VideoPublisher {
    source: NativeVideoSource,
    track: LocalVideoTrack,
    metrics: Arc<TrackMetrics>,
    rate: f64,
    codec: Codec,
    max_bitrate_kbps: Option<u32>,
    simulcast: bool,
    screencast: bool,
}

// Unset, the SDK picks `Balanced` for a source that isn't a camera or screen
// share, which sheds frame rate as well as resolution.
fn degradation_preference(screencast: bool) -> DegradationPreference {
    if screencast {
        DegradationPreference::MaintainResolution
    } else {
        DegradationPreference::MaintainFramerate
    }
}

pub(crate) struct VideoPublisherOptions<'a> {
    pub video: &'a Video,
    pub metrics: Arc<TrackMetrics>,
}

impl VideoPublisher {
    pub fn new(options: VideoPublisherOptions<'_>) -> Self {
        let VideoPublisherOptions { video, metrics } = options;
        let (width, height) = video.resolution.unwrap_or((DEFAULT_WIDTH, DEFAULT_HEIGHT));
        let resolution = VideoResolution { width, height };
        let source = NativeVideoSource::new(resolution, video.screencast);
        let rtc_source = RtcVideoSource::Native(source.clone());
        let track = LocalVideoTrack::create_video_track(&video.name, rtc_source);
        Self {
            source,
            track,
            metrics,
            rate: video.rate,
            codec: video.codec,
            max_bitrate_kbps: video.max_bitrate_kbps,
            simulcast: video.simulcast,
            screencast: video.screencast,
        }
    }

    pub async fn publish(&self, local_participant: &LocalParticipant) -> PortalResult<()> {
        // The receive path aligns frames by `user_timestamp` and skips
        // frames without one.
        let mut features = FrameMetadataFeatures::default();
        features.user_timestamp = true;

        // Without `video_encoding`, libwebrtc picks conservative defaults and
        // drops frames to stay under its own rate target. Twice the capture
        // rate keeps adaptive framerate from throttling below our cadence;
        // the bitrate is a ceiling, not a target.
        let max_bitrate_kbps = self.max_bitrate_kbps.unwrap_or(DEFAULT_MAX_BITRATE_KBPS);
        let options = TrackPublishOptions {
            video_codec: match self.codec {
                Codec::H264 => VideoCodec::H264,
                Codec::Vp8 => VideoCodec::VP8,
                Codec::Vp9 => VideoCodec::VP9,
                Codec::Av1 => VideoCodec::AV1,
                Codec::H265 => VideoCodec::H265,
            },
            simulcast: self.simulcast,
            frame_metadata_features: features,
            video_encoding: Some(VideoEncoding {
                max_framerate: self.rate * 2.0,
                max_bitrate: (max_bitrate_kbps as u64) * 1_000,
            }),
            degradation_preference: Some(degradation_preference(self.screencast)),
            ..Default::default()
        };
        local_participant
            .publish_track(LocalTrack::Video(self.track.clone()), options)
            .await
            .map_err(|e| PortalError::Room(e.to_string()))?;
        Ok(())
    }

    pub fn send_frame(
        &self,
        rgb_data: &[u8],
        width: u32,
        height: u32,
        timestamp_us: u64,
    ) -> PortalResult<()> {
        // I420 halves chroma in each axis, so odd dimensions would
        // desynchronize the plane sizes.
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(PortalError::InvalidFrameDimensions { width, height });
        }
        let expected_size = width as usize * height as usize * 3;
        if rgb_data.len() != expected_size {
            return Err(PortalError::WrongFrameSize {
                expected: expected_size,
                got: rgb_data.len(),
            });
        }
        let mut buffer = I420Buffer::new(width, height);
        rgb_to_i420(rgb_data, width, height, &mut buffer);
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

// The drain task must never block on downstream work (user callbacks, the
// core), or libwebrtc's native receive queue overflows and drops frames in
// bulk. It pushes here without blocking; when the consumer falls behind, the
// oldest queued frame is dropped.
struct FrameChannel {
    inner: Mutex<FrameChannelState>,
    notify: Notify,
    capacity: usize,
}

struct FrameChannelState {
    queue: VecDeque<VideoFrameData>,
    closed: bool,
}

impl FrameChannel {
    fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(FrameChannelState { queue: VecDeque::new(), closed: false }),
            notify: Notify::new(),
            capacity,
        }
    }

    // Returns `true` when the oldest frame was dropped to make room.
    fn push(&self, frame: VideoFrameData) -> bool {
        let dropped = {
            let mut st = self.inner.lock();
            let dropped = st.queue.len() >= self.capacity && st.queue.pop_front().is_some();
            st.queue.push_back(frame);
            dropped
        };
        self.notify.notify_one();
        dropped
    }

    fn close(&self) {
        self.inner.lock().closed = true;
        self.notify.notify_one();
    }

    // `None` once the channel is closed and drained.
    async fn recv(&self) -> Option<VideoFrameData> {
        loop {
            // Interest is registered before the check, so a `push` racing
            // between the check and the await is not missed.
            let notified = self.notify.notified();
            {
                let mut st = self.inner.lock();
                if let Some(frame) = st.queue.pop_front() {
                    return Some(frame);
                }
                if st.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

pub(crate) struct VideoReceiverOptions {
    /// Who publishes it.
    pub peer: String,
    pub name: String,
    pub stream: NativeVideoStream,
    pub shared: Arc<Shared>,
    pub metrics: Arc<TrackMetrics>,
}

pub(crate) struct VideoReceiver {
    drain_handle: JoinHandle<()>,
    process_handle: JoinHandle<()>,
}

impl VideoReceiver {
    pub fn spawn(options: VideoReceiverOptions) -> Self {
        let VideoReceiverOptions { peer, name, stream, shared, metrics } = options;
        let channel = Arc::new(FrameChannel::new(RECV_CHANNEL_CAPACITY));

        let drain_channel = channel.clone();
        let drain_shared = shared.clone();
        let (drain_peer, drain_name) = (peer.clone(), name.clone());
        let session = shared.sinks.session();
        let drain_handle = tokio::spawn(async move {
            let mut stream = stream;
            let mut dropped_total: u64 = 0;
            let mut last_warn: Option<Instant> = None;
            let mut untimed_total: u64 = 0;
            let mut last_untimed_warn: Option<Instant> = None;
            while let Some(frame) = stream.next().await {
                // Frames decoded before the SDK attaches its trailer handler
                // arrive without a user_timestamp, as do frames from publishers
                // that never enable it. They are skipped rather than stamped
                // with a made-up time.
                let Some(timestamp_us) =
                    frame.frame_metadata.as_ref().and_then(|m| m.user_timestamp)
                else {
                    untimed_total += 1;
                    // The first frame routinely races the trailer handler;
                    // only repeated skips point at the sender.
                    if untimed_total == 1 {
                        log::debug!("[missing-timestamp] '{drain_name}' skipped first frame");
                        continue;
                    }
                    let now = Instant::now();
                    if last_untimed_warn
                        .is_none_or(|t| now.duration_since(t) >= RECV_DROP_WARN_INTERVAL)
                    {
                        log::warn!(
                            "[missing-timestamp] '{drain_name}' skipped {untimed_total} frame(s) \
                             with no user_timestamp; the sender must enable \
                             FrameMetadataFeatures.user_timestamp"
                        );
                        last_untimed_warn = Some(now);
                    }
                    continue;
                };
                let frame_data = convert_frame(&frame, timestamp_us);

                metrics.record_received(timestamp_us, anchored_now_us());

                // Ahead of the core, which may be behind on callbacks, so the same check
                // as the core's: a camera is the robot's track, not one named like it.
                if drain_shared.sinks.is_camera(&drain_peer, &drain_name) {
                    drain_shared.sinks.keep_video_frame(session, &drain_name, frame_data.clone());
                }

                if drain_channel.push(frame_data) {
                    dropped_total += 1;
                    let now = Instant::now();
                    let should_warn =
                        last_warn.is_none_or(|t| now.duration_since(t) >= RECV_DROP_WARN_INTERVAL);
                    if should_warn {
                        log::warn!(
                            "[recv-overflow] '{drain_name}' frame processing is behind; dropped \
                             {dropped_total} frame(s) so far to keep the receive loop \
                             draining. A slow on-frame or on-observation callback is the \
                             usual cause."
                        );
                        last_warn = Some(now);
                    }
                }
            }
            drain_channel.close();
        });

        let process_handle = tokio::spawn(async move {
            while let Some(frame) = channel.recv().await {
                shared.step(Input::VideoFrame { peer: &peer, track: &name, frame });
            }
        });

        Self { drain_handle, process_handle }
    }

    pub fn abort(&self) {
        self.drain_handle.abort();
        self.process_handle.abort();
    }
}

// To packed RGB24 (R,G,B byte order), what the publisher accepted on the
// other end.
fn convert_frame<T: AsRef<dyn VideoBuffer>>(
    frame: &VideoFrame<T>,
    timestamp_us: u64,
) -> VideoFrameData {
    let i420 = frame.buffer.as_ref().to_i420();
    let (sy, su, sv) = i420.strides();
    let (y, u, v) = i420.data();
    let width = i420.width();
    let height = i420.height();
    let total = (width as usize) * (height as usize) * 3;
    let dst_stride = (width as i32) * 3;

    // No zero-init: zeroing a 1080p buffer would cost ~6 MB of writes per
    // frame for nothing.
    let mut buf: Vec<u8> = Vec::with_capacity(total);
    // SAFETY: the source planes are sized by libwebrtc for `width` x `height`;
    // libyuv writes exactly `total` bytes within `dst_stride` bounds, inside
    // the capacity reserved above, so `set_len(total)` exposes initialized bytes.
    unsafe {
        yuv_sys::rs_I420ToRAW(
            y.as_ptr(),
            sy as i32,
            u.as_ptr(),
            su as i32,
            v.as_ptr(),
            sv as i32,
            buf.as_mut_ptr(),
            dst_stride,
            width as i32,
            height as i32,
        );
        buf.set_len(total);
    }
    VideoFrameData { width, height, data: Bytes::from(buf), timestamp_us, source: Source::Live }
}

// libyuv's `RAW` is R,G,B and its `RGB24` is B,G,R. Portal takes R,G,B.
fn rgb_to_i420(src: &[u8], width: u32, height: u32, buffer: &mut I420Buffer) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ts: u64) -> VideoFrameData {
        VideoFrameData {
            width: 2,
            height: 2,
            data: Bytes::from_static(&[0u8; 12]),
            timestamp_us: ts,
            source: Source::Live,
        }
    }

    #[tokio::test]
    async fn channel_drops_oldest_when_full() {
        let ch = FrameChannel::new(2);
        assert!(!ch.push(frame(1)));
        assert!(!ch.push(frame(2)));
        assert!(ch.push(frame(3)));
        assert_eq!(ch.recv().await.unwrap().timestamp_us, 2);
        assert_eq!(ch.recv().await.unwrap().timestamp_us, 3);
    }

    #[tokio::test]
    async fn channel_close_drains_then_ends() {
        let ch = FrameChannel::new(4);
        ch.push(frame(1));
        ch.close();
        assert_eq!(ch.recv().await.unwrap().timestamp_us, 1);
        assert!(ch.recv().await.is_none());
    }

    #[tokio::test]
    async fn channel_recv_wakes_on_push() {
        let ch = Arc::new(FrameChannel::new(4));
        let producer = ch.clone();
        let handle = tokio::spawn(async move { producer.push(frame(42)) });
        assert_eq!(ch.recv().await.unwrap().timestamp_us, 42);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn channel_recv_wakes_on_close() {
        let ch = Arc::new(FrameChannel::new(4));
        let closer = ch.clone();
        let handle = tokio::spawn(async move { closer.close() });
        assert!(ch.recv().await.is_none());
        handle.await.unwrap();
    }
}
