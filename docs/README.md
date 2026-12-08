# LiveKit Portal documentation

Read the pages in order the first time. Each one assumes the ones before it.

## Start

- [Quickstart](01-quickstart.md). Run a robot and an operator on your machine,
  with no hardware, and see observations and actions flow.

## Understand

- [Concepts](02-concepts.md). Roles, the schema, groups and views, the control
  loop, who holds control, and RPC.

## Build

- [Control handoffs](03-control-handoffs.md). Move control between a policy and
  a human, or route it from a supervisor.
- [Recording](04-recording.md). Record a session, inspect the archive, and
  convert it into a training dataset.

## Run it well

- [Tuning](05-tuning.md). Choose rates, `max_age_ms`, `stall_behavior` and a
  view's `tick`.
- [Troubleshooting](06-troubleshooting.md). Symptoms, log lines and what to
  check.

## Reference

- [API](reference/api.md). Every class, method and callback, including
  [RPC](reference/api.md#rpc), the
  [code environment](reference/api.md#code-environment) and
  [metrics](reference/api.md#metrics).
- [Schema](reference/schema.md). Every key of the robot's yaml.
- [Synchronization](reference/synchronization.md). How a view builds an
  observation.
- [Wire protocol](reference/wire-protocol.md). For writing another client.
- [E2EE](reference/e2ee.md). What end-to-end encryption covers.
- [LeRobot](reference/lerobot.md). The LeRobot `Robot` and `Teleoperator`
  plugins.

## Upgrading

- [Migrating to v0.4](07-migrating-to-v0.4.md). What changed from v0.3 and how
  to move a project over.
