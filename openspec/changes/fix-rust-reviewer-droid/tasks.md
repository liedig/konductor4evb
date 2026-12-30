# Tasks

## 1. Start-up fix

- [x] 1.1 Change `model: kimi-k2.6` to `model: inherit` in `.factory/droids/rust-reviewer.md` (line 4) and verify a live Task launch of the rust-reviewer droid starts and returns a review-shaped response instead of a model-unavailable error (superseded 2026-12-26: `main` pinned `glm-5.3`, which this change keeps)

## 2. Incorrect rules

- [x] 2.1 Replace the universal event-source rule with the per-capability convention (`konductor.domain-management`, `konductor.event-streams`, `konductor.schema-management`, `konductor.control-plane` on `konductor-bus`; `konductor.system` on the system bus; producer-namespace source for published domain events per the event-envelope spec), and fix the identical BLOCK/REQUIRED examples; verify the two examples now differ and every source named matches AGENTS.md Product Naming and `openspec/specs/event-envelope/spec.md`
- [x] 2.2 Scope the failed-PutEvents rule: error surfacing stays required for the domain-management publish flow, while a failed emission after a committed registry write must be logged without failing the API response; verify the rule text cites both flows and quotes the requirement at `openspec/specs/schema-management/spec.md` (SHALL NOT fail the API response)
- [x] 2.3 Remove the "caught by clippy in most contexts" note for unwrap/expect/unused Result (the workspace enables no restriction lints) and correct the lint table: drop `needless_if`, relabel `unused_variables`/`dead_code` as rustc lints, fix the `ptr_arg` and `manual_map` descriptions; verify every surviving lint name passes `cargo clippy --explain` and each label matches its rustc or clippy origin
- [x] 2.4 Remove the GOOD example showing `task_token[..24]` partial logging; verify no partial-token example remains and the token-exposure checks match `openspec/specs/domain-management/spec.md`
- [x] 2.5 Correct the DynamoDB `SET` claim (a static `SET` updates only named attributes) and replace the `.as_ss().ok()`-then-`unwrap_or_default()` recommendation with an absent-vs-wrong-typed distinction; verify the guidance treats a missing attribute differently from a wrong-typed one (e.g. stored as `L` instead of `SS`)

## 3. Missing checks and example sync

- [x] 3.1 Add the missing linter-invisible checks inline in the existing sections (async cancellation and lock guards held across `.await`, vacuous `all()` on empty iterators, release-build integer wrap in quota/limit arithmetic, `unsafe` per AGENTS.md, secrets in derived `Debug`, Step Functions execution-name idempotency, the side-effects rubric pointer to `docs/development/side-effects/README.md`); verify each check names the project document or AGENTS.md rule it enforces and no new top-level section was added (section numbering 0-6 intact)
- [x] 3.2 Sync the flagship examples to the real APIs: `DomainAlreadyExists { domain_name }`, `ValidationException` variant name, `error_response(u16, ApiError)` signature, the conditional put and the two-transaction `REJECTED` re-registration in `register.rs`, and the `deny_unknown_fields` inverse (stored-record types tolerate unknown fields, per the test in `konductor-common` models.rs); verify each example matches `konductor-common` `error.rs`/`api.rs` and `register.rs`

## 4. Process, thresholds, and documentation

- [x] 4.1 Replace the `wc -l` bash steps with Read-based measurement (count production lines excluding the `#[cfg(test)]` module) and drop the Metrics table; verify no bash fences remain in the process steps and the output contract still opens with `Summary:` followed by the Issues and Correctness Checks tables
- [x] 4.2 Recalibrate the main.rs size threshold to the wiring-only behavior definition (tracing init, client/config construction, `lambda_runtime::run`; no request/response branching) and update D22 in `docs/reference/documentation-discrepancies.md` in the same change; verify the three largest entrypoints (`metadata-bootstrap` 81 production lines, `system-schema-bootstrap` 80, `publish-events-admission` 71) pass the new definition and D22 records the recalibration
- [x] 4.3 Add a decision record under `docs/decisions/` for the rejected rust-skills imports (hexagonal architecture, `check_core_imports.py`, pedantic/restriction lint set, new dependencies) with reasons, index it in `docs/decisions/README.md`, and verify `mkdocs build --strict` passes
- [x] 4.4 Add the contributor-facing entry under `Unreleased` in `CHANGELOG.md` and verify it describes the droid fix and its effect on the required review step

## 5. Verification

- [x] 5.1 Verify the edited droid file is net shorter than the original 650 lines (Read the file and count), with section numbering and the `Summary:` output contract intact
- [x] 5.2 Run the fixed droid against an archived Rust diff (from `openspec/changes/archive/`) and verify: the old false findings are gone (no universal event-source BLOCK, no blanket PutEvents error on committed-write handlers, no main.rs line-count flags on wiring-only entrypoints) and kept checks still fire (unwrap in handler code, token exposure, missing `deny_unknown_fields` on request DTOs)
- [x] 5.3 Run `openspec validate fix-rust-reviewer-droid` and verify the change is valid

## Workflow follow-up

- Archive the change after the project's review requirements are satisfied (the fixed rust-reviewer droid can now run the required pass itself).
- Verify the archived result.
