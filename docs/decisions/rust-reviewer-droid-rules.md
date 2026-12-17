# Rust reviewer rules stay Konductor-specific

[Decision index](README.md)

- Recorded: 2026-12-17, OpenSpec change `fix-rust-reviewer-droid`.
- Status: accepted.
- Evidence: [rust-reviewer droid](../../.factory/droids/rust-reviewer.md),
  [proposal](../../openspec/changes/fix-rust-reviewer-droid/proposal.md), and
  the reviewed external source `nmoutschen/rust-skills` at commit
  `286aeb69b6e06a0ea4c43fa5c9285a3c7c65f865`.

## Decision and rationale

The droid remains the review enforcement point for Konductor conventions; it
is not a general Rust style guide. A two-round review, including an
independent pass on the current session model and a live start test, found
that the droid could not start (`model: kimi-k2.6` is not in Factory's model
catalog) and that several rules were false, unsafe, or contradicted
`openspec/specs/**`. The change corrects those rules, adds the
linter-invisible checks that fit this codebase, and removes process steps the
droid's `Read`/`Grep`/`Glob` tool set cannot run.

The following imports from `rust-skills` were considered and rejected:

- **Hexagonal service architecture and `check_core_imports.py`.** The
  `rust-service` guide prescribes `App`/`Context`/`Box<dyn Port>` layering and
  a script that forbids `aws_sdk_*` imports in "core". Konductor is
  feature-per-Lambda plus `lib/konductor-common`; the script would flag
  `konductor-common/src/dynamodb.rs` and every handler. The testing guide
  already says "Introduce a trait abstraction only when multiple functions
  duplicate the same AWS interaction pattern, not solely to support mocks"
  ([testing.md](../development/testing.md)).
- **The pedantic/restriction lint set.** `docs-and-lints.md` proposes a broad
  lint configuration and itself warns not to add it to existing code
  unprompted. The workspace gate is `cargo fmt` plus
  `clippy -D warnings` with three workspace lints. The droid must review what
  those gates do not cover, not assume lints that are not enabled.
- **New dependencies and runtimes.** `nutype`, `strum`, `bon`, `clap`,
  Kubernetes/ConfigMap startup, OTLP export, `proptest`, `cargo-fuzz`, and
  `cargo-mutants` either conflict with the Lambda runtime shape and workspace
  dependency set or belong to a separate tooling decision. `cargo-deny` is a
  genuine gap (no `deny.toml` exists), but adopting it is not a droid change.

The droid references project documents instead of restating them: AGENTS.md
for the side-effects rubric and `unsafe` policy, the capability specs for
contracts, and `docs/development/testing.md` for test strategy. That keeps
the prompt net-shorter and lets the source of truth move without stale copies.

## Limits

This change first set `model: inherit`. On 2026-12-26, before it merged, `main`
pinned both project reviewers to `glm-5.3`, and that newer choice stands. A pin
keeps review quality consistent across sessions, but the droid stops starting
if Factory retires the model, as happened with `kimi-k2.6`.

The handler and shared-library file-size thresholds remain under the open
assessment in D22; only the `main.rs` row was recalibrated to a behavioral
wiring contract.

## Validation

The droid starts through the Task tool and replies `READY`. Running the
repaired droid against an archived Rust diff checks that the old false
findings are gone and the kept checks still fire. `openspec validate
fix-rust-reviewer-droid` passes.
