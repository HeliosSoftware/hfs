# helios-ui browser tests (Playwright + axe-core)

The outer ring of the UI test pyramid (issue #249): behavior only a real browser
can observe — WCAG 2.2 AA conformance, `theme.js` before first paint, the
`/_user/settings` merge-patch, progressive enhancement with JS off, and the
no-CDN invariants. The fast inner ring stays in Rust (`crates/ui/tests/*.rs`,
`tower::oneshot`).

Everything Node lives here; the cargo workspace is untouched.

## Layout

Specs live in `tests/`; the **Page Object Model** lives in `pages/` — one class
per page/component, wired onto Playwright's `test` via `pages/fixtures.ts`. Specs
import `{ test, expect }` from `../pages/fixtures` and receive page objects as
fixtures (`async ({ resources, history }) => …`); `pages/api.ts` seeds resources
over the REST API for state-dependent tests.

Most projects share one server and one user (`l2:`, the default when auth is
disabled) across every test. The server-side rail state introduced by
#754/#755 — "recently used" + "last selected" per page, stored in `rails`
under `/_user/settings` — is therefore per-*user*, not per-test: without a
reset, a selection recorded by one test would still be there for the next one
to restore from. `pages/fixtures.ts`'s `page` fixture resets `rails` (a merge
patch of `{"rails": null}`) before every test runs. Nothing else under
`/_user/settings` is touched by the reset.

The reset is **100% best-effort** and never fails a test over its own result:
the whole request is wrapped in `try`/`catch`, and no response status is
checked at all. This matters beyond the plain SQLite leg — the `auth` and
`auth-degraded` projects run against `HFS_AUTH`-enabled servers and this
fixture carries no bearer token, so the reset there always comes back
401/403; other legs can 501 (no settings store configured) or fail to connect
outright. All of that is silently swallowed; only navigation failures a test
actually depends on should ever fail it.

