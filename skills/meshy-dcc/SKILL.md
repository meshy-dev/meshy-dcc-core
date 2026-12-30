---
name: meshy-dcc
description: Work inside a creator's running DCC application through the local meshy-dcc CLI - find the live instance, discover and load its tools, call them, and read the scene back. Use for scene edits and for importing Meshy-generated models into a DCC project. Supported today - Blender, Unity, Godot, Unreal, OpenSCAD, Material Maker, FreeCAD, Roblox Studio, Houdini, Maya, 3ds Max, Substance 3D Painter, ZBrush, OpenUSD, TouchDesigner and SketchUp.
---

# Meshy DCC

`meshy-dcc` is a local CLI. DCC hosts running a Meshy DCC adapter register themselves on
the machine; the CLI lists them, searches their tools and runs a tool inside the instance
you choose. This path needs no MCP connector; MCP clients can use the gateway's
native MCP entry instead.

**Supported hosts.** Read the host's reference before working in it:

- [Blender](references/blender.md) 4.5+
- [Unity](references/unity.md) 2018.4+
- [Godot](references/godot.md) 4.4+
- [Unreal Engine](references/unreal.md) 5.0+
- [OpenSCAD](references/openscad.md)
- [Material Maker](references/material-maker.md) 1.7+
- [FreeCAD](references/freecad.md) 1.0 and 1.1
- [Roblox Studio](references/roblox.md): imported models last for the Studio session only.
- [Houdini](references/houdini.md) 20.5+
- [Maya](references/maya.md) 2023+
- [3ds Max](references/3dsmax.md) 2023+, Windows only.
- [Substance 3D Painter](references/substance3d-painter.md) 10.0+
- [ZBrush](references/zbrush.md) 2026.1+, only when Meshy DCC started it.
- [OpenUSD](references/openusd.md): headless, no application needed.
- [TouchDesigner](references/touchdesigner.md) 2025+
- [SketchUp](references/sketchup.md) 2021+

Cinema 4D is not supported in this release.

For any other host, tell the user it is not supported yet instead of improvising.

