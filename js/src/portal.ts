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

// Every decision lives in the wasm core; this driver feeds it LiveKit events
// and carries out its outputs. It mirrors `livekit-portal/src/peer.rs` and `driver.rs`.

import {
  ExternalE2EEKeyProvider,
  type LocalDataTrack,
  type LocalParticipant,
  type Participant as LkParticipant,
  type RemoteDataTrack,
  type RemoteTrack,
  type RemoteTrackPublication,
  type RemoteVideoTrack,
  Room,
  RoomEvent,
  type RoomOptions,
  RpcError,
} from 'livekit-client';

import { FrameStore, VideoReceiver } from './frames';
import type {
  Action,
  Keypoint,
  Observation,
  ObservationDrop,
  PortalMetrics,
  PortalOptions,
  Role,
  Rpc,
  RpcHandler,
  RpcMethod,
  RpcToolSchema,
  SchemaJson,
  Schemas,
  State,
  Telemetry,
  Values,
  VideoFrameData,
  View,
} from './types';
import init, { Core, setLogLevel as setWasmLogLevel, wireNames } from './generated/livekit_portal_wasm';

export interface ConnectOptions {
  /**
   * Worker that reads Portal's frame timestamps off received video. Defaults
   * to `livekit-client/frame-metadata-worker`.
   */
  frameMetadataWorker?: Worker;
  /** Required with an E2EE key: `livekit-client/e2ee-worker`. */
  e2eeWorker?: Worker;
  /** Extra LiveKit room options. */
  roomOptions?: Partial<RoomOptions>;
}

export interface RpcOptions {
  /** Defaults to the robot for an operator or observer, the active operator for the robot. */
  destination?: string;
  responseTimeoutMs?: number;
}

// The wasm core's shapes (js/wasm/src/core.rs, js.rs).
interface JsFrame {
  handle: number | null;
  data: Uint8Array | null;
  width: number;
  height: number;
  timestampUs: number;
  source: VideoFrameData['source'];
}
interface JsRobot {
  identity: string;
  schemaName: string;
  yaml: string;
  schema: SchemaJson;
  rpcTools: RpcToolSchema[];
}
interface JsParticipant {
  identity: string;
  role: 'operator' | 'observer';
  schemaName: string | null;
  yaml: string | null;
  schema: SchemaJson | null;
  rpcTools: RpcToolSchema[];
}
interface RpcResult {
  ok: string | null;
  error: { code: number; message: string; data: string | null } | null;
}
type CoreEvent =
  | ({ kind: 'action' } & Action)
  | ({ kind: 'state' } & State)
  | ({ kind: 'telemetry' } & Telemetry)
  | { kind: 'videoFrame'; track: string; frame: JsFrame }
  | ({ kind: 'observation'; frames: Record<string, JsFrame> } & Omit<Observation, 'frames'>)
  | ({ kind: 'observationDropped' } & ObservationDrop)
  | ({ kind: 'keypoint' } & Keypoint)
  | { kind: 'timeSynced' }
  | { kind: 'operatorJoined' | 'operatorLeft'; identity: string }
  | { kind: 'activeOperatorChanged'; identity: string | null }
  | { kind: 'robotChanged'; robot: JsRobot | null }
  | { kind: 'robotRejected'; identity: string; reason: string }
  | { kind: 'participantChanged'; identity: string; participant: JsParticipant | null }
  | { kind: 'rpcResult'; id: number; result: RpcResult };
type Bytes = Uint8Array<ArrayBuffer>;
type Output =
  | { type: 'defineSchema'; name: string; yaml: string }
  | { type: 'fetchSchema'; id: number; peer: string; name: string }
  | { type: 'openTrack'; track: string; schema: string }
  | { type: 'closeTrack'; track: string }
  | { type: 'pushFrame'; track: string; timestampUs: number; payload: Bytes }
  | { type: 'subscribe' | 'unsubscribe'; peer: string; track: string }
  | { type: 'sendPacket'; topic: string; payload: Bytes; reliable: boolean; to: string | null }
  | { type: 'setAttributes'; id: number | null; attributes: Record<string, string> }
  | { type: 'rpc'; id: number; to: string; method: string; payload: string; timeoutMs: number | null }
  | { type: 'rpcReply'; id: number; result: RpcResult }
  | { type: 'event'; event: CoreEvent }
  | { type: 'scheduleWake'; atUs: number | null };
type Input =
  | { type: 'presenceChanged'; peer: string; attributes: Record<string, string> }
  | { type: 'peerLeft'; peer: string }
  | { type: 'trackPublished'; peer: string; track: string; schema: string | null }
  | { type: 'trackUnpublished'; peer: string; track: string }
  | { type: 'frame'; peer: string; track: string; timestampUs: number | null; payload: Uint8Array }
  | { type: 'packet'; topic: string; from: string; payload: Uint8Array }
  | { type: 'schema'; id: number; peer: string; name: string; yaml: string | null; error: string | null }
  | { type: 'videoFrame'; peer: string; track: string; handle: number; width: number; height: number; timestampUs: number }
  | { type: 'rpcRequest'; id: number; method: string; from: string; payload: string }
  | { type: 'rpcResponse'; id: number; result: RpcResult }
  | { type: 'presenceSet'; id: number; error: string | null }
  | { type: 'linkRestored' }
  | { type: 'wake' };
