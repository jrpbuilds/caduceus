# Contributing

Thanks for helping improve Caduceus. Bug reports, documentation fixes, tests,
and focused pull requests are all welcome.

## Start here

- Search existing issues and pull requests before opening a new one.
- Use [GitHub Issues](https://github.com/jrpbuilds/caduceus/issues) for bugs
  and feature requests.
- Report vulnerabilities privately through [SECURITY.md](SECURITY.md), not in a
  public issue.
- Follow [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
- Read [AGENTS.md](AGENTS.md) before making a change. It is the canonical
  source for repository boundaries, safety rules, comment and documentation
  style, `Cargo.toml` `[[test]]` registration, and sandboxed build settings.

## Prerequisites

- Rust 1.97 or newer (`rust-version` in `Cargo.toml`), with `rustfmt` and
  `clippy`.
- [`cargo-nextest`](https://nexte.st/).
- Python 3.12 and [`uv`](https://docs.astral.sh/uv/). After cloning, run
  `uv sync` once to install the locked Python dependencies.

## Pull requests

Keep each pull request focused and explain the problem, the change, and the
tests you ran. Changes to the CLI, flat YAML configuration, OCI `worker-run`
contract, or state format may affect the public contract; consult
[RELEASING.md](RELEASING.md) before opening the pull request.

Title the pull request as a Conventional Commit (see Commits). Run the
required checks before requesting review:

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo nextest run --locked --all-targets
uv run pytest -q tests/unit/
```

Register any new `tests/**/*_test.rs` file under `[[test]]` in `Cargo.toml`;
Cargo auto-discovery does not find nested test files.

## Commits

Every commit (and squash-merge PR title) follows
[Conventional Commits 1.0.0](https://www.conventionalcommits.org/en/v1.0.0/)
with a required, non-empty scope:

```text
<type>(<scope>): <description>
```

Type and scope are lowercase. The description is imperative, has no trailing
period, and keeps the complete subject at 80 characters or fewer. For example:
`feat(lang): add Polish language example`. Use the type and scope appropriate
to the actual change; the example is not a prescribed value.

## License

By contributing, you agree that your contributions are licensed under the MIT
License ([LICENSE](LICENSE)).
