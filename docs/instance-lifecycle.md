# Instance launch ownership

`meshy-dcc start-instance` launches or reuses one exact project-bound instance.
Its JSON result separates `ready`, `launched`, `reused` and `owned`, and includes
the operation ID, instance ID, host PID and project. Readiness is separate from
process liveness; installation success does not establish either.

## Refused input and unknown outcomes

Two kinds of failure carry a `category`, so a client can tell them apart without
reading the message:

| `category` | `reason` | Meaning | What to do |
| --- | --- | --- | --- |
| `invalid_input` | `project_not_found` | Nothing exists at the project path | Ask for an existing project folder |
| `invalid_input` | `project_not_directory` | The path is a file, such as a `.blend` | Ask for the project folder, not the file |
| `invalid_input` | `project_not_absolute` | The path is relative (MCP only) | Pass an absolute path |
| `invalid_input` | `project_inaccessible` | The path cannot be read | Check its permissions |
| `outcome_unknown` | `outcome_unknown` | The app runs, or was started, but was not seen ready in time | Follow `next_action`; do not start it again |

With `invalid_input` nothing was started: no app, no gateway and no operation
record. `input` names the argument to change and what it has to be, for example
`{"field":"project","expected":"existing_directory"}`. The same request is
refused again until it changes.

With `outcome_unknown` the app may still be loading. `retryable` is false and
`next_action` only observes: `list` while no instance has registered, or
`wait-ready` for the instance that has. Start again only once the app is known
to be closed. Other failures have no `category`; `blocking_state` names their
cause.

| Where | `invalid_input` | `outcome_unknown` |
| --- | --- | --- |
| CLI stdout | The report, with `category`, `reason`, `input` | The report, with `category`, `reason` |
| CLI stderr and exit status | `INVALID_INPUT`, exit 2, the same fields in `error.details` | `UNAVAILABLE`, exit 3, the same fields in `error.details` with `launched`, `operation_id`, and `pid` or `instance_id` when known |
| MCP `lifecycle` through the gateway | `isError`, `not_admitted: true` and the same fields | The operation ends `failed`; its `result` is the same report |

`blocking_state` stays `project_not_found` for every refused project path, as in
earlier versions; use `reason` for the exact cause. Accept values you do not know
in all of these fields.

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