interface Call {
  id: number;
  outputs: Output[];
}
interface WireNames {
  setActiveOperatorRpc: string;
  rpcNoRobot: number;
  rpcNotConnected: number;
}

const DEFAULT_TIMEOUT_MS = 10_000;

let wasmReady: Promise<unknown> | undefined;
let logLevel: string | undefined;
const loadWasm = () => (wasmReady ??= init().then(() => logLevel && setWasmLogLevel(logLevel)));
const wire = () => wireNames() as WireNames;

/** Route Portal's logs at or above `level` to the console. Defaults to "warn"; safe to call any time. */
export function setLogLevel(level: 'error' | 'warn' | 'info' | 'debug' | 'trace' | 'off'): void {
  logLevel = level;
  if (wasmReady) void wasmReady.then(() => setWasmLogLevel(level));
}

class Callbacks {
  action?: (a: Action) => void;
  state?: (s: State) => void;
  telemetry?: (t: Telemetry) => void;
  observation?: (o: Observation) => void;
  views = new Map<string, (o: Observation) => void>();
  observationDropped?: (d: ObservationDrop) => void;
  video = new Map<string, (f: VideoFrameData) => void>();
  keypoint?: (k: Keypoint) => void;
  timeSynced?: () => void;
  operatorJoined?: (identity: string) => void;
  operatorLeft?: (identity: string) => void;
  activeOperatorChanged?: (identity: string | null) => void;
  robotChanged?: (robot: RobotParticipant | null) => void;
}

class Latest {
  actions = new Map<string, Action>();
  states = new Map<string, State>();
  observations = new Map<string, Observation>();
  telemetry = new Map<string, Telemetry>();
  video = new Map<string, VideoFrameData>();
}

type RobotState = { kind: 'unknown' } | { kind: 'ready'; robot: RobotParticipant } | { kind: 'rejected'; reason: string };

interface RemoteData {
  track: RemoteDataTrack;
  reader?: AbortController;
}

const key = (peer: string, track: string) => `${peer}\u0000${track}`;

/** A peer whose declared RPCs can be called, or handed to an LLM as tools. */
abstract class Callee {
  readonly identity: string;
  protected constructor(
    protected readonly info: { identity: string; rpcTools: RpcToolSchema[] },
    private readonly owner: Portal,
  ) {
    this.identity = info.identity;
  }

  /**
   * Calls one of its RPCs with a JSON object of arguments; resolves to the
   * reply parsed from JSON. Waits the RPC's declared timeout.
   */
  async call(method: string, args: Record<string, unknown> = {}): Promise<unknown> {
    const reply = await this.owner.performRpc(method, JSON.stringify(args), { destination: this.identity });
    return reply ? JSON.parse(reply) : null;
  }

  /** Every RPC it declared as a tool definition, each name after `prefix`. */
  getRpcToolSchemas(prefix = ''): RpcToolSchema[] {
    return this.info.rpcTools.map((tool) => ({ ...tool, name: prefix + tool.name }));
  }
}

/** The robot, as an operator or observer sees it. */
export class RobotParticipant extends Callee {
  /** `portal/` and a hash of the schema's text. */
  readonly schemaName: string;
  constructor(protected override readonly info: JsRobot, owner: Portal) {
    super(info, owner);
    this.schemaName = info.schemaName;
  }
  getSchema(): SchemaJson {
    return this.info.schema;
  }
  /** The schema as the robot wrote it, comments included, with its RPCs. */
  getRawSchema(): string {
    return this.info.yaml;
  }
}

/** An operator or observer, as any other peer sees it. */
export class Participant extends Callee {
  readonly role: 'operator' | 'observer';
  /** `portal/` and a hash of its schema's text; `null` without one. */
  readonly schemaName: string | null;
  constructor(protected override readonly info: JsParticipant, owner: Portal) {
    super(info, owner);
    this.role = info.role;
    this.schemaName = info.schemaName;
  }
  /** `null` when it declared no schema. */
  getSchema(): SchemaJson | null {
    return this.info.schema;
  }
  /** The schema as the participant wrote it, comments included, with its RPCs. */
  getRawSchema(): string | null {
    return this.info.yaml;
  }
}

/** One LiveKit Portal peer. Use `Robot`, `Operator` or `Observer`. */
export class Portal {
  protected core?: Core;
  private room?: Room;
  /** Counts connections: what an earlier one started is dropped when it lands. */
  private session = 0;
  /** Room events reach the core only once it is connected. */
  private live = false;
  private readonly frames = new FrameStore();
  private timer?: ReturnType<typeof setTimeout>;
  private wakeAtUs?: number;
  private readonly receivers = new Map<string, VideoReceiver>();
  private readonly localData = new Map<string, LocalDataTrack | null>();
  private readonly remoteData = new Map<string, RemoteData>();
  private readonly rpcHandlers = new Map<string, RpcHandler>();
  /** Calls to Portal's own RPC methods, waiting on the core's reply. */
  private readonly rpcWaiters = new Map<number, (r: RpcResult) => void>();
  /** Calls this peer made, waiting on the `rpcResult` event. */
  private readonly opWaiters = new Map<number, (r: RpcResult) => void>();
  private readonly changeListeners = new Set<() => void>();
  private nextRpc = 0;
  protected readonly cb = new Callbacks();
  protected latest = new Latest();
  protected robotState: RobotState = { kind: 'unknown' };