The same `page` fixture fails a test in teardown when its page logged a
Content-Security-Policy violation (#3679, `pages/csp.ts`). A browser only logs
a blocked script, handler or load; the control then does nothing. Messages
from another origin's document, such as the identity provider's login page,
are ignored. `crates/hts-ui/e2e/fixtures.ts` applies the same check to the HTS
suite.

| Path | What it covers |
|------|----------------|
| `tests/a11y.spec.ts` | axe-core WCAG 2.2 AA over every full page, light × dark, plus three targeted states on the ViewDefinition editor (#821): the completion popup, the lint hover tooltip, and the lint panel, each open, in both themes |
| `tests/no-cdn.spec.ts` | no off-origin requests, no page errors, no inline `<script>` — every page, plus a whole ViewDefinition editing session (#821: an edit that fires the lint's server round trip, then a completion popup) |
| `tests/theme.spec.ts` | FOUC guard, OS-preference precedence, PATCH merge-patch, server-roam, graceful degradation |
| `tests/chrome.spec.ts` | the collapsible nav: toggle, aria sync, localStorage cache, `/_user/settings` roam |
| `tests/dashboard.spec.ts` | stat cards, chart, time-window + legend link controls |
| `tests/resources.spec.ts` | type rail (filter narrows list and recents + live counts), **every resource type is reachable**, modal open/close, delete |
| `tests/resources-editor.spec.ts` | edit flows: Create targets the picked type, inline binding validation, Save blocked on invalid, raw-edit round-trips |
| `tests/editor-controls.spec.ts` | fold/expand, add-node (+filter), remove, `value[x]` choice, ad-hoc extension, standalone `/ui/editor` |
| `tests/history.spec.ts` | version rail, from/to selects, the **show-metadata diff checkbox**, deep-link, not-found |
| `tests/compartments.spec.ts` | rail + tabs, the membership tester's four outcomes (member/self/not-member/fan-out), the stored `last` restore through the nav, standalone-editor deletion with refreshed definitions and seed restoration, and one Delete confirmation/request after repeated boosted navigation, including cancel/Escape/backdrop and the native fallback (#1771) |
| `tests/back-navigation.spec.ts` | Back shows current data (#3765): after a delete the result list has the server's current rows, and after a tenant switch it has the selected tenant's rows; after Back no script `fetch` is answered from the disk cache (#3886, read through CDP). The second test provisions a tenant, deregisters it at the end so later specs see a single-tenant sidebar, and skips if there is no tenant store |
| `tests/search-builder.spec.ts` | Shared builder in Search mode: run → results, pagination, conditions, per-type parameter catalog, existing Saved/Recent loading in Search and Resources, and settings-unavailable behavior |
| `tests/nl-search.spec.ts` | NL mode toggle; translation lands a query and never runs it; refusal; example chips (stubbed `/$nl-search`) |
| `tests/search-parameters.spec.ts` | registry table, htmx rail filter (list and recents), facet narrowing, row → detail |
| `tests/tenants.spec.ts` | add-tenant slide-over, htmx search filter, delete (skips if no tenant store) |
| `tests/sql-view-definitions.spec.ts` | View Definitions playground: rail (filter-as-you-type narrows list and recents without a discard prompt over a dirty draft, #1275), live `$sql-run` preview (#752); the guided-form card beside the editor (#843) — add a column from the form, edit `resource` in CodeMirror and see the row (and an invalid value's error) sync back, Ctrl+Z after a form edit, the two cards' shared internally-scrolling height, and the row↔editor cross-highlight in both directions (hover a row, click a JSON line, reveal stays inside each pane's own scroll); (#1757) Format on the Definition (JSON) card — Shift+Alt+F and the Format button rewrite whitespace only, sync the textarea, keep focus in the editor and undo in one Ctrl+Z; invalid JSON is left untouched and reported beside the button until the next edit; the card head does not overflow at 1280 or 768 px wide |
| `tests/vd-editor-lint.spec.ts` | the ViewDefinition editor's lint UI (#821): gutter marker + underline for an unknown key, the hover tooltip's message and fix buttons, applying a fix by click, Ctrl+. (one action applies directly, several open a quick-fix menu next to the cursor; Ctrl-Shift-M opens the lint panel), a duplicate column name's `_2` fix, an extra iteration directive's remove fix leaving valid JSON, an undeclared constant underlined at exactly its own `%name` token, Ctrl+Z undoing a fix in one step, the save-with-errors confirmation (cancel/accept, never for a valid document or for Duplicate), and `?lang=es` rendering |
| `tests/vd-editor-completion.spec.ts` | the ViewDefinition editor's completion popup (#821): structural keys inside `column[]` (offered, excluded-if-present, required marker), skeleton insertion with valid surrounding commas and the cursor left inside the value, FHIRPath elements after a dot, the ancestor `select`'s own `forEach` context, `%` for constants/environment variables, a function candidate's call insertion, no popup/request outside a completion context, Ctrl+Space opening it with nothing typed, and the required marker's `?lang=es` translation; (#1757) Tab accepts the highlighted option while the popup is open, moves focus on to Cancel when the popup is closed or after Escape, and never leaves the editor when pressed right after the popup opens |
| `tests/sql-libraries.spec.ts` | SQL Queries/SQL Views playgrounds (#839): rail split by kind, SQL pane decode/highlight/roundtrip, the live `$sql-run` preview, recents (and the rail filter-as-you-type narrowing them), and a parse error's tinted line — plus, since #840, the Details section's own `describe`: a guided-form edit lands in the JSON pane and Save persists the merge, an invalid value errors on its row without saving, Save fuses an edited SQL pane with an edited Details title into one Library, Ctrl+Z after a form edit, the two Details cards' shared internally-scrolling height, and the type-code Save gate (`sql-view` saved from SQL Queries, and the reverse) on both routes; and, since #841, the Parameters card's own `describe`: an undeclared `:fam` placeholder shows a hint with a *Declare* button, declaring it writes `Library.parameter` into the (unsaved) Details JSON and reveals a form-associated value field, filling it runs the query and clears the "waiting" notice, clearing it waits again while the last successful table stays on screen, and Ctrl+Z in Details undoes the declaration as one step; and, since #842,
the Tables panel's own `describe`: on a SQL View, *Add table* searches and
selects a ViewDefinition, autofills the Alias from the option's own name,
*Add* resolves and renders the row (with a link to the ViewDefinition's own
page) and carries the dependency into the (unsaved) JSON pane, *Used by*
lists the SQL Query created in the test as depending on it, and *Remove*
clears the row and the JSON entry again (removing the *only* declaration a
still-referenced SQL reads turns it into its own unknown-table row instead
of emptying the card, #842/04) — none of it ever saved; and, since #842/04,
the "Unknown-table lint and Columns" `describe`: typing an undeclared table
name lints live (notice, tinted line, `@codemirror/lint` underline with a
hover tooltip, a gutter marker, a red *Reads from* row) with the previous
table and Columns card left on screen under a "last successful run" meta,
*Declare* fills the always-visible add row's alias with that exact name and
focuses its search field, and resolving it through the combobox clears the
lint, refreshes the table, and fills Columns with the newly declared
label's own origin; (#1757) Tab leaves the SQL editor for Cancel; Format on the Library (JSON) card (button and Shift+Alt+F) formats the Details JSON and leaves the SQL alone, with no Format control on the SQL card and no effect from the shortcut inside the SQL editor; and the preview notice (a broken edit, "Waiting for a value") renders inside the SQL card, between the editor and the Save row, with the results table still below the tables panel |
| `tests/editor-pair.spec.ts` | The shared editor/guided-form host (`assets/editor-pair.js`, #840) — coverage of the pairing's own contract that is not tied to one page: the invalid-JSON chip still switches after a guided-form round trip has replaced the `.editor-form` card underneath it |
| `tests/unsaved-navigation.spec.ts` | Internal discard-and-leave confirmations (#1880): Cancel/Escape/backdrop, baseline undo/focus, rail/Create/GET destinations and submitter overrides, pending primitive settlement, changed drafts, cancelled/failed/204 navigation recovery, downloads/new-tab/modifier/anchor exclusions, HTMX replacement vs fragment updates, real native fallback, Resources modal navigation, boosted script reloading, rejected Library saves, and native reload/tab-close protection |
| `tests/auth/unsaved-navigation.spec.ts` | The same local draft guard with bearer authentication enabled and with outbound self-fetch unavailable; no REST seed/write and no claim of a logged-in Keycloak session |
| `tests/nojs/*.spec.ts` | the README promise: the UI works with JavaScript disabled (`nojs` project) — includes `sql-view-definitions.spec.ts`'s and `sql-libraries.spec.ts`'s own cases: the guided-form card (#843/#840) stays hidden and both editors work alone; (#821) a ViewDefinition with lint errors still saves through Save with no dialog and no `.cm-editor` on the page at all; for `sql-libraries.spec.ts`, editing the Details JSON's own `application/sql` attachment by hand wins over the SQL card on Save (#1233 — the JSON is the document of record, the card only fills in when the JSON carries no readable SQL attachment of its own), (#841) the Parameters card's native `<details>` disclosure plus a plain `formaction` submit adds a declaration and re-renders the page around it, with the saved page then showing the "waiting" notice for the still-unfilled value, (#842) the Tables panel's own fallback textarea (`data-combobox-fallback`) takes a hand-typed `ViewDefinition/{id}` reference — *Add table* re-renders the page around the resolved row and Save persists the `depends-on` entry, and (#842/04) saving a SQL that reads an undeclared table shows the same lint notice and red row on `?…&saved=1`'s own server-rendered page, with the always-visible add row's own alias already pre-filled — the only way a no-JS visitor can reach it |

Pure-function browser modules (`assets/combobox.js`; `assets/editor-pair.js`'s
`minimalChange`; `assets/vd-editor.js`'s completion/diagnostic-fix helpers
(#821) — `skeletonForDetail`, `classifyObjectGap`, `buildKeyInsertion`,
`codePointOffset`/`utf16OffsetForCodePoints`, `stringContentRange`,
`escapeJsonStringContent`, `removeKeyRange`; `assets/sql-library-sync.js`'s
own base64/JSON helpers behind the live Details JSON <-> SQL card sync
(#1233) — `encodeSql`, `decodeSql`, `findSqlAttachment`, `sqlFromJson`,
`jsonWithSql`; `assets/code-editor.js`'s whitespace-only JSON formatter
(#1757) — `formatJson`, `mapOffset`; the vendored bundle's own export surface
and size budget) get a third, faster ring: plain Node tests under `unit/`
(`editor-pair.test.cjs`, `vd-editor.test.cjs`, `code-editor.test.cjs`,
`codemirror-bundle.test.cjs`, `sql-library-sync.test.cjs`), run with
`npm run test:unit` — no browser, no server. `editor-pair.js`,
`vd-editor.js` and `code-editor.js` are wired UMD-style (`module.exports`
under Node; `window.HfsEditorPair` / `window.HfsCodeEditor` / auto-mount
under a real `document`) specifically so this stays possible without a
second copy of the diff algorithm, the completion helpers or the formatter.

Enhancements derived from #1771's repeated Delete confirmations also exercise
the shared row-navigation and JSON-fold listeners through repeated script loads
and replacement nodes (`unit/delegated-lifecycle.test.cjs`), with real boosted
navigation before row activation and editor folding in the browser specs.
`unit/native-dialog-policy.test.cjs` tests the same native-dialog policy used by
the page fixture: unexpected confirm/alert/prompt dialogs fail, `beforeunload`
remains allowed, and an intentional native interaction needs an exact one-shot
type/message/response allowance. The existing Saved Queries Rename prompt has
its own allowance and persistence test; unused or repeated allowances fail.
Fallback confirmation tests stub `window.confirm` and count its calls instead
of exempting native confirmations globally.

## Run it

```bash
# 1. Build the server once (the suite boots it via boot.mjs).
cargo build -p helios-hfs --features ui

# 2. Install deps + a browser (first time only).
cd crates/ui/e2e
npm ci
npx playwright install chromium

# 3. Run.
npx playwright test              # all projects
npx playwright test theme        # one spec
npx playwright test --ui         # watch mode
npx playwright show-report       # last HTML report
```

`boot.mjs` starts the most recently built `target/{release,debug}/hfs` on
`127.0.0.1:8080` with a throwaway SQLite DB, and Playwright tears it down.
Locally the suite reuses a server you already have up on that port; set `CI=1`
to force a fresh boot.

The axe gate is strict: **every** WCAG 2.2 AA rule (including `color-contrast`,
in both themes) is a hard failure.

## Driving an external server

Set `HFS_E2E_BASE_URL` to point the suite at an hfs you started yourself; the
config then skips `boot.mjs` and drives that server instead:

```bash
HFS_E2E_BASE_URL=http://127.0.0.1:8080 npx playwright test
```

This is how the backend matrix runs it: `ui-tests-matrix.yml` builds hfs with
every storage backend, boots it on the runner host against a containerized
Postgres / Mongo / Elasticsearch / S3, and runs this suite (in the Playwright
container) against `http://<runner-ip>:<port>`. The per-PR `ui-tests.yml` stays
on SQLite for fast feedback; the matrix is manual + nightly.

Search lifecycle coverage in Resources and Search uses delayed FHIR
responses to check replacement, cancellation, previous results, elapsed time,
and the sixty-second waiting notice. Timer checks use the browser clock; request
cancellation must also be observed on the pending request. Manual captures use
matching data, viewport and interactions before and after the change.

## Unsaved navigation checks

Internal navigation asks the shared application dialog before replacing a dirty
editor. Cancel, Escape and backdrop dismissal preserve the draft, baseline and
focus; acceptance replays the requested action once. Browser-controlled exits
continue to use `beforeunload`. The fixture allows that native type, so tests
explicitly inspect `dialogsSeen` to prove absence of a second prompt. The native
fallback uses an exact one-shot `expectNativeDialog` allowance.

Focused navigation coverage runs with:

```bash
npx playwright test tests/unsaved-navigation.spec.ts tests/unsaved-changes.spec.ts tests/editor-navigation.spec.ts tests/paired-editor-navigation.spec.ts --project=chromium
npx playwright test tests/a11y.spec.ts --project=chromium --grep=issue1880
npx playwright test tests/auth/unsaved-navigation.spec.ts --project=auth --project=auth-degraded
```

Auth projects boot their existing isolated servers when no external base URL
is supplied. Their navigation smoke edits a local new ViewDefinition and makes
no protected REST write; backend matrix runs reuse the ordinary chromium specs.
The `nojs` paired-editor specs preserve native HTML navigation without the JS
confirmation enhancement.
