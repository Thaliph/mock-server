# Discovery and redaction

Discovery records **inbound** exchanges (the
endpoints a deployment exposes) and, **outbound** ones: see [Egress aggregation](Egress-aggregation).

## What is recorded

Every inbound HTTP/1 and HTTP/2 exchange that got a response head, except:

- probe requests (they never reach the proxy listener);
- `unframed` and `rejected` exchanges, and exchanges with no response head;
- paths over 2048 bytes or 32 segments (`invalid`);
- `404` and `405` answers that do not match an existing endpoint (counted on the matching endpoint if
  there is one, else dropped as `not_found`, so scanners cannot fill the report).

Inbound HTTPS is not decrypted, so it is not discovered. An upgraded exchange (WebSocket) is recorded
without bodies.

Per endpoint (key: direction, port, method, path template) the report keeps: status counters, a latency
histogram of the time to the response head, the `Host` values seen (at most 16), path parameters, query
keys, request and response headers (at most 64 each), request and response body schemas per media
type, volatile fields, and at most 20 redacted samples.

## Path templating

Paths are split on `/`. A segment is a **parameter** when it looks like an id: digits only, UUID, ULID,
hex of 8+ characters with a digit, an RFC 3339 date or date-time, 16+ characters with a letter and a
digit, a value caught by a redaction detector, or anything containing `@`. Other segments are
literals.

| Seen | Template |
|---|---|
| `/users/42/orders/7` | `/users/{users_id}/orders/{orders_id}` |
| `/42` | `/{param1}` |

A parameter is named after the previous literal segment (`{<literal>_id}`), or `{param<n>}`.
Below one node at most `MIMIC_DISCOVERY_MAX_LITERALS` (32) distinct literals are kept; one more makes
the node **absorbing**: its literals merge into one parameter. gRPC paths are never templated. The
result does not depend on the order in which paths were seen. The controller re-applies templating on
the union of all pods (`MIMIC_STORE_MAX_LITERALS`, 32).

### Paths that you declare

The rules above do not know your API. Two cases go wrong: short identifiers (`/products/ab`) stay one endpoint for each
value, and a fixed route that looks like an identifier (`/products/product-search-1`) becomes a parameter. If you have an
OpenAPI document, copy these paths from it:

```yaml
spec:
  deployment: shop
  discovery:
    paths:
      - /products/{sku}
      - /products/product-search-1
      - catalog.shop.svc:8080/items/{id}
```

- An entry without a host is for the calls that the service gets. With `<host>:<port>` before the path, it is for the
  calls that the service makes to this destination. Use the authority that the endpoint list shows.
- A fixed segment comes before a parameter. A fixed segment that you declare never merges with the others.
- With `/products/{sku}`, each other value at this place is the parameter. Declare each fixed route that you want to keep
  there. The list `/products/` with a slash at the end stays apart.
- The name in `{…}` has no effect: the endpoint list shows `{products_id}`.
- At most 64 entries for each deployment. gRPC paths need none.
- In Kubernetes, the entries apply to pods created afterwards (`kubectl rollout restart`). The controller applies them
  to the stored data at the next push: old values go into the declared parameter. The reverse is not possible: calls that
  are in a parameter already stay there. To separate them, [reset the data](Operations) and record again.

To see why a segment is a parameter, and which places are near the limit of 32 values:

```bash
curl -s http://127.0.0.1:8080/v1/workloads/<ns>/<deployment>/endpoints | jq '.merges, (.endpoints[] | {template, parameters})'
```

`parameters` is `declared`, `limit` (too many values) or `value` (the values look like identifiers). The page of the
deployment shows the same list under **Merged paths**.

## Schemas and volatile fields

Bodies of `application/json`, `*/*+json` and `application/x-www-form-urlencoded` get a schema: types
(`integer` when all numbers are integral), formats (`uuid`, `date-time`, `date`, `email`, `uri`,
`ipv4`, `ipv6`), properties, `required`, array `items`, `additionalProperties`. Any other media type
is opaque: media type and size only. `gzip` and `deflate` bodies are decoded; other
`content-encoding` values (including `br` and `zstd`: no Brotli decoder is linked) make the body
opaque. Schemas hold types and formats, never values.

A field (query key, header, JSON/form leaf) is **volatile** when it was seen at least 3 times and its
distinct-value count is at least half of that (idempotency keys, timestamps, ids). Redacted fields are
always marked `redacted`.

## Limits

