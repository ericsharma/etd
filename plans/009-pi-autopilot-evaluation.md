# 009 · Evaluate Pi for Board workers and crash recovery offline

Board #366 · etd · after #364

Check `etd task show 366` and the prerequisite deliveries before starting.
Use the current interfaces on main. Keep existing release holds in place.

## Deliverable

Produce a decision record and an offline test harness for an optional Pi worker. Compare ordinary managed RPC with a separate Pi Durable worker. Keep this task experimental. No production dispatch, installs on the fleet, real spending or changes to approvals.

## Work

1. Trace board/work.rs, board/dispatch.rs, hook/mod.rs and et-proto/src/autopilot. Map one synthetic task through claim, isolated checkout, budget, question, revision and delivery. Retain Board authority for ownership, locks, review, checks and merges. Reuse #312 for the dashboard, #319 for edit and wildcard policy and #320 for scheduling. Never create a second scheduler.
2. Model explicit provider opt-in, validated capacity, tool/time/cost ceilings, unknown price, unavailable login and cancellation. An existing Claude approval or quota cannot authorize Pi spending. Never forward owner-only operations as agent tools. Demonstrate typed task reads and delivery using a fake Board. Evaluate OS isolation independently of Pi extensions.
3. Compare process loss and machine restart with https://docs.earendil.com/pi/latest/durable. Use durable IDs and checkpoints. Inject failure before and after a tool side effect, pending reply and delivery. Reconcile uncertain effects with authoritative state or stop for review. Never blindly replay a push, payment, deployment or delivery. Distinguish this from a phone disconnect, already handled by E.T.
4. Record recovery behavior, complexity, runtime footprint, billing assumptions and rollback. Recommend adopt, defer or reject each option. List follow-up work only if supported by the experiment. Existing terminal and Claude defaults remain unchanged.

## Acceptance

Provide reproducible offline commands and results for duplicate delivery, budget exhaustion, rejected approval, a crash with ambiguous effect, a long wait and restart. Demonstrate that no real Board, provider or checkout changed. Include the decision record in the delivery.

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
