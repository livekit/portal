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
  DisconnectReason,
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

import { notConnected, PortalError } from './errors';
import { FrameStore, VideoReceiver } from './frames';
import type {
  Action,
  Keypoint,
  Observation,
  Options,
  ParticipantSchemaJson,
  PortalMetrics,
  Role,
  Rpc,
  RpcHandler,
  RpcMethod,
  RpcToolSchema,
  SchemaJson,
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
  /** Defaults to the timeout the destination declared for the method. */
  timeoutMs?: number;
}

// The wasm core's shapes (js/wasm/src/core.rs, js.rs).
/** `handle` names a browser `VideoFrame` in the `FrameStore`. */
type JsFrame = VideoFrameData & { handle?: number };
interface PeerInfo<S> {
  identity: string;
  yaml: string;
  schema: S;
  rpcTools: RpcToolSchema[];
}
type JsParticipant = PeerInfo<ParticipantSchemaJson> & { role: 'operator' | 'observer' };
interface RpcResult {
  ok: string | null;
  error: { code: number; message: string; data: string | null; kind?: string } | null;
}
type CoreEvent =
  | { kind: 'action'; data: Action }
  | { kind: 'state'; data: State }
  | { kind: 'telemetry'; data: Telemetry }
  | { kind: 'videoFrame'; data: { track: string; frame: JsFrame } }
  | { kind: 'observation'; data: Observation & { frames: Record<string, JsFrame> } }
  | { kind: 'keypoint'; data: Keypoint }
  | { kind: 'timeSynced' }
  | { kind: 'activeOperatorChanged'; data: string | null }
  | { kind: 'robotChanged'; data: PeerInfo<SchemaJson> | null }
  | { kind: 'participantsChanged'; data: JsParticipant[] }
  | { kind: 'rpcResult'; data: { id: number; result: RpcResult } };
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
interface Peer {
  identity: string;
  attributes: Record<string, string>;
}
type Input =
  | { type: 'presenceChanged'; peer: string; attributes: Record<string, string> }
  | { type: 'peerLeft'; peer: string }
  | { type: 'trackPublished'; peer: string; track: string; schema: string | null }
  | { type: 'trackUnpublished'; peer: string; track: string }
  | { type: 'frame'; peer: string; track: string; timestampUs: number | null; payload: Uint8Array }
  | { type: 'packet'; topic: string; from: string; payload: Uint8Array }
  | { type: 'schema'; id: number; peer: string; name: string; yaml: string | null; error: string | null }
  | { type: 'videoFrame'; peer: string; track: string; handle: number; width: number; height: number; timestampUs: number }
  | { type: 'rpcRequest'; id: number; from: string; payload: string }
  | { type: 'rpcResponse'; id: number; result: RpcResult }
  | { type: 'presenceSet'; id: number; error: string | null }
  | { type: 'linkRestored'; peers: Peer[] }
  | { type: 'wake' };
interface Call {
  id: number;
  outputs: Output[];
}
interface WireNames {
  setActiveOperatorRpc: string;
  rpcNotConnected: number;
}

const DEFAULT_TIMEOUT_MS = 10_000;

let wasmReady: Promise<unknown> | undefined;
let logLevel: string | undefined;
/** Set once the wasm loads. */
let wire: WireNames;
const loadWasm = () =>
  (wasmReady ??= init().then(() => {
    wire = wireNames() as WireNames;
    if (logLevel) setWasmLogLevel(logLevel);
  }));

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
  video = new Map<string, (f: VideoFrameData) => void>();
  keypoint?: (k: Keypoint) => void;
  participantsChanged?: (participants: Participant[]) => void;
  activeOperatorChanged?: (identity: string | null) => void;
  robotChanged?: (robot: RobotParticipant | null) => void;
  disconnected?: (reason: string) => void;
}

class Latest {
  actions = new Map<string, Action>();
  states = new Map<string, State>();
  observations = new Map<string, Observation>();
  telemetry = new Map<string, Telemetry>();
  video = new Map<string, VideoFrameData>();
}

interface RemoteData {
  track: RemoteDataTrack;
  reader?: AbortController;
}

const key = (peer: string, track: string) => `${peer}\u0000${track}`;