A model can come from any Meshy surface: Meshy's hosted tools (`https://mcp.meshy.ai/mcp`,
or `https://mcp.meshy.cn/mcp` for `cn`), the `meshy` CLI or the Meshy website. `meshy-dcc`
does not generate models. It brings one into the running application by task ID when the
signed-in account can see the task, and by file path otherwise ([Meshy models](#meshy-models)).

## Invocation

Run every command in this form:

```sh
meshy-dcc --non-interactive --output json <command> ...
```

It is shortened to `meshy-dcc <command>` below. Every command goes through the local
Meshy gateway, which routes each call to the instance you name; the CLI starts the gateway
when it is not running (it says so on stderr). `start-instance`, `stop-instance`,
`install` and `dcc-types` manage the local machine and run without it.

- Read the JSON on stdout and the exit status.
- Errors go to stderr as `{"error": {"code", "message", "exit_code", "retryable",
  "details"}}`, and the exit status is non-zero. `details.reason` names the cause, for
  example `skill_not_loaded`, `invalid_params`, `unknown_slug`, `instance_offline`,
  `instance_not_found` or a host's `unsaved_changes`. Codes: `INVALID_INPUT` and
  `NOT_FOUND` (exit 2, change the request), `UNAVAILABLE` (exit 3, may work later),
  `TIMEOUT` (exit 4), `CONFLICT` (exit 7, the target refuses in its current state, for
  example a skill that is not loaded yet), `GENERAL_ERROR` (exit 1; also a tool that ran
  and reported `success: false`, whose result is still on stdout: its `message` says what
  to change).
- Failed calls to Meshy's cloud (`auth`, `assets list`, `import --task-id`) also exit 1,
  with these codes for what you can act on: `NOT_SIGNED_IN` (sign in with
  `meshy-dcc auth login`), `ACCESS_DENIED` (Meshy refused this API key or account: read
  the message), `TASK_NOT_FOUND` (see [Meshy models](#meshy-models)), `PLAN_OR_CREDITS`
  (the plan, its download limit or the credits do not cover it: tell the user),
  `RATE_LIMITED` (wait, then try again) and `MESHY_UNAVAILABLE` (Meshy cannot be reached
  or has a problem).
- Before using `next_action.command`, fill in any placeholder and check `requires_consent`.
- If `meshy-dcc` is not on PATH, or the gateway cannot start, stop and tell the user.

## 1. Choose the instance

```sh
meshy-dcc list
```

Each entry in `instances` has:

- `dcc_type`, `instance_id`, `instance_short`, `pid` and host `version`;
- `scene`, which can be `null` (the host reference says how to read the open file), and
  `metadata.meshy_dcc_project` for a host started for a project;
- `status`, `available` when the instance takes calls.

Choose by host, scene or project, and PID. If more than one fits, ask the user. Never take
the first entry.

If no instance is listed, check whether the host can be launched for the
project:

```sh
meshy-dcc dcc-types --dcc-type blender --project /absolute/project
```

- If `next_action.id` is `start_instance`, the adapter is installed and left a
  launch plan. With the user's go-ahead to open the application, run
  `meshy-dcc start-instance --dcc-type blender --project /absolute/project --wait-ready --yes`.
  Then use the instance it reports. `--project` takes an existing project folder.
  For `invalid_input` (exit 2), use `error.details.reason` to correct the path or its
  permissions. For `outcome_unknown` (exit 3), follow `next_action` to list instances or
  wait for the exact one. Ask the user to confirm the app is closed before starting again.
- If `next_action.id` is `report_unavailable`, there is nothing to run. Tell the user
  `next_action.reason`, for example that the adapter for that host is not published yet.
- Unity, Godot and Unreal install into each project. If such a project has no
  launch plan yet, see the host reference ([Unity](references/unity.md#set-up-a-project),
  [Godot](references/godot.md#set-up-a-project), [Unreal](references/unreal.md#set-up-a-project)).
- Otherwise, ask the user to open the host with the Meshy adapter enabled.

Name that instance explicitly in every later command:

- search and load-skill take `--instance-id <instance_id>`;
- call and describe take the full slug `<dcc_type>.<instance_short>.<tool>`. The gateway
  refuses a bare tool name.

A restarted host gets a new ID and new slugs. Run `list` again, load the skills again and
use the new slugs. Never reroute a call to another instance.

## 2. Find and load the tool

```sh
meshy-dcc search --instance-id ID --query "import gltf" --limit 20
meshy-dcc load-skill SKILL_NAME --instance-id ID
```

- **Hits come best match first.** Each hit has `tool_slug`, `skill_name`, `summary` and
  `loaded`. When `loaded` is false, `next_step.action` is `load_skill`: load that
  `skill_name` on the same instance before calling the tool.
- **What load-skill returns:** `tools` lists every tool in the skill with its `name`,
  `inputSchema` and `annotations`. The call slug is
  `<dcc_type>.<instance_short>.<tools[].name>`, for example
  `blender.1a2b3c4d.blender_interchange__import_file`.
- **One tool's schema:** `meshy-dcc describe SLUG`.

## 3. Call, then read back

```sh
meshy-dcc call SLUG --json '{"path": "/absolute/model.glb"}'
meshy-dcc call SLUG --json-file args.json
```

- **Where the outcome is:** `output` has the tool's `success`, `message`, `error` and
  `context` (for example `imported_object_names`). A tool that reports failure also
  exits non-zero.
- **Delivered is not changed:** after a write, read the scene back with a read-only tool
  and compare it with what you intended.
- **Unknown outcomes:** keep `request_id`. If a call times out, is interrupted or returns
  something malformed, the outcome is unknown. Read the scene back and do not repeat the
  write. The one exception is `details.reason` `not_applied` with `retryable: true`: the
  call's `--timeout-secs` ran out while it waited for the host, so it never ran and may be
  sent again. `outcome_unknown` (`retryable: false`) means it was running and may still
  change the scene.
- **Long and async tools:** raise `--timeout-secs` for long sync tools. An async tool
  returns a job; `--wait` polls that same job until it finishes, so don't resubmit it.
  With `--wait`, `structuredContent.status` is the job's final state and
  `structuredContent.result` holds the tool's `success`, `message`, `error` and `context`.
  If the instance stops meanwhile, the wait ends with `tracking_status`
  `instance_offline` or `owner_exited`: the job's outcome is unknown.
- **Many similar edits:** send up to 25 calls in one batch instead of one command each.
  The calls run in order; each result says whether it succeeded, and a failed call does not
  stop the rest unless `stop_on_error` is true.

  ```sh
  meshy-dcc call --batch --json-file batch.json
  ```

  ```json
  {"calls": [
    {"tool_slug": "blender.1a2b3c4d.blender_objects__move_object",
     "arguments": {"object_name": "Tree.001", "location": [4, 0, 0]}},
    {"tool_slug": "blender.1a2b3c4d.blender_objects__move_object",
     "arguments": {"object_name": "Tree.002", "location": [8, 0, 0]}}
  ]}
  ```

  `results[]` holds `index`, `ok`, and `result.output` or `error` for each call. Check
  every entry, and read the scene back once at the end.
- **Paths:** use absolute paths, and save only where the user asked.
- **Prefer typed tools.** Use script-execution tools (`execute_python`,
  `dcc_introspect__eval` and similar) only when the user asked for scripting.

## 4. Stopping a host

`stop-instance` works only for an instance that `start-instance` launched and that
advertises a safe-stop hook. It refuses for a host the user opened, and you should
never kill a host process.

```sh
meshy-dcc stop-instance --operation-id OPERATION_ID
```

`stopping: true` means the host accepted the stop; it closes a few seconds later. A
`start-instance` for the same project waits for it to close, then launches a new host.

A host with unsaved scenes refuses with `CONFLICT` and `details.reason`
`unsaved_changes` (Unity, Godot, Unreal; Unreal lists them in `details.unsaved`). A host
that cannot tell whether work is unsaved, such as Blender, refuses with
`unsaved_state_unknown`. When either happens:

1. Save what the user wants kept.
2. Ask the user whether the rest may be lost.
3. Add `--discard-unsaved` only after they agree.

If `start-instance` timed out before registration, keep the original operation ID.
Check `meshy-dcc list` or query the original MCP operation. Never relaunch on a
timeout. When `recovery.state` becomes `registered`, check readiness for that
exact instance. Without a verified connector, even `--discard-unsaved` cannot
close the app. Ask the user to save and quit in the app.

If a host needs to close and you cannot stop it this way, ask the user to save and close
it.

## Installing or removing a connector

When the user asks to set up or remove a host's connector, follow
[the connector reference](references/connectors.md).

## The user's own skills

When the user wants a tool that no skill has (a routine they repeat, a house rule for
imports), write it as a skill in their skills folder. Read
[the authoring guide](references/authoring.md) first. Blender only for now.

## Reporting a bug

When Meshy DCC Core or a connector itself misbehaves (a tool fails in a way the arguments
don't explain, a host never becomes ready, a result reads back wrong), offer to send a
bug report. Never send one without the user's go-ahead.

1. Write the summary in the user's words plus what you saw: what you asked for, what
   happened, what you expected. Leave out file contents, prompts and anything private.
2. Run `meshy-dcc report --summary "<summary>"`. It sends nothing; it prints the exact
   report, with versions, a diagnostic summary and recent agent error reports.
3. Show the user what it will send and ask. Only after a yes, run the `send_command` it
   printed (the same command plus `--yes`).
4. Tell the user the report ID and that it becomes a public issue at the printed
   `issues_url`. On `unknown`, don't resend; it may have arrived.

## Updating Meshy DCC Core

When `meshy-dcc --version` shows `(client-only)`, direct the user to the original
installation channel for upgrades. The desktop update commands below are disabled
in this build.

When a command prints that a newer meshy-dcc is available, tell the user and ask before
updating. After a yes, run `meshy-dcc update apply --yes`. It updates the CLI and the
server and restarts the local gateway, so open apps reconnect; run `list` again before
the next call. Check `gateway_restart.status` in the result: on `skipped`, `failed` or
`unknown`, tell the user what its `message` says, and don't run the update again. With
`reason: apps_open`, the apps in `processes` would close with the old gateway: ask the user
to save and quit them, then run `meshy-dcc gateway restart`. On macOS, before updating from
0.4.2 or earlier, have the user save and quit the apps Meshy DCC opened: that version closes
them without asking. Add
`--no-restart` when the user wants the gateway left running; it then picks up the update
on its next start, or at once with `meshy-dcc gateway restart`.

## Meshy models

1. Sign in once with Meshy OAuth 2.1 (or set `MESHY_API_KEY` in CI/automation):

   ```sh
   meshy-dcc auth login              # browser PKCE flow (add --region cn for China)
   meshy-dcc auth login --device     # headless/SSH device-code flow
   meshy-dcc auth status             # stored sign-in: region, expiry, source (never prints tokens)
   meshy-dcc auth status --verify    # also asks Meshy for the account's email and plan
   ```

   `auth status` only reads this computer. Use `--verify` when it matters which account it
   is: `account` is the one imports by task ID use, and its `email` is `null` when Meshy
   gives none. Add `--region cn` when `MESHY_API_KEY` is a meshy.cn key. It renews an expiring sign-in first. When Meshy cannot be asked,
   `account_error` says why and the rest of the status still holds.

2. List assets on the user's Meshy account, or use a task ID that Meshy's hosted tools or
   the `meshy` CLI returned:

   ```sh
   meshy-dcc assets list --kind models --page 1 --page-size 20
   ```

   For models, `--filter` takes `all`, `untextured`, `textured` or `animation`. There is
   no text search: page through the list to find an asset by its prompt.

3. Import into an explicit live DCC instance (`--instance-id` from `meshy-dcc list`):

   ```sh
   # From the ID of a task the signed-in account can see:
   meshy-dcc import --instance-id ID --task-id TASK_ID --format glb --name "Hero"

   # From a signed Meshy CDN HTTPS URL (assets.meshy.ai / cdn.meshy.ai / assets.meshy.cn / cdn.meshy.cn):
   meshy-dcc import --instance-id ID --url "https://assets.meshy.ai/..." --format glb

   # From a local model file already on disk (uses the host's meshy-import or interchange tool):
   meshy-dcc import --instance-id ID --path /absolute/model.glb
   ```

   `TASK_NOT_FOUND` need not mean the model is gone. The task may belong to another
   account (the message names the one used) or a workspace, or be visible only to the API
   and the CLI, like models the CLI made with an API key. Then download the file with the
   tool that made it, and import that with `--path`. Do not generate the model again.

   For a loose model, let the host read its authored materials. Add
   `--sibling-textures` only when the user wants nearby images used as texture
   maps. Even `model.png` can replace the base color of `model.glb`. Local ZIP
   archives require `--format` and use the images inside the archive.

   Choose a format the host imports well (GLB for Blender, Godot, Substance 3D Painter,
   Unreal; FBX or OBJ for Unity; OBJ for ZBrush). When targeting a host with an open
   project (such as Substance 3D Painter), keep `--conflict-policy ask` unless the user
   explicitly chose `close_and_new` or `import_resource`.

4. Read back what arrived (object names, count, materials, or texture sets) and tell the
   user where it is. Save only when asked.
