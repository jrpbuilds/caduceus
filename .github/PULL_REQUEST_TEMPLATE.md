## Summary

<!-- What changed and why. -->

## Linked issue

<!-- Fixes #NNN, or "none". -->

## Change type

- [ ] Bug fix
- [ ] Feature
- [ ] Documentation
- [ ] Chore / CI / packaging

## Checklist

- [ ] PR title is a Conventional Commit: `<type>(<scope>): <description>`
      (lowercase type and scope, imperative description, no trailing period,
      80 characters or fewer)
- [ ] `cargo fmt --check`
- [ ] `cargo clippy --locked --all-targets -- -D warnings`
- [ ] `cargo nextest run --locked --all-targets`
- [ ] `uv run pytest -q tests/unit/`
- [ ] New `tests/**/*_test.rs` files are registered under `[[test]]` in
      `Cargo.toml`
- [ ] Docs updated in the same change when operator-facing behaviour moved
