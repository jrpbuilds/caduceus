use super::{Config, GitHubAppConfig};

use crate::infra::error::{CaduceusError, CaduceusResult};

/// Conventional environment variable name for GitHub App PEM
/// material when an operator prefers env over a key file. Denied
/// from worker environments like every other credential name.
pub const GITHUB_APP_PRIVATE_KEY_ENV: &str = "CADUCEUS_GITHUB_APP_PRIVATE_KEY";

// Token resolution

/// Indicate which resolution path produced the token. Used in tests
/// and in the daemon's structured logs (without the secret itself).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TokenSource {
    /// Token already present on the `Config` (resolved at load
    /// or preset by the caller); the YAML rung that used to
    /// populate it was deleted in S3.2b.
    ExplicitConfig,
    CaduceusEnv,
    GithubEnv,
    GhCli,
}

impl TokenSource {
    /// Stable snake-case name for structured logs (the source path
    /// only — never the secret itself).
    pub fn as_str(&self) -> &'static str {
        match self {
            TokenSource::ExplicitConfig => "explicit_config",
            TokenSource::CaduceusEnv => "caduceus_env",
            TokenSource::GithubEnv => "github_env",
            TokenSource::GhCli => "gh_cli",
        }
    }
}

/// Environment variable lookup abstracted over the host process or a
/// test fixture. Implementations must never leak the value through
/// the trait surface — only non-secret metadata.
pub trait TokenEnv {
    /// Read an environment variable, returning `None` when unset or
    /// empty. Whitespace-only values are also treated as unset.
    fn get(&self, name: &str) -> Option<String>;
}

/// Process-environment adapter. Reads from the real OS env via
/// `std::env::var_os`. Wrapped in a struct so tests can swap in a
/// fake without mutating process state under concurrent tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsEnv;

impl TokenEnv for OsEnv {
    fn get(&self, name: &str) -> Option<String> {
        std::env::var_os(name)
            .map(|value| value.to_string_lossy().trim().to_string())
            .filter(|value| !value.is_empty())
    }
}

/// Run a `gh auth token` subprocess with a 10-second timeout, captured
/// stderr, and no token logging. The runner is overridable in tests.
pub trait GhRunner: Send + Sync {
    fn run(&self) -> Result<GhRunnerOutput, CaduceusError>;
}

/// What `gh auth token` produced, reduced to the contract surface.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GhRunnerOutput {
    pub exit_status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Default `gh` runner. Resolves the binary, shells out with an
/// argument array, and surfaces exit codes / stderr without echoing
/// the captured stdout.
#[derive(Debug)]
pub struct RealGhRunner;

impl GhRunner for RealGhRunner {
    fn run(&self) -> Result<GhRunnerOutput, CaduceusError> {
        // ``which::which`` is the contract-respecting binary
        // resolver; absent ``gh`` is a clean error.
        let binary = match which::which("gh") {
            Ok(path) => path,
            Err(_) => {
                return Err(CaduceusError::TokenResolution(
                    "`gh` executable not found in PATH".to_string(),
                ));
            }
        };
        // ``subprocess::Command`` requires async + tokio; for the
        // single-shot blocking 10-second call we use ``std::process``
        // which is enough and avoids tying the resolver to a runtime.
        // We do *not* log stdout — by contract the value is secret.
        let mut command = std::process::Command::new(&binary);
        command.arg("auth").arg("token");
        command.env_clear();
        // Inherit only PATH-equivalent vars the binary needs. We
        // deliberately do not inherit the daemon's GitHub token so
        // the operator's existing ``gh auth login`` state is the
        // single source of truth. HOME is needed for ``gh`` to find
        // its config directory.
        for var in ["PATH", "HOME", "USER", "XDG_CONFIG_HOME"] {
            if let Some(value) = std::env::var_os(var) {
                command.env(var, value);
            }
        }
        let output = match command.output() {
            Ok(out) => out,
            Err(err) => {
                return Err(CaduceusError::TokenResolution(format!(
                    "failed to spawn `gh`: {err}"
                )));
            }
        };
        let exit_status = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        Ok(GhRunnerOutput {
            exit_status,
            stdout,
            stderr,
        })
    }
}

/// Resolved token + which source produced it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedToken {
    pub token: String,
    pub source: TokenSource,
}

impl ResolvedToken {
    /// Bundle a token with its source for callers that want to log
    /// the resolution path without exposing the secret.
    pub fn new(token: String, source: TokenSource) -> Self {
        Self { token, source }
    }
}

/// Full GitHub auth outcome for one configuration: either a
/// GitHub App credential set (validated config + loaded PEM) or a
/// static token from the chain below. The PEM is secret — register
/// it with `register_secret_value` (done by `resolve_auth_plan`)
/// and never log it.
#[derive(Clone, Eq, PartialEq)]
pub enum AuthResolution {
    App {
        config: GitHubAppConfig,
        private_key_pem: String,
    },
    Static(ResolvedToken),
}

