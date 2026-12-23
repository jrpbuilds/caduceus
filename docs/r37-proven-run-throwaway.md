# R37 proven-run throwaway (against main)

This branch and PR exist only to prove one real GitHub-side run of
the repro-attribution workflow now on the default branch: admission,
pinned-digest container pull/run, in-container git step, checkout at
merge-base and head, signature capture + artifact round-trip, and
the compare verdict. Close on completion; do not merge.

Retriggered after the pull_request_target Actions policy was enabled
(ruleset 38996, scoped to repro-attribution.yml).
