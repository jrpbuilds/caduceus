# Spec — development record (not shipped docs)

This folder holds planning material that lives in-repo only while 3.0 is
in development. It is not product documentation. Shipped docs live in
`docs/` ([CLI](../cli.md), [architecture](../architecture/auto-review.md))
and `AGENTS.md`. Normative contracts live in code and those pages, never
only here.

Contents:

- `caduceus-3.md` — living 3.0 architecture and decision log (R01–R54).

Drop at tag: extract any still-normative contracts into the shipped docs,
then remove this folder whole (`git rm -r docs/spec`) in the tag package
and sweep remaining `docs/spec` references. Rollback is reverting that
one commit.
