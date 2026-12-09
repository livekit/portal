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

import type { RemoteVideoTrack } from 'livekit-client';

/** The newest frames of a track stay open after the core lets go of them, for callbacks and getters. */
const FRAMES_KEPT = 8;

/**
 * Browser `VideoFrame`s the core refers to by handle. A frame closes once the
 * core released its handle and it is not among the newest of a live track.
 */
export class FrameStore {
  private nextId = 1;
  private readonly frames = new Map<number, VideoFrame>();
  /** Open handles per track, oldest first. */
  private readonly perTrack = new Map<string, number[]>();
  private readonly released = new Set<number>();
  private readonly ended = new Set<string>();

  add(track: string, frame: VideoFrame): number {
    const id = this.nextId++;
    this.frames.set(id, frame);
    this.ended.delete(track);
    let ids = this.perTrack.get(track);
    if (!ids) this.perTrack.set(track, (ids = []));
    ids.push(id);
    this.sweep(track);
    return id;
  }

  get(id: number): VideoFrame | undefined {
    return this.frames.get(id);
  }

  /** The core holds no copy of these handles any more. */
  release(ids: Iterable<number>): void {
    let any = false;
    for (const id of ids) {
      if (!this.frames.has(id)) continue;
      this.released.add(id);
      any = true;
    }
    if (any) this.perTrack.forEach((_, track) => this.sweep(track));
  }

  /** The track is gone: its frames close as soon as the core lets go of them. */
  endTrack(track: string): void {
    this.ended.add(track);
    this.sweep(track);
  }

  clear(): void {
    this.frames.forEach((f) => f.close());
    this.frames.clear();
    this.perTrack.clear();
    this.released.clear();
    this.ended.clear();
  }

  private sweep(track: string): void {
    const ids = this.perTrack.get(track) ?? [];
    const closable = ids.length - (this.ended.has(track) ? 0 : FRAMES_KEPT);
    const kept = ids.filter((id, i) => {
      if (i >= closable || !this.released.delete(id)) return true;
      this.frames.get(id)!.close();
      this.frames.delete(id);
      return false;
    });
    if (kept.length) this.perTrack.set(track, kept);
    else {
      this.perTrack.delete(track);
      this.ended.delete(track);
    }
  }
}

declare class MediaStreamTrackProcessor {
  constructor(init: { track: MediaStreamTrack });
  readable: ReadableStream<VideoFrame>;
}

/**
 * Pulls decoded frames off a subscribed WebRTC track, each stamped with the
 * robot's capture time from its packet trailer. Frames without one are
 * dropped: they cannot be placed on the robot's timeline.
 *
 * Reads frames as they leave the decoder where the browser allows it
 * (`MediaStreamTrackProcessor`), else as a hidden `<video>` presents them,
 * which adds the render path's delay (~20 ms).
 */
export class VideoReceiver {
  private stopped = false;
  private warned = false;
  private element?: HTMLVideoElement;
  private reader?: ReadableStreamDefaultReader<VideoFrame>;

  constructor(
    private readonly track: RemoteVideoTrack,
    private readonly onFrame: (frame: VideoFrame, timestampUs: number) => void,
  ) {
    // Hand frames over as soon as they decode instead of smoothing playout.
    const receiver = track.receiver as (RTCRtpReceiver & { jitterBufferTarget?: number }) | undefined;
    if (receiver && 'jitterBufferTarget' in receiver) receiver.jitterBufferTarget = 0;
    if ('MediaStreamTrackProcessor' in globalThis) void this.pull();
    else this.present();
  }

  stop(): void {
    this.stopped = true;
    // Ends a read that is waiting for the next frame.
    this.reader?.cancel().catch(() => {});
    if (this.element) {
      this.track.detach(this.element);
      this.element.remove();
    }
  }

  private async pull(): Promise<void> {
    const { readable } = new MediaStreamTrackProcessor({ track: this.track.mediaStreamTrack });
    const reader = (this.reader = readable.getReader());
    for (;;) {
      const { value: frame, done } = await reader.read();
      if (done) return;
      if (this.stopped) {
        frame.close();
        return;
      }
      const { rtpTimestamp } = (frame as VideoFrame & { metadata(): { rtpTimestamp?: number } }).metadata();
      const timestampUs = this.timestampUs(rtpTimestamp);
      if (timestampUs === undefined) frame.close();
      else this.onFrame(frame, timestampUs);
    }
  }

  private present(): void {
    const el = (this.element = document.createElement('video'));
    el.muted = true;
    el.playsInline = true;
    // Some browsers stop decoding video that isn't in the document.
    el.style.cssText = 'position:fixed;width:1px;height:1px;opacity:0;pointer-events:none';
    document.body.append(el);
    this.track.attach(el);
    const tick = (_now: number, meta: VideoFrameCallbackMetadata): void => {
      if (this.stopped) return;
      const timestampUs = this.timestampUs(meta.rtpTimestamp);
      if (timestampUs !== undefined) {
        this.onFrame(new VideoFrame(el, { timestamp: timestampUs }), timestampUs);
      }
      el.requestVideoFrameCallback(tick);
    };
    el.requestVideoFrameCallback(tick);
  }

  private timestampUs(rtpTimestamp: number | undefined): number | undefined {
    const meta =
      rtpTimestamp === undefined ? undefined : this.track.lookupFrameMetadata({ rtpTimestamp });
    if (meta && meta.userTimestamp > 0n) return Number(meta.userTimestamp);
    if (!this.warned) {
      this.warned = true;
      console.warn('[livekit-portal] video frame without a Portal timestamp; dropping');
    }
    return undefined;
  }
}