  protected constructor(
    readonly role: Role,
    private readonly schemas: Schemas,
    private readonly options: PortalOptions,
  ) {}

  /** The underlying LiveKit room while connected. */
  get livekitRoom(): Room | undefined {
    return this.room;
  }

  /** The token needs `canUpdateOwnMetadata`: a peer announces its role as participant attributes. */
  async connect(url: string, token: string, options: ConnectOptions = {}): Promise<void> {
    if (this.room) throw new Error('already connected');
    await loadWasm();
    const core = this.makeCore();
    const own = core.ownSchema() as { schema: { videos?: unknown[] } } | null;
    if (this.role === 'robot' && own?.schema.videos?.length) {
      throw new Error('a browser robot cannot publish video tracks yet');
    }
    const room = new Room({
      adaptiveStream: false,
      dynacast: false,
      ...options.roomOptions,
      frameMetadata: { worker: options.frameMetadataWorker ?? defaultFrameMetadataWorker() },
      encryption: await this.encryption(options),
    });
    this.room = room;
    const session = ++this.session;
    try {
      this.listen(room, session);
      await room.connect(url, token);
      if (this.options.e2eeKey) await room.setE2EEEnabled(true);
      if (this.role === 'robot') room.registerRpcMethod(wire().setActiveOperatorRpc, this.relayRpc);
      for (const [method, handler] of this.rpcHandlers) room.registerRpcMethod(method, handler);
      const lp = room.localParticipant;
      const out = core.connect({
        localIdentity: lp.identity,
        localAttributes: lp.attributes,
        peers: [...room.remoteParticipants.values()].map((p) => ({ identity: p.identity, attributes: p.attributes })),
        nowUs: this.rawNowUs(),
      }) as Output[];
      this.live = true;
      // The schema must be stored before this peer announces its name, so whoever reads the name can fetch it.
      for (const o of out) if (o.type === 'defineSchema') throw schemaStoreError(o.name);
      this.execute(out);
      await setAttributes(lp, core.connectAttributes()).catch((e: unknown) => {
        throw new Error(`the role attribute was not set (the token may be missing canUpdateOwnMetadata): ${e}`);
      });
      // What was published before the core connected.
      for (const p of room.remoteParticipants.values()) {
        p.dataTracks.forEach((track) => this.dataTrackPublished(track));
        p.videoTrackPublications.forEach((pub) => pub.track && this.subscribed(pub.track, pub, p.identity));
      }
    } catch (e) {
      await this.disconnect();
      throw e;
    }
  }

  async disconnect(): Promise<void> {
    const room = this.room;
    if (!room) return;
    this.room = undefined;
    this.live = false;
    this.session++;
    // With no room, only the events and replies are carried out.
    this.execute(this.core!.disconnect() as Output[]);
    const notConnected: RpcResult = { ok: null, error: { code: wire().rpcNotConnected, message: 'not connected', data: null } };
    this.opWaiters.forEach((resolve) => resolve(notConnected));
    this.opWaiters.clear();
    this.rpcWaiters.forEach((resolve) => resolve(notConnected));
    this.rpcWaiters.clear();
    this.wakeAtUs = undefined;
    clearTimeout(this.timer);
    this.receivers.forEach((r) => r.stop());
    this.receivers.clear();
    this.remoteData.forEach((r) => r.reader?.abort());
    this.remoteData.clear();
    this.localData.clear();
    this.frames.clear();
    this.latest = new Latest();
    this.robotState = { kind: 'unknown' };
    await room.disconnect();
  }

  // --- Send -----------------------------------------------------------------

  /** Lossy, and never part of an observation. Fields left out carry their last sent value. */
  sendTelemetry(values: Values, timestampUs?: number): void {
    const core = this.connected();
    this.execute(core.sendTelemetry({ values, timestampUs, nowUs: this.rawNowUs() }) as Output[]);
  }

  /**
   * Send an annotation to everyone, this peer's own `onKeypoint` included.
   * Returns the observers present: an empty list means nobody recorded it.
   */
  async sendKeypoint(type: string, payload: Record<string, unknown> = {}, timestampUs?: number): Promise<string[]> {
    const core = this.connected();
    const out = core.sendKeypoint({ type, payload, timestampUs, nowUs: this.rawNowUs() }) as Output[];
    for (const o of out) {
      // Awaited here, not queued, so a failure reaches the caller.
      if (o.type === 'sendPacket') await publish(this.room!.localParticipant, o);
      else this.execute([o]);
    }
    return core.observers();
  }

  // --- Receive --------------------------------------------------------------

