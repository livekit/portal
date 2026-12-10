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

import type { RpcInvocationData } from 'livekit-client';

export type { RpcInvocationData };

/** `boolean` for `bool` fields, `number` for every other dtype. */
export type TypedValue = number | boolean;

/** Field name to value, per the robot's schema. */
export type Values = Record<string, TypedValue>;

export type Role = 'robot' | 'operator' | 'observer';

export interface Options {
  /** Encrypt every stream end to end with a key shared by all peers. */
  e2eeKey?: Uint8Array | string;
  /** `system` trusts the host clock (PTP, GPS) instead of syncing to the robot's. */
  timeSyncSource?: 'portal' | 'system';
  /** Which operators' actions an operator or observer receives. Defaults to `none`. */
  actionSubscription?: 'none' | 'active' | 'all';
  /**
   * Operator and observer only: free-form, stored at connect as this peer's
   * schema with the RPCs it registered. A robot's `meta` is in its schema.
   */
  meta?: Record<string, unknown>;
}

/**
 * Where a sample came from: live, held past its `max_age` (`stall_behavior:
 * hold`), or a stand-in (`stall_behavior: omit`). Always `live` outside of
 * observations.
 */
export type Source = 'live' | 'held' | 'omitted';

/**
 * One received video frame, stamped with the robot's capture time.
 *
 * WebRTC tracks deliver a browser `VideoFrame` in `frame`. Portal owns it:
 * it stays open while the callback runs and for the next few frames on the
 * track, then Portal closes it. Call `frame.clone()` to keep it longer, and
 * close the clone yourself.
 *
 * Placeholders deliver RGB24 pixels in `data`.
 */
export interface VideoFrameData {
  width: number;
  height: number;
  timestampUs: number;
  source: Source;
  frame?: VideoFrame;
  data?: Uint8Array;
}

export interface Action {
  group: string;
  values: Values;
  timestampUs: number;
  /** Timestamp of the observation the sender produced this action from. */
  inReplyToTsUs: number | null;
  sender: string;
  /** Whether the sender was the active operator when the robot received it. */
  active: boolean;
}

export interface State {
  group: string;
  values: Values;
  timestampUs: number;
}

export interface Telemetry {
  values: Values;
  timestampUs: number;
  sender: string;
}

export interface GroupSample {
  values: Values;
  /** The sample's own timestamp. 0 if the group was never heard from. */
  timestampUs: number;
  source: Source;
}

/** One tick of a view: each group and camera it includes, matched in time. */
export interface Observation {
  view: string;
  /** Pass this as `inReplyToTsUs` when answering with an action. */
  timestampUs: number;
  groups: Record<string, GroupSample>;
  frames: Record<string, VideoFrameData>;
}

export interface View {
  name: string;
  rate: number;
  include: string[];
  /** Defaults to the first state group, or the first camera in a view of cameras. */
  tick?: string | null;
}

/** A marker in the session, such as the start of an episode. Portal doesn't interpret `type` or `payload`. */
export interface Keypoint {
  type: string;
  payload: Record<string, unknown>;
  timestampUs: number;
  sender: string;
}

/**
 * The robot's parsed schema with its defaults filled in, spelled as in YAML
 * (`max_age_ms`, `stall_behavior`, ...).
 */
export type SchemaJson = { version: number; meta: Record<string, unknown>; rpcs: Rpc[] } & Record<string, unknown>;

/** An operator's or observer's schema: its `meta` and the RPCs it registered. */
export type ParticipantSchemaJson = { version: number; meta: Record<string, unknown>; rpcs: Rpc[] };

/** A raw RPC handler: it gets the payload as sent and returns the reply text. */
export type RpcHandler = (data: RpcInvocationData) => Promise<string>;

/** An RPC this peer offers, declared before `connect`. */
export interface RpcMethod {
  /** Letters, digits, `_` and `-`, at most 64. */
  name: string;
  /** What an agent reads. */
  description: string;
  /** JSON Schema of the payload, a JSON object of the arguments. */
  params: Record<string, unknown>;
  /** How long a caller waits. Defaults to 10 s. */
  timeoutMs?: number;
  /**
   * Left out of the stored schema: it still answers a call by name, but no
   * peer or agent sees it, so a caller waits the default timeout.
   */
  hidden?: boolean;
  /** Gets the payload as sent, and `callerIdentity` to check who may call. Reply with JSON for `call()`. */
  handler: RpcHandler;
}

/** A declared RPC, as a stored schema lists it under `rpcs` (where its timeout is in seconds). */
export interface Rpc {
  name: string;
  description: string;
  params: Record<string, unknown>;
  timeoutMs: number;
  /** Only in this peer's own `getRpcs()`: a stored schema never lists a hidden one. */
  hidden?: true;
}

/** An RPC as an LLM tool definition. */
export interface RpcToolSchema {
  name: string;
  description: string;
  parameters: Record<string, unknown>;
}

export interface PortalMetrics {
  sync: {
    observationsEmitted: number;
    heldObservationsEmitted: number;
    observationsDropped: number;
    framesOmitted: Record<string, number>;
    /** Per video: frames dropped to keep its buffer under the core's byte budget. */
    framesEvicted: Record<string, number>;
    /** Streams restarted after a clock step. */
    streamsRestarted: number;
    sampleAgeUsP50: number | null;
    sampleAgeUsP95: number | null;
  };
  transport: {
    framesSent: Record<string, number>;
    framesReceived: Record<string, number>;
    statesSent: number;
    statesReceived: number;
    actionsSent: number;
    actionsReceived: number;
    actionsDroppedStale: number;
    telemetrySent: number;
    telemetryReceived: number;
    frameJitterUs: Record<string, number>;
    stateJitterUs: number;
    actionJitterUs: number;
  };
  rtt: {
    rttUsLast: number | null;
    rttUsMean: number | null;
    rttUsP95: number | null;
    pingsSent: number;
    pongsReceived: number;
  };
  timeSync: {
    source: 'portal' | 'system';
    synced: boolean;
    offsetUs: number;
    uncertaintyUs: number | null;
    measuredOffsetUs: number | null;
    resyncs: number;
    samplesRejected: number;
  };
  policy: {
    e2eUsP50: number | null;
    e2eUsP95: number | null;
    correlatedReceived: number;
  };
}
