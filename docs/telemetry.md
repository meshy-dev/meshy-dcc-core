# Usage telemetry

Meshy DCC Core reports its first start and sends anonymous daily counts to
Meshy's analytics service. They tell us which apps, connectors and skills
people use and where installs, imports and tool calls fail. It never sends what you work on.

## Turn it off

Any one of these turns it off:

| How | Scope |
|---|---|
| `meshy-dcc telemetry off` | Saved in `~/.meshy-dcc/settings.json` (`"telemetry": false`) |
| Settings → **Send anonymous usage statistics** in the window | Same setting |
| `DO_NOT_TRACK=1` | Environment of the CLI or gateway |
| `MESHY_DCC_TELEMETRY=0` | Environment of the CLI or gateway |
| A CI environment (`CI`, `GITHUB_ACTIONS`, `GITLAB_CI`, `BUILDKITE`, `CIRCLECI`, `TRAVIS`, `JENKINS_URL`, `TEAMCITY_VERSION`, `TF_BUILD`, `BITBUCKET_BUILD_NUMBER`, `CODEBUILD_BUILD_ID`, `DRONE`) | Detected automatically |

Turning it off also deletes the counts and any unsent days. The gateway reads
the environment it was started with, so after setting `DO_NOT_TRACK`, run
`meshy-dcc gateway daemon restart` (the saved setting needs no restart).
Development (debug) builds send nothing unless `MESHY_DCC_TELEMETRY=1`.

Other commands:

- `meshy-dcc telemetry status` shows whether telemetry is on, what turned it
  off, and the destination.
- `meshy-dcc telemetry preview` requires a running gateway. It never starts
  or restarts one. It shows the full request the gateway would build
  from its current state and the preview time, including the URL, headers and
  body. If today's rollup has already been sent and the queue is empty, the
  preview shows no request. Nothing is sent.
- `meshy-dcc telemetry on`
- `meshy-dcc telemetry reset`: a new random install ID; unsent data is deleted.

## First run

The first CLI command prints a one-time notice on stderr. The window shows a
banner until you click **OK** or **Turn off**. Both say what is collected, how
to turn it off, and link here.

## What is sent

The local gateway prepares one rollup per UTC day. A request can include
queued rollups from multiple days.

Every event name starts with `meshy_dcc_`.

### `meshy_dcc_daily_usage`

| Field | Meaning |
|---|---|
| `schema` | Payload version (`1`) |
| `window_hours` | Hours since the last rollup (24 on the first) |
| `cli_version`, `server_version` | Versions of the CLI that last ran and of the gateway |
| `os`, `arch` | For example `macos`, `aarch64` |
| `connectors` | Installed connectors: `dcc_type` and `version`, from the install receipts |
| `instances` | Live app instances at rollup time: `dcc_type`, `host_major` (for example `4` for Blender 4.5), `count` |
| `tool_calls_total` | Tool calls in the window |
| `tool_calls` | Per `dcc_type` × `skill` × `outcome`: `count`, and the `p50` / `p95` latency as a bucket (`<100ms`, `100-500ms`, `0.5-1s`, `1-5s`, `5-30s`, `30s-2m`, `>2m`). `outcome` is `ok`, `error`, `timeout` or `unknown`. At most 200 rows. |
| `searches` | `meshy-dcc search` runs |
| `bug_reports_sent` | Bug reports sent (the count only) |
| `agents` | Agent kinds the agent Skill was installed into (for example `claude-code`) |
| `window_opened` | Whether the window was opened |
| `service_mode` | Snapshot of the persistence setting at rollup time, configured to stay running (`daemon`) or exit when idle (`ephemeral`). This does not verify OS auto-start. |

`dcc_type` is one of the host types in the bundled catalog, otherwise `other`.
Versions that do not look like version numbers are sent as `other`.

#### How a tool call is counted

A successful call counts as `ok`. A failed call counts as `timeout` when the
result records a deadline or cancellation, or the skill returns a timeout code
or exception type. A host connection failure counts as `error`. Error messages
and tracebacks do not affect the outcome. A batch uses the results of the
failed items.

If a response is too large to store in full, the local trace keeps the timeout
signal. Other failures with recorded output count as `error`. Failures with
neither recorded output nor a timeout signal count as `unknown`.

