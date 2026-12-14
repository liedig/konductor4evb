# Refuse inexact multipleOf divisors at authoring

[Documentation home](../README.md)

- Recorded date: 2026-10-22
- Change ID: none (found during the `jsonschema` 0.37 to 0.59 upgrade)
- Status: recorded decision; validated by the tests named below.

## Decision and rationale

Schema creation (`POST /schemas`) and version append (`POST /schemas/versions`) reject any `multipleOf` divisor above 9007199254740991 (2^53 - 1) with `400 Bad Request`. The message names the keyword, its JSON-pointer location (for example `#/properties/ledger/properties/units`), and the bound.

The divisor cap is Konductor interoperability policy, not a limitation of the currently installed validator. Earlier validators decided large divisors through `f64`: the 0.37 validator accepted 74 of 316 sampled non-multiples, and 0.59 accepted 5 while rejecting true multiples. Although `jsonschema` 0.64.1 repairs its large-number arithmetic, Konductor retains the established admission boundary so schema acceptance does not change with validator versions or across components that compare schema documents. Admission must not stamp a version onto a payload the schema author did not intend to allow. Divisors up to the bound, and fractional divisors such as `0.5`, are unaffected.

The check walks every position that can hold a subschema, including unknown keywords, because a `$ref` can target them. It skips `enum` and `default` values, which are instances, and treats the keys of `properties`, `patternProperties`, `definitions`, and `dependencies` as names, so a property called `multipleOf` is still allowed.

The check runs only at authoring. Publish-time compilation does not apply it, so a document stored before this gate existed keeps validating instead of turning every publish into `503`. The compatibility checker's exact divisor comparison ([compatibility hardening](harden-schema-compatibility-checker.md)) is unchanged; it reasons about documents, not about the validator's arithmetic.

## Evidence

- `schema_validation::tests::integer_multiple_of_divisors_above_the_exact_bound_are_rejected_wherever_they_appear`, `exact_multiple_of_divisors_and_non_schema_values_are_not_rejected`, and `draft4_upgrade_compatibility::large_divisor_rejection_describes_konductor_policy` in `lib/konductor-common/src/schema_validation.rs`
- `integer_multiples_compare_exactly_up_to_the_largest_safe_divisor` and `integer_multiple_of_divisors_above_two_pow_53_minus_1_are_refused_at_authoring` in `lib/konductor-common/src/schema_compatibility/regression_tests.rs`
- `create_schema_with_an_inexact_multiple_of_divisor_returns_400` and `append_version_with_an_inexact_multiple_of_divisor_returns_400` in `event-streams/functions/schema-admin/src/handler.rs`

[Decision index](README.md)
