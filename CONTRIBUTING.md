# Contributing to DuetForge

The easiest first contribution is a small regression test. Pick an area below, run its tests and describe the behavior you want to change. You can also fix an example or improve an error message.

## Local setup

Install [stable Rust](https://rustup.rs/), Git and a C compiler. On Ubuntu, install `build-essential pkg-config libssl-dev`. Python 3.10+ and PyYAML are needed only for the optional runner's policy tests. The dev container includes Rust and Python.

```sh
git clone https://github.com/flaviomartil/duetforge.git
cd duetforge
cargo build --workspace --locked
cargo test --workspace --locked
```

The first build downloads dependencies. Tests use mock drivers and run without API keys or a live account. Keep the ignored browser smoke test disabled unless you have a dedicated test profile.

| Area | Start here | Focused test |
| --- | --- | --- |
| Browser discovery and CLI | `crates/duetforge-cli/src/setup.rs` | `cargo test -p duetforge-cli --test setup` |
| Duplicate requests | `crates/duetforge-ledger` | `cargo test -p duetforge-ledger` |
| MCP contracts | `crates/duetforge-mcp` | `cargo test -p duetforge-mcp --test parity` |
| Overnight jobs | [Offline example](examples/overnight/) | `python3 -m unittest discover -s integrations/overnight` |

Use a virtual environment for Python tests. Run `python3 -m venv .venv`, then `. .venv/bin/activate` and `python -m pip install 'PyYAML>=6,<7'`.

## Your first pull request

1. Browse [good first issues](https://github.com/flaviomartil/duetforge/labels/good%20first%20issue) or [ask a question](https://github.com/flaviomartil/duetforge/issues/new?template=question.yml). For larger changes, describe the intended behavior before starting.
2. Fork the repo and create a feature branch in your fork. Keep each change focused.
3. Add a small failing test, implement the change and run the focused tests. Run `cargo fmt --all --check` and the workspace tests before opening a PR.
4. Open a pull request against `main`. Link the issue, explain how to reproduce the result, and list any tests you skipped. Use synthetic fixtures. Review [SECURITY.md](SECURITY.md) before sharing logs.

## AI policy

AI tools are allowed. Be ready to explain your implementation.

You are responsible for every submitted line. Disclose significant AI assistance in the PR, verify generated code and dependencies, and describe what you tested yourself. Never send private sessions, browser profiles or owner keys to an assistant.

Follow the [code of conduct](CODE_OF_CONDUCT.md). Contributions are licensed under the [MIT license](LICENSE).
