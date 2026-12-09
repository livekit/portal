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
import { Operator, Portal, Robot, RobotParticipant } from './portal';
import type { RpcMethod } from './types';

const SCHEMA = 'version: 2\nrole: robot\n# the arm\nstate:\n  - { name: j1, dtype: f32 }';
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

  it('gives an operator with RPCs and no schema one made from its role', async () => {
    const op = new Operator();
    expect(op.getRawSchema()).toBeUndefined();
    await op.registerRpc(rpc('run_task'));
    expect(op.getRawSchema()).toMatch(/^version: 2\nrole: operator\n\n# Added by Portal from the operator's code\.\nrpcs:\n {2}- \{"name":"run_task"/);
    expect(op.getSchema()).toMatchObject({ role: 'operator', rpcs: [{ name: 'run_task', timeout: 10 }] });
  });

  it('refuses a bad name, a name declared twice, bad params and a bad timeout with the core message', async () => {
    const robot = new Robot(SCHEMA);
    for (const bad of ['', 'arm.move_to', 'move to', 'x'.repeat(65)]) {
      await expect(robot.registerRpc(rpc(bad))).rejects.toThrow(`RPC name \`${bad}\`: use letters, digits, \`_\` and \`-\`, at most 64`);
    }
    await robot.registerRpc(rpc('A-b_9'));
    await expect(robot.registerRpc(rpc('A-b_9'))).rejects.toThrow('RPC `A-b_9` is declared twice');
    await expect(robot.registerRpc(rpc('go', { params: [] as never }))).rejects.toThrow('JSON Schema object');
    await expect(robot.registerRpc(rpc('go', { timeoutMs: 0 }))).rejects.toThrow('`timeout` must be above 0');
    expect(robot.getRpcs().map((r) => r.name)).toEqual(['A-b_9']);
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
    schemaName: 'portal/x',
    yaml: SCHEMA,
    schema: { version: 2, role: 'robot' as const, meta: {} },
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
    expect([robot.identity, robot.schemaName, robot.getRawSchema()]).toEqual(['robot', 'portal/x', SCHEMA]);
  });
});
