//! OCI executor — dispatches workers via Docker or Podman CLI.
//!
//! The executor runs the pre-flight probe (`engine_probe`) to collect
//! the runtime facts (worktree owner, `.git` type, engine mode) and
//! create the daemon-owned host artifacts, resolves a typed
//! [`SandboxSpec`] from the sandbox config and those facts, renders
//! the `create` argv with the pure renderer, acquires and verifies the
//! configured image, then delegates to [`oci_lifecycle::run_oci_lifecycle`]
//! for the single crash-safe container lifecycle. The state DAO is injected
//! through the config's state directory.
//!
//! The renderer is the sole argv producer in the crate: `resolve` owns
//! every host-path and identity decision, `engine_probe` owns runtime facts
//! and daemon-owned artifact creation, `oci_image` owns image acquisition,
//! and `oci_lifecycle` only consumes already-rendered argv.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::executor::{
    engine_probe, oci_env_file, oci_image, oci_lifecycle, oci_platform, sandbox_renderer,
    sandbox_spec, Executor, ExecutorOutcome, ExecutorSpec,
};
use crate::infra::config::Config;
use crate::infra::disk::DiskPressureGuard;
use crate::infra::error::CaduceusResult;
use crate::readiness;
use crate::state::meta::MetaStore;
use crate::state::oci_run::OciRunDao;
use crate::state::store;
use crate::worker::worker_contract::WORKER_RESULT_FILE;

/// Executor that dispatches workers via Docker or Podman CLI.
#[derive(Clone, Debug)]
pub struct OciExecutor {
    cfg: Config,
    /// Host disk-pressure watchdog: refuses new dispatch and
    /// terminates in-flight work on breach.
    disk: Arc<DiskPressureGuard>,
    readiness_options: readiness::ProbeOptions,
}

impl OciExecutor {
    /// Wrap a config snapshot and the shared disk-pressure guard.
    pub fn new(cfg: Config, disk: Arc<DiskPressureGuard>) -> Self {
        Self {
            cfg,
            disk,
            readiness_options: readiness::ProbeOptions::default(),
        }
    }

    /// Construct an executor with an explicit readiness probe seam.
    /// Production callers should use [`Self::new`].
    pub fn new_with_readiness_options(
        cfg: Config,
        disk: Arc<DiskPressureGuard>,
        readiness_options: readiness::ProbeOptions,
    ) -> Self {
        Self {
            cfg,
            disk,
            readiness_options,
        }
    }
}

