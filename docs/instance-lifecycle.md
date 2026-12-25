# Instance launch ownership

`meshy-dcc start-instance` launches or reuses one exact project-bound instance.
Its JSON result separates `ready`, `launched`, `reused` and `owned`, and includes
the operation ID, instance ID, host PID and project. Readiness is separate from
process liveness; installation success does not establish either.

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

A launch can start its host and time out before the host's connector registers.
The operation then has a PID but no instance, and the host may still be running.
Core adds a `recovery` object to the `start-instance` report, to the report of a
later start that waits for the same host, and to the MCP `lifecycle` `operation`
and `wait` results of that launch, where it is observed anew on each query:

```json
{"schema_version":1,"operation_id":"<launch-operation-uuid>",
 "state":"awaiting_registration","reason":null,"pid":4242,"instance_id":null,
 "can_close":true,"unsaved_work":"unknown","message":"...","next_steps":[]}
```

| `state` | Meaning | What to do |
| --- | --- | --- |
| `awaiting_registration` | The launched process runs and is proven to be the host | Start the project again to wait for it, ask the user to save and close it, or close it with consent |
| `registered` | The host registered late | Start again to reuse it, or stop `instance_id` through its safe-stop hook |
| `exited` | The launched process is gone; `reason` is `pid_reused` when its PID now names another process | Check that the app is not still open, then start again |
| `ownership_unverified` | The evidence does not match or cannot be read; `reason` says which | Ask the user to save and close the app |

Each entry of `next_steps` has an `id`, a `summary`, `requires_consent` and, when
there is one, a `command`. `recovery` describes this launch only. It never lists
other processes and says nothing about the one that reused a PID.

Ownership is derived from the existing launch record and the live process; there
is no second registry. The recorded PID is not enough. The process must also have
started when the launch recorded it, run the recorded executable, and hold the
launch's operation ID in its initial environment. Evidence that cannot be read
counts as missing. Two kinds of launch therefore stay `ownership_unverified` or
`exited` although an app is open: a recorded executable that is a wrapper script,
and one that hands over to another process. The user closes those apps.

Core cannot ask an unregistered host whether it holds unsaved work, so a timeout
never closes it. `meshy-dcc stop-instance --operation-id <id>` refuses with
`CONFLICT` and `details.reason` `unsaved_state_unknown`. With `--discard-unsaved`,
after the user agreed to lose unsaved work, Core checks the evidence again and
terminates that one process (`SIGTERM`, or `TerminateProcess` on Windows). It does
not escalate or touch child processes. The report's `exited` says whether the
process is gone; `ok` is false while it still runs. Repeating the command after it
exited reports `terminated: false`. Other refusals are
`launch_ownership_unverified`, with `details.recovery`, and the retryable
`launch_in_progress` while a start of the same project still runs.

MCP `stop` keeps refusing such a launch, because it cannot accept consent to lose
work. A host started without a project, as website imports do, has no launch record
and no `recovery`.
