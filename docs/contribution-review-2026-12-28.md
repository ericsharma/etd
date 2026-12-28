# Contributing to etd and et-ios

Review of December 26–28, 2026, through etd `4e5f61d` and
[et-ios `ba86be3`](https://github.com/ericsharma/et-ios/tree/ba86be3).
The Board tracks implementation. Use `etd task show 394`, for example,
to see the acceptance criteria and current status. The priorities below
are recommendations.

## First fixes

| Board | Project | Priority | Outcome |
| --- | --- | --- | --- |
| #394 | etd | P0 | Expose the running daemon's build revision separately from its version. |
| #401 | et-ios | P0 | After #394, verify the bundled daemon, generated EtLink artifacts and app-owned login item against the pin. |
| #395 | et-ios | P0 | Confirm the requested fork before moving a draft or showing success. |
| #396 | et-ios | P0 | Hide cached private text immediately when recording pauses. |

The last two Apple pins in this review, `880204c` and `4e5f61d`, both
report 0.0.51. Only the second supports managed Pi. The Mac's
[restartIfOld](https://github.com/ericsharma/et-ios/blob/20b1bd5/App/Mac/Sources/Setup.swift#L215)
compares versions, so it can leave an older login item running. Check
upgrades between builds of the same version. Account for active sessions
before restarting an app-owned daemon. Leave external daemons alone and
keep capability discovery for older hosts.

Two findings from code review need reproduction in the app.

- [LiveDesk.change](https://github.com/ericsharma/et-ios/blob/20b1bd5/App/HomeUI/LiveDesk.swift#L233)
  can return success when the pending setting disappeared during a send.
  The production path and the tested ETCore fork helper use different
  criteria. Exercise a session ending mid-fork and a second device
  changing the conversation. Keep the draft intact when uncertain.
- [LiveDesk.withhold](https://github.com/ericsharma/et-ios/blob/20b1bd5/App/HomeUI/LiveDesk.swift#L362)
  leaves failure details, notices and fork previews in the cached view.
  [The daemon](../crates/etd/src/live/session.rs#L571) clears them.
  Check the interval before the next snapshot and replay after reconnect.

## Make verification reproducible

| Board | Project | Priority | Outcome |
| --- | --- | --- | --- |
| #397 | etd | P1 | Give each Rust check a stable name and documented scope. |
| #398 | et-ios | P1 | Name Apple checks consistently and separate UI runs from builds. |
| #399 | etd | P1 | Compile affected paths on macOS and check CI test prerequisites. |
| #400 | etd | P1 | Run a small smoke suite before publishing each platform asset. |
| #402 | et-ios | P1 | Exercise production EtLink adapters and live interactions using shared fixtures. |

The Board looks back 100 commits for customary checks. Through `4e5f61d`,
15 trees had local check notes with 39 distinct names, 31 of them used on
one tree each. Notes stay on the machine that ran the checks. Other
machines may have more results. Use repository scripts with stable
`etd check --name` values and keep focused diagnostics separate.

The delivery for #363 reported 811 passing tests and explicitly listed
macOS as untested. The Mac build then needed a visibility fix. The Node
guard in `5550a7b` lets eight managed tests return successfully without
running their scenarios. Check prerequisites in CI and report local skips.
Repeat lifecycle tests under load and add regression cases for failures.

The [0.0.51 release](https://github.com/ericsharma/etd/actions/runs/52120540664)
published four targets while Linux installer tests failed and macOS tests
were cancelled. Commit `cc57012` fixed the installer fixtures. Keep the
platforms independent and long suites asynchronous. Before making an asset
installable, check its identity and integrity, isolated install and upgrade,
startup, protocol compatibility and a basic session.

## Coordinate changes and review

| Board | Project | Priority | Outcome |
| --- | --- | --- | --- |
| #403 | etd | P1 | After #397, document contribution and review conventions in AGENTS.md. |
| #404 | et-ios | P1 | After #398, document Apple ownership, build and interaction checks in AGENTS.md. |
| #405 | etd | P2 | After #397 and #398, record structured delivery evidence and distinguish required checks from diagnostics. |
| #406 | et-ios | P2 | After #405, show verification gaps and release evidence in Board review. |

Before a substantial change, check active tasks in both projects, their
prerequisites, release holds and overlapping branches. The same macOS fix
landed on two branches in `6d92abb` and `b6c063a`. In et-ios, `ee99eca`
added a 461-line parser file and `aa1b176` removed 444 lines from it the
next day as parsing moved into Rust.

Keep decoding in et-transcript, wire semantics in et-proto, process
management in etd, the Swift bridge in et-link, interaction rules in
ETCore and presentation in App. Explain the reason and removal plan
for any temporary duplicate.

Use one Board task for a coherent outcome. Split large deliveries into
buildable commits with tests, for example protocol and fixtures, process
lifecycle, adapter, then application integration. Review the boundaries
with old peers, interrupted commands and actual UI interactions.

The delivery should identify the commit, dependency revisions, changes,
checks on the final tree, skipped scenarios, compatibility risks and what
deserves review. Distinguish implementation, verification, owner review,
merge and release. Keep manual trials on the existing Board tasks #379,
#382 and #393.
