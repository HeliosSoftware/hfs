---
name: review-pr
description: Review an HFS pull request end to end and give a merge verdict. Use when the user says "review PR 1234", "help me review <PR link>", "should we merge this PR", or passes a PR number or URL to review. Checks the PR out in new git worktrees, tests the behavior with and without the change, assesses security fixes for wider implications, measures performance when an impact is likely, files follow-up issues that are not already recorded, posts the review on the PR with those issues listed, and ends with a clear merge / do-not-merge verdict.
---

# Review a pull request

Input: a PR number or URL, plus anything the user adds ("focus on the Mongo
path", "don't post the review", "don't file issues").

The deliverable is a **verdict backed by evidence you produced yourself**: the
behavior observed without the change, the behavior observed with it, and what
else the change affects. Reading the diff is not a review. The PR description
and its green CI are claims to check, not evidence.

## Hard rules

- Work only in new worktrees (step 2). Never switch branches, pull, or build in
  the main checkout: other sessions use it.
- Do not push to the PR branch, approve, request changes, merge, or close
  anything unless the user asked for that.
- Filing follow-up issues (step 6) and posting the review on the PR as a
  comment that lists them (step 7) *are* part of this skill, unless the user
  said not to. The posted review is always a `COMMENT`, never an approval or
  a change request.
- Never claim a result you did not observe. If a test could not be run, say
  which one and why.

## 1. Read the PR

Use the REST API. On this repo `gh pr view --comments` and `gh pr edit` fail
with a Projects-classic GraphQL error, and `gh pr checks --json` does not
exist in older `gh` builds (it prints usage and exits 0).

```bash
R=HeliosSoftware/hfs; N=<number>
gh api repos/$R/pulls/$N --jq '{title,user:.user.login,draft,base:.base.ref,head:.head.sha,mergeable_state,body}'
gh pr diff $N --name-only
gh pr diff $N
gh api repos/$R/issues/$N/comments --paginate --jq '.[]|{user:.user.login,body}'
gh api repos/$R/pulls/$N/comments  --paginate --jq '.[]|{user:.user.login,path,line,body}'
gh api repos/$R/pulls/$N/reviews   --paginate --jq '.[]|{user:.user.login,state,body}'
gh api "repos/$R/commits/<head sha>/check-runs?per_page=100" --jq '.check_runs[]|[.name,.status,.conclusion]|@tsv'
```

Read the linked issue too (`gh issue view <n>`). It states the bug the PR must
fix; the review tests against the issue, not against the PR's own description.

Establish before going further:

- **What "without" means.** Normally the merge base with `main`. For a stacked
  PR (its base is another PR's branch, or the body says "depends on #X") the
  "without" commit is the parent PR's head, and the verdict must give the
  merge order.
- **What kind of change it is**: bug fix, security fix, feature, performance
  work, refactor, CI/docs only. That decides steps 4 and 5.
- **Which crates, backends and FHIR versions it touches.** Load the matching
  project skill (`/test-hfs`, `/work-with-hts`, `/work-with-auth`,
  `/work-with-sof`, `/work-with-ui`, ...) for how to run that area.

## 2. Create the worktrees

Two worktrees beside the main checkout, each with its own `target/`:

```bash
git fetch origin pull/$N/head:pr-$N
git fetch origin main
BASE=$(git merge-base origin/main pr-$N)        # or the parent PR's head when stacked
git worktree add ../hfs-$N pr-$N
git worktree add --detach ../hfs-$N-base $BASE
```

- **Never point both at one `CARGO_TARGET_DIR`.** Cargo hashes workspace
  crates by relative path, so the two builds overwrite each other and the
  "without" run silently links the "with" code (or the reverse).
- Compiling leaves thousands of R6 spec files dirty by `stat` only. Never
  `git add -A` or `git commit -a` in a worktree; see "Windows and worktree
  notes" in `CLAUDE.md`.
- If the paths already exist, another session may own them. Do not reuse or
  remove them; pick `../hfs-$N-review` and say so.

## 3. Test with and without the change

Prove two things: the problem exists without the PR, and it is gone with it.

1. **Write down the observable claim** in one sentence before building
   anything: "`GET /Patient?_has:...` returns 500 on PostgreSQL; with the PR it
   returns the matching patients."
2. **Run the PR's own new tests against the base.** Copy only the new or
   changed test files into the base worktree (`git -C ../hfs-$N-base checkout
   pr-$N -- <test paths>`). They must fail there for the reason the PR gives.
   A new test that passes on the base proves nothing: report it as a finding.
   If the test cannot compile on the base because it uses new API, reproduce
   the behavior another way (next point) and say so.
3. **Reproduce it independently** when the behavior is reachable from outside:
   build the binary in each worktree, start both servers and send the same
   requests. Do not rely only on tests the author wrote; they share the
   author's blind spots. Add cases the PR does not cover: other backends,
   other FHIR versions, another tenant, empty and oversized input, the
   neighbouring code path.
4. **Run the affected crates' suites on the PR** to look for regressions, on
   every backend the change touches (SQLite, PostgreSQL, MongoDB,
   Elasticsearch, S3; containers via testcontainers, see `/test-hfs`).
5. **Lint what CI lints** when the PR is not yet green: copy the clippy
   command from the `lint-clippy` job in `.github/workflows/ci.yml`, and run
   `rustup update stable` first because the runners float on latest stable.

Build and run rules that have cost time before:

- Scope every run to the affected crates, without debug info:
  `CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
  cargo test -p <crate> [-p <crate>] --features <needed> --no-fail-fast`.
  Never run `cargo test --workspace --all-features` locally: the target
  directory grows past 200 GB.
- One heavy build at a time. Build the base, then the PR, not both at once;
  check `free -g` and `df -h .` first. Launch anything longer than a few
  minutes so it survives a session restart (`systemd-run --user` on Linux).
- For a throwaway server: the port is `HFS_SERVER_PORT`; start it from inside
  the worktree (the search-parameter `./data` directory is resolved against
  the working directory); isolate the database with `HFS_DATABASE_URL`, not
  `HFS_DATA_DIR`; pick free ports, never 8080; stop only the PIDs you started.
- A failure that also happens on the base is not the PR's fault. Check the
  base before blaming the PR, and check whether `main` CI fails the same way.

Record the exact commands and the pass/fail counts for both sides. They go in
the report.

## 4. Security fixes: look past the patch

Do this whenever the PR fixes or touches a security property: authentication,
authorization or scopes, tenant isolation, injection, SSRF or outbound
fetches, secrets in logs or errors, resource exhaustion (unbounded input,
recursion, memory), cryptography, audit logging. Load `/work-with-auth` or
`/work-with-audit` when relevant.

Answer each question with evidence, not by inspection alone:

- **Is the hole closed?** Run the exploit against the base (it must work) and
  against the PR (it must fail), then try to get around the fix: other
  encodings, casing, other HTTP methods, the same call inside a batch or
  transaction Bundle, conditional operations, `_include`/`_revinclude`/chains,
  history and `$operations`, paging links, the tenant-in-URL and
  tenant-in-header routes.
- **Where else does the same pattern live?** The same code usually exists once
  per backend and once per entry point. Search the sibling backends
  (`crates/persistence/src/backends/*`), the other servers (`hfs`, `hts`,
  `sof-server`, `fhirpath-server`), the UI proxy routes, bulk export and bulk
  submit, subscriptions delivery. Probe each hit; an unfixed sibling is a
  follow-up issue at minimum and may be a reason not to merge.
- **Does the fix break legitimate use?** A tightened check must still pass
  every valid request shape. Test the allowed cases next to the denied ones.
- **What does the fix itself add?** New error text that leaks internals, a new
  limit with no configuration or no documentation, a check that costs a query
  per request, a deny path that is not audited.
- **Is data already affected?** If the bug let bad state be written (wrong
  tenant, unindexed rows, stored payloads), say whether existing deployments
  need a cleanup or migration.

The repository is public. In issues and PR comments describe the weakness and
where it lives, but leave out working exploit payloads. If you find something
on `main` that is exploitable without credentials or that crosses tenants, stop
and ask the user how to report it before filing anything public.

## 5. Performance: measure when an impact is likely

Decide explicitly, and say which way you decided and why. An impact is likely
when the PR touches a hot path: search query building or SQL/aggregation
shape, index definitions or index writes, ingest and bulk paths,
serialization, per-request middleware, locking or pool use, anything that runs
once per resource or per row, a new unbounded loop or allocation, schema
migrations on large tables.

When likely, measure base against PR:

- Release builds (`--release`), same data, same machine, one side at a time.
- A workload at a realistic size for that path. Small fixtures hide
  quadratic behavior; state the row and resource counts.
- At least five runs per side; report the median and the spread, and the
  machine load at the time (`uptime`). Other sessions share this machine; a
  difference smaller than the run-to-run spread is "no measurable change".
- For query changes, capture the plan on each side (`EXPLAIN (ANALYZE,
  BUFFERS)`, SQLite `EXPLAIN QUERY PLAN`, Mongo `explain("executionStats")`).
- Measure memory (peak RSS) when the change buffers or batches.

When not likely, write one sentence in the report: "Performance not measured:
the change is confined to <path>, which runs once per <event>."

## 6. Follow-up issues

Collect everything found that should not block or bloat this PR: unfixed
sibling code paths, missing tests, pre-existing bugs met on the way,
documentation gaps, flaky tests, performance work.

For each one, **search before filing**. Use several different keyword sets,
both states, and look at open PRs too:

```bash
gh issue list --search "<keywords> in:title,body" --state all --limit 30
gh pr list --search "<keywords>" --state open --limit 20
```

- Already recorded and open: do not file. Cite its number in the report; add a
  comment there only if you have new evidence.
- Recorded but closed as fixed, and you reproduced it on `main`: say so in the
  report and ask the user whether to reopen or file a new one.
- Not recorded: file it following `/create-issue` (title, body shape, labels
  that exist). Reference the PR ("Found while reviewing #N"), give file and
  line, and the reproduction. One issue per problem.

Do not assign issues to anyone unless the user asks. Things that *must* change
before merging are review findings, not follow-up issues.

## 7. Verdict and report

Start the report with the verdict, on its own line, as exactly one of:

- **MERGE** — verified, nothing blocking.
- **MERGE AFTER: <the specific changes>** — list each required change with
  file and line. Nits are not required changes.
- **DO NOT MERGE** — with the reason: does not fix the problem, breaks
  something, the approach is wrong, or it is superseded by #X.

No "looks good overall", no "probably fine". If the evidence is incomplete,
the verdict is "MERGE AFTER" or "DO NOT MERGE" plus what is missing, never a
hedge.

Then, in this order:

1. **Why**, in two or three sentences.
2. **With and without**: a table of each scenario, the result on the base, the
   result on the PR. Include the commands, or the path of the script that ran
   them.
3. **Security assessment** (when step 4 applied): closed or not, bypass
   attempts, sibling paths checked and what each showed.
4. **Performance** (measured numbers, or the one-sentence reason it was not
   measured).
5. **Findings in the PR**, split into blocking and non-blocking, each with
   `path:line`.
6. **Follow-up issues**: filed (with links) and already recorded (with links).
7. **Merge mechanics**: CI state on the head, behind or conflicting with
   `main`, stack order, anything to do after merging (migration, config,
   deleting a secret).
8. **What was not tested**, and why.

### Post the review on the PR

Post the report on the PR, unless the user said not to. Write it to a file
outside the worktrees and post it as a `COMMENT` review, never as an approval
or a change request unless the user asked for that:

```bash
gh api -X POST repos/$R/pulls/$N/reviews -f event=COMMENT -F body=@review.md \
  --jq .html_url
```

The posted text is for the PR author and for whoever reads the PR later:

- Same order as the report: verdict first, then the sections above. No
  session references, no local paths (worktrees, scratch files, script
  locations); paste the commands that matter instead.
- **Always include the "Follow-up issues" section**, as a list with one line
  per issue: `#1234` and what it covers, in two groups, "Filed from this
  review" and "Already recorded". Write the bare `#number` so GitHub links the
  PR and the issue to each other. When there are none, say "No follow-up
  issues."
- The rule from step 4 holds: describe a weakness and where it lives, without
  working exploit payloads. Leave out anything you stopped to ask the user
  about.

Post once, after step 6, so that every issue number exists. On a re-review,
post a new review that says what changed since the last one; do not edit the
old one. If follow-up issues are filed after the review was posted, add them
in a PR comment (`gh api -X POST repos/$R/issues/$N/comments -f body=...`).

Give the URL of the posted review in the report to the user. If posting
failed, say so and say where the review text is.

## 8. Clean up

Target directories are large and the disk is shared.

- Stop every server and container you started.
- Delete `target/` in both worktrees once the report is written.
- Remove the worktrees and the local `pr-$N` branch when the verdict is final.
  Keep them when the verdict is "MERGE AFTER" and a re-review is likely; say
  in the report that they remain and where.
- Remove only the worktrees you created, and check nothing is using them
  right before each removal (`lsof +D <worktree>/target`).
- Probe scripts worth keeping for a re-review go outside the worktree; give
  their absolute path in the report.
