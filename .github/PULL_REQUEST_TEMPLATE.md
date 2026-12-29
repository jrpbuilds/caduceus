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

- [ ] PR title uses the Conventional Commit format `<type>(<scope>): <description>`
      (lowercase type and scope, imperative description, no trailing period,
      80 characters or fewer)
- [ ] For behaviour changes, named the nearest test, the observable defect and the assertion
      that fails. Extended the existing matrix when only the input changed.
- [ ] For test moves or removals, traced callers, helpers, fixtures, snapshots and CI inputs
      including test filters. Identified replacement coverage or explained why the behaviour
      no longer applies.
- [ ] Ran the [pre-push checks](../AGENTS.md#pre-push-checks).
- [ ] For Rust test changes, checked [discovery](../docs/testing.md#rust-test-discovery)
      and confirmed the intended harness lists each new or moved case.
- [ ] Docs updated in the same change when operator-facing behaviour moved