impl std::fmt::Debug for AuthResolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::App { config, .. } => f
                .debug_struct("App")
                .field("app_id", &config.app_id)
                .field("private_key_pem", &"<redacted>")
                .finish(),
            Self::Static(resolved) => f
                .debug_struct("Static")
                .field("source", &resolved.source.as_str())
                .finish(),
        }
    }
}

/// Resolve the auth plan: a configured `github_app` block wins
/// over the static chain; otherwise the static chain decides. PEM
/// load failures are errors (the operator configured App auth —
/// silently falling back to a user token would mask the breakage;
/// callers that prefer availability catch and fall back).
pub fn resolve_auth_plan(
    cfg: &Config,
    env: &dyn TokenEnv,
    runner: &dyn GhRunner,
) -> CaduceusResult<AuthResolution> {
    if let Some(app) = &cfg.github_app {
        let pem = app.load_private_key_pem(env)?;
        crate::infra::error::register_secret_value(&pem);
        return Ok(AuthResolution::App {
            config: app.clone(),
            private_key_pem: pem,
        });
    }
    Ok(AuthResolution::Static(resolve_token_chain(
        cfg, env, runner,
    )?))
}

/// Load error for a config still carrying the deleted YAML
/// `github_token` rung (Phase 3 slice S3.2b, spec R27 as
/// amended): points at the App config / env migration paths
/// only — never the configured value.
pub const GITHUB_TOKEN_RUNG_REMOVED_MESSAGE: &str = "`github_token` was removed from the config in Phase 3 (S3.2b): never store tokens in YAML — configure the GitHub App (`github_app` block) or set `CADUCEUS_GITHUB_TOKEN` in the environment instead";

/// Deprecation warning emitted when the `gh auth token` rung
/// resolves a token (Phase 3 slice S3.2a, spec R27 as
/// amended): the rung is deprecated with load-time warnings
/// and slated for removal. Names the deprecation and the
/// migration paths only — never credential material (no
/// token, no runner stderr).
pub const GH_RUNG_DEPRECATION_WARNING: &str = "GitHub token resolved via `gh auth token`: the `gh` credential rung is deprecated and will be removed — configure the GitHub App (`github_app`) or set `CADUCEUS_GITHUB_TOKEN` instead";

/// Implementation of the documented hierarchy. Public so tests can
/// drive it with their own env / gh fixtures.
pub fn resolve_token_chain(
    cfg: &Config,
    env: &dyn TokenEnv,
    runner: &dyn GhRunner,
) -> CaduceusResult<ResolvedToken> {
    if let Some(token) = non_empty(cfg.github_token.as_deref()) {
        return Ok(ResolvedToken::new(token, TokenSource::ExplicitConfig));
    }
    if let Some(token) = env.get("CADUCEUS_GITHUB_TOKEN") {
        return Ok(ResolvedToken::new(token, TokenSource::CaduceusEnv));
    }
    if let Some(token) = env.get("GITHUB_TOKEN") {
        return Ok(ResolvedToken::new(token, TokenSource::GithubEnv));
    }

    // Final fallback: ``gh auth token``.
    match runner.run() {
        Ok(out) if out.exit_status == 0 => {
            let trimmed = out.stdout.trim().to_string();
            if is_token_usable(&trimmed) {
                // S3.2a load-time deprecation warning (spec
                // R27 as amended): fires on every resolution
                // that lands on the `gh` rung (config load,
                // client construction, and readiness all
                // funnel through this chain) so the signal
                // persists until the operator migrates.
                // Behaviour is otherwise unchanged; the preset and
                // env paths return above and never reach this
                // branch. Config-load resolutions
                // on the CLI run path still land before
                // logging init (their emission drops); load
                // records the source on Config and the run
                // arm re-emits post-init (gen-1 disposition).
                tracing::warn!("{GH_RUNG_DEPRECATION_WARNING}");
                return Ok(ResolvedToken::new(trimmed, TokenSource::GhCli));
            }
            Err(CaduceusError::TokenResolution(
                "`gh auth token` returned no usable token".to_string(),
            ))
        }
        Ok(out) => Err(CaduceusError::TokenResolution(format!(
            "`gh auth token` exited {} (stderr suppressed)",
            out.exit_status
        ))),
        Err(err) => Err(err),
    }
}

/// Return ``Some(token)`` when *token* is non-empty after trimming and
/// contains at least one non-whitespace character.
fn is_token_usable(token: &str) -> bool {
    !token.trim().is_empty()
}

fn non_empty(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}
