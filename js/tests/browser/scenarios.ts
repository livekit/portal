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

// Scenarios run in one page by run.mjs: every peer is a real Portal over a
// real LiveKit server. Each scenario throws on failure.
import {
  type ConnectOptions,
  Observer,
  Operator,
  type Options,
  type Portal,
  PortalError,
  Robot,
  RpcError,
} from '@livekit/portal';

/** Every browser peer fails to connect until livekit-client can store schemas (README.md). */
const NO_CONNECT = 'a browser peer cannot connect until livekit-client stores Portal schemas';
/** Skipped, with the reason, instead of run. */
const skip = (reason: string, run: () => Promise<void>) => Object.assign(run, { skip: reason });

declare global {
  interface Window {
    scenarios: Record<string, (url: string) => Promise<void>>;
    skipped: Record<string, string>;
    mintToken(identity: string, room: string, grants?: object): Promise<string>;
  }
}

const SCHEMA = `
version: 2
state:
  - group: arm
    rate: 30
    fields: [{ name: j1, dtype: f32 }, { name: gripper, dtype: bool }, { name: mode, dtype: i8 }]
action:
  - group: arm
    rate: 30
    fields: [{ name: j1, dtype: f32 }, { name: gripper, dtype: bool }]
telemetry:
  - { name: battery_v, dtype: f32 }
views:
  - { name: policy, rate: 30, include: [arm] }
`;

let url = '';
const peers: Portal[] = [];
let roomSeq = 0;
const newRoom = () => `portal-test-${Date.now()}-${roomSeq++}`;

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(`assertion failed: ${msg}`);
}

