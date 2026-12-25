# Setup manifest generator design

Design note for the planned post-3.0.0 GitHub App Manifest emitter under
`caduceus setup` (Increment 1: **manifest-only, no keygen**). Manual
registration in [GitHub App setup](../github-app-setup.md) is the supported
3.0.0 path; today's `caduceus setup [--dry-run]` writes only a minimal
`~/.config/caduceus/config.yaml` (see [CLI reference](../cli.md)).

## Scope of Increment 1

Increment 1 emits a deterministic GitHub App Manifest JSON document encoding
Caduceus's exact adopted permission set and polling-only posture. Operators use
the emitted manifest to register an App without hand-clicking every permission
dropdown, then generate the private key, install the App, and write
`github_app:` in `config.yaml` per [GitHub App setup](../github-app-setup.md).

Private-key generation, manifest code conversion, and local/hosted HTTP
callbacks are explicitly deferred past Increment 1.

## Manifest JSON shape

Default emitted document (2-space indented JSON, keys sorted lexicographically,
trailing newline):

```json
{
  "default_events": [],
  "default_permissions": {
    "checks": "write",
    "contents": "read",
    "issues": "read",
    "metadata": "read",
    "pull_requests": "write",
    "statuses": "read"
  },
  "hook_attributes": {
    "active": false
  },
  "name": "caduceus-review",
  "public": false,
  "url": "https://github.com/jrpbuilds/caduceus"
}
```

### Field contract

| Field | Type | Increment 1 contract |
|---|---|---|
| `name` | string | Default `"caduceus-review"`; overridable via CLI flag |
| `url` | string | Required by GitHub; default `"https://github.com/jrpbuilds/caduceus"`, overridable |
| `public` | bool | Default `false` (single-owner safety); `--public` sets `true` for multi-owner installs |
| `hook_attributes` | object | Fixed `{"active": false}` with no `url` (polling only, no webhooks) |
| `default_events` | array | Fixed `[]` (no webhook event subscriptions) |
| `default_permissions` | object | Exact 6-key repository permission map below; zero org/account keys |
| `redirect_url` | omitted | Omitted by default in Increment 1 (no callback server or conversion exchange) |

### Adopted `default_permissions` invariants

| Key | Value | Reason |
|---|---|---|
| `checks` | `"write"` | Publish advisory `caduceus-review` check runs; read CI check runs |
| `contents` | `"read"` | Clone and fetch watched repositories via the git credential pipe |
| `issues` | `"read"` | Read PR conversation threads; **invariant: never `"write"`** |
| `metadata` | `"read"` | Installation and repository enumeration (required by GitHub) |
| `pull_requests` | `"write"` | PR discovery; publish/update sticky comments on `/issues/{pr}/comments` |
| `statuses` | `"read"` | Read legacy commit statuses for the CI gate |

No organization or account permissions are requested.

## CLI surface and emission format

The manifest emitter extends `caduceus setup` without altering the existing
config-skeleton behaviour of bare `caduceus setup [--dry-run]`:

- Invocation shape: `caduceus setup --github-app-manifest [--name NAME]
  [--url URL] [--public] [--output PATH]` (exact flag names finalized at
  implementation time; `--github-app-manifest` conflicts with writing the YAML
  config skeleton).
- Output: deterministic pretty-printed JSON written to stdout by default, or
  written atomically (`tmp` + rename) to `PATH` when `--output` is given
  (refusing to overwrite an existing file unless an explicit overwrite flag is
  passed).
- Offline and non-secret: zero network calls, zero secret material in output,
  and no requirement for `$CADUCEUS_CONFIG` or an existing config file.

## Single source of truth in Rust

The adopted permission set must live in one canonical Rust module — e.g.,
`src/github/app_manifest.rs` — and never be duplicated across CLI handlers,
config code, or tests:

```rust
pub enum PermissionLevel { Read, Write }

pub struct AppPermission {
    pub key: &'static str,
    pub level: PermissionLevel,
}

pub const REQUIRED_APP_PERMISSIONS: &[AppPermission] = &[
    AppPermission { key: "checks", level: PermissionLevel::Write },
    AppPermission { key: "contents", level: PermissionLevel::Read },
    AppPermission { key: "issues", level: PermissionLevel::Read },
    AppPermission { key: "metadata", level: PermissionLevel::Read },
    AppPermission { key: "pull_requests", level: PermissionLevel::Write },
    AppPermission { key: "statuses", level: PermissionLevel::Read },
];
```

All consumers derive from `REQUIRED_APP_PERMISSIONS`:

1. **Manifest serialization** builds `default_permissions` as a
   `BTreeMap<&'static str, &'static str>` directly from this slice so output
   key order is deterministic.
2. **Contract tests** pin the exact 6-key set, explicitly assert
   `issues == "read"` (never `"write"`), assert zero org/account keys, and
   snapshot the serialized JSON document.
3. **Future runtime checks** (such as comparing granted installation
   permissions against required scopes in `doctor` or tick diagnostics) read
   the same constant table so registration and runtime expectations cannot
   drift.

## Explicit non-goals (Increment 1)

- **No keygen or manifest conversion:** Increment 1 never calls
  `POST /app-manifests/{code}/conversions` and never generates, downloads, or
  persists private keys.
- **No callback server or browser flow:** no local or hosted HTTP listener, no
  OAuth redirect dance, and no browser launch.
- **No automatic installation or config mutation:** operators still install the
  App and configure `github_app:` manually.
- **No webhooks, `issues: write`, GraphQL, or SaaS multi-tenant onboarding:**
  all remain outside scope.
