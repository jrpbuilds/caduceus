//! Unix signal handling for operator-initiated shutdown.
//!
//! First `SIGINT`/`SIGTERM` drains the pool, then cancels the shared
//! [`tokio_util::sync::CancellationToken`]; a second signal before
//! cleanup completes escalates to self-`SIGKILL`.
//!
//! Startup mask discipline: `run_blocking` blocks both signals on the
//! orchestrator thread before the tokio runtime exists
//! ([`block_idle_signals`]) so a signal in that window pends instead
//! of hitting the default disposition; [`install_idle_handlers`]
//! registers handlers eagerly inside `block_on`, before the tick,
//! then each thread restores its own mask so subprocesses never
//! inherit a blocked `SIGTERM`. Idle (no worker session yet): the
//! first signal yields `TickOutcome::Cancelled` / exit 0, and the
//! listener itself never mutates state files.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
// The non-Unix fallbacks in `wait_for_signal`, `wait_for_signal_on`,
// and `listen` sleep; `listen_on` itself has no non-Unix branch.
#[cfg(not(unix))]
use std::time::Duration;

use nix::sys::signal::{pthread_sigmask, SigSet, SigmaskHow, Signal as NixSignal};
use tokio::signal::unix::{signal, Signal as TokioSignal, SignalKind as TokioSignalKind};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::scheduler::Pool;

/// Set by [`install_idle_handlers`]; worker threads spin on it in
/// [`unblock_worker_after_handlers_installed`] before unblocking.
static IDLE_HANDLERS_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Sets the wake flag on drop so workers blocked in
/// [`unblock_worker_after_handlers_installed`] never deadlock `Runtime::drop`.
pub(crate) struct WakeWorkersGuard;

impl Drop for WakeWorkersGuard {
    fn drop(&mut self) {
        IDLE_HANDLERS_INSTALLED.store(true, Ordering::Release);
    }
}

/// Block `SIGINT`/`SIGTERM` on this thread (idempotent); call before
/// building the runtime so workers inherit the mask and an early
/// signal pends instead of killing the daemon. Restore via
/// [`unblock_idle_signals`] / [`unblock_worker_after_handlers_installed`].
pub fn block_idle_signals() -> std::io::Result<()> {
    let mut set = SigSet::empty();
    set.add(NixSignal::SIGINT);
    set.add(NixSignal::SIGTERM);
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&set), None)?;
    Ok(())
}

/// Unblock `SIGINT`/`SIGTERM` on this thread after
/// [`install_idle_handlers`], so a pending signal reaches the handler.
/// Other blocked signals are preserved.
pub fn unblock_idle_signals() -> std::io::Result<()> {
    let mut set = SigSet::empty();
    set.add(NixSignal::SIGINT);
    set.add(NixSignal::SIGTERM);
    pthread_sigmask(SigmaskHow::SIG_UNBLOCK, Some(&set), None)?;
    Ok(())
}

/// `on_thread_start` hook: wait for [`install_idle_handlers`], then
/// unblock this thread so subprocesses don't inherit blocked `SIGTERM`.
pub(crate) fn unblock_worker_after_handlers_installed() {
    while !IDLE_HANDLERS_INSTALLED.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    let mut set = SigSet::empty();
    set.add(NixSignal::SIGINT);
    set.add(NixSignal::SIGTERM);
    let _ = pthread_sigmask(SigmaskHow::SIG_UNBLOCK, Some(&set), None);
}

