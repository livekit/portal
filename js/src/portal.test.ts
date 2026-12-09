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

// RPCs declared in code, through the driver, with no room: the core declares
// and checks them and writes them into the stored schema.
import { readFileSync } from 'node:fs';
import { beforeAll, describe, expect, it } from 'vitest';

import { Core, initSync } from './generated/livekit_portal_wasm';
import { Observer, Operator, type Participant, Portal, Robot, RobotParticipant } from './portal';
import type { FrameStore } from './frames';
import type { Observation, RpcMethod } from './types';

const SCHEMA = 'version: 2\n# the arm\nstate:\n  - { name: j1, dtype: f32 }';
const PARAMS = { type: 'object', properties: { x: { type: 'number' } }, required: ['x'] };

beforeAll(() => {
  initSync({ module: readFileSync(new URL('./generated/livekit_portal_wasm_bg.wasm', import.meta.url)) });
});

const rpc = (name: string, more: Partial<RpcMethod> = {}): RpcMethod => ({
  name,
  description: `Run ${name}.`,
  params: PARAMS,
  handler: async () => '"done"',
  ...more,
});

describe('registerRpc', () => {
  it('adds the RPC to the stored schema', async () => {
    const robot = new Robot(SCHEMA);
    await robot.registerRpc(rpc('move_to'));
    await robot.registerRpc(rpc('stop', { timeoutMs: 2500 }));
    const entry = (name: string, timeout: number) =>
      `{"name":"${name}","description":"Run ${name}.","params":${JSON.stringify(PARAMS)},"timeout":${timeout}}`;
    expect(robot.getRawSchema()).toBe(
      `${SCHEMA}\n\n# Added by Portal from the robot's code.\nrpcs:\n  - ${entry('move_to', 10)}\n  - ${entry('stop', 2.5)}\n`,
    );
    expect(robot.getRpcs()).toEqual([
      { name: 'move_to', description: 'Run move_to.', params: PARAMS, timeout: 10 },
      { name: 'stop', description: 'Run stop.', params: PARAMS, timeout: 2.5 },
    ]);
    expect(robot.getSchema()?.rpcs).toEqual(robot.getRpcs());
  });

  it("writes an operator's meta and RPCs into the schema it stores", async () => {
    const op = new Operator({ meta: { task: 'pick' } });
    await op.registerRpc(rpc('run_task'));
    expect(op.getRawSchema()).toMatch(/^# Written by Portal\nversion: 2\nmeta: \{"task":"pick"\}\nrpcs:\n {2}- \{"name":"run_task"/);
    expect(op.getSchema()).toEqual({ version: 2, meta: { task: 'pick' }, rpcs: op.getRpcs() });
    expect(op.getRpcs()).toMatchObject([{ name: 'run_task', timeout: 10 }]);
  });

  it('passes `hidden` through', async () => {
    const robot = new Robot(SCHEMA);
    await robot.registerRpc(rpc('reset', { hidden: true }));
    expect(robot.getRpcs()).toMatchObject([{ name: 'reset', hidden: true }]);
  });

  it('refuses what the core refuses, with its message', async () => {
    const robot = new Robot(SCHEMA);
    await expect(robot.registerRpc(rpc('arm.move_to'))).rejects.toThrow('RPC name `arm.move_to`: use letters');
    await expect(robot.registerRpc(rpc('go', { timeoutMs: 0 }))).rejects.toThrow('`timeout` must be above 0');
    expect(robot.getRpcs()).toEqual([]);
  });

  it('is refused once the core has connected', async () => {
    const robot = new Robot(SCHEMA);
    await robot.registerRpc(rpc('home'));
    // What `connect` does to the core, without a room.
    (robot as unknown as { core: Core }).core.connect({ localIdentity: 'robot', localAttributes: {}, peers: [], nowUs: 1 });
    await expect(robot.registerRpc(rpc('late'))).rejects.toThrow('RPCs are declared before connect');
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
      performRpc: async (method: string, payload: string, opts: unknown) => {
        sent.push([method, payload, opts]);
        return payload === '{}' ? '' : '{"at":[1,2]}';
      },
    } as unknown as Portal;
    const robot = new RobotParticipant(robotInfo, owner);
    expect(await robot.call('home', { x: 1 })).toEqual({ at: [1, 2] });
    expect(await robot.call('stop')).toBeNull();
    expect(sent).toEqual([
      ['home', '{"x":1}', { destination: 'robot' }],
      ['stop', '{}', { destination: 'robot' }],
    ]);
  });

  it('lists its RPCs as tool schemas, named after a prefix', () => {
    const robot = new RobotParticipant(robotInfo, {} as Portal);
    expect(robot.getRpcToolSchemas()).toEqual(robotInfo.rpcTools);
    expect(robot.getRpcToolSchemas('robot_')).toEqual([{ name: 'robot_home', description: 'Go home.', parameters: PARAMS }]);
    expect([robot.identity, robot.getRawSchema()]).toEqual(['robot', SCHEMA]);
  });
});

// A driver's core stepped by hand, the way its room would step it.
type Out = { type: string; [k: string]: any };
type Driven = { makeCore(): Core; execute(out: Out[]): void };
const T0 = 1_700_000_000_000_000;
const driven = (p: Portal) => p as unknown as Driven;
const step = (p: Portal, input: object) => {
  const out = driven(p).makeCore().step(input, T0) as Out[];
  driven(p).execute(out);
  return out;
};

