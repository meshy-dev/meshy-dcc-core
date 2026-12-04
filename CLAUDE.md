# Project guidance

## Scope and current stage

`meshy-dcc-core` is a public Meshy product repository (`meshy-dev/meshy-dcc-core`),
checked out on its own. Version 0.3.0: one version line for crates, the Python
wheel and the product.

The code began as a fork of an MIT-licensed project and has fully diverged
from it. There is no upstream to track: no patches, no shared names, no
compatibility with other runtimes. Keep `LICENSE` and `NOTICE` intact; they are
the only required attribution.

Read `docs/plan.md` before proposing changes; it lists the confirmed direction,
DCC scope and phases.

On a Windows machine, start from `docs/windows-validation.md`: the Windows test
plan, and the results of each Windows round at its end.

Start new work by inspecting context and stating the intended change and checks.
A planning request authorizes a plan; implement when the user requests it.

Agent-facing entries include Core's native MCP gateway and the `meshy-dcc`
CLI (built from `crates/meshy-dcc`) with `skills/meshy-dcc/SKILL.md`. Their
software preparation and project lifecycle use shared application services.
Core owns its first-party OAuth 2.1 public client (`crates/meshy-dcc-cloud`,
`client_id = "meshy-dcc"`), stateless Hosted MCP consumption (`mcp.meshy.ai` /
`mcp.meshy.cn`), and allowlisted Meshy CDN asset transfer for Send To and
`meshy-dcc import`. Core still does not duplicate Meshy business REST APIs,
billing, or generation task orchestration.

The Node.js prototype 0.3.30 lives on the local branch
`archive/js-prototype-0.3.30` as a behavior reference only; do not revive the JS
code. Some of its constraints came from test-environment problems, so re-check
each one on a real host before porting it as a Rust test.

## Naming and scope

- Everything is Meshy-named: the CLI crate `meshy-dcc` and the other crates
  `meshy-dcc-*`, Python package
  `meshy_dcc_core`, environment variables `MESHY_DCC_*`, registry and state
  under `meshy-dcc`, gateway port 19765.
- Host adapters are Meshy-owned and live together in one repository,
  `meshy-dev/meshy-dcc-adapters` (a directory per host, its own version line
  and releases tagged `<host>-v<version>`), each built against this repo's
  `meshy_dcc_core` wheel. Never release an adapter from this repository: its
  GitHub `releases/latest` must stay core's. The bundled catalog
  (`meshy-dcc-catalog.yml`) lists only Meshy adapters; an entry stays
  `not_available` until its build is published.
- Other hosts reach users as opt-in Meshy marketplace packages, built the same
  way when someone needs them; add hosts to the bundled catalog only when the
  user decides.
- Folding the webapp's Send To into core is planned (`docs/plan.md`, R4). Until
  then the Meshy Send To plugins stay separate; take only their import rules and
  host-side processing logic (as Meshy skill packs), not their transport code.

## Design constraints

- Keep host-specific installation, launch, main-thread dispatch and API behavior
  in adapters. Do not add per-host branches to common routing.
- Route every call to a concrete live instance and project/scene context.
  Never pick the first process or fail over to another instance.
- A live process or endpoint does not establish readiness, and an accepted
  command does not establish that the scene changed. Read back after writes.
- Preserve user scenes and files, reject path and symlink escapes, protect
  credentials, and report unknown outcomes instead of replaying mutations.
- Core's cloud surface (`crates/meshy-dcc-cloud`) is limited to first-party
  OAuth 2.1 (`client_id = "meshy-dcc"`), stateless Hosted MCP calls, and
  allowlisted Meshy CDN downloads. Do not duplicate Meshy business REST APIs,
  billing logic, or a second credential store; protect stored tokens with `0600`
  permissions, single-flight refresh locking, and redacted `Debug` output so
  secrets never enter logs, bug reports, or telemetry.
- The bundled `polyhaven-assets` skill uses HTTPS only for the allowlisted
  public Poly Haven API (`api.polyhaven.com`) and asset CDN hosts
  (`dl.polyhaven.org`, `cdn.polyhaven.org`). Requests send only the asset
  category, validated asset ID, resolution, and format as needed to select
  and fetch an asset. Search text is filtered locally. Requests carry no
  user or device identifiers.
- Besides installs, updates, Hosted MCP calls, allowlisted CDN downloads and
  the Poly Haven requests above, two things leave the machine. A bug report,
  sent only when the user runs `meshy-dcc report --yes` (or clicks **Send** in
  the window) after seeing it;
  its intake (`scripts/reports/`) holds no GitHub credentials. And anonymous
  usage telemetry (`docs/telemetry.md`): on by default, off with
  `meshy-dcc telemetry off`, `DO_NOT_TRACK=1`, `MESHY_DCC_TELEMETRY=0` or in
  CI. The gateway posts one aggregate rollup a day to Meshy's PostHog and
  Statsig (the `SINKS` list in the telemetry module; each tracked on its own):
  counts, versions, OS, host types and known skill names only, never arguments,
  outputs, paths, scene/project/instance names, IDs, OAuth tokens or prompts.
  The CLI only appends local counters. Its random install ID never goes into a
  bug report or cloud auth requests. Any new field must be added to
  `docs/telemetry.md` and the leak test in
  `crates/meshy-dcc-gateway/src/gateway/telemetry.rs`.
- Only list OS × host × adapter combinations in the support matrix after a real
  host check passes; a mock or loopback fixture is not host support.

## Verification and Git

Toolchain: Rust `1.95.0` (edition 2024). Focused checks:

```sh
cargo build -p meshy-dcc
cargo test -p meshy-dcc
```

Real-host checks start only test-owned projects and processes and never touch an
existing user project. Private development records live in the ignored
`docs/local/`; never force-add them, and keep local absolute paths, instance
UUIDs and private task logs out of tracked files.

Use the authenticated `gh` CLI for GitHub operations. Local commits are allowed;
do not push, publish, open PRs or change repository visibility unless the user
explicitly asks for that task. `main` takes changes only through pull requests
with squash merge.

The repository is public. Commit messages, PR titles and bodies, code comments,
tests and docs carry no internal ticket IDs, private repository or backend
names, internal hosts or people, and no AI attribution lines.