  onTelemetry(cb: (t: Telemetry) => void): void {
    this.cb.telemetry = cb;
  }
  getTelemetry(sender: string): Telemetry | undefined {
    return this.latest.telemetry.get(sender);
  }
  /** Fires on every keypoint in the room, this peer's own included. */
  onKeypoint(cb: (k: Keypoint) => void): void {
    this.cb.keypoint = cb;
  }
  /** Fires on the first sync with the robot's clock, and after each resync. */
  onTimeSynced(cb: () => void): void {
    this.cb.timeSynced = cb;
  }
  onOperatorJoined(cb: (identity: string) => void): void {
    this.cb.operatorJoined = cb;
  }
  /** The active operator is not cleared when it leaves: the same identity resumes control. */
  onOperatorLeft(cb: (identity: string) => void): void {
    this.cb.operatorLeft = cb;
  }
  onActiveOperatorChanged(cb: (identity: string | null) => void): void {
    this.cb.activeOperatorChanged = cb;
  }

  // --- Room -----------------------------------------------------------------

  /** `undefined` until connected. */
  get identity(): string | undefined {
    return this.core?.identity();
  }
  /** `undefined` until connected. */
  get roomName(): string | undefined {
    return this.room?.name;
  }
  /** The operator whose actions the robot executes. */
  getActiveOperator(): string | undefined {
    return this.core?.activeOperator();
  }
  get robotIdentity(): string | undefined {
    return this.core?.robotIdentity();
  }
  /** This peer's own schema, with the RPCs declared so far; `undefined` before the wasm loads or without one. */
  getSchema(): SchemaJson | undefined {
    return (this.core?.ownSchema() as { schema: SchemaJson } | null)?.schema;
  }
  /** This peer's own schema as stored: as written, with the RPCs declared so far. */
  getRawSchema(): string | undefined {
    return (this.core?.ownSchema() as { yaml: string } | null)?.yaml;
  }

  /**
   * The operators in the room, each with its schema if it declared one. One
   * that announced a schema is listed once the schema has arrived. This peer excluded.
   */
  getOperatorParticipants(): Participant[] {
    return this.participants('operator');
  }
  getObserverParticipants(): Participant[] {
    return this.participants('observer');
  }
  /** Waits for the operator `identity` and its schema, if it announced one. */
  findOperatorParticipant(identity: string, timeoutMs = DEFAULT_TIMEOUT_MS): Promise<Participant> {
    return this.findParticipant('operator', identity, timeoutMs);
  }
  findObserverParticipant(identity: string, timeoutMs = DEFAULT_TIMEOUT_MS): Promise<Participant> {
    return this.findParticipant('observer', identity, timeoutMs);
  }
  private participants(role: Participant['role']): Participant[] {
    const found = (this.core?.participants(role) as JsParticipant[] | undefined) ?? [];
    return found.map((info) => new Participant(info, this));
  }
  private findParticipant(role: Participant['role'], identity: string, timeoutMs: number): Promise<Participant> {
    const found = () => this.participants(role).find((p) => p.identity === identity);
    return this.waitFor(found, timeoutMs, () => new Error(`no ${role} '${identity}' in the room, or its schema has not arrived`));
  }

  // --- RPC ------------------------------------------------------------------

  /**
   * Before the first `connect`: the RPC is added to the schema this peer
   * stores, so other peers and agents can call it. Rejects a bad name or
   * `params`, a name declared twice, or a call after `connect`.
   */
  async registerRpc(rpc: RpcMethod): Promise<void> {
    await loadWasm();
    const { handler, ...declared } = rpc;
    this.makeCore().declareRpc(declared);
    this.rpcHandlers.set(rpc.name, handler);
  }

  /** The RPCs this peer declared, as its stored schema lists them. */
  getRpcs(): Rpc[] {
    return (this.core?.declaredRpcs() as Rpc[] | undefined) ?? [];
  }

  /**
   * With no destination the call goes to the robot for an operator or
   * observer, the active operator for the robot, else the only other Portal
   * peer. Without `responseTimeoutMs` it waits the timeout the peer declared for `method`.
   */
  performRpc(method: string, payload: string, opts: RpcOptions = {}): Promise<string> {
    return this.call((core, nowUs) =>
      core.performRpc({ to: opts.destination, method, payload, timeoutMs: opts.responseTimeoutMs, nowUs }),
    );
  }

  /** Asks the robot to execute `identity`'s actions; `null` drops every action. */
  async setActiveOperator(identity: string | null): Promise<void> {
    await this.call((core, nowUs) => core.setActiveOperator({ identity, nowUs }));
  }

  // --- Clock and metrics ----------------------------------------------------

  /**
   * Microseconds on the robot's clock. Before the first sync it is local time,
   * and at the first sync it switches to the robot's clock in one step.
   */
  getTimeUs(): number {
    return this.core ? this.core.getTimeUs(this.rawNowUs()) : this.rawNowUs();
  }

  isTimeSynced(): boolean {
    return this.core?.isTimeSynced() ?? false;
  }

  /** Waits until `getTimeUs` is on the robot's clock. */
  async waitTimeSynced(timeoutMs = DEFAULT_TIMEOUT_MS): Promise<void> {
    await this.waitFor(
      () => this.isTimeSynced() || undefined,
      timeoutMs,
      () => new Error(`no clock sync with the robot within ${timeoutMs} ms; is it in the room, with the same E2EE key and Portal version?`),
    );
  }

  /** Since construction or the last `resetMetrics`. */
  getMetrics(): PortalMetrics | undefined {
    return this.core?.metrics();
  }

  /** Time sync state is kept. */
  resetMetrics(): void {
    this.core?.resetMetrics();
  }

