# 004 · Share transcript parsing between etd and EtLink

Board #358 · etd · after #337

Check `etd task show 358` and the prerequisite deliveries before starting.
Use the current interfaces on main. Keep existing release holds in place.

## Outcome

Give the archive and the Apple apps the same meaning for a turn. Preserve the archive's raw bytes, offsets and existing Logbook calls. Use #337 for machine inventory, accounts and limits. Its session ID, machine and process fields must agree with the reader. Do not add another scanner or account endpoint.

## Work

1. Start with crates/etd/src/logbook/{jsonl,formats,reader}.rs and the five vendor readers. Separate pure decoding into a small shared Rust module or crate linked by etd and et-link. Keep disk, process and credential access in etd. Keep the crate dependency graph acyclic.
2. Define stable source, session, entry, parent and tool IDs. Expose ordered prompts, assistant text and replacements, tools and outcomes, timestamps, interruptions, compaction and gaps. Keep model usage optional. Filter private reasoning and internal metadata. Treat unknown formats as unsupported. Never fall through to Claude for an explicit unknown agent.
3. Add an EtLink decoder over existing LogChunk lines with state across chunks. Support a partial first turn, byte-offset resume, rereading a larger tail and resetting on a gap. Preserve IDs used for Ask, Send, deep links and the upcoming #351 and #352. Leave the existing Swift API working during rollout.
4. Compare the same sanitized fixtures against ETCore/Sources/ETCore/{Transcript,AgentTranscripts}.swift. Publish expected turns and IDs in crates/et-link/tests/fixtures. Document the interface and any intentional differences. The Swift migration belongs to et-ios 010.

## Acceptance

Test all five formats, malformed lines, a line larger than the first window, a split tool result, a repeated Gemini ID, compaction and missing chunks. Assert identical displayed text and stable IDs across resume and load-earlier. Confirm Overview, Ask and watcher results still agree. Do not change et/1 or transmit a second copy of the archive.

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
