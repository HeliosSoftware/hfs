# Multi-Tenancy

The Helios FHIR Server has first-class multi-tenancy support. All storage operations are scoped to a tenant, ensuring complete data isolation at the query level.

## Tenant Routing

Configure how the server identifies the active tenant with `HFS_TENANT_ROUTING_MODE`:

| Mode | Description |
|------|-------------|
| `header_only` (default) | Tenant ID comes from the `X-Tenant-ID` request header |
| `url_path` | Tenant ID is the first path segment: `/{tenant-id}/Patient` |
| `both` | Accept either header or URL path |

## Examples

### Via Header (default)

```bash
curl -H "X-Tenant-ID: clinic-a" http://localhost:8080/Patient
curl -H "X-Tenant-ID: clinic-b" http://localhost:8080/Patient
```

### Via URL Path

```bash
# Requires HFS_TENANT_ROUTING_MODE=url_path or both
curl http://localhost:8080/clinic-a/Patient
curl http://localhost:8080/clinic-b/Patient
```

## Configuration Reference

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_DEFAULT_TENANT` | `default` | Tenant ID used when none is specified |
| `HFS_TENANT_ROUTING_MODE` | `header_only` | How tenant is resolved from the request |
| `HFS_TENANT_STRICT_VALIDATION` | `false` | Return an error if URL and header tenant disagree |
| `HFS_TENANT_REQUIRE_PROVISIONED` | `false` | Reject (`404`) a request for a tenant that was not provisioned through the admin API (backends that keep a tenant registry). While this and authentication are both off, a caller chooses its tenant, so per-tenant caps do not bound it: only the shared `HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS`, `HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS` and `HFS_EXPORT_MAX_JOBS_ANONYMOUS` budgets do, and startup logs a warning saying so |
| `HFS_AUTH_TENANT_CLAIM` | `tenant_id` | JWT claim carrying the tenant id when authentication is enabled |
| `HFS_AUTH_REQUIRE_TENANT_CLAIM` | `false` | Never serve a token without the tenant claim from the default tenant: a user token is refused `401`; a token whose scopes are all `system/` scopes keeps the cross-tenant admin API and is refused `403` on tenant-scoped routes |

With authentication enabled, a token that carries the tenant claim is bound to
that tenant. It is refused `403` on the cross-tenant admin API
(`/admin/tenants`, `/console/metrics/tenants`, `/console/metrics/traffic`)
whatever its scopes; that API takes a `system/*` token with no tenant claim.

A token that carries no tenant claim is served from `HFS_DEFAULT_TENANT`, and
refused `403` when the request names another tenant. Each request served that
way is logged at `debug` and counted in `auth_tenant_claim_fallback_total` on
`/metrics`. In a multi-tenant deployment where every user must belong to a
tenant, set `HFS_AUTH_REQUIRE_TENANT_CLAIM=true`: a user token without the
claim is then refused `401`. A token whose scopes are all `system/` scopes (no
`user/` or `patient/` scope) is still accepted without the claim, for the
cross-tenant admin API only. On every tenant-scoped route it is refused `403`
instead of being served from the default tenant, whether or not the request
names a tenant. The one exception is the web UI's conformance self-call: a
`GET` of `/metadata`, `/SearchParameter` or `/CompartmentDefinition` made with
the configured `HFS_OUTBOUND_BEARER_TOKEN` is still served from the default
tenant, and is the only request the counter then counts.

## Implementation Notes

All persistence operations accept a `TenantContext` as their first argument. Storage backends enforce tenant boundaries at the query level — there is no application-level filtering after the fact. Data isolation is guaranteed even when backends share the same underlying database or index.