/** Connects `p`'s core as `identity`; returns the presence and schema it announces. */
function join(p: Portal, identity: string) {
  const core = driven(p).makeCore();
  const out = core.connect({ localIdentity: identity, localAttributes: {}, peers: [], nowUs: T0 }) as Out[];
  driven(p).execute(out);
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
  it("lists every operator and observer with its meta and RPCs, sorted, without the robot", async () => {
    const robot = new Robot(SCHEMA);
    await robot.registerRpc(rpc('home'));
    join(robot, 'robot');
    const op = new Operator({ meta: { task: 'pick', arm: { dof: 6 } } });
    await op.registerRpc(rpc('run_task'));
    const observer = new Observer();
    const opPeer = join(op, 'op');
    const obsPeer = join(observer, 'obs');

    expect(robot.getParticipants()).toEqual([]);
    arrive(robot, opPeer);
    arrive(robot, obsPeer);
    const [obs, found] = robot.getParticipants();
    expect([obs!.identity, obs!.role, found!.identity, found!.role]).toEqual(['obs', 'observer', 'op', 'operator']);
    expect(found!.getSchema()).toEqual({ version: 2, meta: { task: 'pick', arm: { dof: 6 } }, rpcs: op.getRpcs() });
    expect(found!.getRawSchema()).toBe(op.getRawSchema());
    expect(found!.getRawSchema()).toMatch(/^# Written by Portal\nversion: 2\nmeta: \{"task":"pick","arm":\{"dof":6\}\}\nrpcs:\n/);
    expect(found!.getSchema()).not.toHaveProperty('role');
    expect(found!.getRpcToolSchemas('op_')).toEqual([{ name: 'op_run_task', description: 'Run run_task.', parameters: PARAMS }]);

    // An operator sees the observer, never the robot nor itself.
    arrive(op, obsPeer);
    expect(op.getParticipants().map((p) => p.identity)).toEqual(['obs']);
  });

  it('has no schema of its own until its core exists', () => {
    const plain = new Observer();
    expect(plain.getSchema()).toBeUndefined(); // until the wasm loads
    driven(plain).makeCore();
    expect(plain.getSchema()).toEqual({ version: 2, meta: {}, rpcs: [] });
  });

  it('finds an operator and an observer once their schema arrives, and times out on anyone else', async () => {
    const robot = new Robot(SCHEMA);
    join(robot, 'robot');
    const opPeer = join(new Operator({ meta: { who: 'op' } }), 'op');
    const obsPeer = join(new Observer({ meta: { who: 'obs' } }), 'obs');

    const op = robot.findParticipant('op', 1000);
    const obs = robot.findParticipant('obs', 1000);
    const fetch = step(robot, { type: 'presenceChanged', peer: 'op', attributes: opPeer.attributes }).find((o) => o.type === 'fetchSchema')!;
    arrive(robot, obsPeer);
    expect((await obs).getSchema().meta).toEqual({ who: 'obs' });
    // `op` is in the room, and found only once its schema arrives.
    expect(robot.getParticipants().map((p) => p.identity)).toEqual(['obs']);
    step(robot, { type: 'schema', id: fetch.id, peer: 'op', name: fetch.name, yaml: opPeer.yaml });
    const found = await op;
    expect([found.identity, found.role, found.getSchema().meta]).toEqual(['op', 'operator', { who: 'op' }]);
    expect((await robot.findParticipant('op')).identity).toBe('op');

    await expect(robot.findParticipant('nobody', 50)).rejects.toThrow("no operator or observer 'nobody' in the room, or its schema has not arrived");
  });

  it('hands each participants list to onParticipantsChanged as participants', () => {
    const robot = new Robot(SCHEMA);
    join(robot, 'robot');
    const seen: string[][] = [];
    robot.onParticipantsChanged((list: Participant[]) => seen.push(list.map((p) => `${p.identity}:${p.role}:${JSON.stringify(p.getSchema().meta)}`)));
    arrive(robot, join(new Operator({ meta: { v: 1 } }), 'op'));
    step(robot, { type: 'peerLeft', peer: 'op' });
    expect(seen).toEqual([['op:operator:{"v":1}'], []]);
  });

  it("hands a camera frame over as the browser frame its handle names", () => {
    const op = new Operator();
    join(op, 'op');
    arrive(op, join(new Robot(`${SCHEMA}\nvideos:\n  - { name: cam, codec: h264, rate: 30 }\nviews:\n  - { name: cams, rate: 30, include: [cam] }`), 'r1'));
    const browserFrame = {} as VideoFrame;
    const handle = (op as unknown as { frames: FrameStore }).frames.add('r1\u0000cam', browserFrame);
    const seen: Observation[] = [];
    op.onObservation((o) => seen.push(o));
    step(op, { type: 'videoFrame', peer: 'r1', track: 'cam', handle, width: 4, height: 2, timestampUs: T0 });
    const expected = { width: 4, height: 2, timestampUs: T0, source: 'live', frame: browserFrame };
    expect(op.getVideoFrame('cam')).toStrictEqual(expected);
    expect(seen.map((o) => o.frames.cam)).toStrictEqual([expected]);
  });

  it('hands the robot to onRobotChanged as a participant, and undefined when it leaves', () => {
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