  // --- Driver ---------------------------------------------------------------

  /** Once the wasm is loaded. */
  private makeCore(): Core {
    return (this.core ??= new Core({ role: this.role, ...this.schemas, options: this.options }));
  }

  protected connected(): Core {
    if (!this.core || !this.room) throw new Error('not connected');
    return this.core;
  }

  /** Carries out a call the core answers with an `rpcResult` event. */
  protected async call(f: (core: Core, nowUs: number) => unknown): Promise<string> {
    const core = this.connected();
    const { id, outputs } = f(core, this.rawNowUs()) as Call;
    // The waiter is in place before the result can arrive.
    const result = new Promise<RpcResult>((resolve) => this.opWaiters.set(id, resolve));
    this.execute(outputs);
    const r = await result;
    if (r.error?.code === wire().rpcNoRobot) throw new Error('no robot in the room yet, or its schema has not arrived');
    return unwrap(r);
  }

  /** Resolves once `probe` returns a value, re-checked whenever the core reports something. */
  protected waitFor<T>(probe: () => T | undefined, timeoutMs: number, timeout: () => Error): Promise<T> {
    const now = probe();
    if (now !== undefined) return Promise.resolve(now);
    return new Promise((resolve, reject) => {
      const check = () => {
        const value = probe();
        if (value === undefined) return;
        done();
        resolve(value);
      };
      const timer = setTimeout(() => {
        done();
        reject(timeout());
      }, timeoutMs);
      const done = () => {
        clearTimeout(timer);
        this.changeListeners.delete(check);
      };
      this.changeListeners.add(check);
    });
  }

  private async encryption(options: ConnectOptions): Promise<RoomOptions['encryption']> {
    const key = this.options.e2eeKey;
    if (!key) return undefined;
    if (!options.e2eeWorker) throw new Error('an E2EE key is set: pass ConnectOptions.e2eeWorker');
    const keyProvider = new ExternalE2EEKeyProvider();
    const bytes = typeof key === 'string' ? new TextEncoder().encode(key) : key.slice();
    await keyProvider.setKey(bytes.buffer);
    return { keyProvider, worker: options.e2eeWorker };
  }

  /** Raw local time: wall time advanced monotonically, or the host clock as is. */
  protected rawNowUs(): number {
    const ms = this.options.timeSyncSource === 'system' ? Date.now() : performance.timeOrigin + performance.now();
    return Math.floor(ms * 1000) + (this.options.clockSkewUs ?? 0);
  }

  /** One input at the local time, if `session` is still the current one. */
  private input(input: Input, session = this.session): void {
    if (!this.live || session !== this.session) return;
    this.execute(this.core!.step(input, this.rawNowUs()) as Output[]);
  }

  protected execute(out: Output[]): void {
    const room = this.room;
    const session = this.session;
    let changed = false;
    for (const o of out) {
      switch (o.type) {
        case 'event':
          this.dispatch(o.event);
          changed = true;
          break;
        case 'rpcReply':
          this.rpcWaiters.get(o.id)?.(o.result);
          this.rpcWaiters.delete(o.id);
          break;
        case 'scheduleWake':
          this.wakeAtUs = o.atUs ?? undefined;
          this.armWake();
          break;
        default:
          if (room) this.io(o, room, session);
      }
    }
    if (changed) this.changeListeners.forEach((check) => check());
  }

  private io(o: Exclude<Output, { type: 'event' | 'rpcReply' | 'scheduleWake' }>, room: Room, session: number): void {
    const lp = room.localParticipant;
    switch (o.type) {
      case 'defineSchema':
        console.warn(`[livekit-portal] [schema] ${schemaStoreError(o.name).message}`);
        break;
      case 'fetchSchema': {
        // TODO: `get_schema`, as in the Rust SDK, once livekit-client has it.
        const error = 'reading a schema from the room is not supported by livekit-client yet';
        queueMicrotask(() => this.input({ type: 'schema', id: o.id, peer: o.peer, name: o.name, yaml: null, error }, session));
        break;
      }
      case 'openTrack':
        this.openTrack(lp, o.track, session);
        break;
      case 'closeTrack': {
        const published = this.localData.get(o.track);
        this.localData.delete(o.track);
        void published?.unpublish();
        break;
      }
      case 'pushFrame': {
        // Lossy: a frame pushed before the track is up is dropped.
        const frame = { payload: o.payload, userTimestamp: BigInt(o.timestampUs) };
        this.localData.get(o.track)?.tryPush(frame).catch(() => {});
        break;
      }
      case 'subscribe':
        this.subscribeData(o.peer, o.track, session);
        break;
      case 'unsubscribe': {
        const entry = this.remoteData.get(key(o.peer, o.track));
        entry?.reader?.abort();
        if (entry) entry.reader = undefined;
        break;
      }
      case 'sendPacket':
        publish(lp, o).catch((e) => console.warn(`[livekit-portal] [publish-failed] ${o.topic}: ${e}`));
        break;
      case 'setAttributes':
        void setAttributes(lp, o.attributes).then(
          () => null,
          (e: unknown) => {
            console.warn(`[livekit-portal] [presence] the active operator was not announced: ${e}`);
            return String(e);
          },
        ).then((error) => o.id !== null && this.input({ type: 'presenceSet', id: o.id, error }, session));
        break;
      case 'rpc':
        void lp
          .performRpc({ destinationIdentity: o.to, method: o.method, payload: o.payload, responseTimeout: o.timeoutMs ?? undefined })
          .then(
            (ok): RpcResult => ({ ok, error: null }),
            (e: { code?: number; message?: string; data?: string }): RpcResult => ({
              ok: null,
              error: { code: e.code ?? RpcError.ErrorCode.APPLICATION_ERROR, message: e.message ?? String(e), data: e.data ?? null },
            }),
          )
          .then((result) => this.input({ type: 'rpcResponse', id: o.id, result }, session));
        break;
    }
  }

