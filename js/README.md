# @livekit/portal (browser)

LiveKit Portal for web pages. Teleoperate a robot, watch a session, or run a
policy from a browser, in the same room as Python and Rust peers.

It is the same Portal: `livekit-portal-core` compiled to WebAssembly
([`wasm/`](wasm)) makes every decision (sync, clock, control handoff, wire
format), and a thin TypeScript driver ([`src/portal.ts`](src/portal.ts))
connects it to [`livekit-client`](https://github.com/livekit/client-sdk-js).

## Install

Not on npm yet. Build it from this repo and add it to your app:

```bash
# Rust with the wasm target, and the wasm-bindgen CLI matching js/wasm/Cargo.toml
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.126 --locked

cd portal/js
pnpm install
pnpm build                      # wasm + TypeScript into dist/

cd your-app
pnpm add /path/to/portal/js livekit-client   # or npm install / yarn add
```

`livekit-client` (2.24.1 or newer) is a peer dependency. The package is ESM and
loads its `.wasm` and the frame-metadata worker with `new URL(..., import.meta.url)`,
which Vite, webpack 5, Rollup and esbuild-based bundlers resolve on their own.

Tokens must allow `canUpdateOwnMetadata` (Portal announces each peer's role in
its attributes). Mint them on your server, never in the page.

## Use

```ts
import { Operator } from '@livekit/portal';

const op = new Operator({ meta: { policy: 'act' } }); // meta is optional, for other peers to read

op.onObservation((obs) => {
  // obs.groups.arm.values, obs.frames.cam1.frame (a VideoFrame)
  op.sendAction(policy(obs), { inReplyToTsUs: obs.timestampUs });
});

await op.connect(url, token); // token from your server
await op.findRobotParticipant(); // the robot, its schema, and clock sync
await op.setActiveOperator(op.identity!);
```

The API mirrors Python's v0.4 API, in camelCase. `new Robot(schemaYaml, options)`
takes the robot's schema; `new Operator(options)` and `new Observer(options)`
take no schema: an optional `meta` is stored as theirs, with the RPCs they
register. Then `send*`, `on*` callbacks and `get*` latest values,
views (`getViews`, `addView`, `removeView`), `setActiveOperator`,
`sendKeypoint`, RPCs (`registerRpc` before `connect`, `participant.call`,
`getRpcToolSchemas`, `performRpc`), the other operators and observers
(`getParticipants`, `findParticipant`, `onParticipantsChanged`), `getTimeUs`
and `getMetrics()`. See [JS in the API reference](../docs/reference/api.md#js).

**Frames.** WebRTC tracks deliver browser `VideoFrame`s. Portal closes each
one a few frames later; `clone()` it to keep it.

**Limits.** `livekit-client` cannot yet store or read Portal schemas in the
room, nor tag a data track with its schema. Until it can, every browser peer
fails to connect: each one stores its schema in the room. A browser robot can't publish
video yet. With an E2EE key, pass `connect(url, token, { e2eeWorker })` with
`livekit-client/e2ee-worker`. Video is read from the decoder with
`MediaStreamTrackProcessor` (Chromium), or from a hidden `<video>` elsewhere,
which adds about 20 ms.

## Develop

```bash
pnpm build      # wasm + TypeScript into dist/
pnpm typecheck
pnpm test       # the wasm binding, in Node
pnpm exec playwright install chromium
pnpm test:browser   # real peers in Chromium against `livekit-server --dev`
```
