use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::executor::oci::OciExecutor;
use crate::github::Client;
use crate::infra::config::Config;
use crate::infra::disk::DiskPressureGuard;
use crate::scheduler::Pool;
use crate::worktree::GitRunner;

/// Trait abstraction over wall-clock access. Production callers
/// use [`SystemClock`]; tests use a fake that returns deterministic
/// [`DateTime<Utc>`] values.
pub trait Clock: Send + Sync {
    /// The current wall-clock time in UTC.
    fn now(&self) -> DateTime<Utc>;

    /// The current Unix timestamp in seconds. Default impl delegates
    /// to `now().timestamp()` so existing implementors get it for free.
    fn now_unix(&self) -> i64 {
        self.now().timestamp()
    }
}

/// Production wall-clock adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Bundle of dependencies the orchestrator needs for one tick.
/// Production constructs one per daemon process; tests construct
/// one per test.
///
/// `executor` is the `Arc<dyn Executor>` that the tick dispatch
/// site uses to spawn workers. The trait object seam is the
/// single point of dispatch — `OciExecutor` implements the
/// `Executor` trait.
#[derive(Clone)]
pub struct Services {
    pub clock: Arc<dyn Clock>,
    pub github: Arc<Client>,
    pub git: GitRunner,
    pub executor: Arc<dyn crate::executor::Executor>,
    /// Host disk-pressure watchdog shared across the tick: the tick's
    /// sampler refreshes it, the OCI executor consults it for
    /// dispatch refusal and links its token into in-flight runs.
    pub disk: Arc<DiskPressureGuard>,
    pub pool: Arc<Pool>,
    #[cfg(feature = "test-seams")]
    pub llm_retry_base_delay: Option<std::time::Duration>,
}

impl std::fmt::Debug for Services {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Services")
            .field("clock", &"Arc<dyn Clock>")
            .field("github", &"Arc<Client>")
            .field("git", &"GitRunner")
            .field("executor", &"Arc<dyn Executor>")
            .field("disk", &"Arc<DiskPressureGuard>")
            .field("pool", &"Arc<Pool>")
            .finish()
    }
}

impl Services {
    /// Production constructor. Builds the OCI executor from the
    /// supplied `Config`; the shared `disk` watchdog guard is
    /// constructed by the caller (the tick) and shared with the
    /// sampler task.
    pub fn production(
        cfg: &Config,
        clock: Arc<dyn Clock>,
        github: Arc<Client>,
        git: GitRunner,
        pool: Arc<Pool>,
        disk: Arc<DiskPressureGuard>,
    ) -> Self {
        let executor: Arc<dyn crate::executor::Executor> =
            Arc::new(OciExecutor::new(cfg.clone(), Arc::clone(&disk)));
        Self {
            clock,
            github,
            git,
            executor,
            disk,
            pool,
            #[cfg(feature = "test-seams")]
            llm_retry_base_delay: None,
        }
    }

    /// Test-only constructor with a disabled disk watchdog so tests
    /// can inject a custom executor directly.
    #[cfg(feature = "test-seams")]
    pub fn for_tests(
        clock: Arc<dyn Clock>,
        github: Arc<Client>,
        git: GitRunner,
        executor: Arc<dyn crate::executor::Executor>,
        pool: Arc<Pool>,
    ) -> Self {
        Self {
            clock,
            github,
            git,
            executor,
            disk: Arc::new(DiskPressureGuard::disabled()),
            pool,
            llm_retry_base_delay: None,
        }
    }
}