  private openTrack(lp: LocalParticipant, track: string, session: number): void {
    if (this.localData.has(track)) return;
    this.localData.set(track, null);
    // TODO: tag the track with the output's `schema` once livekit-client can;
    // until then no Portal peer subscribes to it.
    lp.publishDataTrack({ name: track }).then(
      (published) => {
        if (session === this.session && this.localData.has(track)) this.localData.set(track, published);
        else void published.unpublish();
      },
      (e: unknown) => {
        console.error(`[livekit-portal] [publish-failed] data track '${track}' was not published: ${e}`);
        if (session === this.session) this.localData.delete(track);
      },
    );
  }

  private dataTrackPublished(track: RemoteDataTrack): void {
    const peer = track.publisherIdentity;
    this.remoteData.set(key(peer, track.info.name), { track });
    // TODO: pass the track's schema tag once livekit-client exposes it.
    this.input({ type: 'trackPublished', peer, track: track.info.name, schema: null });
  }

  private subscribeData(peer: string, name: string, session: number): void {
    const entry = this.remoteData.get(key(peer, name));
    if (!entry || entry.reader) return;
    const abort = (entry.reader = new AbortController());
    void (async () => {
      try {
        const reader = entry.track.subscribe({ signal: abort.signal }).getReader();
        for (;;) {
          const { value, done } = await reader.read();
          if (done) return;
          const timestampUs = value.userTimestamp === undefined ? null : Number(value.userTimestamp);
          this.input({ type: 'frame', peer, track: name, timestampUs, payload: value.payload }, session);
        }
      } catch (e) {
        if (!abort.signal.aborted) console.error(`[livekit-portal] [subscribe-failed] data track '${name}' of '${peer}': ${e}`);
      } finally {
        if (entry.reader === abort) entry.reader = undefined;
      }
    })();
  }

  /** Re-armed after every fire: the core does not repeat an unchanged wake-up. */
  private armWake(): void {
    clearTimeout(this.timer);
    if (this.wakeAtUs === undefined) return;
    // The 1 ms floor keeps a rounding gap between the clocks from spinning the loop.
    const delay = Math.max(1, (this.wakeAtUs - this.rawNowUs()) / 1000);
    this.timer = setTimeout(() => {
      this.input({ type: 'wake' });
      this.armWake();
    }, delay);
  }

  private dispatch(e: CoreEvent): void {
    const { cb, latest } = this;
    switch (e.kind) {
      case 'action': {
        const { kind: _, ...a } = e;
        latest.actions.set(a.group, a);
        cb.action?.(a);
        break;
      }
      case 'state': {
        const { kind: _, ...s } = e;
        latest.states.set(s.group, s);
        cb.state?.(s);
        break;
      }
      case 'telemetry': {
        const { kind: _, ...t } = e;
        latest.telemetry.set(t.sender, t);
        cb.telemetry?.(t);
        break;
      }
      case 'videoFrame': {
        const frame = this.frame(e.frame);
        latest.video.set(e.track, frame);
        cb.video.get(e.track)?.(frame);
        break;
      }
      case 'observation': {
        const frames = Object.fromEntries(Object.entries(e.frames).map(([k, f]) => [k, this.frame(f)]));
        const o: Observation = { view: e.view, timestampUs: e.timestampUs, groups: e.groups, frames };
        latest.observations.set(o.view, o);
        cb.views.get(o.view)?.(o);
        cb.observation?.(o);
        break;
      }
      case 'observationDropped': {
        const { kind: _, ...d } = e;
        cb.observationDropped?.(d);
        break;
      }
      case 'keypoint': {
        const { kind: _, ...k } = e;
        cb.keypoint?.(k);
        break;
      }
      case 'timeSynced':
        cb.timeSynced?.();
        break;
      case 'operatorJoined':
        cb.operatorJoined?.(e.identity);
        break;
      case 'operatorLeft':
        cb.operatorLeft?.(e.identity);
        break;
      case 'activeOperatorChanged':
        cb.activeOperatorChanged?.(e.identity);
        break;
      case 'robotChanged': {
        this.latest = new Latest();
        const robot = e.robot && new RobotParticipant(e.robot, this);
        this.robotState = robot ? { kind: 'ready', robot } : { kind: 'unknown' };
        cb.robotChanged?.(robot);
        break;
      }
      case 'robotRejected':
        this.robotState = { kind: 'rejected', reason: e.reason };
        break;
      case 'rpcResult':
        this.opWaiters.get(e.id)?.(e.result);
        this.opWaiters.delete(e.id);
        break;
    }
  }