| Limit | Value |
|---|---|
| Body parsed | up to 256 KiB (encoded and decoded); larger: media type and size only (`too_large`) |
| Schema size | 512 nodes, 16 levels; an object with more than 128 keys becomes a map |
| Names (query key, header, JSON field) | cut at 128 bytes |
| Query keys / headers per endpoint | 64 / 64 (first in byte order) |
| Volatile fields per endpoint | 128 |
| Samples per endpoint | 20 (deterministic selection: one per status, then one per class, then the rest) |
| Endpoints per sidecar and direction | `MIMIC_DISCOVERY_MAX_ENDPOINTS` (256) |
| Sample bytes per sidecar | `MIMIC_DISCOVERY_SAMPLE_BUDGET` (16Mi) |
| Body bytes in flight | `MIMIC_DISCOVERY_CAPTURE_BUDGET` (8Mi) |
| Records waiting for the recorder | `MIMIC_DISCOVERY_QUEUE` (1024) |
| Endpoints per direction in one push / in the store | 256 / 512 (`MIMIC_STORE_MAX_PUSH_ENDPOINTS`, `MIMIC_STORE_MAX_ENDPOINTS`) |
| Sample bytes per deployment in the store | `MIMIC_STORE_SAMPLE_BUDGET` (4Mi) |
| Deployments with data per namespace | `MIMIC_STORE_MAX_DEPLOYMENTS` (50) |
| Deployments with missing calls per namespace | `MIMIC_STORE_MAX_DEPLOYMENTS` (50), 64 pods and 64 calls for each pod |

Discovery is **best effort under load**: a full queue, capture budget, sample budget or the endpoint
limit make counters and samples partial (counted in `mimic_discovery_*` metrics, see
[Operations](Operations)), and never slow or refuse traffic. At a store limit the controller keeps the
endpoints with the most traffic and refuses new samples unless their endpoint has none of that status
class.

To check completeness before you promote mock assets, compare sample counts at each stage:

- **Sidecar (`mimic_discovery_samples_total{direction,result}`):** `kept`, `replaced`, `rejected`,
  `budget`, and `stripped` (samples removed when a `413` resend sends counters and schemas only).
- **Controller store (`mimic_store_samples_total{direction,result}`):** `observed`, `retained`,
  `dropped_budget`, `dropped_endpoint_limit`, `dropped_authority_limit`, and `evicted` (already-stored
  samples displaced to make room). For each direction, `observed == retained + dropped_budget +
  dropped_endpoint_limit + dropped_authority_limit`.

## Redaction

Applied in the sidecar before anything is stored, logged or sent, and **again** in the controller
before anything reaches Valkey. The marker is a readable **placeholder** `mimic-<type>`: one constant per
type, chosen by the rule that fired and never by the value, so no byte, length or hash of a secret is kept.

| Placeholder | Given by |
|---|---|
| `mimic-auth` | names `authorization`, `proxy-authorization`, `auth`, `credential`; the credential after a scheme other than `Bearer` (`Basic mimic-auth`); a `Bearer `/`Basic ` credential found by value (`Bearer x` under a neutral header) |
| `mimic-token` | name `token`; the credential after `Bearer` (`Bearer mimic-token`); `ghp_`, `glpat-`, `xox*-` tokens |
| `mimic-jwt` | a JWT found by value |
| `mimic-api-key` | name `apikey`; AWS and Google API keys; `sk-`, `sk_live_`, `rk_live_` |
| `mimic-password` | names `password`, `passwd`; the password of a URL's userinfo |
| `mimic-private-key` | name `privatekey`; a PEM block |
| `mimic-secret` | name `secret`; names of `spec.discovery.redact`; unlisted outbound headers |
| `mimic-session` | name `session` |
| `mimic-cookie` | each value of `Cookie` and `Set-Cookie` (`a=mimic-cookie; b=mimic-cookie`) |
| `mimic-signature` | name `signature` |
| `mimic-card` | names `cardnumber`, `pan`, `cvv`, `cvc`; a card number found by value |
| `mimic-iban` | name `iban` |
| `mimic-ssn` | name `ssn` |

A name rule wins over a value rule (`token: <JWT>` gives `mimic-token`, `note: <JWT>` gives `mimic-jwt`);
when several names match, the one that ends last wins (`session_token` gives `mimic-token`). Placeholders are
valid wherever a value can sit (header token, cookie value, URL, JSON string) and no detector catches them, so
redaction is idempotent.

`<redacted>` is the **legacy marker**: data written up to 0.2.0-alpha.1 holds it. Every reader upgrades it to
a placeholder on read (the field name gives the type, else `mimic-secret`), and data is rewritten with
placeholders at the next push. The only place where `<redacted>` remains is the host of a redacted outbound
authority (`<redacted>:443`): a scope key, never a value that gets sent.

