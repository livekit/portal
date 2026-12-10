# Contributing

Thanks for your interest in contributing!

## Before writing code

If you'd like to contribute code, it's recommended to first discuss your idea on the
[LiveKit Developer Community](https://community.livekit.io/c/robotics). This helps keep changes aligned with the LiveKit roadmap and avoids duplicated or unnecessary work.

## Before you open a pull request

Please make sure your change passes all of the following:

```sh
cargo fmt --all -- --check                              # formatting
cargo clippy --workspace --all-targets -- -D warnings   # lints
cargo test --workspace                                  # Rust tests

bash scripts/build_ffi_python.sh debug                  # Python: the native library
(cd python && uv sync --group dev && uv run pytest packages/livekit-portal/tests)

(cd js && pnpm install && pnpm build && pnpm typecheck && pnpm test)   # JS
```

Live tests need a local `livekit-server --dev` with participant data blobs
enabled (see the [quickstart](docs/01-quickstart.md#prerequisites)):

- Rust: install the [`lk` CLI](https://github.com/livekit/livekit-cli) and set
  `PORTAL_LIVE_URL=ws://localhost:7880`.
- Python: set `LIVEKIT_URL=ws://localhost:7880`.
- JS: `pnpm exec playwright install chromium`, then `pnpm test:browser`.

On macOS, tests that link the LiveKit SDK need
`RUSTFLAGS="-C link-arg=-ObjC"`.

The rules for code and tests are in [AGENTS.md](AGENTS.md).

## Pull requests

- Open PRs against the `main` branch
- Describe *what* the change does and *why*
- Link any related issues (e.g. `Closes #123`)
- Keep commits focused, and keep PRs limited to a single, logical change. 
- For larger changes, consider using [stacked PRs](https://docs.github.com/en/pull-requests/how-tos/stacked-pull-requests).

## Reporting bugs

The issue tracker is for bugs or suspected bugs only. Bug reports must use the "Bug Report" template; issues that don't will be closed automatically.

## License

By contributing, you agree that your contributions will be licensed under the same terms as this project (see the `LICENSE` file)