#### When a skill name is sent

`skill` carries a skill's name only when the skill came with a connector or
from the marketplace; every other skill is sent as `custom`.

- **Connector skill.** The skill's folder lies inside the package folder an
  installed connector was extracted to. The install receipt records that
  folder (`package_dir`); the gateway asks the running app which folder it
  loaded each skill from, resolves symbolic links, `..`, Windows `\\?\` and
  short (8.3) names on both sides, ignores case on Windows and macOS (not on
  Linux), and requires the skill folder to be strictly inside the package
  folder, compared folder by folder (`pkg-old` is not inside `pkg`).
- **Marketplace skill.** Installed from the Meshy marketplace.
- **Everything else is `custom`**, whatever registered it: your own skill
  folders, project folders, `~/.meshy-dcc/<app>/skills`, a folder added in the
  window, or an explicit path that is not under a connector package. A folder
  that cannot be resolved counts as `custom`.

Only the names that qualify are kept (in `state.json`, so a name still counts
when the app is closed at rollup time). Folder paths are never kept or sent.

Not recognized, so their skills are `custom`:

- Blender. Its connector is a Blender extension that Blender itself unpacks
  into its own extensions folder, so the install receipt has no package folder
  to compare with.
- Connectors installed before the receipt recorded `package_dir`, until they
  are installed again (`meshy-dcc install`).
- An app that opens and closes between two hourly checks, since the gateway
  has to ask it while it runs.

### Imports and connector installation

Each detail row counts actions with the same UTC `activity_day`, `source`,
`dcc_type`, `outcome` and other dimensions. A report can include more than
one activity day. Older counters without a date use `unknown`. The count is in `value` and copied to `metadata.event_value`
as a string. Use either copy once. Numbered connector releases can include
`adapter_version`. Custom build labels are omitted.

Failures and cancellations can include `fail_stage`, `fail_reason` and
`raw_error`. Despite its name, `raw_error` is a short structured code such
as `cdn_http:404`, `exc:ValueError` or `install:DCC_PATH_REQUIRED`. It never
contains an error message, stack trace or command output.

Timed actions include `p50`, `p95` and `latency_buckets`. The last field is a
JSON array of seven counts in the order of the tool-call ranges above.
Actions without a measured duration omit all three fields.

**`meshy_dcc_webapp_imports`** covers the website (`webapp`), import links
(`link`) and local library (`admin_ui`). Up to 200 detail groups per UTC day.

- `phase=received` counts a new admission (`accepted`) or synchronous refusal
  (`rejected`) on the request arrival day. This includes blocked website
  import posts and oversized submissions. Preflight requests, job polling
  and retries returning an existing job add nothing. A refused submission
  creates no job, so a new attempt is evaluated separately.
- `phase=terminal` counts `ok`, `error` or `cancelled` on the completion day,
  even if the page closed. Invalid links and dismissed confirmations are
  link outcomes only. A job may finish on another day or never finish.
  Keep the two phases separate when counting imports.

**`meshy_dcc_connector_installs`** covers the window (`admin_ui`) and CLI
installs with `--execute` (`cli`). Up to 100 detail groups per UTC day.
Opening or cancelling the folder or app picker and declining a restart
count as `form_opened`, `form_cancelled` and `restart_declined`. The window
reports only the app type and action for these steps. A submission
(`submitted`) and its result (`ok` or `error` with `fail_reason`) count
separately. A timeout describes the wait for the installer, which may
still be running.

**When a limit is exceeded**, the most frequent groups are kept. One extra
row for that event and activity day has `truncated=true`, `dropped_groups`
and `dropped_count`. Its count equals the omitted actions. Adding that count
to the retained details recovers the full count. Its `totals` field is a JSON
object containing **all** counts before truncation, grouped by source, then
phase (imports only), then outcome. Use those totals alone for breakdowns
on a truncated day. Limits apply separately to each report.

### Lifecycle events

- `meshy_dcc_installed` marks the first gateway start with telemetry enabled,
  including after upgrading from a version without telemetry. It sends
  `server_version`, `os`, `arch` and `launch_mode` (`service` for a persistent
  gateway, `manual` otherwise). This snapshots the persistence setting at
  first start. It cannot verify successful OS auto-start. Upgrades from a
  version that recorded first start do not send it again. Installing the CLI
  alone sends nothing.
- `meshy_dcc_updated`: the gateway version changed since the last rollup.
  `from_version`, `server_version`, `os`, `arch`.

### Event payload

The request body contains an `events` array. Each event uses these fields.

| Field | Example | Notes |
|---|---|---|
| `eventName` | `meshy_dcc_daily_usage` | One of the event names described on this page |
| `time` | `1800000000000` | Time of this send attempt, in Unix milliseconds. Every event and the request's client-time header use the same time. |
| `value` | `12` | Count for each tool-call, import or connector installation row |
| `user.customIDs.dcc_install_id` | `ff812f9c-…` | Random install ID (UUID v4) in `~/.meshy-dcc/telemetry/install_id`. It stays separate from Meshy accounts, bug reports, and cloud OAuth/MCP requests. The event omits `userID`, `email`, `ip` and `userAgent`. |
| `user.appVersion` | `0.2.3` | Gateway version |
| `user.statsigEnvironment.tier` | `production` | |
| `metadata` | | The event fields described above, with each value stored as a string. Lists such as `connectors` are JSON text, and null values are omitted. |
| `metadata.event_value` | `"12"` | String copy of the top-level count for tool calls, imports and connector installations |
| `metadata.client_type` | `meshy_dcc` | |
| `metadata.rolled_up_at` | `2026-12-08T03:06:12.345Z` | Original rollup time in ISO 8601 UTC with milliseconds. Shared by all events in the rollup and retained on retry. |
| `metadata.meta` | `{"event_id":"…","schema_version":2}` | JSON text. `event_id` is a UUID v5 of the install ID, rollup UTC day, event name and row (including `activity_day` and `phase` where present). It stays the same on retry so duplicate deliveries can be recognized. |

For events queued by an older version, the gateway derives `rolled_up_at` from
the original `time` and keeps their `meta.schema_version` at `1`.

The `meshy_dcc_daily_usage` event omits `tool_calls`. Each row goes in its own
`meshy_dcc_tool_calls` event with `dcc_type`, `skill`, `outcome`, `p50`, `p95`,
`client_type`, `rolled_up_at` and `meta` in `metadata`, and the count in `value` and `metadata.event_value`.
The limit is 200 rows a day.

### Never sent

Tool arguments or outputs, file paths, project, scene or instance names,
instance, job or request IDs, prompts, search queries, host or computer names, user
names, import tickets, signed download links, OAuth tokens or API keys, Meshy account data.

## Where the numbers come from

- Tool calls: the call history the gateway already keeps for `meshy-dcc stats`
  (its SQLite store, plus the in-memory buffer).
- Instances: the gateway's live instance list. Connectors: the install receipts.
- Skill names: the folder each running app loaded a skill from (its own
  `get_skill_info`), checked against the package folders in the install
  receipts.
- Each observed import phase, connector installation action, search, bug
  report, agent install or window opening adds one line to
  `~/.meshy-dcc/telemetry/counters.log`, appended by the CLI or gateway. The CLI
  never touches the network for telemetry.

## Cadence and failures

The gateway sends the first-start event immediately, separately from the
daily usage count. It retries queued events on startup. It checks for today's
rollup after a 5-minute delay and then every hour. Each hourly check also
retries the queue, even if today's rollup has already been recorded.

The request has a 10-second timeout. If it fails (no answer, a server error,
408 or 429), the queued days stay in `~/.meshy-dcc/telemetry/state.json` for
retry. The queue holds up to 3 days and drops the oldest first. A successful
response or any other 4xx clears the queue. Failures are silent. Retries can
deliver the same event more than once. Nothing happens while no gateway runs.
A gateway started without the window (`--no-admin`) keeps no call history,
so its tool-call counts are zero.

## IP address and location

Meshy's analytics service uses the request's source IP address to record the
approximate city and country. It also records the `meshy-dcc/<version>` user
agent. The event payload omits `user.ip`.

## Testing

`MESHY_DCC_TELEMETRY_HOST` replaces the request host.
`MESHY_DCC_TELEMETRY_DELAY_SECS` sets the number of seconds before the first
rollup. Both are for tests only.