**By name** (header name, query key, form field, JSON key). Names are split into tokens (at `-`, `_`,
`.`, case changes, letters/digits) and compared in lower case. Built-in names: `authorization`,
`proxy-authorization`, `cookie`, `set-cookie`, `password`, `passwd`, `secret`, `token`, `apikey`,
`auth`, `session`, `signature`, `credential`, `privatekey`, `cvv`, `cvc`, `cardnumber`, `pan`, `iban`,
`ssn` (plural `s` accepted). `auth`, `pan`, `iban`, `ssn`, `cvv`, `cvc` match whole tokens only; the
others also match inside a token (`JSESSIONID`, `csrftoken`, `clientsecret`). So `X-Api-Key`,
`auth_token`, `client_secret`, `Session-Id` are redacted; `company`, `author`, `panel` are not. The
whole value (a JSON subtree included) becomes the marker, except `Authorization` keeps its scheme
(`Bearer mimic-token`), `Cookie` keeps cookie names, `Set-Cookie` keeps name and attributes.

**By value** (every other string and number): JWTs, PEM blocks, `Bearer`/`Basic` credentials, 13-19
digit card numbers passing Luhn, AWS access key ids (`AKIA`/`ASIA`), tokens with a known prefix
(`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_`, `glpat-`, `xox[abprs]-`, `sk_live_`, `rk_live_`,
`sk-`), and a URL's userinfo password. Path segments and query values are percent-decoded for the
detectors. URLs in header values (`Location`, `Referer`, `Link`, ...) are redacted like path plus
query. The access-log `path` goes through the value detectors too.

### Adding names: `spec.discovery.redact`

```yaml
spec:
  deployment: users
  discovery:
    redact: [x-tenant-key, badge, pin]
```

Up to 64 names of `A-Za-z0-9_-` in one `MimicWorkload`, compared like the built-in ones (case-insensitive, whole tokens,
`-` and `_` ignored). The webhook gives the sidecar the sorted union over every `MimicWorkload`
naming the deployment (`MIMIC_DISCOVERY_REDACT_NAMES`); it applies to pods created afterwards
(`kubectl rollout restart`), but the controller re-redacts every push with the current list, so a name
added later applies to stored data from the next push. On a virtual machine or with Docker Compose, the
sidecar follows the list [without a restart](VM#keys-that-add-to-a-variable).

Non-secret business headers explicitly listed in `spec.mock.matchHeaders` are kept in outbound request samples
for [mock matching](Mock-mode#match-headers). Built-in secret names and `spec.discovery.redact` names are always
rejected, and all value detectors and URL redaction still apply.

### What is never stored

- Opaque bodies (only media type and size).
- Header values, queries, bodies or samples in logs: no log line holds them.
- A hash of a redacted value, or any byte of it: a placeholder only names the kind of secret (accepted limit).
- Keys, seed and tokens.
- Query strings in the access log.

## gRPC reflection

When an inbound HTTP/2 call gets an `application/grpc` or `application/grpc+proto` response, the
sidecar checks the reflection cache of that port. If the port has no lookup yet, the sidecar starts
one lookup to the original destination address.

Security limits:

- The lookup connects only to the local destination address of the inbound connection.
- It never reads `:authority` or `Host` to pick a target.
- It never runs for outbound calls, TLS ports, or in mode `none`.
- It never sends a descriptor, a message name, or a field name to a log line or a metric label.

Protocol and bounds:

- The sidecar asks `grpc.reflection.v1.ServerReflection/ServerReflectionInfo`. If the first answer
  returns `grpc-status` `12` or HTTP `404`, it tries `v1alpha` on the same connection.
- One lookup runs per port and sidecar start, for at most 4 ports (a fifth port gets `limit`).
- Each lookup times out after 2 seconds and reads at most 1 MiB of reflection answers in total.
- While the lookup runs, the recorder drops gRPC exchanges of that port as `reflection_pending` so
  no message is kept without field names.

Names from reflection feed the name rules of redaction and fill `request.fields` and
`response.fields` on inbound samples. The controller checks `fields` on each push, applies
redaction again with those names, and adds `title` to the OpenAPI schema.
`mimic_grpc_reflection_total{result}` counts each lookup when it ends and each `limit` refusal.

### What can still be stored

A secret under an unlisted name **and** in a form no detector recognises (for example a random API key
in a custom header) is kept in samples. Personal data that is not a credential (names, e-mail
addresses, amounts) is kept in samples by design; the `@` rule only keeps it out of path templates. Add
such names to `spec.discovery.redact`, and use an encrypted StorageClass for the Valkey PVC. See
[Security](Security).
