# Browser teleoperator

The [`basic`](../../python/basic) teleoperator as a web page. It reads the
robot's schema from the room, takes control of the Python robot, shows its
camera and sends actions back. It cannot connect until `livekit-client` can
store Portal schemas (see [js/README.md](../../../js/README.md)).

```bash
(cd ../../../js && pnpm install && pnpm build)
pnpm install
pnpm dev
```

The example links `js/` and runs its built `dist/`: run `pnpm build` in `js/`
again after pulling or editing it, or the page runs the old build.

Start `robot.py` from `examples/python/basic`, mint a token for the same room
with `canUpdateOwnMetadata` (for example `lk token create --api-key … --api-secret …
--identity web-teleop --grant '{"roomJoin":true,"room":"portal-demo","canPublish":true,"canSubscribe":true,"canUpdateOwnMetadata":true}'`),
and open `http://localhost:5173/?url=<LIVEKIT_URL>&room=portal-demo&token=<token>`.