impl Executor for OciExecutor {
    fn run<'a>(
        &'a self,
        spec: &'a ExecutorSpec,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<ExecutorOutcome>> + Send + 'a>> {
        Box::pin(async move {
            // 0. Disk-pressure gate: refuse new OCI dispatch while the host
            //    watchdog is breached before any readiness probe or other
            //    per-run side effect.
            self.disk.try_acquire_oci()?;

            // 1. Live readiness gate: no cached doctor result is consulted.
            let image_acquisition =
                readiness::assert_live_with_options(&self.cfg, &self.readiness_options).await?;

            // 2. Load and durably establish the installation identity
            //    before any labels or create argv are rendered.
            let meta = if self.cfg.state_backend == "sqlite" {
                MetaStore::open_sqlite(&self.cfg.state_dir)?
            } else {
                MetaStore::open(&self.cfg.state_dir)?
            };
            let daemon_id = meta.get_or_create_installation_uuid()?;

            // 3. Pre-flight probe: collect the runtime facts (worktree
            //    owner uid/gid, host `.git` type, engine mode) and
            //    create the daemon-owned host artifacts. Every
            //    unsupported-configuration refusal (typed
            //    `OciIdentityUnsupported`) is raised here — before any
            //    `create` argv exists, so `oci_lifecycle` is never
            //    reached on a refusal path.
            let runtime =
                engine_probe::probe_runtime_facts_with_daemon_id(&self.cfg, spec, &daemon_id)
                    .await?;
            let run_dir = runtime.state_dir.join("oci-runs").join(&runtime.run_id);

            // 4–6. Pre-container setup: resolve the closed typed
            //    spec (pass_env validation lives here), open the
            //    state database, and write the assembled
            //    environment to the daemon-private env file. Any
            //    failure here removes the freshly created run dir
            //    so an aborted dispatch leaves zero trace. The
            //    lifecycle call (step 8) stays outside this
            //    cleanup so a container-create failure keeps
            //    provenance evidence for the retention sweep.
            let (resolved, dao, env_file) =
                match prepare_pre_container(&self.cfg, &runtime, spec, &run_dir) {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = std::fs::remove_dir_all(&run_dir);
                        return Err(err);
                    }
                };
            let engine = self.cfg.sandbox().engine;
            let argv = sandbox_renderer::render_with_env_files(
                &resolved,
                engine,
                &[env_file.path().to_path_buf()],
            );

            // 7. Record the immutable worker image facts acquired by the
            //    readiness gate before the lifecycle can insert its Created
            //    state or invoke create. The run directory is already
            //    created by the probe and keeps provenance scoped to this run.
            let host = oci_platform::host_platform();
            oci_image::write_acquisition_provenance(
                &run_dir,
                engine,
                resolved.image_ref(),
                self.cfg.sandbox().pull_policy,
                &host,
                &runtime.run_id,
                &image_acquisition,
            );

            // 8. Run the lifecycle with the rendered argv. The run's
            //    lifecycle token is linked with the watchdog token so
            //    a disk-pressure breach terminates in-flight work via
            //    the existing stop path. The adapter
            //    carries the target-neutral display identity
            //    (`WorkTarget::display()`) — issue runs
            //    `owner/repo#N`, PR runs `owner/repo#pr/N`.
            let issue_id = spec.target.display();
            let adapter = oci_lifecycle::OciAdapter::new(
                engine,
                Arc::new(dao),
                self.cfg.state_dir.clone(),
                daemon_id,
                issue_id,
                WORKER_COMMAND_SENTINEL_SHA256.to_string(),
                argv,
                Some(env_file),
            );
            let outcome = oci_lifecycle::run_oci_lifecycle(
                &resolved,
                &adapter,
                &oci_lifecycle::LifecycleTimeouts::from_config(&self.cfg),
                spec.cancellation.child_token(),
                self.disk.watchdog_token(),
            )
            .await?;
            Ok(ExecutorOutcome {
                outcome,
                result_path: runtime.output_dir.join(WORKER_RESULT_FILE),
                // PR-H5a minimal: thread the acquired
                // inspection id to the host capture persist
                // seam (the run this dispatch acquired).
                image_digest: Some(image_acquisition.image.id.clone()),
                // PR-H5a full: thread the verified repo
                // entry and the pin half from the same
                // acquisition facts (never re-inspect).
                image_repo_digest: oci_image::matching_repo_digest(
                    &image_acquisition.image,
                    resolved.image_ref(),
                ),
                image_pin_digest: resolved
                    .image_ref()
                    .rsplit_once("@sha256:")
                    .map(|(_, digest)| format!("sha256:{digest}")),
            })
        })
    }
}

/// Resolve the sandbox spec, open the OCI run DAO, and create the
/// env file. Separated from [`OciExecutor::run`] so the caller can
/// remove the run dir on any error raised before the container
/// lifecycle starts.
fn prepare_pre_container(
    cfg: &Config,
    runtime: &sandbox_spec::RuntimeFacts,
    spec: &ExecutorSpec,
    run_dir: &std::path::Path,
) -> CaduceusResult<(
    sandbox_spec::SandboxSpec,
    OciRunDao,
    oci_env_file::OciEnvFile,
)> {
    // 4. Resolve the closed typed spec. All host-path, identity,
    //    and mount decisions happen here; the renderer invents
    //    nothing. Missing `pass_env` names fail closed here.
    let resolved = sandbox_spec::resolve(cfg.sandbox(), runtime, spec)?;

    // 5. Open the state database.
    let db_path = cfg.state_dir.join(store::DB_FILENAME);
    let conn = store::open(&db_path)?;
    let dao = OciRunDao::new(conn);

    // 6. Write the assembled environment (canonical + compat +
    //    resolved `pass_env` from `spec.environment`) to the
    //    daemon-private, randomly named, mode-0600 env file
    //    under `state_dir/oci-runs/<run_id>`. Its path is the
    //    ONLY env surface that reaches argv: the renderer emits
    //    one `--env-file` token and zero `-e` tokens. A creation
    //    failure fails the run pre-create — there is no `-e`
    //    fallback (design D4). The lifecycle owns the deletion
    //    guard and drops it immediately after `create` returns.
    let env_map: BTreeMap<String, String> = resolved.environment().iter().cloned().collect();
    let env_file = oci_env_file::OciEnvFile::create(run_dir, &env_map)?;
    Ok((resolved, dao, env_file))
}

/// Sentinel `worker_command_sha256` written since P6-4 (#959).
///
/// The `worker_command` config field was deleted (no host worker
/// argv exists any more), but the `oci_runs.worker_command_sha256`
/// column is retained until the next schema bump. The sentinel is
/// the SHA-256 of the empty string — the digest the deleted
/// `spec.worker_command.join(" ")` produced for the empty argv
/// the OCI path always resolved.
const WORKER_COMMAND_SENTINEL_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