/** What a participant calls its RPCs through. */
interface Caller {
  performRpc(method: string, payload?: string, opts?: RpcOptions): Promise<string>;
}

/** A peer whose declared RPCs can be called, or handed to an LLM as tools. */
abstract class Callee<S> {
  readonly identity: string;
  constructor(
    protected readonly info: PeerInfo<S>,
    private readonly owner: Caller,
  ) {
    this.identity = info.identity;
  }

  getSchema(): S {
    return this.info.schema;
  }

  /** The schema as stored, comments included, with its RPCs. */
  getRawSchema(): string {
    return this.info.yaml;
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
export class RobotParticipant extends Callee<SchemaJson> {}

/** An operator or observer, as any other peer sees it. Its schema is empty if it could not be read. */
export class Participant extends Callee<ParticipantSchemaJson> {
  readonly role: 'operator' | 'observer';
  constructor(info: JsParticipant, owner: Caller) {
    super(info, owner);
    this.role = info.role;
  }
}

/** One LiveKit Portal peer. Use `Robot`, `Operator` or `Observer`. */
export class Portal<S extends SchemaJson | ParticipantSchemaJson = SchemaJson | ParticipantSchemaJson> {
  protected core?: Core;
  private room?: Room;
  /** Set while `connect` runs, before there is a room. */
  private connecting = false;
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
  /** Calls this peer made, waiting on the `rpcResult` event; `undefined` once disconnected. */
  private readonly opWaiters = new Map<number, (r?: RpcResult) => void>();
  private readonly changeListeners = new Set<() => void>();
  private nextRpc = 0;
  protected readonly cb = new Callbacks();
  protected latest = new Latest();
  protected robot?: RobotParticipant;

  protected constructor(
    readonly role: Role,
    private readonly options: Options,
    private readonly schema?: string,
  ) {}

  /** The underlying LiveKit room while connected. */
  get livekitRoom(): Room | undefined {
    return this.room;
  }

  /** The token needs `canUpdateOwnMetadata`: a peer announces its role as participant attributes. */
  async connect(url: string, token: string, options: ConnectOptions = {}): Promise<void> {
    if (this.room || this.connecting) throw new PortalError('AlreadyConnected', 'already connected');
    this.connecting = true;
    const session = ++this.session;
    try {
      await this.open({ url, token, options, session });
    } catch (e) {
      // A `disconnect` meanwhile has torn down already.
      if (session === this.session) await this.disconnect();
      throw e;
    } finally {
      this.connecting = false;
    }
  }

  private async open({ url, token, options, session }: { url: string; token: string; options: ConnectOptions; session: number }): Promise<void> {
    const current = () => {
      if (session !== this.session) throw notConnected();
    };
    await loadWasm();
    current();
    const core = this.makeCore();
    const own = core.ownSchema() as { schema: { videos?: unknown[] } };
    if (this.role === 'robot' && own.schema.videos?.length) {
      throw new PortalError('Room', 'a browser robot cannot publish video tracks yet');
    }
    const encryption = await this.encryption(options);
    current();
    const room = new Room({
      adaptiveStream: false,
      dynacast: false,
      ...options.roomOptions,
      frameMetadata: { worker: options.frameMetadataWorker ?? defaultFrameMetadataWorker() },
      encryption,
    });
    this.room = room;
    this.listen(room, session);
    await room.connect(url, token);
    current();
    if (this.options.e2eeKey) {
      await room.setE2EEEnabled(true);
      current();
    }
    if (this.role === 'robot') room.registerRpcMethod(wire.setActiveOperatorRpc, this.relayRpc);
    for (const [method, handler] of this.rpcHandlers) room.registerRpcMethod(method, handler);
    const lp = room.localParticipant;
    const out = core.connect({
      localIdentity: lp.identity,
      localAttributes: lp.attributes,
      peers: peersOf(room),
      nowUs: this.rawNowUs(),
    }) as Output[];
    this.live = true;
    this.execute(out.filter((o) => o.type !== 'defineSchema'));
    // What was published before the core connected. Later tracks come as events, each once.
    for (const p of room.remoteParticipants.values()) {
      p.dataTracks.forEach((track) => this.dataTrackPublished(track));
      p.videoTrackPublications.forEach((pub) => pub.track && this.subscribed(pub.track, pub, p.identity));
    }
    // The schema must be stored before this peer announces its name, so whoever reads the name can fetch it.
    for (const o of out) {
      if (o.type !== 'defineSchema') continue;
      await this.storeSchema(o);
      current();
    }
    await setAttributes(lp, core.connectAttributes()).catch((e: unknown) => {
      throw new PortalError('Room', `the role attribute was not set (the token may be missing canUpdateOwnMetadata): ${e}`);
    });
    current();
  }

  // TODO: `define_schema`, as in the Rust SDK, once livekit-client has it.
  private async storeSchema(o: Extract<Output, { type: 'defineSchema' }>): Promise<void> {
    throw schemaStoreError(o.name);
  }

  async disconnect(): Promise<void> {
    // Ends a `connect` still on its way.
    this.session++;
    const room = this.room;
    if (!room) return;
    this.teardown();
    await room.disconnect();
  }

  /**
   * Fires when the server or the network ends the connection, with LiveKit's
   * name for the reason, such as `PARTICIPANT_REMOVED`. The peer is then
   * disconnected, as after `disconnect`, and can connect again.
   */
  onDisconnected(cb: (reason: string) => void): void {
    this.cb.disconnected = cb;
  }

  private teardown(): void {
    this.room = undefined;
    this.live = false;
    // With no room, only the events and replies are carried out.
    this.execute(this.core!.disconnect() as Output[]);
    this.opWaiters.forEach((resolve) => resolve());
    this.opWaiters.clear();
    const notConnectedRpc: RpcResult = { ok: null, error: { code: wire.rpcNotConnected, message: 'not connected', data: null } };
    this.rpcWaiters.forEach((resolve) => resolve(notConnectedRpc));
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
    this.robot = undefined;
    // Waits end with `NotConnected`.
    this.changeListeners.forEach((check) => check());
  }

  // --- Send -----------------------------------------------------------------

  /** Lossy, and never part of an observation. Fields left out carry their last sent value. */
  sendTelemetry(values: Values, opts: { timestampUs?: number } = {}): void {
    const core = this.connected();
    this.execute(core.sendTelemetry({ values, ...opts, nowUs: this.rawNowUs() }) as Output[]);
  }

  /**
   * Send a keypoint to everyone, this peer's own `onKeypoint` included.
   * Returns the observers present: an empty list means nobody recorded it.
   */
  async sendKeypoint(type: string, payload: Record<string, unknown> = {}, opts: { timestampUs?: number } = {}): Promise<string[]> {
    const core = this.connected();
    const out = core.sendKeypoint({ type, payload, ...opts, nowUs: this.rawNowUs() }) as Output[];
    for (const o of out) {
      // Awaited here, not queued, so a failure reaches the caller.
      if (o.type === 'sendPacket') {
        await publish(this.room!.localParticipant, o).catch((e: unknown) => {
          throw new PortalError('Room', String(e));
        });
      } else this.execute([o]);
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
  /** The active operator is not cleared when it leaves: the same identity resumes control. */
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
  /**
   * This peer's own schema as the core parsed it, with the RPCs registered so
   * far. `undefined` until the wasm loads (the first `registerRpc` or `connect`).
   */
  getSchema(): S | undefined {
    return (this.core?.ownSchema() as { schema: S } | undefined)?.schema;
  }
  /** This peer's own schema as stored, with the RPCs registered so far. */
  getRawSchema(): string | undefined {
    return (this.core?.ownSchema() as { yaml: string } | undefined)?.yaml;
  }

  /**
   * Every operator and observer in the room, sorted by identity, each listed
   * once its schema has arrived. This peer and the robot are not in it.
   */
  getParticipants(): Participant[] {
    return this.participantsOf((this.core?.participants() as JsParticipant[] | undefined) ?? []);
  }
  /**
   * Waits for the operator or observer `identity` and its schema. Rejects with
   * `NoParticipant` on timeout, `NotConnected` if this peer is not or stops being connected.
   */
  findParticipant(identity: string, timeoutMs = DEFAULT_TIMEOUT_MS): Promise<Participant> {
    const found = () => this.getParticipants().find((p) => p.identity === identity);
    const timeout = () => new PortalError('NoParticipant', `no operator or observer '${identity}' in the room, or its schema has not arrived`);
    return this.waitFor(found, timeoutMs, timeout);
  }
  /** Fires with the whole list when a participant joins (once its schema arrived), leaves or changes its schema. */
  onParticipantsChanged(cb: (participants: Participant[]) => void): void {
    this.cb.participantsChanged = cb;
  }
  private participantsOf(found: JsParticipant[]): Participant[] {
    return found.map((info) => new Participant(info, this));
  }

  // --- RPC ------------------------------------------------------------------

  /**
   * Before the first `connect`: unless `hidden`, the RPC is added to the
   * schema this peer stores, so other peers and agents can call it. Rejects a bad name or
   * `params`, a name declared twice, or a call after `connect`.
   */
  async registerRpc(rpc: RpcMethod): Promise<void> {
    await loadWasm();
    const { handler, ...declared } = rpc;
    this.makeCore().declareRpc(declared);
    this.rpcHandlers.set(rpc.name, handler);
  }

  /** The RPCs this peer declared, hidden ones included. */
  getRpcs(): Rpc[] {
    return (this.core?.declaredRpcs() as Rpc[] | undefined) ?? [];
  }

  /**
   * With no destination the call goes to the robot for an operator or
   * observer, the active operator for the robot, else the only other Portal
   * peer. Without `timeoutMs` it waits the timeout the peer declared for
   * `method`. A failed call rejects with a `PortalError` of kind `Rpc`.
   */
  performRpc(method: string, payload = '', opts: RpcOptions = {}): Promise<string> {
    return this.call((core, nowUs) =>
      core.performRpc({ to: opts.destination, method, payload, timeoutMs: opts.timeoutMs, nowUs }),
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

  /** Since construction. */
  getMetrics(): PortalMetrics | undefined {
    return this.core?.metrics();
  }

  // --- Driver ---------------------------------------------------------------

  /** Once the wasm is loaded. */
  private makeCore(): Core {
    return (this.core ??= new Core({ role: this.role, schema: this.schema, options: this.options }));
  }

  protected connected(): Core {
    if (!this.core || !this.room) throw notConnected();
    return this.core;
  }

  /** Carries out a call the core answers with an `rpcResult` event. */
  protected async call(f: (core: Core, nowUs: number) => unknown): Promise<string> {
    const core = this.connected();
    const { id, outputs } = f(core, this.rawNowUs()) as Call;
    // The waiter is in place before the result can arrive.
    const result = new Promise<RpcResult | undefined>((resolve) => this.opWaiters.set(id, resolve));
    this.execute(outputs);
    const r = await result;
    if (!r) throw notConnected();
    const { ok, error } = r;
    if (!error) return ok ?? '';
    if (error.kind === 'NoRobot') throw new PortalError('NoRobot', 'no robot in the room yet, or its schema has not arrived');
    throw new PortalError('Rpc', error.message, { code: error.code, data: error.data });
  }

  /**
   * Resolves once `probe` returns a value, re-checked whenever the core reports
   * something. Rejects with `NotConnected` if this peer is not or stops being connected.
   */
  protected waitFor<T>(probe: () => T | undefined, timeoutMs: number, timeout: () => Error): Promise<T> {
    if (!this.live) return Promise.reject(notConnected());
    const now = probe();
    if (now !== undefined) return Promise.resolve(now);
    return new Promise((resolve, reject) => {
      const check = () => {
        if (!this.live) {
          done();
          reject(notConnected());
          return;
        }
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
    if (!options.e2eeWorker) throw new PortalError('Room', 'an E2EE key is set: pass ConnectOptions.e2eeWorker');
    const keyProvider = new ExternalE2EEKeyProvider();
    const bytes = typeof key === 'string' ? new TextEncoder().encode(key) : key.slice();
    await keyProvider.setKey(bytes.buffer);
    return { keyProvider, worker: options.e2eeWorker };
  }

  /** Raw local time: wall time advanced monotonically, or the host clock as is. */
  protected rawNowUs(): number {
    const ms = this.options.timeSyncSource === 'system' ? Date.now() : performance.timeOrigin + performance.now();
    return Math.floor(ms * 1000);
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
    // After the events: a callback reads a frame before it can close.
    const released = this.core?.releasedFrames();
    if (released?.length) this.frames.release(released);
    if (changed) this.changeListeners.forEach((check) => check());
  }

  private io(o: Exclude<Output, { type: 'event' | 'rpcReply' | 'scheduleWake' }>, room: Room, session: number): void {
    const lp = room.localParticipant;
    switch (o.type) {
      case 'defineSchema':
        void this.storeSchema(o).catch((e: unknown) => console.warn(`[livekit-portal] [schema] ${(e as Error).message}`));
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
      case 'action':
        latest.actions.set(e.data.group, e.data);
        cb.action?.(e.data);
        break;
      case 'state':
        latest.states.set(e.data.group, e.data);
        cb.state?.(e.data);
        break;
      case 'telemetry':
        latest.telemetry.set(e.data.sender, e.data);
        cb.telemetry?.(e.data);
        break;
      case 'videoFrame': {
        const { track } = e.data;
        const frame = this.frame(e.data.frame);
        latest.video.set(track, frame);
        cb.video.get(track)?.(frame);
        break;
      }
      case 'observation': {
        const o = e.data;
        for (const k in o.frames) o.frames[k] = this.frame(o.frames[k]!);
        latest.observations.set(o.view, o);
        cb.views.get(o.view)?.(o);
        cb.observation?.(o);
        break;
      }
      case 'keypoint':
        cb.keypoint?.(e.data);
        break;
      // Only wakes `findRobotParticipant`.
      case 'timeSynced':
        break;
      case 'participantsChanged':
        cb.participantsChanged?.(this.participantsOf(e.data));
        break;
      case 'activeOperatorChanged':
        cb.activeOperatorChanged?.(e.data);
        break;
      case 'robotChanged':
        this.latest = new Latest();
        this.robot = e.data ? new RobotParticipant(e.data, this) : undefined;
        cb.robotChanged?.(this.robot ?? null);
        break;
      case 'rpcResult':
        this.opWaiters.get(e.data.id)?.(e.data.result);
        this.opWaiters.delete(e.data.id);
        break;
    }
  }

  private frame({ handle, ...frame }: JsFrame): VideoFrameData {
    if (handle !== undefined) frame.frame = this.frames.get(handle);
    return frame;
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
        this.frames.endTrack(k);
      })
      .on(RoomEvent.Reconnected, () => {
        // What arrived before the outage is stale: getters read nothing until fresh data arrives.
        this.latest = new Latest();
        // The SDK reports only what changed during the outage: the core is handed the room as it is now.
        input({ type: 'linkRestored', peers: peersOf(room) });
      })
      // Torn down as `disconnect` would, so the peer can connect again.
      .on(RoomEvent.Disconnected, (reason) => {
        if (!this.live || session !== this.session) return;
        const name = DisconnectReason[reason ?? DisconnectReason.UNKNOWN_REASON];
        console.warn(`[livekit-portal] [disconnected] the connection to the room ended: ${name}`);
        this.session++;
        this.teardown();
        this.cb.disconnected?.(name);
      });
  }

  /** Every video track is received; the core keeps the robot's cameras. */
  private subscribed(track: RemoteTrack, pub: RemoteTrackPublication, peer: string): void {
    const name = pub.trackName;
    const k = key(peer, name);
    if (this.role === 'robot' || track.kind !== 'video' || this.receivers.has(k)) return;
    const session = this.session;
    const receiver = new VideoReceiver(track as RemoteVideoTrack, (frame, timestampUs) => {
      if (!this.live || session !== this.session) return frame.close();
      const handle = this.frames.add(k, frame);
      const { displayWidth: width, displayHeight: height } = frame;
      this.input({ type: 'videoFrame', peer, track: name, handle, width, height, timestampUs }, session);
    });
    this.receivers.set(k, receiver);
  }

  /** Robot side: relays `set_active_operator` to the core and waits for its answer. */
  private relayRpc: RpcHandler = (data) => {
    if (!this.live) return Promise.reject(new RpcError(wire.rpcNotConnected, 'robot not connected'));
    const id = this.nextRpc++;
    const reply = new Promise<RpcResult>((resolve) => this.rpcWaiters.set(id, resolve));
    this.input({ type: 'rpcRequest', id, from: data.callerIdentity, payload: data.payload });
    return reply.then(({ ok, error }) => {
      if (error) throw new RpcError(error.code, error.message, error.data ?? undefined);
      return ok ?? '';
    });
  };
}

function peersOf(room: Room): Peer[] {
  return [...room.remoteParticipants.values()].map((p) => ({ identity: p.identity, attributes: p.attributes }));
}

function schemaStoreError(name: string): Error {
  return new PortalError('Room', `storing the schema '${name}' in the room is not supported by livekit-client yet`);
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
export class Robot extends Portal<SchemaJson> {
  /** `schema` is the robot's schema as YAML: it defines everything on the wire. */
  constructor(schema: string, options: Omit<Options, 'meta'> = {}) {
    super('robot', options, schema);
  }

  /** Splits `values` into the state groups they belong to, or sends one `group`. */
  sendState(values: Values, opts: { group?: string; timestampUs?: number } = {}): void {
    const core = this.connected();
    this.execute(core.sendState({ values, ...opts, nowUs: this.rawNowUs() }) as Output[]);
  }

  /** The newest action of `group` from the active operator; `undefined` once older than its `max_age`: stop. */
  getAction(group: string): Action | undefined {
    return (this.core?.getAction(group, this.rawNowUs()) as Action | null | undefined) ?? undefined;
  }

  /** The newest action of each group from the active operator. A group older than its `max_age` is left out: stop. */
  getActions(): Record<string, Action> {
    return (this.core?.getActions(this.rawNowUs()) as Record<string, Action> | undefined) ?? {};
  }

  /** Fires only for the active operator's actions. */
  onAction(cb: (a: Action) => void): void {
    this.cb.action = cb;
  }
}

/** What an operator and an observer share: the robot and its streams, as seen from the room. */
export class Remote extends Portal<ParticipantSchemaJson> {
  /** `undefined` until the robot is in the room and its schema has arrived. */
  getRobotParticipant(): RobotParticipant | undefined {
    return this.robot;
  }

  /** Fires when the robot's schema arrives or changes, and when the robot leaves (`null`). */
  onRobotChanged(cb: (robot: RobotParticipant | null) => void): void {
    this.cb.robotChanged = cb;
  }

  /**
   * Waits for the robot, its schema, and the first sync with its clock. Rejects
   * with `NoRobot` or `TimeSyncTimeout` on timeout, `NotConnected` if this peer
   * is not or stops being connected.
   */
  async findRobotParticipant(timeoutMs = DEFAULT_TIMEOUT_MS): Promise<RobotParticipant> {
    const deadline = performance.now() + timeoutMs;
    const robot = await this.waitFor(
      () => this.robot,
      timeoutMs,
      () => new PortalError('NoRobot', 'no robot in the room yet, or its schema has not arrived'),
    );
    await this.waitFor(
      () => this.isTimeSynced() || undefined,
      Math.max(0, deadline - performance.now()),
      () =>
        new PortalError(
          'TimeSyncTimeout',
          `no clock sync with the robot within ${timeoutMs} ms; is it in the room, with the same E2EE key and Portal version?`,
        ),
    );
    return robot;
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
  getVideoFrame(video: string): VideoFrameData | undefined {
    return this.latest.video.get(video);
  }
  onVideoFrame(video: string, cb: (f: VideoFrameData) => void): void {
    this.cb.video.set(video, cb);
  }

  /** The subscribed WebRTC track, to show it in a `<video>` with `attach()`. */
  videoTrack(video: string): RemoteVideoTrack | undefined {
    const robot = this.robot?.identity;
    const p = robot === undefined ? undefined : this.livekitRoom?.remoteParticipants.get(robot);
    return p?.getTrackPublicationByName(video)?.videoTrack as RemoteVideoTrack | undefined;
  }
}

/** Drives the robot: sends actions, and reads what the robot sends. */
export class Operator extends Remote {
  constructor(options: Options = {}) {
    super('operator', options);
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
  constructor(options: Options = {}) {
    super('observer', options);
  }
}
