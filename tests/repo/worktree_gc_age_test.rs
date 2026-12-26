//! Worktree GC age bounds: large `older_than_days` values must
//! fail instead of wrapping or panicking in `chrono`.

use caduceus::worktree::gc_age_cutoff;
use chrono::Utc;

#[test]
fn one_day_cutoff_is_in_the_past() {
    let now = Utc::now();
    let cutoff = gc_age_cutoff(now, 1).expect("one day is representable");
    assert!(cutoff < now);
}

#[test]
fn absurd_older_than_days_is_rejected() {
    let err = gc_age_cutoff(Utc::now(), u64::MAX).expect_err("u64::MAX days must fail");
    let msg = format!("{err}");
    assert!(msg.contains("outside the supported range"), "got: {msg}");
}
