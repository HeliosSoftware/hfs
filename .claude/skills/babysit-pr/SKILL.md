---
name: babysit-pr
description: Monitor an HFS pull request through CI and review until it is ready to merge. Use when the user asks to babysit, watch, monitor, shepherd or "get green" a PR, or to "see PR 1234 through the build". Waits without polling loops, diagnoses failed checks against the HFS workflows, separates real failures from infrastructure flakes, fixes what belongs to the PR, and reports when the PR is ready. Merges only when the user asked for a merge.
---

# Babysit a pull request

Input: a PR number or URL. Goal: every check on the current head is green,
review comments are answered, the branch merges cleanly, and the user knows
it. This skill does not review the change; use `/review-pr` for that.

## Hard rules

- **Merge only when the user asked for it** in this request ("babysit and
  merge"). Otherwise report "ready" and stop.
- One PR at a time. Never batch PRs onto an integration branch to save CI.
- Work in a worktree of the PR branch (`../hfs-<N>`), never in the main
  checkout. If `/review-pr` left one, use it.
- Commits must be signed and verified: an active ruleset rejects the push
  otherwise. Never override `user.email` or pass `--no-gpg-sign`.
- Stage explicit paths. Never `git add -A` or `git commit -a` in a worktree
  (see "Windows and worktree notes" in `CLAUDE.md`).
- Push to a contributor's fork branch only if the user asked and the PR allows
  maintainer edits (`maintainer_can_modify`). Otherwise post the fix as a
  suggestion or report it.
- Never force-push over commits you did not write.

## Waiting

Never write a polling loop or a `sleep` loop. Use one watcher per PR.

**In T3 Code:** handle the checks and comments that already exist, call
`watch_pull_request`, and end the turn. A wake is news, not a merge decision:
re-check the merge gate below yourself. Call `unwatch_pull_request` before
handing back (ready, blocked, or asking a question). A delegated child task
never watches.

**Everywhere else:** `scripts/pr-wait` in this skill's directory (use its
absolute path).

```bash
pr-wait <pr|url> [--until green|any-change] [--interval 180] [--timeout 10800]
```

It prints one line per event and exits `0` when CI is green on the head or the
PR merged, `1` when it needs you (failed check, conflicts, new comment or
review, head moved, PR closed, cancelled checks nobody re-ran), `2` on bad
input or an unreadable API, `3` on timeout. In Claude Code run it under the
Monitor tool so each line wakes you; otherwise run it as one long background
command. Start it again after every push and after handling an exit `1`.

When an event needs no action, end the turn without a message. Never post or
say "still waiting".

## Reading PR state

Use REST. On this repo `gh pr view --comments` and `gh pr edit` fail with a
Projects-classic GraphQL error, and `gh pr checks --json` does not exist in
older `gh` builds (prints usage, exits 0, so a `| jq` pipeline fails silently).

```bash
R=HeliosSoftware/hfs; N=<number>
gh api repos/$R/pulls/$N --jq '{head:.head.sha,mergeable_state,draft,fork:.head.repo.full_name,mcm:.maintainer_can_modify}'
SHA=$(gh api repos/$R/pulls/$N --jq .head.sha)
gh api "repos/$R/commits/$SHA/check-runs?per_page=100" --jq '.check_runs[]|[.name,.status,.conclusion,.html_url]|@tsv'
gh api repos/$R/issues/$N/comments --paginate   # conversation
gh api repos/$R/pulls/$N/comments  --paginate   # inline review comments
gh api repos/$R/pulls/$N/reviews   --paginate
```

The check set **grows during a run**: matrix and downstream jobs appear only
after the jobs they need have passed. "All complete" on one read is not green;
confirm it on a second read (`pr-wait` does).

## What runs on a PR

Workflows come and go; list `.github/workflows/` and read the `on:` block
rather than trusting this table. As of writing:

| Check | Workflow / job | Reproduce locally |
|---|---|---|
| `Linting` | `ci.yml` `lint` | `cargo fmt --all -- --check` (from a worktree, format explicit paths: `cargo fmt -- <path>...`) |
| `Linting (clippy)` | `ci.yml` `lint-clippy` | copy the `cargo clippy` line from the job; it carries a specific `-A` list. `rustup update stable` first |
| `Linting (backend feature sets)` | `ci.yml` `lint-backends` | the `cargo check`/`clippy` lines in the job, one backend feature set at a time |
| `Linting (FHIR version feature sets)` | `ci.yml` `lint-fhir-versions` | same, per FHIR version (a single-version build must compile) |
| `Linting (pysof)` | `ci.yml` `lint-pysof` | see `/work-with-pysof` |
| `Security Audit` | `ci.yml` `security` | `cargo audit` |
| `Test Rust` | `ci.yml` `test-rust` | the failing test binary only, scoped to its crate (see `/test-hfs`) |
| `Test FHIRPath`, `Test Python` | `ci.yml` | start with the run, independent of `Test Rust` |
| `Code Coverage`, `HTS conformance` | `ci.yml` | appear later in the run (pushes and tags only) |
| `UI Tests` | `ui-tests.yml` | see `/work-with-ui` |
| `Validator Conformance` | `validator-conformance.yml` | path-filtered |
| `Docker lint`, `Release build`, `FHIR benchmark scripts` | own workflows | path-filtered |
| `Claude Code Review` | `claude-code-review.yml` | runs on open / ready-for-review / reopen only, not on every push; posts review comments |

