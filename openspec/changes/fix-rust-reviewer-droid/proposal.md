# Proposal

> **Update, 2026-12-26:** `main` replaced the retired model with `glm-5.3` in both project reviewers before this change merged. That fixed the start-up failure, so this change keeps `glm-5.3` and delivers the rule corrections only.

## Why

The `rust-reviewer` droid cannot start: its frontmatter pins `model: kimi-k2.6`, which is not in Factory's model catalog, so every invocation fails before any review begins. `openspec/config.yaml` requires a rust-reviewer pass to complete each change, so the required review step cannot run as configured.

Beyond the broken pin, a two-round verified review (including an independent re-review on the current model and a live start test) found rules that are factually wrong or unsafe. Some would force false BLOCK findings on spec-compliant code: the event-source check demands `konductor.domain-management` for every publisher, the failed-PutEvents rule demands an error response even where the schema-management spec requires log-and-continue after a committed write, and the main.rs size thresholds flag three deliberate wiring-only entrypoints. Others approve unsafe patterns: an example labels partial task-token logging as GOOD, a note tells the reviewer to skip unwrap/expect checks that no enabled lint catches, and the DynamoDB section recommends `.ok()`-then-`unwrap_or_default()` reading, which silently maps a wrong-typed attribute to an empty value.

## What Changes

- Fix the model pin (line 4) so the droid starts. Delivered on `main` as `glm-5.3`; see the update above.
- Replace the universal event-source rule with the per-capability source convention from AGENTS.md (`konductor.domain-management`, `konductor.event-streams`, `konductor.schema-management`, `konductor.control-plane` on `konductor-bus`; `konductor.system` on the system bus; producer-namespace source for published domain events), scoped to the capability under review. Fix the identical BLOCK/REQUIRED examples (both are `.source("konductor.domain-management")`).
- Scope the failed-PutEvents rule: surfacing failed entries as errors stays required for the domain-management publish flow, but a failed emission after a committed registry write (schema-management create/append) must be logged without failing the API response, per `openspec/specs/schema-management/spec.md`.
- Remove the false "clippy catches this" claims: the workspace enables no restriction lints, so unwrap/expect outside `#[cfg(test)]` is a review finding, not a linter concern. Correct the lint table: `needless_if` does not exist, `unused_variables`/`dead_code` are rustc lints, and the `ptr_arg`/`manual_map` descriptions are wrong.
- Remove the GOOD example for partial task-token logging (`task_token[..24]`); token exposure checks follow the domain-management spec.
- Correct the DynamoDB `SET` claim: a static `SET` expression updates only the named attributes; it does not clobber unrelated fields.
- Add an absent-vs-wrong-typed distinction for DynamoDB attribute reads, replacing the `.as_ss().ok()`-then-`unwrap_or_default()` recommendation that collapses a wrong-typed attribute into "no value".
- Add missing linter-invisible checks drawn from the verified findings and `rust-skills` material: async cancellation and lock-guards held across `.await`, vacuous `all()` on empty iterators, release-build integer wrap in quota/limit arithmetic, `unsafe` (forbidden by AGENTS.md, needs SAFETY comment and sign-off), secrets leaked through derived `Debug`, Step Functions execution-name idempotency, and the side-effects rubric for changed handler write paths.
- Sync the flagship examples to the real APIs and specs: `DomainAlreadyExists { domain_name }`, `ValidationException` variant name, `error_response(u16, ApiError)` signature, how registration lets a `REJECTED` domain re-register, and the inverse of the `deny_unknown_fields` rule (stored-record types deliberately tolerate unknown fields, asserted by a test in `models.rs`).
- Replace the `wc -l` shell steps with Read-based instructions (the droid's tool set has no Execute), and drop or make objective the Metrics table entries ("Error context quality: 100%", "Clones in loops").
- Recalibrate the main.rs size thresholds to a behavior-based definition (wiring only: tracing init, client/config construction, `lambda_runtime::run`) or exempt wiring-only entrypoints, and record the decision against D22 in `docs/reference/documentation-discrepancies.md` in the same change.
- Preserve what is verified correct: the droid name (invoked by `openspec/config.yaml` and archived task records), the section 6 heading (cited by `docs/development/testing.md`), the `Summary:` first-line output contract, the source-of-truth note (AGENTS.md and specs win over examples), and all spec-aligned checks (taskToken exposure, domainName identifier, secondary-owner, status-code mapping, SS-for-unique-strings, conditional-write TOCTOU, client-init-in-main).
- Record the rejected `rust-skills` imports with reasons (hexagonal architecture, `check_core_imports.py`, pedantic/restriction lint set, new dependencies) so a future pass does not re-litigate them.

## Capabilities

None. The droid is agent tooling; this change alters no product behavior and no spec requirement. The change sets `skip_specs: true`.

## Impact

- `.factory/droids/rust-reviewer.md` (primary; the only file whose behavior changes)
- `docs/reference/documentation-discrepancies.md` (D22 entry updated alongside the threshold recalibration)
- `CHANGELOG.md` (Unreleased contributor-facing entry)
- No runtime code, product APIs, or dependencies are affected. Reviews routed to rust-reviewer via `openspec/config.yaml` become runnable and stop contradicting `openspec/specs/**`.
