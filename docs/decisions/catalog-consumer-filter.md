# The consumer domain filter applies to platform roles in the schema catalog

[Documentation home](../README.md)

- Recorded date: 2026-12-26
- Area: Identity and access, web UI
- Status: accepted. Reverses the October 2026 change that made platform roles
  bypass the entitlement filter when they named a consumer domain.

## Decision

`GET /schemas?consumerDomain={domain}` lists only the schemas that domain is
entitled to, for every caller. `platform-admin` and `platform-auditor` need no
binding on the domain. Without `consumerDomain` they still receive the
platform-wide catalog.

In the console, the catalog's consumer domain filter defaults to "All domains"
for platform roles, and an empty result says why it is empty.

## Why

The October change fixed a real complaint: an administrator who picked a
consumer domain on a fresh install saw an empty catalog. Ignoring the parameter
removed the empty page, but it left a filter that did nothing. It also listed
schemas the chosen domain could not subscribe to, because subscribing requires
a covering entitlement even for an administrator.

The empty page was confusing because the console gave no reason for it and no
way back to the full list. Both are now fixed in the console.

## Alternative considered

**Hide the filter for platform roles.** This needs no API change. It was
rejected because administrators start a subscription from the catalog by
choosing a consumer domain first.

## Consequences

- A platform-role client that sends `consumerDomain` and expects the full
  catalog must drop the parameter.
- Schema detail is unchanged. Platform roles can read any schema, covered or not.

## Evidence

`platform_roles_see_only_the_queried_consumers_entitled_schemas` in
`event-streams/functions/list-schemas/src/handler.rs` and
`web/tests/ui/catalog-filters.spec.ts`.

[Decision index](README.md)
