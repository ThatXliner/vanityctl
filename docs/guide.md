# Operator guide

The complete installation, configuration and operations reference for vanityctl.
For a guided migration of an existing machine, start with [onboarding](onboarding.md).
See the [documentation index](README.md) for focused guides.

## Contents

- [Manual installation](#manual-installation) and [quick start](#quick-start)
- [Configuration and service types](#configuration)
- [Git deployments](#git-deployment-and-automatic-deploys) and [DNS](#dns-integration)
- [CLI and API](#cli-and-api) and [agent integration](#ai-agent-integration)
- [Troubleshooting](#troubleshooting), [limitations](#project-status-and-limitations) and [development](#development)
- [Design rationale](#why-rust) and [architecture](#current-architecture)

## Why Rust

Rust provides a small, low-overhead single binary; reliable typed configuration;
strong process and concurrency primitives; and mature CLI, YAML, and HTTP libraries.
It also makes it practical for `hostd`, the CLI, and the embedded UI to share one
model without requiring a runtime such as Node.js on the managed machine.

## Not Kubernetes

vanityctl assumes one machine. It has no nodes, pods, replica sets, cluster network,
distributed scheduler, or consensus layer. Docker still runs containers, Compose
still describes multi-container applications, and launchd still supervises native
processes. vanityctl is the boring layer above them that owns machine-level intent.

Use Coolify for a self-hosted app PaaS, Portainer for container administration, PM2
for application processes, or Kubernetes for distributed orchestration. vanityctl's
niche is a version-controlled whole-machine registry spanning all those workload
shapes without turning everything into a container.

For a detailed feature comparison and discussion of Coolify, Portainer, PM2,
Docker Compose, launchd/systemd, CasaOS, Umbrel, Kubernetes, and shell scripts, see
[How vanityctl differs from existing tools](comparison.md).

## Current architecture

```text
~/.vanityctl/config.yaml + services/*.yaml
                    |
                  hostd
       +-------------+------------+------------+
       |             |            |            |
 Docker/Compose   launchd      Git deploys   Cloudflare DNS
       |             |            |            |
       +-------------+------------+------------+
                    |
        localhost HTTP/JSON + SSE
             +-------------+
             |             |
         vanityctl      dashboard
```

`hostd` alone performs orchestration. The CLI and dashboard consume its API. See
[the V0 architecture](architecture.md) for ownership and safety boundaries.

## Manual installation

Requirements:

- macOS (native processes/jobs use launchd)
- Rust 1.88 or newer to build from source
- Docker Desktop or another compatible Docker engine for Docker workloads
- Git for source-backed services

```console
git clone https://github.com/ThatXliner/vanityctl.git
cd vanityctl
cargo install --locked --path .
export PATH="$HOME/.cargo/bin:$PATH"
vanityctl install --start --codex-skill
```

Cargo installs both `hostd` and `vanityctl`. The install command creates a private
loopback API configuration/token, the user `hostd` launch agent, and an optional
Codex operations skill. It starts hostd, preserves existing configuration and a
compatible existing agent, and does not apply or restart managed workloads.
`CODEX_HOME` selects the Codex skill destination when set. A conflicting
user-written skill or agent is preserved with an actionable error.

For evaluation without launchd, omit the install command and run hostd manually
after configuring the registry:

```console
RUST_LOG=hostd=info hostd
```

When upgrading, install both binaries into the same directory already on your
PATH. `vanityctl install` preserves an already-loaded daemon; reload only hostd
to use the new binary (`launchctl kickstart -k gui/$(id -u)/dev.vanityctl.hostd`).
This does not restart its managed workloads. Do not replace a custom agent that
uses a different executable or configuration without reviewing it.

## Quick start

After installation, add your service fragments to the machine registry. On a
fresh host you can start from the examples (preserve the generated API block):

```console
mkdir -p ~/.vanityctl/services
cp examples/machine/services/*.yaml ~/.vanityctl/services/
vanityctl config validate
```

In another terminal:

```console
vanityctl doctor
vanityctl agent-context SERVICE --json
vanityctl up SERVICE
vanityctl status
vanityctl dashboard
```

`vanityctl dashboard` prints the local dashboard URL (by default
<http://127.0.0.1:7788>). `apply` is idempotent: unchanged launchd definitions and
matching managed Docker container configuration are left alone. Compose `up -d` is
delegated to Compose, which performs its own reconciliation.
`vanityctl up NAME` reconciles only that service and always lets Compose re-read
its environment files. `start NAME` resumes existing resources; it does not create
missing Compose containers. Global `apply` still reconciles the entire registry.

## Configuration

The default root is `~/.vanityctl`:

```text
~/.vanityctl/
├── config.yaml             # main desired state; safe to version-control
├── services/               # optional service fragments; safe to version-control
├── plugins/cache/          # pinned third-party plugin checkouts; do not edit
├── generated/              # owned launchd artifacts
├── logs/                   # service, job, and deployment logs
└── state/state.json        # observations and bounded history
```

Set `VANITYCTL_CONFIG=/path/to/infra/config.yaml` to use a checked-out infrastructure
repository elsewhere. Add `state/`, `logs/`, `generated/`, and `plugins/cache/` to that repository's
`.gitignore`. The main file and every fragment use strict parsing: misspelled or
unknown fields fail validation instead of being ignored.

A complete single-file registry is available at
[examples/full-config.yaml](../examples/full-config.yaml). A minimal container is:

```yaml
version: 1
services:
  minecraft:
    type: docker
    image: itzg/minecraft-server
    ports: ["25565:25565"]
    volumes: ["~/data/minecraft:/data"]
    environment:
      EULA: "TRUE"
    restart: always
```

Reusable integrations can be declared as version-pinned, data-only plugins. The
built-in standard library starts with `supabase-selfhost`; local directories and
immutable Git commit sources are also supported. Plugins resolve to ordinary
services without install-time extension code. A plugin may also materialize one
commit-pinned upstream application repository into a missing or empty directory. See
[Declarative plugins](plugins.md).

### Docker

`type: docker` supports an existing `image` or a `build` block, ports, bind/named
volumes, environment variables, `env_file`, command/arguments, and Docker restart
policies. Managed containers are named `vanityctl-<service>` and labeled with an
ownership marker and configuration hash. A changed Dockerfile workload builds the
new image before the old managed container is replaced. Persistent volumes are never
deleted by `apply`.

```yaml
billion:
  type: docker
  directory: ~/services/billion
  build:
    dockerfile: Dockerfile
    context: .
    args:
      APP_ENV: production
  ports: ["3000:3000"]
  env_file: ~/secrets/billion.env
  restart: unless-stopped
```

### Compose

Compose remains responsible for its application's internal topology:

```yaml
immich:
  type: compose
  directory: ~/services/immich
  files:
    - compose.yaml
    - compose.production.yaml
```

vanityctl runs the matching `docker compose` lifecycle and log commands from that
directory. File order is preserved for every command. The singular `file:` key is
still accepted for existing configurations, but new configurations should use
`files:`. Relative paths resolve from `directory`; validation fails before mutation
if any file is missing or unreadable.

`vanityctl pull immich` and `vanityctl build immich` expose Compose's corresponding
operations. A Git deployment pulls and builds before replacing the running stack.
Repeated `apply` calls skip unchanged Compose projects; changes to any configured
Compose file invalidate the reconciliation fingerprint.
For changes to `.env` or referenced environment files, use `vanityctl up NAME`.
It delegates the fully resolved comparison to Compose rather than skipping on
the Compose YAML fingerprint alone, and preserves every configured overlay.

### Native processes

```yaml
local-llm:
  type: process
  directory: ~/services/llm
  command: ./serve.sh
  args: ["--port", "11434"]
  restart: always
  throttle_interval: 30
  process_type: background
  env_file: ~/.config/vanityctl/secrets/local-llm.env
```

On macOS, `apply` generates an owned `dev.vanityctl.<name>` plist beneath
`~/.vanityctl/generated/launchd` and bootstraps it into the current user's launchd
GUI domain. stdout and stderr go to `~/.vanityctl/logs/<name>.log`. vanityctl refuses
to overwrite a generated-path file that lacks its ownership marker.

`command` is executed directly, not via an implicit shell. Use an explicit script
or `/bin/sh` plus arguments if shell behavior is actually needed.
Native `env_file` inputs must be private (`chmod 600`). Optional launchd tuning also
includes `run_at_load`, `restart: on-failure`, `low_priority_io`, and
`resource_limits.open_files`.

Existing user LaunchAgents require an explicit, dry-run-first ownership handoff:

```console
vanityctl adopt launchd com.example.worker --as worker
vanityctl adopt launchd com.example.worker --as worker --execute
```

See [Adopting an existing launchd service](launchd-adoption.md) for the
supported plist shape, duplicate-process protection, rollback, and limitations.

### Scheduled jobs

```yaml
scraper:
  type: job
  directory: ~/services/scraper
  command: ./scrape.sh
  schedule: "0 4 * * *"
  run_at_load: true # run at login, then follow the schedule
```

V0 compiles exact daily times (`0 4 * * *`) and minute intervals
(`*/30 * * * *`) to launchd. Other cron shapes fail with a clear validation/apply
error rather than silently changing semantics. Manual runs record start time,
duration, exit code, and a log file:

```console
vanityctl jobs
vanityctl run scraper
vanityctl history scraper --json
vanityctl disable scraper
vanityctl enable scraper
```

Enable/disable is a runtime override. `vanityctl apply` restores the declarative
`enabled` value from YAML.

## Git deployment and automatic deploys

vanityctl deploys a service from a Git branch by itself. Don't write a watcher
script, a `while true` loop, a launchd job or a cron entry that fetches, resets
and restarts. Use `deploy init` instead.

### Set up a deploy with `deploy init`

To give a registered service an automatic deploy, run `deploy init`. It prints
a plan and changes nothing:

```console
vanityctl deploy init web --repo git@github.com:me/web.git --build "pnpm build"
```

Review the plan, then run the same command with `--execute`. It edits the file
that declares the service, keeps a copy of the old file in
`~/.vanityctl/backups/`, and reloads the registry to prove the edit is valid.
hostd starts polling within about 30 seconds and does not need a restart. To
deploy right away, run `vanityctl deploy web`.

The plan checks these things before it writes anything:

- The service is registered, valid and not generated by a plugin.
- The service has a `directory`. That directory is the service's one Git
  checkout. No other Git-deployed service may use it.
- `git ls-remote` can resolve the branch from this host.
- The directory is empty, or a clean checkout of the same repository. Every
  deploy runs `git reset --hard`, so `deploy init` refuses a checkout that has
  uncommitted changes, commits that are not on `origin`, or tracked database
  files (`*.db`, `*.sqlite`).
- A process service names its restart behavior (see the next section).

The plan also warns when untracked data sits inside the checkout, when a Docker
volume mounts a path inside it, and when a hand-written deploy loop already
serves the service. Deploys never delete untracked files, but keep databases and
uploads outside the service directory so that no Git operation can reach them.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--repo URL` | required | Git URL this host can fetch |
| `--branch NAME` | `main` | Branch to deploy |
| `--interval DURATION` | `60s` | How often hostd runs `git ls-remote` |
| `--manual` | off | Configure the source without polling. Deploy with `vanityctl deploy NAME`. |
| `--before CMD`, `--build CMD`, `--after CMD` | none | Hook commands. Each flag can repeat. |
| `--restart always\|never\|when-changed` | required for `process` | What a deploy does to a running process |
| `--watch PATH` | none | With `when-changed`: a file or directory, relative to the checkout |
| `--execute` | off | Write the configuration |

### Docker and Compose deploys

```console
vanityctl deploy init billion --repo git@github.com:ThatXliner/billion.git \
	--before "pnpm install --frozen-lockfile" --build "pnpm build"
```

This writes:

```yaml
billion:
  type: docker
  directory: ~/services/billion
  build: { dockerfile: Dockerfile }
  source:
    type: git
    repo: git@github.com:ThatXliner/billion.git
    branch: main
  deploy:
    auto: true
    trigger: { type: poll, interval: 60s }
    before: [pnpm install --frozen-lockfile]
    build: [pnpm build]
```

A Docker deploy rebuilds the image and replaces the container. A Compose deploy
runs `pull`, `build` and `up -d`.

### Native process deploys

A process deploy rebuilds the checkout and re-applies the launchd plist. It
does not restart the running process unless `deploy.restart` says so. Choose one
value:

- `always` restarts the process after every successful deploy.
- `never` leaves the process running. It picks up the new code at its next start.
- `when-changed` restarts the process only when a watched file or directory
  differs from the code the process last started with. Use it for servers with
  live sessions, such as a game server that must not drop matches for a change
  to static files. If a restart fails, the next deploy or `--retry` restarts it.

```console
vanityctl deploy init game --repo git@github.com:me/game.git \
	--build "npm ci" --build "npm run build" \
	--restart when-changed --watch server --watch src/net/rules.json
```

This writes:

```yaml
game:
  type: process
  directory: ~/Developer/game
  command: /opt/homebrew/bin/node
  args: [server/index.js]
  restart: always
  source:
    type: git
    repo: git@github.com:me/game.git
    branch: main
  deploy:
    auto: true
    trigger: { type: poll, interval: 60s }
    build: [npm ci, npm run build]
    restart:
      when-changed: [server, src/net/rules.json]
```

`deploy.restart` is valid only for `type: process`. Without it, a process
deploy never restarts the process, and `doctor` reports an advisory.

The restart happens after the `build` hooks and before the `after` hooks.
Put every step that produces or publishes what the restarted process runs in
`build`. Use `after` only for checks that run against the restarted process.

### How a deploy runs

A deploy fetches the configured branch, checks out its exact remote commit,
runs the `before` and `build` hooks, reconciles the workload, applies
`deploy.restart`, runs the `after` hooks, and records a deployment entry and a
log. Hooks run with `/bin/sh -lc` in the service directory. The running service
is not stopped before the hooks and the Docker build succeed.

```console
vanityctl deploy billion
vanityctl deploy billion --retry
vanityctl deploy history billion --json
vanityctl deploy logs billion
vanityctl deploy auto-disable billion
```

Polling uses `git ls-remote` and continues during a deploy. When a poll or a
manual deploy sees a newer branch tip, hostd stops any running `before` or
`build` hook and its process group. If a Git command is running, hostd lets it
finish or reach its timeout, then skips the remaining build steps. Once
workload reconciliation begins, it finishes publishing, including any restart
and `after` hooks, before the next deploy starts. hostd keeps only the latest
pending commit for each service.

Before updating the checkout, hostd removes and logs stale lock files in its
`.git` directory that a timeout or crash may have left behind. The deploy
directory belongs to vanityctl. During a deploy, run manual Git commands in a
separate checkout so hostd can safely clean up these locks.

Deploy history records the stopped deploy as `superseded`, with the replacement
commit in `supersededBy` and in the log. Status shows the latest completed
deploy's outcome. A superseded commit remains eligible for deployment. A
failed commit requires `--retry` or a newer push. If the remote lookup fails,
hostd logs an event and tries again on the next poll.

hostd runs Git without a terminal. Once the checkout exists, `git ls-remote`
runs inside it, so the checkout's own Git settings apply. For a private
repository, configure a credential helper that never prompts. One option is
`git config credential.helper store` with the token in `~/.git-credentials`.
The macOS `osxkeychain` helper can wait on a keychain dialog that nobody
answers. vanityctl stops `git ls-remote` after 60 seconds and `git clone` or
`git fetch` after 15 minutes, records the failure, and polls again later.

`auto-enable` and `auto-disable` are runtime overrides. `apply` restores
`deploy.auto` from YAML. The webhook and GitHub trigger types are reserved in
the model. V0 rejects them until signature verification and repository and
branch checks are complete.

### Find hand-written deploy loops

`vanityctl doctor` lists `advisories`. They don't affect `healthy`. An advisory
names a registered process service or a user LaunchAgent whose script runs a Git
fetch, pull or reset together with a restart, and that points at a registered
service. `agent-context NAME --json` shows the same findings under
`handRolledDeployers`. After the built-in deploy works, remove the loop.

## DNS integration

Cloudflare credentials are referenced by a private file (recommended for `hostd`)
or an environment variable and never returned by `describe`, JSON status, or the
dashboard:

```yaml
dns:
  provider: cloudflare
  credentials: ~/.config/vanityctl/cloudflare-token
  dynamic:
    - billion.example.com
    - mc.example.com
```

```console
vanityctl dns status
vanityctl dns records --json
vanityctl dns reconcile
```

Each `dynamic` hostname means an unproxied `A` record following this machine's
public IPv4 address. vanityctl discovers the matching Cloudflare zone and uses a
five-minute interval by default. The expanded `zone_id`, `token_file`/`token_env`,
`interval`, and `records` form remains available for uncommon record types and
provider settings.

The reconciler resolves the public IP only when checking, compares desired records
with provider state, and writes only drifted records. Registrar operations, email
DNS, DNSSEC, nameserver migration, and general Cloudflare administration are out of
scope.

DNS desired state and reconciliation remain part of the control plane. Providers
are adapters, so another provider can be added without turning dynamic DNS into a
generated shell job.

## CLI and API

```text
vanityctl list [--json]
vanityctl status [SERVICE] [--json]       (alias: ps)
vanityctl describe SERVICE [--json]
vanityctl start|stop|restart SERVICE
vanityctl pull|build SERVICE              (Compose services)
vanityctl logs SERVICE [-f] [--lines N]
vanityctl apply
vanityctl apply --dry-run
vanityctl plugin [list|library]
vanityctl plugin describe INSTANCE
vanityctl deploy SERVICE [--retry]
vanityctl deploy init SERVICE --repo URL [--execute]   (see Git deployment)
vanityctl deploy history|logs SERVICE
vanityctl deploy auto-enable|auto-disable SERVICE
vanityctl jobs
vanityctl run SERVICE
vanityctl history SERVICE [--json]
vanityctl enable|disable SERVICE
vanityctl doctor [--json]
vanityctl config validate
vanityctl dns [status|records|reconcile]
vanityctl agent-context
vanityctl dashboard
```

A registry entry can point at something that is missing on this machine, such
as a deleted Compose directory, an unreadable Compose file, or an `env_file`
that is missing or not private. vanityctl sets only that service aside as
invalid. Every other service keeps working. `list` and `status` show the invalid
service with its reason, commands on it fail with that reason, and `apply`
reports it as an error. `config validate` and `doctor` report every such problem
and fail until it is fixed. When the file or directory appears again, the service
is valid on the next command. Errors in the configuration itself, such as bad
YAML, duplicate service names, or an invalid schedule, still stop every command,
because vanityctl cannot tell what was meant.

The daemon API includes `/api/services`, per-service lifecycle/log/deployment routes,
`/api/jobs`, `/api/system`, `/api/events`, `/api/events/stream`, `/api/dns`, and
`/api/agent-context`. API errors are JSON. The browser dashboard is embedded in
`hostd`, refreshes machine state, offers workload-appropriate restart/run actions,
and shows redacted configuration and recent logs.

The API binds to `127.0.0.1:7788` by default. Configure `api.token_env` or
`api.token_file` to require a bearer token. For a public status dashboard while
keeping machine controls private, enable the explicit read-only allowlist:

```yaml
api:
  token_file: ~/.vanityctl/api-token
  public_read_only: true
```

This exposes status, host resource usage, jobs, activity, and DNS status. Logs,
configuration, agent context, and every mutating route remain authenticated. A
non-loopback listener still requires a token source. Do not assume a LAN is trusted.

The dashboard reports host CPU and RAM usage and, on Apple Silicon Macs, GPU
utilization and GPU-associated system memory when the graphics driver publishes
those counters. Docker and Compose rows report CPU and RAM; Compose values are
aggregated across the project's running containers.

## AI-agent integration

Stable JSON output and a redacted description keep agents from rediscovering deploy
instructions or exposing secrets:

```console
vanityctl list --json
vanityctl status --json
vanityctl describe billion --json
vanityctl agent-context billion --json
vanityctl discover billion --json
vanityctl agent-context > /tmp/vanityctl-context.md
```

A useful machine-level `AGENTS.md` is:

```markdown
All services on this machine are managed through vanityctl.
Do not manually start, kill, or replace managed workloads.
Before changing deployment behavior, run `vanityctl describe <service> --json`.
Use `vanityctl status`, `logs`, `restart`, and `deploy` for operations.
```

`vanityctl install --codex-skill` installs the canonical
[operations skill](../skills/vanityctl/SKILL.md). On a separate coding-agent client,
copy that skill into the client's Codex skills directory too; run the commands
over the target host's existing SSH alias. The skill is discoverable in subsequent
sessions. [Agent workflows](agent-workflows.md) explains the short command
sequence for discovery, configuration changes, deployment and verification.

`agent-context NAME --json` emits focused, versioned metadata and command arrays
without probing every backend or exposing environment values, source URLs or
command arguments. `discover [QUERY]` inventories Docker/Compose metadata and
installed launchd labels, showing registered names where known. It never imports,
starts or rewrites resources. Discovery and agent context remain token-protected
even when the dashboard's public read-only mode is enabled. Installed plists may
be legacy/stopped definitions; verify ownership and status before adoption.

## Troubleshooting

- **Cannot reach hostd:** start `hostd`; confirm its logged listen address and that
  `VANITYCTL_CONFIG` is the same in both shells.
- **Docker check fails:** start Docker Desktop and run `vanityctl doctor` again.
- **launchd service is stopped:** inspect `vanityctl logs <name>` and
  `vanityctl status <name> --json`, then rerun `apply` after fixing configuration.
- **A process keeps running old code after a deploy:** set `deploy.restart`. See
  [Native process deploys](#native-process-deploys).
- **Deploy will not retry a commit:** inspect `vanityctl deploy logs <name>`, fix the
  cause, and explicitly run `vanityctl deploy <name> --retry`.
- **Config reports an unknown field:** correct the spelling. Strict schema errors are
  intentional.
- **DNS credential missing:** use a mode-`600` `dns.token_file`, or export the
  variable named by `dns.token_env` in the `hostd` environment. The value belongs
  outside version control.

## Project status and limitations

V0 is macOS-first. Linux/systemd is an architectural extension point but is not yet
implemented. Current limitations include: a deliberately small launchd cron subset;
no health-check schema or readiness gate; no blue/green port switching; no webhook
receiver; best-effort CPU/RAM metrics for Docker and
native PIDs; polling-based rather than push-based live logs; a read-only config UI;
and launchd-only daemon installation. Compose reconciliation inherits Compose's own
idempotence. State uses a bounded atomic JSON file, which is appropriate for one
host but may move to SQLite as history/query volume grows.

The next reliability milestones are systemd, readiness checks, webhook signature
verification, richer job next-run
calculation, and end-to-end macOS integration fixtures.

## Development

```console
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
cargo build --release
```

Tests use injected command runners and temporary roots, so they do not modify real
launchd jobs, containers, source directories, or DNS records.

Licensed under the MIT License.
