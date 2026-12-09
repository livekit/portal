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

// The wasm binding's JS shapes. Portal's logic is tested in Rust; these only
// check what crosses the boundary, with two cores wired back to back the way
// a LiveKit room would wire them.
import { readFileSync } from 'node:fs';
import { beforeAll, describe, expect, it } from 'vitest';

import { Core, initSync, wireNames } from './generated/livekit_portal_wasm';

const ROBOT_SCHEMA = `
version: 2
state:
  - group: arm
    rate: 30
    fields: [{ name: j1, dtype: f32 }, { name: gripper, dtype: bool }]
action:
  - group: arm
    rate: 30
    fields: [{ name: j1, dtype: f32 }]
telemetry:
  - { name: volts, dtype: f32 }
views:
  - { name: policy, rate: 10, include: [arm] }
`;
const T0 = 1_700_000_000_000_000;

type Out = { type: string; [k: string]: any };

beforeAll(() => {
  initSync({ module: readFileSync(new URL('./generated/livekit_portal_wasm_bg.wasm', import.meta.url)) });
});

const events = (out: Out[]) => out.filter((o) => o.type === 'event').map((o) => o.event);
const ofType = (out: Out[], type: string) => out.filter((o) => o.type === type);

/** A robot and an operator in one room, with the robot's schema delivered. */
function pair() {
  const robot = new Core({ role: 'robot', schema: ROBOT_SCHEMA });
  const op = new Core({ role: 'operator' });
  const robotOut = robot.connect({ localIdentity: 'robot', localAttributes: {}, peers: [], nowUs: T0 }) as Out[];
  robot.step({ type: 'presenceChanged', peer: 'op', attributes: op.connectAttributes() }, T0);
  let out = op.connect({
    localIdentity: 'op',
    localAttributes: {},
    peers: [{ identity: 'robot', attributes: robot.connectAttributes() }],
    nowUs: T0,
  }) as Out[];
  const [fetch] = ofType(out, 'fetchSchema');
  const [define] = ofType(robotOut, 'defineSchema');
  out = op.step({ type: 'schema', id: fetch!.id, peer: 'robot', name: fetch!.name, yaml: define!.yaml }, T0) as Out[];
  return { robot, op, robotOut, define: define!, fetch: fetch!, out };
}

