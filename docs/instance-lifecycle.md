# Instance launch ownership

`meshy-dcc start-instance` launches or reuses one exact project-bound instance.
Its JSON result separates `ready`, `launched`, `reused` and `owned`, and includes
the operation ID, instance ID, host PID and project. Readiness is separate from
process liveness; installation success does not establish either.

## Refused input and unknown outcomes

When Core refuses a project path, `start-instance` exits **2** (`INVALID_INPUT`).
It skips gateway auto-start and creates no launch record. Read `category`,
`reason` and `input` on stdout or in `error.details` on stderr. The category is
`invalid_input`. The legacy `blocking_state` remains `project_not_found`.

| `reason` | What to change |
| --- | --- |
| `project_not_found` | Choose an existing project folder or create the project first. |
| `project_not_directory` | Choose the folder that contains the scene file. |
| `project_inaccessible` | Check permissions and symbolic links. |
| `project_not_absolute` | Pass an absolute path (MCP only). |

For example, a scene file gives `{"field":"project","expected":"existing_directory"}`
in `input`. MCP `lifecycle` returns the same fields with `not_admitted: true`.
The CLI report retains the requested path. The refusal message omits it.

A launch or reuse that times out waiting for registration or readiness exits
**3** (`UNAVAILABLE`). Both `category` and `reason` are `outcome_unknown`.
`retryable` is false. Follow `next_action` on stdout to list instances or wait
for the exact registered instance with the original readiness requirements.
Run the suggested command on the launch machine. It reads that machine's
registry even if a remote gateway profile is selected. Seeing a late registration
in the list does not establish ownership. If Core cannot verify ownership for
`stop-instance`, ask the user to save and close the app manually.

When a previous launch is still pending, `converged_on_operation_id` identifies
that launch. Check the app before starting it again. A timeout waiting for an
app to close also suggests listing instances, without claiming a new launch.

Known blockers keep their own actions. For `host_restart_required`, ask the
user to save work and restart the app. For `ambiguous_instance`, select the
exact instance. Their existing `blocking_state` values remain `restart_required`
and `ambiguous_reuse`, respectively.

## Launch ownership in the inventory

For local inventory, including a loopback gateway, `meshy-dcc list` adds an
optional `launch` object to each instance row:

```json
{"operation_id":"<original-operation-uuid>","owned":true,"launched":true}
```

Core derives this projection from its original launch receipt and a live local
registry snapshot. The full instance ID, host PID, DCC type and bound project
must match, and the original receipt must record an owned launch. Missing,
unreadable, stale or mismatched evidence omits `launch`; absence does not mean
that a host cannot be used. Remote inventory cannot grant local ownership.
Clients can rebuild this view after restarting without copying Core's receipt
store or maintaining a second instance registry.

Native MCP lifecycle operations also preserve caller origin and may produce
derived Session associations for an exact reused instance. See the
[shared lifecycle contract](session-lifecycle.md) for admission handles,
reconciliation, origin fields and the distinction between association and ownership.

To request a safe stop, pass the returned operation ID to
`meshy-dcc stop-instance --operation-id <id>` and retain the exact instance ID.
Core revalidates ownership and invokes the adapter's advertised stop hook.
An accepted stop is not proof of process exit: read the inventory again.
Unsaved work may cause the adapter to refuse; save it in the host before
retrying. `--discard-unsaved` requires authorization to lose unsaved changes.

## A host that never registered

If a project launch times out before registration, keep the original operation
ID. The app may still be running. Follow the read-only `next_action` to check
inventory. Do not repeat the launch. The timeout report and any later start
that waits on the same launch include a snapshot like this one.

```json
{"schema_version":1,"operation_id":"<original-operation-uuid>",
 "state":"awaiting_registration","reason":null,"pid":4242,"instance_id":null,
 "can_close":false,"unsaved_work":"unknown","message":"..."}
```

MCP `lifecycle` with `operation` or `wait` refreshes the original launch's
top-level `recovery`. Its saved `result.recovery` describes the timeout.

| State | What to do |
| --- | --- |
| `awaiting_registration` | Check `meshy-dcc list` again. If `reason` is `host_restart_required`, save your work and restart the app yourself. |
| `registered` | Check readiness for the exact `instance_id`. A verified connector can now handle a safe-stop request. |
| `exited` | The recorded process is gone or its PID has been reused. Check for any open app before considering another launch. |
| `ownership_unverified` | Evidence is missing, conflicting or ambiguous. Ask the user to inspect the app and save and close it themselves. |

A late match requires one live row with the same DCC type, original operation
ID and canonical project directory. Core checks the launched PID, process
start time, executable and launch marker. If Core started a sidecar and its row
names a separate host, that host must be a live direct child that inherited
the launch marker. Watching an existing app grants no ownership.

An ambiguous match reports `ambiguous_instance`. Reading inventory or status
never claims a row or sends a stop. If the controller exited before it could
record a timeout, a verified registration can still be recovered once the
project lock is free. For a reused instance, keep the original launch ID in
`converged_on_operation_id` for any authorized stop.

Core never signals the process. Without a verified connector, even
`stop-instance --operation-id <id> --discard-unsaved` refuses. After a match,
the original ID can request the connector's normal safe stop. The connector
may refuse, including when it cannot detect unsaved work. There is no portable
way to request a save dialog. To keep work, save and quit in the app itself.

The existing local registry stores `start-instance/<operation-id>.json` and
a project index. Records include project and executable paths, persist across
restarts and have no automatic expiry. The recovery view adds no paths or
environment values. The records are excluded from telemetry and bug reports.
A projectless start has no project launch receipt or recovery view.