async function until(pred: () => boolean, msg: string, ms = 8000): Promise<void> {
  const deadline = performance.now() + ms;
  while (!pred()) {
    if (performance.now() > deadline) throw new Error(`timed out: ${msg}`);
    await sleep(20);
  }
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function rejects(p: Promise<unknown>, pattern: RegExp, msg: string): Promise<unknown> {
  try {
    await p;
  } catch (e) {
    assert(pattern.test(String((e as Error)?.message ?? e)), `${msg}: got "${(e as Error)?.message ?? e}"`);
    return e;
  }
  throw new Error(`expected rejection: ${msg}`);
}

function throws(f: () => unknown, pattern: RegExp, msg: string): void {
  try {
    f();
  } catch (e) {
    assert(pattern.test(String((e as Error)?.message ?? e)), `${msg}: got "${(e as Error)?.message ?? e}"`);
    return;
  }
  throw new Error(`expected throw: ${msg}`);
}

async function connect<P extends Portal>(p: P, identity: string, room: string, opts?: ConnectOptions): Promise<P> {
  peers.push(p);
  await p.connect(url, await window.mintToken(identity, room), opts);
  return p;
}

/** Connected, with the robot found and its clock synced. */
async function remote<P extends Operator | Observer>(p: P, identity: string, room: string, opts?: ConnectOptions): Promise<P> {
  await connect(p, identity, room, opts);
  await p.findRobotParticipant();
  return p;
}

const robot = (room: string, schema = SCHEMA, options?: Omit<Options, 'meta'>) => connect(new Robot(schema, options), 'robot', room);
const operator = (room: string, identity: string, options?: Options) => remote(new Operator(options), identity, room);
const observer = (room: string, identity = 'observer') =>
  remote(new Observer({ actionSubscription: 'active' }), identity, room);

/** Robot loop at 30 fps. */
function drive(r: Robot): () => void {
  let i = 0;
  const timer = setInterval(() => {
    r.sendState({ j1: i / 10, gripper: i % 2 === 0, mode: i % 3 }, { timestampUs: r.getTimeUs() });
    i++;
  }, 1000 / 30);
  return () => clearInterval(timer);
}

async function cleanup(): Promise<void> {
  await Promise.all(peers.splice(0).map((p) => p.disconnect()));
}

const scenarios: Record<string, (() => Promise<void>) & { skip?: string }> = {
  'observations reach the operator and actions reach the robot': skip(NO_CONNECT, async () => {
    const room = newRoom();
    const r = await robot(room);
    const op = await operator(room, 'op');
    const stop = drive(r);
    let observations = 0;
    op.onObservation((obs) => {
      observations++;
      const arm = obs.groups.arm!.values;
      assert(typeof arm.gripper === 'boolean' && Number.isInteger(arm.mode), 'typed state');
      op.sendAction({ j1: arm.j1!, gripper: arm.gripper }, { inReplyToTsUs: obs.timestampUs });
    });
    await op.setActiveOperator('op');
    await until(() => observations > 30 && r.getAction('arm')?.sender === 'op', 'observations and actions');
    stop();
    const action = r.getAction('arm')!;
    assert(action.active && typeof action.values.gripper === 'boolean', 'action from the active operator');
    const m = r.getMetrics()!;
    assert(m.policy.e2eUsP95 !== null && m.transport.actionsReceived > 0, 'robot metrics');
    assert(op.getObservation() !== undefined, 'latest values');
    assert(Math.abs(op.getTimeUs() - r.getTimeUs()) < 50_000, 'operator clock on the robot timeline');
  }),

  'control hands off between operators, an observer and the robot': skip(NO_CONNECT, async () => {
    const room = newRoom();
    const r = await robot(room);
    const changes: (string | null)[] = [];
    r.onActiveOperatorChanged((who) => changes.push(who));
    const a = await operator(room, 'op-a');
    const b = await operator(room, 'op-b');
    const obs = await observer(room);
    const roles = () => r.getParticipants().map((p) => `${p.identity}:${p.role}`).join(',');
    await until(() => roles() === 'observer:observer,op-a:operator,op-b:operator', 'participants');
    assert(r.getActiveOperator() === undefined, 'no one in control at start');

    const send = () => {
      a.sendAction({ j1: 1, gripper: true });
      b.sendAction({ j1: 2, gripper: false });
    };
    await a.setActiveOperator('op-a');
    assert(r.getActiveOperator() === 'op-a', 'robot pointer');
    await until(() => (send(), r.getAction('arm')?.sender === 'op-a'), 'op-a actions executed');
    await until(() => b.getActiveOperator() === 'op-a', 'other operators see the pointer');

    await obs.setActiveOperator('op-b');
    await until(() => (send(), r.getAction('arm')?.sender === 'op-b'), 'observer hands control to op-b');
    assert(r.getAction('arm')!.active, 'executed action is active');

    await r.setActiveOperator(null);
    assert(r.getActiveOperator() === undefined, 'robot clears the pointer');
    assert(changes.join(',') === 'op-a,op-b,', `pointer changes: ${changes.join(',')}`);

    let listed: string[] = [];
    r.onParticipantsChanged((list) => (listed = list.map((p) => p.identity)));
    await b.disconnect();
    await until(() => listed.join(',') === 'observer,op-a' && roles() === 'observer:observer,op-a:operator', 'operator left');
  }),

  'observer receives state, active actions, telemetry and keypoints': skip(NO_CONNECT, async () => {
    const room = newRoom();
    const r = await robot(room);
    const op = await operator(room, 'op');
    const obs = await observer(room);
    const actions: string[] = [];
    const keypoints: string[] = [];
    const telemetry: string[] = [];
    obs.onAction((a) => actions.push(`${a.sender}:${a.active}`));
    obs.onKeypoint((k) => keypoints.push(`${k.sender}:${k.type}`));
    obs.onTelemetry((t) => telemetry.push(t.sender));
    let states = 0;
    obs.onState(() => states++);
    const stop = drive(r);
    await op.setActiveOperator('op');
    await until(() => (op.sendAction({ j1: 1, gripper: true }), actions.includes('op:true')), 'active actions');
    await until(() => states > 10, 'states');

    r.sendTelemetry({ battery_v: 12.5 });
    op.sendTelemetry({ battery_v: 3.7 });
    await until(() => telemetry.includes('robot') && telemetry.includes('op'), 'telemetry from every role');
    assert(obs.getTelemetry('robot')?.values.battery_v === 12.5, 'latest telemetry per sender');

    const own: string[] = [];
    op.onKeypoint((k) => own.push(k.type));
    const recorders = await op.sendKeypoint('recording', { task: 'pick' }, { timestampUs: op.getTimeUs() });
    assert(recorders.length === 1 && recorders[0] === 'observer', `keypoint recorders: ${recorders}`);
    await until(() => keypoints.includes('op:recording') && own.includes('recording'), 'keypoint everywhere');
    stop();
  }),

  "participants: an operator's meta and RPCs reach every peer": skip(NO_CONNECT, async () => {
    const room = newRoom();
    const r = await robot(room);
    const op = new Operator({ meta: { task: 'pick' } });
    await op.registerRpc({ name: 'ping', description: 'Ping.', params: { type: 'object' }, handler: async () => '"pong"' });
    await remote(op, 'op', room);
    const obs = await observer(room);
    for (const peer of [r, obs]) {
      const found = await peer.findParticipant('op');
      assert(found.role === 'operator' && found.getSchema().meta.task === 'pick', 'meta reaches the peer');
      assert(found.getRawSchema() === op.getRawSchema(), 'the stored schema');
      assert(found.getRpcToolSchemas()[0]?.name === 'ping' && (await found.call('ping')) === 'pong', 'its RPCs');
    }
    const plain = await op.findParticipant('observer');
    assert(JSON.stringify(plain.getSchema()) === '{"version":2,"meta":{},"rpcs":[]}', 'an empty schema');
    await rejects(r.findParticipant('nobody', 500), /no operator or observer 'nobody'/, 'find times out');
  }),

  'rpc: declared methods, application errors and unknown methods': skip(NO_CONNECT, async () => {
    const room = newRoom();
    const r = new Robot(SCHEMA);
    const params = { type: 'object', properties: { text: { type: 'string' } } };
    await r.registerRpc({
      name: 'echo',
      description: 'Echo the text.',
      params,
      handler: async (d) => JSON.stringify(`${d.callerIdentity}:${JSON.parse(d.payload).text}`),
    });
    await r.registerRpc({
      name: 'fail',
      description: 'Always fails.',
      params,
      handler: async () => {
        throw new RpcError(2001, 'nope', 'details');
      },
    });
    await connect(r, 'robot', room);
    const op = new Operator();
    await op.registerRpc({ name: 'ping', description: 'Ping.', params: { type: 'object' }, handler: async () => '"pong"' });
    await remote(op, 'op', room);
    assert((await op.performRpc('echo', '{"text":"hi"}')) === '"op:hi"', 'default destination is the robot');
    assert((await op.getRobotParticipant()!.call('echo', { text: 'hi' })) === 'op:hi', 'call parses the reply');
    const e = (await rejects(op.performRpc('fail'), /nope/, 'application error')) as PortalError;
    assert(e instanceof PortalError && e.kind === 'Rpc', `a PortalError of kind Rpc: ${e}`);
    assert(e.code === 2001 && e.data === 'details', `error code and data: ${e.code} ${e.data}`);
    await rejects(op.performRpc('missing'), /./, 'unknown method');
    // Robot to operator, after a handoff names the counterpart.
    await op.setActiveOperator('op');
    assert((await r.performRpc('ping')) === '"pong"', 'robot reaches the active operator');
  }),

  'a portal reconnects after disconnect and stays usable': skip(NO_CONNECT, async () => {
    const room = newRoom();
    const r = await robot(room);
    const stop = drive(r);
    const op = new Operator();
    let observations = 0;
    op.onObservation(() => observations++);
    for (let round = 0; round < 3; round++) {
      await remote(op, 'op', room);
      const before = observations;
      await until(() => observations > before + 10, `observations in round ${round}`);
      await op.setActiveOperator('op');
      await until(() => r.getActiveOperator() === 'op', `handoff in round ${round}`);
      await op.disconnect();
      assert(op.getObservation() === undefined, 'latest values cleared on disconnect');
    }
    stop();
  }),

  'an operator takes a robot with another schema after a restart': skip(NO_CONNECT, async () => {
    const room = newRoom();
    const r1 = await robot(room);
    const op = await operator(room, 'op');
    const robots: (string | null)[] = [];
    op.onRobotChanged((robot) => robots.push(robot?.identity ?? null));
    await r1.disconnect();
    await robot(room, 'version: 2\nstate:\n  - { name: x, dtype: u8 }\n');
    const found = await op.findRobotParticipant();
    const fields = (found.getSchema().state as { fields: { name: string }[] }[])[0]!.fields.map((f) => f.name);
    assert(fields.join(',') === 'x', `the new robot's fields: ${fields}`);
    assert(robots.join(',') === ',robot', `robot changes: ${robots.join(',')}`);
  }),

  'operators recover after the robot restarts': skip(NO_CONNECT, async () => {
    const room = newRoom();
    const r1 = await robot(room);
    let stop = drive(r1);
    const op = await operator(room, 'op');
    let observations = 0;
    op.onObservation(() => observations++);
    await until(() => observations > 10, 'observations from the first robot');
    stop();
    await r1.disconnect();
    const r2 = await robot(room);
    stop = drive(r2);
    const before = observations;
    await until(() => observations > before + 10, `observations from the restarted robot`);
    await op.setActiveOperator('op');
    await until(() => r2.getActiveOperator() === 'op', 'handoff on the new robot');
    stop();
  }),

  'a network blip reconnects and the loop carries on': skip(NO_CONNECT, async () => {
    const room = newRoom();
    const r = await robot(room);
    const stop = drive(r);
    const op = await operator(room, 'op');
    await op.setActiveOperator('op');
    let observations = 0;
    op.onObservation((obs) => {
      observations++;
      op.sendAction({ j1: obs.groups.arm!.values.j1!, gripper: true }, { inReplyToTsUs: obs.timestampUs });
    });
    await until(() => observations > 10, 'observations before the blip');
    for (const scenario of ['signal-reconnect', 'resume-reconnect', 'full-reconnect'] as const) {
      await op.livekitRoom!.simulateScenario(scenario);
      const before = observations;
      await until(() => observations > before + 20, `observations after ${scenario}`, 15_000);
    }
    await r.livekitRoom!.simulateScenario('full-reconnect');
    const before = r.getMetrics()!.transport.actionsReceived;
    await until(() => r.getMetrics()!.transport.actionsReceived > before + 20 && r.getActiveOperator() === 'op', 'robot keeps executing after its own reconnect', 15_000);
    stop();
  }),

  async 'connect fails loudly on bad setups'() {
    const room = newRoom();
    const bad = new Robot('version: 2\nrole: robot\n');
    await rejects(bad.connect(url, await window.mintToken('bad', room)), /unknown field `role`/, '`role:` in a schema');
    const webrtc = new Robot(`${SCHEMA}videos:\n  - { name: cam, codec: h264, rate: 30 }\n`);
    await rejects(webrtc.connect(url, await window.mintToken('robot', room)), /video tracks/, 'browser robot with h264');
    const keyed = new Robot(SCHEMA, { e2eeKey: 'k' });
    await rejects(keyed.connect(url, await window.mintToken('robot', room)), /e2eeWorker/, 'E2EE key without a worker');

    const idle = new Operator();
    throws(() => idle.sendAction({ j1: 0, gripper: true }), /not connected/, 'send before connect');
    await rejects(idle.setActiveOperator('x'), /not connected/, 'handoff before connect');
    const early = await rejects(idle.findRobotParticipant(), /not connected/, 'find before connect');
    assert(early instanceof PortalError && early.kind === 'NotConnected', `a NotConnected PortalError: ${early}`);

    // Today every connect ends here; the peer is torn down and can try again.
    const r = new Robot(SCHEMA);
    const token = await window.mintToken('robot', room);
    const first = r.connect(url, token);
    await rejects(r.connect(url, token), /already connected/, 'a second connect while the first runs');
    await rejects(first, /not supported by livekit-client/, 'storing the schema');
    await rejects(r.connect(url, token), /not supported by livekit-client/, 'connect again after a failure');
    assert(r.livekitRoom === undefined, 'no room left behind');
  },

  'e2ee: a shared key connects, a wrong key never syncs': skip(NO_CONNECT, async () => {
    const worker = () => new Worker(new URL('livekit-client/e2ee-worker', import.meta.url), { type: 'module' });
    const room = newRoom();
    const key = { e2eeKey: 'shared-secret' };
    const r = await connect(new Robot(SCHEMA, key), 'robot', room, { e2eeWorker: worker() });
    const stop = drive(r);
    const op = await remote(new Operator(key), 'op', room, { e2eeWorker: worker() });
    let observations = 0;
    op.onObservation(() => observations++);
    await until(() => observations > 10, 'encrypted observations');
    const wrong = await connect(new Operator({ e2eeKey: 'wrong' }), 'intruder', room, { e2eeWorker: worker() });
    await rejects(wrong.findRobotParticipant(2000), /no clock sync|no robot/, 'wrong key');
    stop();
  }),

  'many operators and a long run keep matching': skip(NO_CONNECT, async () => {
    const room = newRoom();
    const r = await robot(room);
    const stop = drive(r);
    const ops = await Promise.all([1, 2, 3, 4].map((i) => operator(room, `op-${i}`)));
    const counts = ops.map(() => 0);
    ops.forEach((op, i) => op.onObservation(() => counts[i]!++));
    await sleep(10_000);
    stop();
    for (const [i, op] of ops.entries()) {
      const m = op.getMetrics()!;
      assert(counts[i]! > 250, `op-${i + 1} observations: ${counts[i]}`);
      assert(m.sync.observationsDropped < 10, `op-${i + 1} dropped ${m.sync.observationsDropped} observations`);
    }
  }),
};

const runnable = Object.entries(scenarios).filter(([, run]) => !run.skip);
window.skipped = Object.fromEntries(Object.entries(scenarios).flatMap(([name, run]) => (run.skip ? [[name, run.skip]] : [])));
window.scenarios = Object.fromEntries(
  runnable.map(([name, run]) => [
    name,
    async (u: string) => {
      url = u;
      try {
        await run();
      } finally {
        await cleanup();
      }
    },
  ]),
);
