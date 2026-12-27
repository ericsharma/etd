# 008 · Offer Pi as an opt-in writer for Logbook reports

Board #365 · etd · after #359

Check `etd task show 365` and the prerequisite deliveries before starting.
Use the current interfaces on main. Keep existing release holds in place.

## Outcome

Let an archive use a chosen Pi model for existing watcher and meta prompts. Keep the four current writers, their order and the owner's settings intact. Installing Pi alone must never change where transcript contents are sent.

## Work

1. Extend the writer setting and CLI in logbook/options.rs, logbook/model.rs and the associated profile. Separate explicit choices from default detection. Verify flags and output against https://docs.earendil.com/pi/latest/cli. Show the selected provider and model and require explicit configuration. Keep credentials on the archive host.
2. Run an isolated one-shot invocation with no tools, MCP, extensions, sessions, project context or ambient templates. Check the installed version supports isolation before passing input. Fail closed if the required restrictions cannot be enforced. Keep existing redaction, Quote delimiters, process-group cancellation, output cap, timeout and JSON validation.
3. Document setup, diagnosis and reverting to the previous writer. Keep #314's search and export work independent. This path cannot execute Board tasks or silently select a different model.

## Acceptance

Use a fixture executable and synthetic transcripts. Verify exact invocation, isolation from a project with extensions, missing or incompatible Pi, malformed output, timeout, oversized output, redaction and unchanged default order. No real account or paid call in CI.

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