/// Register tokio `SIGINT`/`SIGTERM` streams; call inside the runtime.
/// Synchronous: on return the OS handlers exist, pending signals
/// deliver to them, and worker threads may restore their masks.
pub fn install_idle_handlers() -> std::io::Result<(TokioSignal, TokioSignal)> {
    let int_stream = signal(TokioSignalKind::interrupt())?;
    let term_stream = signal(TokioSignalKind::terminate())?;
    IDLE_HANDLERS_INSTALLED.store(true, Ordering::Release);
    Ok((int_stream, term_stream))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalKind {
    Interrupt,
    Terminate,
}

impl SignalKind {
    pub fn label(self) -> &'static str {
        match self {
            SignalKind::Interrupt => "SIGINT",
            SignalKind::Terminate => "SIGTERM",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalOutcome {
    /// Cancellation token cancelled; cooperative shutdown in progress.
    First(SignalKind),
    /// Self-`SIGKILL` already delivered on the second signal.
    Second(SignalKind),
}

/// Await one signal on fresh streams (acceptance-test seam;
/// production passes pre-registered streams to [`wait_for_signal_on`]).
pub async fn wait_for_signal() -> std::io::Result<SignalKind> {
    #[cfg(unix)]
    {
        let mut int_stream = signal(TokioSignalKind::interrupt())?;
        let mut term_stream = signal(TokioSignalKind::terminate())?;
        wait_for_signal_on(&mut int_stream, &mut term_stream).await
    }
    #[cfg(not(unix))]
    {
        let _ = sleep(Duration::from_secs(3600)).await;
        Ok(SignalKind::Terminate)
    }
}

/// Await one signal on streams pre-registered by [`install_idle_handlers`].
pub async fn wait_for_signal_on(
    int_stream: &mut TokioSignal,
    term_stream: &mut TokioSignal,
) -> std::io::Result<SignalKind> {
    #[cfg(unix)]
    {
        tokio::select! {
            _ = int_stream.recv() => Ok(SignalKind::Interrupt),
            _ = term_stream.recv() => Ok(SignalKind::Terminate),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = sleep(Duration::from_secs(3600)).await;
        Ok(SignalKind::Terminate)
    }
}

/// On first signal: spawn the second-signal escalation
/// watcher, drain the pool, then cancel `cancellation`.
/// Returns after the cancel; the spawned watcher keeps owning
/// the signal streams, so a second signal escalates to
/// self-SIGKILL even if the caller drops this future (#878).
/// Callers await the tick future after this returns so it can
/// observe the cancellation and finish finalization instead of
/// being dropped at the cancel instant.
pub async fn listen(pool: Arc<Pool>, cancellation: CancellationToken) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let int_stream = signal(TokioSignalKind::interrupt())?;
        let term_stream = signal(TokioSignalKind::terminate())?;
        listen_on(pool, cancellation, int_stream, term_stream).await
    }
    #[cfg(not(unix))]
    {
        let _ = sleep(Duration::from_secs(3600)).await;
        Ok(())
    }
}

/// Like [`listen`] on streams from [`install_idle_handlers`], so
/// handler installation precedes the tick.
pub async fn listen_on(
    pool: Arc<Pool>,
    cancellation: CancellationToken,
    mut int_stream: TokioSignal,
    mut term_stream: TokioSignal,
) -> std::io::Result<()> {
    let first = wait_for_signal_on(&mut int_stream, &mut term_stream).await?;
    info!(
        signal = first.label(),
        "operator signal received; draining worker pool"
    );

    // Second-signal escalation lives in a spawned watcher that
    // owns the streams, so it survives this future being dropped
    // (e.g. the caller's `select!` completing on the tick arm
    // during drain/grace) — shutdown never depends solely on
    // the cancellation token once the operator has signalled
    // twice (#878). Detached on purpose: not awaited here.
    tokio::spawn(async move {
        if let Ok(second) = wait_for_signal_on(&mut int_stream, &mut term_stream).await {
            warn!(
                signal = second.label(),
                "operator sent second signal; escalating to SIGKILL",
            );
            // Self-SIGKILL; the supervisor subreaper still reaps setsid grandchildren.
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(std::process::id() as i32),
                nix::sys::signal::Signal::SIGKILL,
            )
            .ok();
        }
    });

    // The pool logs its own drain timeout (with the outstanding
    // permit count); there are no timed-out run ids to surface.
    if pool.drain().await {
        warn!("worker pool drain timed out; runs may still be in flight");
    } else {
        info!("worker pool drain completed");
    }

    info!("cancelling tick after drain");
    cancellation.cancel();
    Ok(())
}

/// `First` wrapper for acceptance tests; production uses the token.
pub fn outcome_from_signal(kind: SignalKind) -> SignalOutcome {
    SignalOutcome::First(kind)
}
