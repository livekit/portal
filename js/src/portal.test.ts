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

// The driver's own logic: its cores stepped by hand, or driven by a fake
// LiveKit room. The rules the core decides are tested in Rust.
import { readFileSync } from 'node:fs';
import { DisconnectReason } from 'livekit-client';
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';

import { PortalError } from './errors';
import { FrameStore, VideoReceiver } from './frames';
import { Core, initSync } from './generated/livekit_portal_wasm';
import { Observer, Operator, type Participant, type Portal, Robot, RobotParticipant } from './portal';
import type { Observation, RpcMethod } from './types';

/** A LiveKit room in memory: it connects at once, and `setAttributes` waits on `FakeRoom.gate` if set. */
const fake = vi.hoisted(() => {
  type Handler = (...args: unknown[]) => void;
  class FakeRoom {
    static rooms: FakeRoom[] = [];
    static gate?: Promise<void>;
    readonly name = 'room';
    readonly remoteParticipants = new Map<string, unknown>();
    private readonly handlers = new Map<string, Handler[]>();
    announcing = false;
    readonly localParticipant = {
      identity: 'me',
      attributes: {} as Record<string, string>,
      setAttributes: async (attributes: Record<string, string>) => {
        this.announcing = true;
        await FakeRoom.gate;
        Object.assign(this.localParticipant.attributes, attributes);
      },
      publishDataTrack: async ({ name }: { name: string }) => ({ name, tryPush: async () => {}, unpublish: async () => {} }),
      publishData: async () => {},
    };
    constructor() {
      FakeRoom.rooms.push(this);
    }
    on(event: string, handler: Handler): this {
      this.handlers.set(event, [...(this.handlers.get(event) ?? []), handler]);
      return this;
    }
    emit(event: string, ...args: unknown[]): void {
      this.handlers.get(event)?.forEach((h) => h(...args));
    }
    async connect(): Promise<void> {}
    async disconnect(): Promise<void> {}
    registerRpcMethod(): void {}
  }
  return { FakeRoom };
});
vi.mock('livekit-client', async (original) => ({ ...(await original<object>()), Room: fake.FakeRoom }));

const SCHEMA = 'version: 2\n# the arm\nstate:\n  - { name: j1, dtype: f32 }';
const PARAMS = { type: 'object', properties: { x: { type: 'number' } }, required: ['x'] };

beforeAll(() => {
  initSync({ module: readFileSync(new URL('./generated/livekit_portal_wasm_bg.wasm', import.meta.url)) });
});

afterEach(() => {
  fake.FakeRoom.rooms.length = 0;
  fake.FakeRoom.gate = undefined;
  vi.restoreAllMocks();
});

const rpc = (name: string, more: Partial<RpcMethod> = {}): RpcMethod => ({
  name,
  description: `Run ${name}.`,
  params: PARAMS,
  handler: async () => '"done"',
  ...more,
});

