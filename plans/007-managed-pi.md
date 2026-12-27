# 007 · Run optional Pi RPC sessions under etd

Board #363 · etd · after #362

Check `etd task show 363` and the prerequisite deliveries before starting.
Use the current interfaces on main. Keep existing release holds in place.

## Outcome

Add an explicitly selected managed session alongside ordinary terminal Pi. Reuse etd 006 and the same event types. A managed session has no attachable Pi TUI. Never silently convert an existing session or change the default launcher.

## Work

1. Verify the installed CLI version against https://docs.earendil.com/pi/latest/rpc and https://docs.earendil.com/pi/latest/rpc-commands. Spawn pi --mode rpc in the selected directory with explicit resource and project-trust policy. Keep credentials on the host. Limit frames, queues, output and child lifetime. Drain stdout continuously using LF framing and isolate stderr. Define ownership, discovery, shutdown, cleanup, reconnect and explicit resume after a crash.
2. Translate pending IDs, accepted/queued/handled results, streaming deltas, tool outcomes and agent_settled through the existing interface. Implement the supported dialogs from https://docs.earendil.com/pi/latest/rpc-extension-ui with cancellation and timeout. Reject unsupported methods honestly. Never expose raw RPC, arbitrary file paths or shell commands through the app API.
3. Advertise model list, model and thinking changes, usage and fork only when verified. Persist source and child IDs and the selected branch. A fork copies conversation context and shares a checkout unless separately isolated. Never claim it rolls back edits. Keep #352's selective sharing separate. Preserve #337's distinction between account limits and session usage.
4. Reuse recording policies and access checks. No hidden restart of interrupted operations, automatic paid fallback, Autopilot routing or terminal emulation.

## Acceptance

Run a fake subprocess for reordered responses, split UTF-8, backpressure, queue plus abort, provider failure after acceptance, stale prompt, cancelled fork, process crash, reconnect and teardown. Verify isolation across machines, no orphan processes, no silent reruns and continued use of terminal Pi with RPC disabled.

## Verification

Run in `nix develop` from the repository root.

```sh
env -u TMUX cargo test
```

Use temporary homes and synthetic data. For wire changes run the contract tests
and update the examples in `crates/et-link/tests/fixtures` and the protocol
documentation together. See [Development](../docs/DEVELOPMENT.md).

Record the tested revisions, any Pi version used, results and remaining gaps
in the delivery. Update [the plan index](README.md) on completion. No release
or fleet rollout is part of this task.