describe('wasm core', () => {
  it('rejects a bad schema or role with the core message', () => {
    expect(() => new Core({ role: 'robot' })).toThrow(/needs its schema/);
    expect(() => new Core({ role: 'pilot' })).toThrow(/unknown role/);
    expect(() => new Core({ role: 'robot', schema: 'version: 2\nrole: robot\n' })).toThrow('unknown field `role`');
  });

  it("stores an operator's or observer's meta as its schema, an empty one without", () => {
    const op = new Core({ role: 'operator', options: { meta: { task: 'pick', arms: 2 } } });
    expect(op.ownSchema()).toEqual({
      yaml: '# Written by Portal\nversion: 2\nmeta: {"task":"pick","arms":2}\n',
      schema: { version: 2, meta: { task: 'pick', arms: 2 }, rpcs: [] },
    });
    const observer = new Core({ role: 'observer' });
    expect(observer.ownSchema()).toEqual({ yaml: '# Written by Portal\nversion: 2\nmeta: {}\n', schema: { version: 2, meta: {}, rpcs: [] } });
    const [define] = ofType(observer.connect({ localIdentity: 'obs', localAttributes: {}, peers: [], nowUs: T0 }) as Out[], 'defineSchema');
    expect(define).toMatchObject({ yaml: '# Written by Portal\nversion: 2\nmeta: {}\n', name: expect.stringMatching(/^portal\//) });
    expect(observer.connectAttributes()).toMatchObject({ 'lk.portal.schema': define!.name });
  });

  it('lists an operator or observer, with its schema, once the schema arrives', () => {
    const { robot } = pair();
    const op2 = new Core({ role: 'operator', options: { meta: { task: 'pick' } } });
    const [define] = ofType(op2.connect({ localIdentity: 'op2', localAttributes: {}, peers: [], nowUs: T0 }) as Out[], 'defineSchema');
    let out = robot.step({ type: 'presenceChanged', peer: 'op2', attributes: op2.connectAttributes() }, T0) as Out[];
    expect(events(out).filter((e) => e.kind === 'participantsChanged')).toEqual([]);
    const [fetch] = ofType(out, 'fetchSchema');
    expect(fetch).toMatchObject({ peer: 'op2', name: define!.name });
    out = robot.step({ type: 'schema', id: fetch!.id, peer: 'op2', name: fetch!.name, yaml: define!.yaml }, T0) as Out[];
    const op2Info = {
      identity: 'op2',
      role: 'operator',
      yaml: define!.yaml,
      schema: { version: 2, meta: { task: 'pick' }, rpcs: [] },
      rpcTools: [],
    };
    expect(events(out)).toContainEqual({ kind: 'participantsChanged', participants: [op2Info] });
    expect(robot.participants()).toEqual([op2Info]);

    // One with no schema announced is listed at once, with an empty one.
    const { 'lk.portal.schema': _, ...bare } = new Core({ role: 'observer' }).connectAttributes() as Record<string, string>;
    out = robot.step({ type: 'presenceChanged', peer: 'bare', attributes: bare }, T0) as Out[];
    const bareInfo = { identity: 'bare', role: 'observer', yaml: '', schema: { version: 2, meta: {}, rpcs: [] }, rpcTools: [] };
    expect(events(out)).toContainEqual({ kind: 'participantsChanged', participants: [bareInfo, op2Info] });

    out = robot.step({ type: 'peerLeft', peer: 'op2' }, T0) as Out[];
    expect(events(out)).toContainEqual({ kind: 'participantsChanged', participants: [bareInfo] });
    expect(events(robot.disconnect() as Out[])).toContainEqual({ kind: 'participantsChanged', participants: [] });
  });

  it('stores the schema and opens a data track per state group', () => {
    const { robotOut, define, fetch } = pair();
    expect(define.name).toMatch(/^portal\//);
    expect(fetch).toMatchObject({ peer: 'robot', name: define.name, id: expect.any(Number) });
    expect(ofType(robotOut, 'openTrack')).toContainEqual({ type: 'openTrack', track: 'portal.state.arm', schema: define.name });
  });

  it('hands the robot to the operator once its schema arrives', () => {
    const { op, out, define } = pair();
    const robot = events(out).find((e) => e.kind === 'robotChanged')?.robot;
    expect(robot).toMatchObject({ identity: 'robot', yaml: define.yaml, schema: { state: [{ name: 'arm', stall_behavior: 'drop' }] } });
    expect(define.yaml).toBe(ROBOT_SCHEMA);
    expect(robot.schema).not.toHaveProperty('role');
    expect(robot).not.toHaveProperty('schemaName');
    expect(op.getViews()).toEqual([{ name: 'policy', rate: 10, include: ['arm'], tick: null }]);
  });

  it('subscribes to a tagged track and decodes its frames', () => {
    const { robot, op, define } = pair();
    const out = op.step({ type: 'trackPublished', peer: 'robot', track: 'portal.state.arm', schema: define.name }, T0) as Out[];
    expect(out).toContainEqual({ type: 'subscribe', peer: 'robot', track: 'portal.state.arm' });

    const [push] = robot.sendState({ values: { j1: 0.5, gripper: true }, timestampUs: T0, nowUs: T0 }) as Out[];
    expect(push).toMatchObject({ type: 'pushFrame', track: 'portal.state.arm', timestampUs: T0 });
    expect(push!.payload).toBeInstanceOf(Uint8Array);
    const frame = { type: 'frame', peer: 'robot', track: push!.track, timestampUs: push!.timestampUs, payload: push!.payload };
    expect(events(op.step(frame, T0 + 1000) as Out[])).toContainEqual({
      kind: 'state',
      group: 'arm',
      values: { j1: 0.5, gripper: true },
      timestampUs: T0,
    });
  });

  it('carries clock packets and keypoints by LiveKit topic', () => {
    const { robot, op } = pair();
    const deliver = (out: Out[], from: string, to: Core, nowUs: number) =>
      ofType(out, 'sendPacket').flatMap((o) => to.step({ type: 'packet', topic: o.topic, from, payload: o.payload }, nowUs) as Out[]);
    let out = op.step({ type: 'wake' }, T0) as Out[];
    const seen: Out[] = [];
    for (let now = T0; !op.isTimeSynced() && now < T0 + 10_000_000; ) {
      const wake = ofType(out, 'scheduleWake')[0]?.atUs ?? now + 100_000;
      const pongs = deliver(out, 'op', robot, now + 1000);
      seen.push(...deliver(pongs, 'robot', op, now + 2000));
      now = Math.max(wake, now + 2000);
      out = op.step({ type: 'wake' }, now) as Out[];
      seen.push(...out);
    }
    expect(events(seen)).toContainEqual({ kind: 'timeSynced' });

    const mark = robot.sendKeypoint({ type: 'recording', payload: { task: 'pick' }, timestampUs: T0, nowUs: T0 }) as Out[];
    expect(ofType(mark, 'sendPacket')[0]).toMatchObject({ topic: 'portal_keypoint', reliable: true, to: null });
    expect(events(deliver(mark, 'robot', op, T0))).toContainEqual({
      kind: 'keypoint',
      type: 'recording',
      payload: { task: 'pick' },
      timestampUs: T0,
      sender: 'robot',
    });
  });

  it('sets the robot pointer as a LiveKit attribute and answers with the op id', () => {
    const { robot } = pair();
    const { id, outputs } = robot.setActiveOperator({ identity: 'op', nowUs: T0 }) as { id: number; outputs: Out[] };
    const [set] = ofType(outputs, 'setAttributes');
    expect(set).toEqual({ type: 'setAttributes', id: expect.any(Number), attributes: { 'lk.portal.active_operator': 'op' } });
    const done = robot.step({ type: 'presenceSet', id: set!.id, error: null }, T0) as Out[];
    expect(events(done)).toContainEqual({ kind: 'rpcResult', id, result: { ok: '', error: null } });
    expect(robot.activeOperator()).toBe('op');
    expect(wireNames()).toMatchObject({ setActiveOperatorRpc: 'portal.set_active_operator' });
  });

  it('routes an operator rpc to the robot', () => {
    const { op } = pair();
    const { id, outputs } = op.performRpc({ method: 'ping', payload: '{}', nowUs: T0 }) as { id: number; outputs: Out[] };
    expect(outputs).toContainEqual({ type: 'rpc', id, to: 'robot', method: 'ping', payload: '{}', timeoutMs: null });
    const answer = op.step({ type: 'rpcResponse', id, result: { ok: 'pong', error: null } }, T0) as Out[];
    expect(events(answer)).toContainEqual({ kind: 'rpcResult', id, result: { ok: 'pong', error: null } });
  });

  it('hands over the RPCs a peer declared as tool schemas', () => {
    const robot = new Core({ role: 'robot', schema: ROBOT_SCHEMA });
    robot.declareRpc({ name: 'home', description: 'Go home.', params: { type: 'object' }, timeoutMs: 1500 });
    const [define] = ofType(robot.connect({ localIdentity: 'robot', localAttributes: {}, peers: [], nowUs: T0 }) as Out[], 'defineSchema');
    const op = new Core({ role: 'operator' });
    const out = op.connect({ localIdentity: 'op', localAttributes: {}, peers: [{ identity: 'robot', attributes: robot.connectAttributes() }], nowUs: T0 }) as Out[];
    const [fetch] = ofType(out, 'fetchSchema');
    const got = op.step({ type: 'schema', id: fetch!.id, peer: 'robot', name: fetch!.name, yaml: define!.yaml }, T0) as Out[];
    const found = events(got).find((e) => e.kind === 'robotChanged')?.robot;
    expect(found.rpcTools).toEqual([{ name: 'home', description: 'Go home.', parameters: { type: 'object' } }]);
    expect(found.schema.rpcs).toEqual([{ name: 'home', description: 'Go home.', params: { type: 'object' }, timeout: 1.5 }]);
    // A call without a timeout waits the one the robot declared.
    const { outputs } = op.performRpc({ method: 'home', payload: '{}', nowUs: T0 }) as { outputs: Out[] };
    expect(ofType(outputs, 'rpc')[0]).toMatchObject({ to: 'robot', method: 'home', timeoutMs: 1500 });
  });

  it('reports metrics as plain numbers', () => {
    const { robot } = pair();
    expect(robot.metrics()).toMatchObject({ transport: { statesSent: 0 }, timeSync: { source: 'portal' } });
  });
});