  private frame(f: JsFrame): VideoFrameData {
    const { handle, data, ...rest } = f;
    return {
      ...rest,
      ...(handle !== null && { frame: this.frames.get(handle) }),
      ...(data !== null && { data }),
    };
  }

  private listen(room: Room, session: number): void {
    const input = (i: Input) => this.input(i, session);
    const presence = (p: LkParticipant) => input({ type: 'presenceChanged', peer: p.identity, attributes: p.attributes });
    room
      .on(RoomEvent.DataReceived, (payload, participant, _kind, topic) => {
        if (topic && participant) input({ type: 'packet', topic, from: participant.identity, payload });
      })
      // The attributes may still be empty here; the attributes event that follows reclassifies the peer.
      .on(RoomEvent.ParticipantConnected, presence)
      // Includes this peer's own updates, which the core ignores.
      .on(RoomEvent.ParticipantAttributesChanged, (_changed, p) => presence(p))
      .on(RoomEvent.ParticipantDisconnected, (p) => {
        for (const [k, entry] of this.remoteData) {
          if (entry.track.publisherIdentity !== p.identity) continue;
          entry.reader?.abort();
          this.remoteData.delete(k);
        }
        // Its video receivers already stopped on `TrackUnsubscribed`.
        input({ type: 'peerLeft', peer: p.identity });
      })
      .on(RoomEvent.DataTrackPublished, (track) => {
        if (this.live && session === this.session) this.dataTrackPublished(track);
      })
      .on(RoomEvent.DataTrackUnpublished, (sid) => {
        for (const [k, entry] of this.remoteData) {
          if (entry.track.info.sid !== sid) continue;
          entry.reader?.abort();
          this.remoteData.delete(k);
          input({ type: 'trackUnpublished', peer: entry.track.publisherIdentity, track: entry.track.info.name });
        }
      })
      .on(RoomEvent.TrackSubscribed, (track, pub, p) => this.subscribed(track, pub, p.identity))
      .on(RoomEvent.TrackUnsubscribed, (_track, pub, p) => {
        const k = key(p.identity, pub.trackName);
        this.receivers.get(k)?.stop();
        this.receivers.delete(k);
      })
      .on(RoomEvent.Reconnected, () => {
        // What arrived before the outage is stale: getters read nothing until fresh data arrives.
        this.latest = new Latest();
        input({ type: 'linkRestored' });
        // The core forgets who is in the room, and the SDK reports only what changed during the outage.
        room.remoteParticipants.forEach(presence);
      });
  }

  /** Every video track is received; the core keeps the robot's cameras. */
  private subscribed(track: RemoteTrack, pub: RemoteTrackPublication, peer: string): void {
    const name = pub.trackName;
    const k = key(peer, name);
    if (this.role === 'robot' || track.kind !== 'video' || this.receivers.has(k)) return;
    const session = this.session;
    const receiver = new VideoReceiver(track as RemoteVideoTrack, (frame, timestampUs) => {
      const handle = this.frames.add(k, frame);
      const { displayWidth: width, displayHeight: height } = frame;
      this.input({ type: 'videoFrame', peer, track: name, handle, width, height, timestampUs }, session);
    });
    this.receivers.set(k, receiver);
  }

  /** Robot side: relays `set_active_operator` to the core and waits for its answer. */
  private relayRpc: RpcHandler = (data) => {
    if (!this.live) return Promise.reject(new RpcError(wire().rpcNotConnected, 'robot not connected'));
    const id = this.nextRpc++;
    const reply = new Promise<RpcResult>((resolve) => this.rpcWaiters.set(id, resolve));
    const method = wire().setActiveOperatorRpc;
    this.input({ type: 'rpcRequest', id, method, from: data.callerIdentity, payload: data.payload });
    return reply.then(unwrap);
  };
}

function unwrap({ ok, error }: RpcResult): string {
  if (error) throw new RpcError(error.code, error.message, error.data ?? undefined);
  return ok ?? '';
}

// TODO: `define_schema`, as in the Rust SDK, once livekit-client has it.
function schemaStoreError(name: string): Error {
  return new Error(`storing the schema '${name}' in the room is not supported by livekit-client yet`);
}

function publish(lp: LocalParticipant, o: Extract<Output, { type: 'sendPacket' }>): Promise<void> {
  return lp.publishData(o.payload, { topic: o.topic, reliable: o.reliable, destinationIdentities: o.to ? [o.to] : undefined });
}

// The SDK can miss the server's reply although the attributes landed: they themselves say.
async function setAttributes(lp: LocalParticipant, attributes: Record<string, string>): Promise<void> {
  try {
    await lp.setAttributes(attributes);
  } catch (e) {
    if (!Object.entries(attributes).every(([k, v]) => lp.attributes[k] === v)) throw e;
  }
}

function defaultFrameMetadataWorker(): Worker {
  return new Worker(new URL('livekit-client/frame-metadata-worker', import.meta.url), { type: 'module' });
}

/** The robot: publishes its state, and executes the active operator's actions. */
export class Robot extends Portal {
  /** `schema` is the robot's schema as YAML (`role: robot`): it defines everything on the wire. */
  constructor(schema: string, options: PortalOptions = {}) {
    super('robot', { schema }, options);
  }

