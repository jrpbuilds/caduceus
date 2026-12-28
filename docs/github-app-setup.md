# GitHub App setup

Step-by-step manual registration, installation, configuration, and verification
of a GitHub App for Caduceus. A manifest-only generator is planned post-3.0.0;
see the [setup manifest design](architecture/setup-manifest-design.md).

## 1. Create the GitHub App

Open GitHub **Settings -> Developer settings -> GitHub Apps -> New GitHub App**
(or the equivalent page under your organization settings) and set:

| Field | Value |
|---|---|
| GitHub App name | Unique name on your GitHub host (e.g., `myorg-caduceus-review`) |
| Homepage URL | `https://github.com/jrpbuilds/caduceus` (or your internal URL) |
| Webhook -> Active | **Unchecked** (leave Webhook URL blank; Caduceus polls the REST API) |
| Where can this GitHub App be installed? | **Only on this account** for one owner, or **Any account** to install across multiple accounts/orgs |

Under **Permissions -> Repository permissions**, grant this exact set:

| Permission | Access | Used for |
|---|---|---|
| Metadata | Read-only | Installation and repository enumeration (mandatory) |
| Contents | Read-only | Clone and fetch watched repositories via the git credential pipe |
| Pull requests | Read and write | PR discovery; publish and update sticky comments via `/issues/{pr}/comments` |
| Issues | Read-only | Read PR conversation threads (**never** Read and write) |
| Checks | Read and write | Publish advisory `caduceus-review` check runs; read CI check runs |
| Commit statuses | Read-only | Read legacy commit statuses for the CI gate |

`Pull requests: Read and write` already covers PR sticky comments on the
`/issues/{pr}/comments` endpoint; do **not** grant `Issues: Read and write`.
Leave every **Organization** and **Account** permission at **No access**, and
leave all **Subscribe to events** checkboxes cleared.

Click **Create GitHub App**, then record the numeric **App ID** shown at the
top of the App settings page.

## 2. Generate and store the private key

On the App settings page, click **Generate a private key** to download the RSA
`.pem` file. Configure **exactly one** of these key sources (setting both fails
config load):

### Option A: Key file (`private_key_path`)

Store the `.pem` with mode `0600` (or `0400`) and reference it in `config.yaml`
(`private_key_path` expands a leading `~`; the path must be absolute after
expansion). On Unix, Caduceus checks file permissions on the opened descriptor
and refuses any key file carrying group or other permission bits before
reading it.

```bash
install -d -m 0700 ~/.config/caduceus
install -m 0600 ~/Downloads/<app-name>.private-key.pem \
  ~/.config/caduceus/github-app.pem
```

### Option B: Environment variable (`private_key_env`)

Export the PEM contents in an environment variable — conventionally
`CADUCEUS_GITHUB_APP_PRIVATE_KEY` — and name that variable in
`github_app.private_key_env`. For packaged systemd installs, place the variable
in `/etc/caduceus/environment` (mode `0600`). Caduceus refuses to forward the
configured key variable through `sandbox.pass_env`.

## 3. Install the App on target repositories

Open **Install App** in the App sidebar, pick the owner or organization, and
choose **All repositories** or **Only select repositories**.

If this deployment targets a single installation, you may record the numeric
ID from the post-install URL (`.../settings/installations/<ID>`) to pin
`github_app.installation_id`. Omit `installation_id` for multi-owner installs so
Caduceus resolves the installation per repository owner automatically.

## 4. Write the 3.0 configuration

Caduceus reads `$CADUCEUS_CONFIG` when set (a missing file is a hard error) and
otherwise loads `~/.config/caduceus/config.yaml`. Packaged systemd units pin
`CADUCEUS_CONFIG=/etc/caduceus/config.yaml` in `/etc/caduceus/environment`.

Use the flat 3.0 YAML layout — no top-level `caduceus:` wrapper and no
`github_token:` key in YAML (both are rejected at load):

```yaml
poll_interval_seconds: 120
watched_repos:
  - owner/repo

github_app:
  app_id: 1234567
  private_key_path: /home/user/.config/caduceus/github-app.pem
  # Mutually exclusive alternative:
  # private_key_env: CADUCEUS_GITHUB_APP_PRIVATE_KEY
  # Optional single-installation pin (omit to resolve per owner):
  # installation_id: 123456789

review:
  # Presence enables PR review (`review.enabled` is rejected at load).
  # Default engine is `in_process` (no `sandbox:` block required).
  # Set `engine: oci` and add a digest-pinned `sandbox:` block for OCI mode.
```

- When `watched_repos` is omitted or empty under App auth, ticks discover all
  non-archived repositories accessible to the App's installations. Listing at
  least one `owner/repo` (or pinning `installation_id`) also gives
  `caduceus doctor` a target to probe.
- For the default `in_process` review engine, export `CADUCEUS_LLM_BASE_URL`
  and `CADUCEUS_LLM_MODEL` (plus `CADUCEUS_LLM_API_KEY` if your gateway
  requires auth, and optionally `CADUCEUS_LLM_MODEL_VERIFIER`).

## 5. Verify with `caduceus doctor`

```bash
caduceus doctor --config-check
caduceus doctor --skip-canary
caduceus doctor --llm-probe   # for the default in_process review engine
```

1. `doctor --config-check` validates the flat 3.0 config and prints LLM env
   advisories; it exits `0` when the config is valid.
2. `doctor --skip-canary` runs `diagnostic github_app`, signing an App JWT and
   minting a live installation token for `installation_id` or the first
   `watched_repos` entry. Confirm the output contains:

   ```text
   diagnostic github_app: PASS: github app installation token minted (...)
   ```

   `doctor`'s mandatory `readiness:` line checks the OCI `sandbox:` section. If
   you use `review.engine: in_process` without a `sandbox:` block, `readiness:`
   reports `UNAVAILABLE` (exit `1`), while `diagnostic github_app: PASS` still
   confirms App auth works. If neither `installation_id` nor `watched_repos` is
   set, `diagnostic github_app` reports `SKIP`.
3. `doctor --llm-probe` verifies gateway structured-output and tool-calling
   support for `in_process` reviews.

### Common failures

| Symptom | Fix |
|---|---|
| `wider than 0600 refused` | Run `chmod 600 <path>` on the `.pem` file |
| `set exactly one of private_key_path / private_key_env` | Keep only one key-source field under `github_app:` |
| `private key is not a valid RSA PEM` | Re-download the `.pem` file from GitHub App settings |
| `installation token exchange failed` | Verify `app_id`, confirm installation on the repo, inspect `caduceus logs` |

See the [CLI reference](cli.md) and [Auto Review](auto-review.md) for full
command, exit-code, and review-configuration details.
