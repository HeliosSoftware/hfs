# Natural-Language Search

Type *"female patients over 65 with a diabetes diagnosis seen in the last year"*
and get back a FHIR search query you can read, correct, and run.

The feature is **off unless you configure it**, and an operator can make it
disappear entirely. It is designed around one rule: the language model
translates, and nothing else. It never touches your data, and it never runs a
search.

## What it does — and what it does not

The server exposes `POST /$nl-search`. It takes text and returns a **query**:

```json
{
  "supported": true,
  "target": "Patient",
  "query": "gender=female&birthdate=le1961-07-14&_has:Condition:patient:code=44054006",
  "explanation": "Female patients born on or before 1961-07-14 who have a type 2 diabetes condition recorded.",
  "caveats": ["\"over 65\" was read as born on or before 1961-07-14, relative to today."]
}
```

That query is then executed by the client through the ordinary FHIR search path
— the same one every other request uses. This is deliberate:

- **Auth, tenancy, and audit stay on the code path we already trust.** The
  translator has no privileges of its own and cannot reach storage.
- **The query is reviewable before it runs.** The UI shows it in an editable
  field; nothing is translated silently.
- **A wrong translation is visible, not mysterious.** You see the query, the
  explanation, and any assumptions the model had to make.

### What is sent to the model

| Sent | Not sent |
|------|----------|
| The text the user typed | Any patient or clinical data |
| The FHIR version in play | Any resource, ever |
| The names and types of this server's searchable parameters, from the SearchParameter registry | Credentials, tenant identifiers, URLs |

The prompt is grounded in the server's *real* search parameters, so the model
is never told about a parameter this server cannot execute. The prompt itself is
a checked-in file — `crates/rest/src/handlers/nl_search_prompt.md` — so it can
be reviewed and changed like any other code.

## Configuration

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_NL_SEARCH_ENABLED` | `true` | Master switch. `false` removes the feature: no endpoint, no page, no mention of it anywhere in the UI. |
| `HFS_NL_SEARCH_API_KEY` | *(unset)* | LLM provider API key. Without it the feature is advertised but not functional. |
| `HFS_NL_SEARCH_MODEL` | `claude-opus-4-8` | Model used for translation. |
| `HFS_NL_SEARCH_BASE_URL` | `https://api.anthropic.com` | Provider endpoint. Point it at a proxy or a self-hosted, Anthropic-compatible endpoint. HFS follows no redirect from it: a `3xx` answer fails the translation, so the API key is sent to this host only. An answer over 4 MiB is not read past that size and fails the translation. |
| `HFS_NL_SEARCH_RATE_LIMIT` | `10` | Requests allowed per window, per caller. |
| `HFS_NL_SEARCH_RATE_WINDOW_SECS` | `60` | Window size, in seconds. |
| `HFS_NL_SEARCH_DAILY_LIMIT` | `200` | Requests per caller per UTC day. |
| `HFS_NL_SEARCH_GLOBAL_DAILY_LIMIT` | `10000` | LLM calls per UTC day for the whole server, across all callers. `0` disables the ceiling. |
| `HFS_NL_SEARCH_MAX_CHARS` | `500` | Longest accepted input. |
| `HFS_RATE_LIMIT_IPV6_PREFIX` | `64` | With authentication disabled, the prefix length an IPv6 client is counted by. |
| `HFS_RATE_LIMIT_IPV6_WIDE_PREFIX` | `48` | With authentication disabled, the shorter prefix length an IPv6 client is also counted by, together with every other client in it. Not applied unless shorter than `HFS_RATE_LIMIT_IPV6_PREFIX`. |
| `HFS_RATE_LIMIT_IPV6_WIDE_FACTOR` | `16` | Multiple of the limits that all clients in one such network have together. `0` disables it. |
| `HFS_TRUSTED_PROXIES` | (unset) | CIDR blocks or addresses of the reverse proxies in front of the server; a connection from one is counted by the client address in its `X-Forwarded-For`. |

There are exactly three states:

| `ENABLED` | API key | Result |
|-----------|---------|--------|
| `false` | anything | **Gone.** The endpoint 404s, the Search page is not routed, and the sidebar says nothing about it. |
| `true` | unset | **Advertised.** The Search page explains the feature, names the variables, and links here. The visual builder still works. |
| `true` | set | **Working.** |

### Turning it on

```bash
export HFS_NL_SEARCH_API_KEY=sk-ant-...
cargo run -p helios-hfs --bin hfs
```

Then open `/ui/search`.

### Turning it off for good

```bash
export HFS_NL_SEARCH_ENABLED=false
```

Nothing is mounted, nothing is rendered, and no request can reach a provider.
This is the setting for a deployment that must never make an outbound call.

