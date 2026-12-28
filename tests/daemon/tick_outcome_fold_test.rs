//! Tick outcome folding: a one-shot tick must record and exit by
//! what its review workers did, not collapse every non-rate-limit
//! result to `IdleEmpty`.

use caduceus::error::CaduceusError;
use caduceus::meta::TickOutcome;
use caduceus::tick::{exit_code_for, fold_joined_for_tests, outcome_for_fold_for_tests};

fn fold(results: Vec<Result<TickOutcome, CaduceusError>>) -> (TickOutcome, Option<CaduceusError>) {
    let mut folded = TickOutcome::IdleEmpty;
    let mut http_status: Option<u16> = None;
    let mut last_error: Option<CaduceusError> = None;
    for result in results {
        fold_joined_for_tests(
            Ok((result, None)),
            &mut http_status,
            &mut last_error,
            &mut folded,
            "worker task join error",
        );
    }
    (folded, last_error)
}

fn persisted(results: Vec<Result<TickOutcome, CaduceusError>>) -> TickOutcome {
    let (folded, last_error) = fold(results);
    outcome_for_fold_for_tests(folded, last_error.as_ref())
}

#[test]
fn failed_only_tick_records_failed_and_exits_nonzero() {
    let outcome = persisted(vec![Ok(TickOutcome::Failed)]);
    assert_eq!(outcome, TickOutcome::Failed);
    assert_eq!(exit_code_for(&outcome), 1);
}

#[test]
fn worker_error_only_tick_records_failed() {
    let outcome = persisted(vec![Err(CaduceusError::Other("review exploded".into()))]);
    assert_eq!(outcome, TickOutcome::Failed);
    assert_eq!(exit_code_for(&outcome), 1);
}

#[test]
fn processed_tick_records_processed_not_idle() {
    let outcome = persisted(vec![Ok(TickOutcome::Processed)]);
    assert_eq!(outcome, TickOutcome::Processed);
    assert_eq!(exit_code_for(&outcome), 0);
}

#[test]
fn failure_is_not_downgraded_by_a_later_success() {
    assert_eq!(
        persisted(vec![Ok(TickOutcome::Processed), Ok(TickOutcome::Failed)]),
        TickOutcome::Failed
    );
    assert_eq!(
        persisted(vec![Ok(TickOutcome::Failed), Ok(TickOutcome::Processed)]),
        TickOutcome::Failed
    );
}

#[test]
fn rate_limited_tick_stays_rate_limited() {
    assert_eq!(
        persisted(vec![Ok(TickOutcome::RateLimited)]),
        TickOutcome::RateLimited
    );
    assert_eq!(
        persisted(vec![
            Ok(TickOutcome::RateLimited),
            Ok(TickOutcome::Processed)
        ]),
        TickOutcome::RateLimited
    );
    assert_eq!(
        persisted(vec![Err(CaduceusError::RateLimited {
            reset_at: 60,
            remaining: 0,
            limit: Some(5000),
        })]),
        TickOutcome::RateLimited
    );
    assert_eq!(exit_code_for(&TickOutcome::RateLimited), 0);
}

#[test]
fn cancelled_and_idle_ticks_keep_their_outcomes() {
    assert_eq!(
        persisted(vec![Ok(TickOutcome::Cancelled)]),
        TickOutcome::Cancelled
    );
    assert_eq!(persisted(vec![]), TickOutcome::IdleEmpty);
}