  /** Splits `values` into the state groups they belong to, or sends one `group`. */
  sendState(values: Values, opts: { group?: string; timestampUs?: number } = {}): void {
    const core = this.connected();
    this.execute(core.sendState({ values, ...opts, nowUs: this.rawNowUs() }) as Output[]);
  }

  /** The newest action of each group from the active operator. A group older than its `max_age` is left out: stop. */
  getAction(): Record<string, Action> {
    return (this.core?.getAction(this.rawNowUs()) as Record<string, Action> | undefined) ?? {};
  }

  /** Fires only for the active operator's actions. */
  onAction(cb: (a: Action) => void): void {
    this.cb.action = cb;
  }
}

/** What an operator and an observer share: the robot and its streams, as seen from the room. */
export class Remote extends Portal {
  /** `undefined` until the robot is in the room and its schema has arrived. */
  getRobotParticipant(): RobotParticipant | undefined {
    return this.robotState.kind === 'ready' ? this.robotState.robot : undefined;
  }

  /** Fires when the robot's schema arrives or changes, and when the robot leaves (`null`). */
  onRobotChanged(cb: (robot: RobotParticipant | null) => void): void {
    this.cb.robotChanged = cb;
  }

  /**
   * Waits for the robot, its schema, and the first sync with its clock.
   * Rejects if the schema cannot be used, or on timeout.
   */
  async findRobotParticipant(timeoutMs = DEFAULT_TIMEOUT_MS): Promise<RobotParticipant> {
    const deadline = performance.now() + timeoutMs;
    const state = await this.waitFor(
      () => (this.robotState.kind === 'unknown' ? undefined : this.robotState),
      timeoutMs,
      () => new Error('no robot in the room yet, or its schema has not arrived'),
    );
    if (state.kind === 'rejected') throw new Error(`the robot's schema cannot be used: ${state.reason}`);
    await this.waitTimeSynced(Math.max(0, deadline - performance.now()));
    return state.robot;
  }

  /** The robot's views, with this peer's own added or replacing them. */
  getViews(): View[] {
    return (this.core?.getViews() as View[] | undefined) ?? [];
  }

  /** Replaces a view of the same name. Throws before the robot is found, or if the view does not fit its schema. */
  addView(view: View): void {
    this.execute(this.connected().addView(view) as Output[]);
  }

  /** A robot view the removed one replaced comes back. */
  removeView(name: string): void {
    this.execute(this.connected().removeView(name) as Output[]);
  }

  /** `view` defaults to the first one. */
  getObservation(view?: string): Observation | undefined {
    const name = view ?? this.getViews()[0]?.name;
    return name === undefined ? undefined : this.latest.observations.get(name);
  }

  /** Without `view`, fires on every view. */
  onObservation(cb: (o: Observation) => void, view?: string): void {
    if (view === undefined) this.cb.observation = cb;
    else this.cb.views.set(view, cb);
  }

  /** Fires when a view skips a tick because a stream set to `drop` was stale. */
  onObservationDropped(cb: (d: ObservationDrop) => void): void {
    this.cb.observationDropped = cb;
  }

  /** Receive every state group, not only the groups a view reads. */
  setRawState(rawState: boolean): void {
    this.execute(this.connected().setRawState(rawState) as Output[]);
  }

  getState(group: string): State | undefined {
    return this.latest.states.get(group);
  }
  onState(cb: (s: State) => void): void {
    this.cb.state = cb;
  }
  /** With `actionSubscription` set: the newest action per group. */
  getAction(group: string): Action | undefined {
    return this.latest.actions.get(group);
  }
  getActions(): Record<string, Action> {
    return Object.fromEntries(this.latest.actions);
  }
  onAction(cb: (a: Action) => void): void {
    this.cb.action = cb;
  }
  getVideoFrame(track: string): VideoFrameData | undefined {
    return this.latest.video.get(track);
  }
  onVideoFrame(track: string, cb: (f: VideoFrameData) => void): void {
    this.cb.video.set(track, cb);
  }

  /** The subscribed WebRTC track, to show it in a `<video>` with `attach()`. */
  videoTrack(name: string): RemoteVideoTrack | undefined {
    const robot = this.robotIdentity;
    const p = robot === undefined ? undefined : this.livekitRoom?.remoteParticipants.get(robot);
    return p?.getTrackPublicationByName(name)?.videoTrack as RemoteVideoTrack | undefined;
  }
}

/** Drives the robot: sends actions, and reads what the robot sends. */
export class Operator extends Remote {
  constructor(schemas: Schemas = {}, options: PortalOptions = {}) {
    super('operator', schemas, options);
  }

  /**
   * Splits `values` into the action groups they belong to, or sends one
   * `group`. Pass the observation's `timestampUs` as `inReplyToTsUs` to give
   * the robot end-to-end policy latency.
   */
  sendAction(values: Values, opts: { group?: string; timestampUs?: number; inReplyToTsUs?: number } = {}): void {
    const core = this.connected();
    this.execute(core.sendAction({ values, ...opts, nowUs: this.rawNowUs() }) as Output[]);
  }
}

/** Sees everything in the room but never sends state or actions. */
export class Observer extends Remote {
  constructor(schemas: Schemas = {}, options: PortalOptions = {}) {
    super('observer', schemas, options);
  }
}
