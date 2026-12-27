# 005 · Discover Pi and archive its active conversation branch

Board #359 · etd · after #358

Check `etd task show 359` and the prerequisite deliveries before starting.
Use the current interfaces on main. Keep existing release holds in place.

## Outcome

Pi is an optional sixth terminal agent. A normal machine with no Pi keeps working. Ship a minimal, opt-in Pi extension for reliable identity first. Interactive commands follow in etd 006.

## Work

1. Verify an installed release against https://docs.earendil.com/pi/latest/cli and record its version. Add the profile, executable and version probe in et-proto and etd. Validate keys, paste and launch with a prompt. Match the actual executable or an explicit identity. Words like "pipeline" and "Copilot" must never identify Pi. Reuse #337 for inventory. Provider cost or token counts cannot imply a subscription balance.
2. Follow https://docs.earendil.com/pi/latest/extensions for a bundled, inspectable extension. Offer explicit setup with preview and undo. Never silently install packages or modify project trust. Bind the PID, manymux session, Pi session ID, leaf and session file on start, resume, fork and tree change. Validate ownership, live process association and transcript location in etd. Clear stale registrations on exit, reload or PID reuse. With no reliable association, leave the terminal accessible and report missing features.
3. Add a Logbook Reader and shared decoder using https://docs.earendil.com/pi/latest/session-format. Retain ancestry and project only the selected branch. Resolve missing ancestors outside a tail on the source or archive. On branch changes invalidate incompatible cached turns. Never flatten siblings, infer the selected leaf solely from file order or backfill an excluded conversation.
4. Apply capture opt-out, pause, redaction, retention and resume rules before storing or forwarding content. Handle ephemeral sessions without creating history. Include fixtures and setup, uninstall and troubleshooting instructions. Leave headless reports and Autopilot defaults untouched.

## Acceptance

Exercise two Pi sessions in one directory, resume, fork, tree switch without a new prompt, a late tool result, compaction, malformed entries, no extension, no Pi and an older client. Verify correct Home and Logbook IDs, no sibling text in the selected branch and no captured content during opt-out. Test with a temporary home and a fixture extension.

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