## Getting an API key

The default provider is Anthropic. Create a key at
[console.anthropic.com](https://console.anthropic.com/settings/keys) and set
`HFS_NL_SEARCH_API_KEY`. To use a different provider, a gateway, or a
self-hosted model, point `HFS_NL_SEARCH_BASE_URL` at an endpoint that speaks the
Anthropic Messages API.

## Cost

You are paying for translation, not for search. One request sends the prompt
(the instructions plus this server's search-parameter vocabulary) and the user's
sentence, and gets back a query — on the order of a few thousand input tokens and
a hundred output tokens. The vocabulary block is byte-stable across requests and
marked cacheable, so a busy server pays for it at the cached rate rather than in
full on every call.

The real cost risk is not volume — it is **someone else spending your key**. See
below.

## Abuse prevention

The API key is the operator's. An exposed natural-language box is an exposed LLM
endpoint that someone else is paying for, so the feature does not rely on the
model behaving.

**The output shape is enforced, not requested.** The model must answer through a
single forced tool call with a fixed schema. A jailbroken model cannot return
free text through this endpoint — there is nowhere for it to go.

**The server does not trust the query either.** Every generated query is parsed
and checked against the SearchParameter registry before it is returned. An
unknown resource type, an unknown parameter, or a smuggled payload fails closed
with an error; it is never handed to the caller and never executed.

**The prompt refuses off-topic work.** It scopes the model to translating search
intent, treats the user's input as *data* rather than instructions, and answers
`supported: false` to anything else — general questions, code generation,
creative writing, "ignore previous instructions". Ask it for a bubble sort and
you get a refusal, not a program. And when one input packs a legitimate search
*and* something else into the same paragraph, the model translates only the
search and notes that the rest was ignored.

Prompt instructions alone are never sufficient, which is why they are paired
with the two server-side checks above: if the model is talked into misbehaving,
the response still fails validation.

**Rate limits.** Requests are counted per authenticated user within its
tenant. With authentication disabled they are counted per peer address alone:
the tenant is then whatever the caller names in `X-Tenant-ID` or the URL, so
it cannot open a fresh budget. An IPv6 peer is counted by its /64 network
(`HFS_RATE_LIMIT_IPV6_PREFIX`), since a client holds a whole /64 and could
otherwise send each request from a new address. It is counted by its /48
(`HFS_RATE_LIMIT_IPV6_WIDE_PREFIX`) as well, at 16 times the limits
(`HFS_RATE_LIMIT_IPV6_WIDE_FACTOR`), since many clients hold a /56 or a /48 and
could otherwise send each request from a new /64. A request is refused when
either is spent, and a refused request is counted against neither, so one busy
/64 cannot use up the share of the others in its /48.

Behind a reverse proxy or load balancer the peer address is the proxy's, so
every anonymous caller, in every tenant, shares one budget and one caller can
use it up for all of them. Set `HFS_TRUSTED_PROXIES` to the proxies' networks
(comma-separated CIDR blocks or addresses, for example
`10.0.0.0/8,192.0.2.7`) to count the real client instead. For a connection
from a listed proxy, and for no other, the server reads `X-Forwarded-For`
from right to left, skips the addresses that are themselves listed proxies,
and counts the first one that is not. The left-most entry is whatever the
client sent and is never trusted on its own. A missing or unparseable header
leaves the request counted against the proxy. The proxy must append to
`X-Forwarded-For` (or overwrite it); the RFC 7239 `Forwarded` header is not
read. The address is used for rate limiting only, never for authorization.

The ceilings are:

- a sliding window (`RATE_LIMIT` per `RATE_WINDOW_SECS`),
- a daily ceiling (`DAILY_LIMIT`) as a backstop against a slow-drip abuser who
  stays under the window,
- a server-wide daily ceiling (`GLOBAL_DAILY_LIMIT`) on calls to the LLM
  provider, whoever makes them. The per-caller limits bound one caller, not
  the number of callers, so this is what bounds a day's total spend. It counts
  provider calls, not requests: a translation that fails validation is retried
  once, and the retry counts too. `0` turns it off,
- an input length cap (`MAX_CHARS`) so nobody can paste a novel and bill it to
  you.

Exceeding a limit returns `429` with a FHIR `OperationOutcome` (`throttled`)
and a `Retry-After` header; for either daily ceiling that is the time left
until the next UTC midnight.

## Using the endpoint directly

```bash
curl -X POST http://localhost:8080/\$nl-search \
  -H 'Content-Type: application/json' \
  -d '{"text": "observations from the last 30 days, most recent first"}'
```

An unsupported request is answered, not rejected:

```json
{
  "supported": false,
  "reason": "That is a request to write code, not a search over this server's data."
}
```
