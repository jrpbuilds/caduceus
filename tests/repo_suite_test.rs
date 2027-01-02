//! Repository domain harness: mirror, worktree, quarantine, and
//! storage-root tests consolidated into one binary.

#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;
#[allow(dead_code)]
#[allow(clippy::duplicate_mod)]
#[path = "fixtures/git_commit.rs"]
mod git_commit;
#[allow(dead_code)]
#[allow(clippy::duplicate_mod)]
#[path = "fixtures/git_refs.rs"]
mod git_refs;
#[allow(dead_code)]
#[path = "fixtures/review_support.rs"]
mod review_support;

#[path = "repo/fork_quarantine_sweep_test.rs"]
mod fork_quarantine_sweep_test;
#[path = "repo/fork_quarantine_test.rs"]
mod fork_quarantine_test;
#[path = "worktree/git_runner_capped_test.rs"]
mod git_runner_capped_test;
#[path = "repo/mirror_engine_test.rs"]
mod mirror_engine_test;
#[path = "repo/mirror_test.rs"]
mod mirror_test;
#[path = "repo/repository_discovery_test.rs"]
mod repository_discovery_test;
#[path = "repo/repository_poll_test.rs"]
mod repository_poll_test;
#[path = "repo/review_integrity_test.rs"]
mod review_integrity_test;
#[path = "repo/storage_root_test.rs"]
mod storage_root_test;
#[path = "repo/worktree_gc_age_test.rs"]
mod worktree_gc_age_test;
#[path = "repo/worktree_gc_test.rs"]
mod worktree_gc_test;
#[path = "repo/worktree_origin_test.rs"]
mod worktree_origin_test;
#[path = "repo/worktree_remove_test.rs"]
mod worktree_remove_test;
#[path = "repo/worktree_retry_test.rs"]
mod worktree_retry_test;
#[path = "repo/worktree_review_test.rs"]
mod worktree_review_test;
#[path = "repo/worktree_test.rs"]
mod worktree_test;
