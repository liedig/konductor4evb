# Design

## Context

`.factory/droids/rust-reviewer.md` is a 650-line single-file droid invoked by `openspec/config.yaml` and cross-referenced by `docs/development/testing.md` (section 6) and `docs/reference/documentation-discrepancies.md` D22 (per-type thresholds). It cannot start (`model: kimi-k2.6` is not in Factory's catalog), and a two-round verified review found incorrect rules, unsafe approvals, example drift from the real `konductor-common` APIs, and process steps its tool set (`Read`, `Grep`, `Glob`) cannot perform. See proposal.md for the full findings.

No handler write paths change in this work, so the side-effects rubric does not apply.

## Goals / Non-Goals

**Goals:**
- A droid that starts and whose rules match `openspec/specs/**`, AGENTS.md, and the real `konductor-common` APIs.
- A net-shorter prompt: additions are paid for by removing the duplicated checklist, the Metrics table, the bash fences, and the incorrect rules.
- External references (`rust-reviewer` name, section 6 heading, `Summary:` first-line contract, source-of-truth note) survive intact.

**Non-Goals:**
- No runtime code, spec, or CI gate changes.
- No new lint configuration; the droid must not assume lints it cannot verify are enabled.
- No re-architecture of the droid into companion guide files or a multi-skill setup.
- No adoption of rust-skills material beyond the specific checks listed in the proposal.

## Decisions

1. **Model: `inherit` (user decision; superseded 2026-12-26, when `main` pinned `glm-5.3`).** The droid runs on the parent session's model. Alternative: pin `kimi-k3.1-pro` (fixed behavior, but breaks again on every model rename/retirement, which is exactly how this droid died). Alternative: `modelFallbacks` in settings (keeps a pin but requires configuration outside the repo, invisible to a fresh clone).
2. **Single file, in-place edits.** Each incorrect rule is corrected where it stands; verified-correct checks are untouched. No new top-level sections: new checks fold into the existing sections (DynamoDB attribute reading, event emission, error handling), so section numbering 0-6 and the `testing.md` section-6 citation stay valid. Alternative rejected: splitting into topic guides loaded on demand — nothing verified shows Factory loads companion files for droids, and the measured value was a net-shorter prompt.
3. **Point at project docs instead of restating them.** Where AGENTS.md already owns content (side-effects rubric, `unsafe` policy, testing rules), the droid references the canonical file (`docs/development/side-effects/README.md`, AGENTS.md) and checks only what a reviewer must judge. This is the main source of the net length reduction.
4. **main.rs threshold becomes behavioral.** Replace the Warning 25 / Critical 50 line-count row with a wiring-only definition (tracing init, client/config construction, `lambda_runtime::run`; no request/response branching). Three existing wiring-only entrypoints exceed 50 lines and must pass. D22 is updated in the same change to record the recalibration, per AGENTS.md documentation rules. Handler and shared-library rows stay as they are pending D22's open assessment.
5. **Metrics table dropped; check tables stay.** Output contract is the existing Issues and Correctness Checks tables plus the `Summary:` first line. "Error context quality" and "Clones in loops" had no measurement method and are removed rather than redefined.
6. **Shell steps become Read steps.** The review process measures file size by reading the file and counting production lines excluding the `#[cfg(test)]` module, matching the tool set.
7. **Rejected rust-skills imports become a decision record.** A new entry in `docs/decisions/` (indexed in its README) records what was rejected and why (hexagonal architecture, `check_core_imports.py`, pedantic/restriction lint set, new dependencies), so a future pass does not re-litigate. Alternative rejected: a comment block inside the droid — decisions of this kind live in `docs/decisions/` per AGENTS.md.
8. **Verification is comparative, not unit-based.** The droid is a prompt, not code; AGENTS.md test-first does not apply. Verification is: (a) a live Task launch confirms the droid starts; (b) a review run over an archived Rust diff (from `openspec/changes/archive/`) produces findings that match the fixed rules — false findings from the old rules gone, kept checks still firing.

## Risks / Trade-offs

- [Model retirement: a pinned `glm-5.3` stops the droid from starting if Factory retires it] → Accepted with the newer pin on `main`; the fix is a one-line model change in both reviewers.
- [Net-shorter prompt removes redundancy a weak model may have leaned on] → Mitigation: every removal is either incorrect (bad rules, invented metrics) or duplicated elsewhere (checklist, restated AGENTS.md content); all verified-correct guidance stays.
- [Example drift recurs as `konductor-common` evolves] → Mitigation: the source-of-truth note stays, and verification step (b) includes checking the flagship examples compile-match against `error.rs` and `api.rs`.
- [D22 and the droid can drift apart again] → Mitigation: both are edited in the same change and the decision record names D22 as the threshold's home.

## Migration Plan

Single branch: edit `.factory/droids/rust-reviewer.md`, update D22, add the decision record and CHANGELOG entry, run the two verification steps, then archive the change. Rollback is reverting the branch; no deployed state is touched.