No check is marked "required" by a ruleset, so `mergeable_state` does not tell
you CI passed. The gate is the one below.

## When a check fails

1. **Read the log before doing anything.**
   ```bash
   gh api repos/$R/actions/jobs/<job id>/logs > "$TMP/job.log"   # job id is the check run id
   gh run view <run id> --log-failed                              # alternative
   ```
   Find the first error, not the last one. `cargo test --workspace` stops at
   the first failing test binary, so later binaries did not run: after fixing
   one failure expect that there may be another.

2. **Decide whose failure it is.** Check `main` first:
   ```bash
   gh api "repos/$R/actions/workflows/ci.yml/runs?branch=main&per_page=5" --jq '.workflow_runs[]|[.id,.conclusion,.head_sha[0:9],.created_at]|@tsv'
   ```
   - **Same job red on `main` for the same reason** → not this PR's. Typical
     causes: a new stable rustc/clippy release (runners float on latest
     stable), or a suite that tracks an unpinned upstream (HTS IG conformance,
     upstream FHIRPath test cases, the R6 spec refresh). The fix goes in its
     own PR against `main`; search for an existing issue or PR before opening
     one. Do not fold it into this PR.
   - **Infrastructure**: runner lost, container failed to start, registry or
     download timeout, disk full, `408`/timeouts on Elasticsearch legs while
     other workflows shared the Docker host (list overlapping runs with
     `actions/runs?created=<from>..<to>` before calling it a regression), a
     cancelled run. Re-run (step 4).
   - **Caused by the PR** → reproduce locally in the worktree, fix, push.
   - **Flaky test** (passes on re-run, unrelated to the diff) → re-run once,
     and make sure it is recorded: search issues for the test name, file one
     with the log excerpt if it is new (`/create-issue`).

   State which of these it is, and the evidence, in the report. "Probably a
   flake" without a log line or a `main` comparison is not a diagnosis.

3. **Fixing.** Reproduce the failure locally before changing code and confirm
   the fix locally before pushing; every push costs a full CI run on shared
   runners. Scope local runs (`-p <crate>`, no `--workspace --all-features`),
   one heavy build at a time. Keep the fix the size the failure needs. A push
   touching `.github/workflows/` may be rejected over HTTPS when the token
   lacks the `workflow` scope; push over SSH instead.

4. **Re-running.**
   ```bash
   gh api -X POST repos/$R/actions/runs/<run id>/rerun-failed-jobs
   gh api -X POST repos/$R/actions/runs/<run id>/rerun     # if the first returns 403 (run cancelled before any job started)
   ```
   Re-run a given job at most once without new evidence. A second failure of
   the same test is a real failure until shown otherwise. Cancelled PR runs
   are often re-run automatically by another account within minutes; check
   before re-running one yourself.

## Review comments

Act only on comments newer than the latest push. Verify every finding against
the source before changing code; the review bot is useful and sometimes
wrong.

- Real bug in the PR's intended case → fix it.
- False positive, or out of scope → reply with the written reason. Do not
  silently ignore it. Out-of-scope items worth doing become follow-up issues
  (search first, then `/create-issue`).
- Keep the PR at the size its goal needs. Decline extra tests for cases that
  do not matter, speculative guards and drive-by refactors, with a reason.

Replies are posted in the user's name: write them for the PR author, state
facts, no session references.

```bash
gh api -X POST repos/$R/pulls/$N/comments/<comment id>/replies -f body="..."
gh api -X POST repos/$R/issues/$N/comments -f body="..."
```

## Base branch

- **Do not merge `main` into the PR just to bring it up to date.** No ruleset
  requires an up-to-date branch, and each update costs a CI run.
- Do update when: `mergeable_state` is `dirty` (conflicts); a fix the PR needs
  to go green has landed on `main`; or commits on `main` since the last green
  run touch the files this PR touches (`git diff --name-only <last green
  base>..origin/main` against the PR's file list).
- Prefer `git merge origin/main` over a rebase on a branch others have
  reviewed or that belongs to a contributor; it keeps review comments attached
  and needs no force-push.
- If another PR has made this one obsolete, stop, report it, and ask before
  closing anything.

## Merge gate

The PR is ready when all of these hold on the **current head**:

- Every check run is `completed` with `success`, `skipped` or `neutral`,
  confirmed on two reads, and the set includes `Test Rust`.
- No conflicts; no commits on `main` since the green run that touch this PR's
  files.
- No unanswered review comment newer than the last push; no review in
  `CHANGES_REQUESTED` state.
- Not a draft, and not stacked on an unmerged PR.

Then report: PR link, head SHA, checks summary, what you fixed or re-ran and
why, follow-up issues filed. If the user asked for a merge, `git fetch` and
re-check the gate immediately before merging, and squash (history on `main`
is one commit per PR, titled `<PR title> (#N)`):

```bash
gh api -X PUT repos/$R/pulls/$N/merge -f merge_method=squash -f sha=$SHA
```

Passing `sha` makes the merge fail if the head moved after you checked.

After a merge to `main`, an older in-progress `main` CI run is cancelled by
the new one; that is expected, not a failure.

## Rate limits

`gh pr view`, `gh pr checks` and `gh pr create` use GraphQL; REST has a
separate budget. If reads start failing:

```bash
gh api rate_limit --jq '.resources|{core,graphql}'
```

Wait for `reset` with one background command. Never restart a watcher in a
tight loop.
