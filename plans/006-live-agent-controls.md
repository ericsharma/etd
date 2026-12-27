# 006 · Stream agent state and route commands through the Pi extension

Board #361 · etd · after #360

Check `etd task show 361` and the prerequisite deliveries before starting.
Use the current interfaces on main. Keep existing release holds in place.

## Outcome

Keep Pi interactive inside manymux. Let the native app control supported actions through an agent-neutral interface. Implement the first adapter in the opt-in extension from etd 005. A terminal-only session continues working without it.

## Work

1. Define versioned capabilities and a snapshot per live session instance. Extend the existing Agents JSON for discovery. Append request and response variants at the end of et-proto enums for snapshot, subscription and command. Freeze existing postcard layouts and variant indices. Use bounded, versioned payloads. Keep Request::Agent dedicated to manymux. Document negotiation and errors in docs/PROTOCOL.md and expose typed EtLink calls and a cancellable feed.
2. Attach machine, session instance, generation and sequence to deltas. Give a reconnecting client a consistent snapshot and cursor or replay newer events from a bounded buffer. Resnapshot on eviction, gap or daemon restart. Limit slow subscribers and coalesce progress. No raw Pi transport, private reasoning or unrestricted command passthrough. Enforce membership, managed-device restrictions, recording preferences and redaction. Keep transient state separate from durable Logbook bytes.
3. Connect the extension locally using a private, session-scoped channel. Validate identity on each attachment. Translate lifecycle, partial text, tool start/progress/end, queues, context and usage. Follow https://docs.earendil.com/pi/latest/extensions and use agent_settled for final idle. Support prompt, steer, follow-up and stop only where upstream confirms the operation. Return an honest disposition, including unknown when necessary.
4. Scope command IDs to the session generation. Deduplicate retries and distinguish acknowledgement from completion. Never replay ambiguous input as keystrokes. Implement explicit extension-owned questions with ID, origin, choices and expiry. Check the requesting device and pending ID before responding. Only one of two concurrent answers may win. Expiry, disconnect and cancellation never grant permission. Preserve existing Answer, Board Confirm and owner-only operations separately. A Pi extension is no sandbox.

## Acceptance

Use an offline fake extension and two clients. Test old peers, forged/stale session IDs, read-only access, duplicate sends, partial streams, out-of-order reconnect, an expired question, simultaneous answers, process death, a new instance with the same name, and retries before settled. Assert no double delivery, premature completion, leaked content or blocked terminal.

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