describe('registerRpc', () => {
  it("writes an operator's meta and RPCs into the schema it stores", async () => {
    const op = new Operator({ meta: { task: 'pick' } });
    await op.registerRpc(rpc('run_task'));
    expect(op.getRawSchema()).toMatch(/^# Written by Portal\nversion: 2\nmeta: \{"task":"pick"\}\nrpcs:\n {2}- \{"name":"run_task"/);
    expect(op.getSchema()).toEqual({ version: 2, meta: { task: 'pick' }, rpcs: op.getRpcs() });
  });

  it('reads RPCs back with their timeout in ms, hidden ones only in getRpcs', async () => {
    const robot = new Robot(SCHEMA);
    await robot.registerRpc(rpc('stop', { timeoutMs: 2500 }));
    await robot.registerRpc(rpc('reset', { hidden: true }));
    const stop = { name: 'stop', description: 'Run stop.', params: PARAMS, timeoutMs: 2500 };
    expect(robot.getRpcs()).toEqual([stop, { name: 'reset', description: 'Run reset.', params: PARAMS, timeoutMs: 10_000, hidden: true }]);
    expect(robot.getSchema()?.rpcs).toEqual([stop]);
  });

  it("rejects with a PortalError of the core's kind", async () => {
    const robot = new Robot(SCHEMA);
    const e = await robot.registerRpc(rpc('arm.move_to')).catch((e: unknown) => e);
    expect(e).toBeInstanceOf(PortalError);
    expect(e).toMatchObject({ kind: 'InvalidRpc', message: expect.stringContaining('RPC name `arm.move_to`') });
    expect(new Error('plain')).not.toBeInstanceOf(PortalError);
  });
});

describe('a participant', () => {
  const robotInfo = {
    identity: 'robot',
    yaml: SCHEMA,
    schema: { version: 2, meta: {}, rpcs: [] },
    rpcTools: [{ name: 'home', description: 'Go home.', parameters: PARAMS }],
  };

  it('calls an RPC with JSON arguments and parses the reply', async () => {
    const sent: unknown[] = [];
    const owner = {
      performRpc: async (method: string, payload?: string, opts?: unknown) => {
        sent.push([method, payload, opts]);
        return payload === '{}' ? '' : '{"at":[1,2]}';
      },
    };
    const robot = new RobotParticipant(robotInfo, owner);
    expect(await robot.call('home', { x: 1 })).toEqual({ at: [1, 2] });
    expect(await robot.call('stop')).toBeNull();
    expect(sent).toEqual([
      ['home', '{"x":1}', { destination: 'robot' }],
      ['stop', '{}', { destination: 'robot' }],
    ]);
  });

  it('lists its RPCs as tool schemas, named after a prefix', () => {
    const robot = new RobotParticipant(robotInfo, { performRpc: async () => '' });
    expect(robot.getRpcToolSchemas()).toEqual(robotInfo.rpcTools);
    expect(robot.getRpcToolSchemas('robot_')).toEqual([{ name: 'robot_home', description: 'Go home.', parameters: PARAMS }]);
    expect([robot.identity, robot.getRawSchema()]).toEqual(['robot', SCHEMA]);
  });
});

// A driver's core stepped by hand, the way its room would step it.
type Out = { type: string; [k: string]: any };
type Driven = { makeCore(): Core; execute(out: Out[]): void; live: boolean; frames: FrameStore };
const T0 = 1_700_000_000_000_000;
const driven = (p: Portal) => p as unknown as Driven;
const step = (p: Portal, input: object, nowUs = T0) => {
  const out = driven(p).makeCore().step(input, nowUs) as Out[];
  driven(p).execute(out);
  return out;
};

/** Connects `p`'s core as `identity`; returns the presence and schema it announces. */
function join(p: Portal, identity: string) {
  const core = driven(p).makeCore();
  const out = core.connect({ localIdentity: identity, localAttributes: {}, peers: [], nowUs: T0 }) as Out[];
  driven(p).execute(out);
  driven(p).live = true;
  const define = out.find((o) => o.type === 'defineSchema');
  return { identity, attributes: core.connectAttributes() as Record<string, string>, yaml: define?.yaml as string };
}

/** `peer` joins the room `p` is in; its schema is fetched and delivered. */
function arrive(p: Portal, peer: { identity: string; attributes: Record<string, string>; yaml: string }) {
  const out = step(p, { type: 'presenceChanged', peer: peer.identity, attributes: peer.attributes });
  const fetch = out.find((o) => o.type === 'fetchSchema');
  if (fetch) step(p, { type: 'schema', id: fetch.id, peer: peer.identity, name: fetch.name, yaml: peer.yaml });
}

describe('participants', () => {
  it('hands each one over with its role, schema and RPCs as tools', async () => {
    const robot = new Robot(SCHEMA);
    join(robot, 'robot');
    const op = new Operator({ meta: { task: 'pick' } });
    await op.registerRpc(rpc('run_task', { timeoutMs: 1500 }));
    const seen: Participant[][] = [];
    robot.onParticipantsChanged((list) => seen.push(list));
    arrive(robot, join(op, 'op'));
    const [found] = robot.getParticipants();
    expect([found!.identity, found!.role]).toEqual(['op', 'operator']);
    expect(found!.getSchema()).toEqual({ version: 2, meta: { task: 'pick' }, rpcs: op.getRpcs() });
    expect(found!.getSchema().rpcs[0]!.timeoutMs).toBe(1500);
    expect(found!.getRawSchema()).toBe(op.getRawSchema());
    expect(found!.getRpcToolSchemas('op_')).toEqual([{ name: 'op_run_task', description: 'Run run_task.', parameters: PARAMS }]);
    expect(seen.map((list) => list.map((p) => p.identity))).toEqual([['op']]);
  });

  it('has no schema of its own until its core exists', () => {
    const plain = new Observer();
    expect(plain.getSchema()).toBeUndefined(); // until the wasm loads
    driven(plain).makeCore();
    expect(plain.getSchema()).toEqual({ version: 2, meta: {}, rpcs: [] });
  });

  it('finds one once it arrives, and times out with NoParticipant on anyone else', async () => {
    const robot = new Robot(SCHEMA);
    join(robot, 'robot');
    const op = robot.findParticipant('op', 1000);
    arrive(robot, join(new Operator({ meta: { who: 'op' } }), 'op'));
    expect((await op).getSchema().meta).toEqual({ who: 'op' });
    await expect(robot.findParticipant('nobody', 10)).rejects.toMatchObject({ kind: 'NoParticipant' });
  });

  it("hands a camera frame over as the browser frame its handle names", () => {
    const op = new Operator();
    join(op, 'op');
    arrive(op, join(new Robot(`${SCHEMA}\nvideos:\n  - { name: cam, codec: h264, rate: 30 }\nviews:\n  - { name: cams, rate: 30, include: [cam] }`), 'r1'));
    const browserFrame = { close() {} } as VideoFrame;
    const handle = driven(op).frames.add('r1\u0000cam', browserFrame);
    const seen: Observation[] = [];
    op.onObservation((o) => seen.push(o));
    step(op, { type: 'videoFrame', peer: 'r1', track: 'cam', handle, width: 4, height: 2, timestampUs: T0 });
    const expected = { width: 4, height: 2, timestampUs: T0, source: 'live', frame: browserFrame };
    expect(op.getVideoFrame('cam')).toStrictEqual(expected);
    expect(seen.map((o) => o.frames.cam)).toStrictEqual([expected]);
  });

  it('hands the robot to onRobotChanged as a participant, and null when it leaves', () => {
    const op = new Operator();
    join(op, 'op');
    const robots: (string | null)[] = [];
    op.onRobotChanged((r) => robots.push(r?.identity ?? null));
    arrive(op, join(new Robot(SCHEMA), 'r1'));
    expect(op.getRobotParticipant()!.getRawSchema()).toBe(SCHEMA);
    step(op, { type: 'peerLeft', peer: 'r1' });
    expect(op.getRobotParticipant()).toBeUndefined();
    expect(robots).toEqual(['r1', null]);
  });
});

describe('frames', () => {
  type Frame = VideoFrame & { closed: boolean };
  const browserFrame = () => {
    const frame = { closed: false, close: () => void (frame.closed = true) };
    return frame as unknown as Frame;
  };

  it('stay open while the core holds them', () => {
    const op = new Operator();
    join(op, 'op');
    // The view waits for `arm`, so the core buffers every camera frame meanwhile.
    const schema = `version: 2\nstate:\n  - { group: arm, rate: 30, fields: [{ name: j1, dtype: f32 }] }\nvideos:\n  - { name: cam, codec: h264, rate: 30 }\nviews:\n  - { name: v, rate: 30, include: [arm, cam], tick: arm }`;
    arrive(op, join(new Robot(schema), 'r1'));
    const frames = Array.from({ length: 20 }, browserFrame);
    frames.forEach((frame, i) => {
      const handle = driven(op).frames.add('r1\u0000cam', frame);
      step(op, { type: 'videoFrame', peer: 'r1', track: 'cam', handle, width: 4, height: 2, timestampUs: T0 + i * 33_333 }, T0 + i * 33_333);
    });
    expect(frames.filter((f) => f.closed)).toEqual([]);
    void op.disconnect();
    driven(op).frames.clear();
    expect(frames.every((f) => f.closed)).toBe(true);
  });

  it('close once released and past the newest of their track, or all once the track ends', () => {
    const store = new FrameStore();
    const frames = Array.from({ length: 10 }, browserFrame);
    const ids = frames.map((f) => store.add('cam', f));
    expect(frames.some((f) => f.closed)).toBe(false);
    store.release(ids);
    expect(frames.map((f) => f.closed)).toEqual([true, true, false, false, false, false, false, false, false, false]);
    store.endTrack('cam');
    expect(frames.every((f) => f.closed)).toBe(true);
  });

  it('stop ends a read waiting for the next frame', async () => {
    let cancelled = false;
    vi.stubGlobal(
      'MediaStreamTrackProcessor',
      class {
        readable = new ReadableStream<VideoFrame>({ cancel: () => void (cancelled = true) });
      },
    );
    const receiver = new VideoReceiver({ mediaStreamTrack: {} } as never, () => {});
    receiver.stop();
    await vi.waitFor(() => expect(cancelled).toBe(true));
    vi.unstubAllGlobals();
  });
});

describe('connect', () => {
  const room = (i = 0) => fake.FakeRoom.rooms[i]!;
  const options = { frameMetadataWorker: {} as Worker };
  /** Connects as far as livekit-client allows today: storing the schema is faked. */
  const portal = <P extends Portal>(p: P) => {
    (p as unknown as { storeSchema(): Promise<void> }).storeSchema = async () => {};
    return p;
  };
  /** Holds `setAttributes` until the returned function is called. */
  const holdAnnouncement = () => {
    let release!: () => void;
    fake.FakeRoom.gate = new Promise((resolve) => (release = resolve));
    return release;
  };
  const announcing = () => vi.waitFor(() => expect(room()?.announcing).toBe(true));

  it('refuses a second connect while the first is on its way', async () => {
    const op = portal(new Operator());
    const first = op.connect('ws://x', 't', options);
    await expect(op.connect('ws://x', 't', options)).rejects.toMatchObject({ kind: 'AlreadyConnected' });
    await first;
    expect(fake.FakeRoom.rooms).toHaveLength(1);
  });

  it('ends with NotConnected if disconnected while announcing itself', async () => {
    const op = portal(new Operator());
    const announce = holdAnnouncement();
    const connecting = op.connect('ws://x', 't', options);
    await announcing();
    await op.disconnect();
    announce();
    await expect(connecting).rejects.toMatchObject({ kind: 'NotConnected' });
    expect(op.livekitRoom).toBeUndefined();
  });

  it('hands a data track published meanwhile to the core once', async () => {
    const spy = vi.spyOn(Core.prototype, 'step');
    const op = portal(new Operator());
    const announce = holdAnnouncement();
    const connecting = op.connect('ws://x', 't', options);
    await announcing();
    const track = { publisherIdentity: 'robot', info: { name: 'portal.state.arm', sid: 'DT1' } };
    room().remoteParticipants.set('robot', {
      identity: 'robot',
      attributes: {},
      dataTracks: new Map([['DT1', track]]),
      videoTrackPublications: new Map(),
    });
    room().emit('dataTrackPublished', track);
    announce();
    await connecting;
    const published = spy.mock.calls.filter(([input]) => (input as { type: string }).type === 'trackPublished');
    expect(published).toHaveLength(1);
  });

  it('tears down when the server ends the connection, ending waits, and can connect again', async () => {
    const op = portal(new Observer());
    const reasons: string[] = [];
    op.onDisconnected((reason) => reasons.push(reason));
    await expect(op.findRobotParticipant()).rejects.toMatchObject({ kind: 'NotConnected' });
    await op.connect('ws://x', 't', options);
    const waiting = op.findRobotParticipant();
    room().emit('disconnected', DisconnectReason.PARTICIPANT_REMOVED);
    expect(reasons).toEqual(['PARTICIPANT_REMOVED']);
    await expect(waiting).rejects.toMatchObject({ kind: 'NotConnected' });
    expect(op.livekitRoom).toBeUndefined();
    await op.connect('ws://x', 't', options);
    expect(op.livekitRoom).toBe(room(1));
  });

  it('hands the core everyone in the room when the link comes back', async () => {
    const spy = vi.spyOn(Core.prototype, 'step');
    const op = portal(new Operator());
    await op.connect('ws://x', 't', options);
    room().remoteParticipants.set('robot', { identity: 'robot', attributes: { a: '1' }, dataTracks: new Map(), videoTrackPublications: new Map() });
    room().emit('reconnected');
    const restored = spy.mock.calls.map(([input]) => input as { type: string }).filter((i) => i.type === 'linkRestored');
    expect(restored).toEqual([{ type: 'linkRestored', peers: [{ identity: 'robot', attributes: { a: '1' } }] }]);
  });
});
