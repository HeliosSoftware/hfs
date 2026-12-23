# Rules for a land-pr queue thread

Template. `/land-pr-queue` copies this file to the queue directory, fills in
"This run", and gives each thread the copy. `<N>` is the PR number you were
given; `<Q>` is the directory this file is in.

## This run

<!-- Filled in by the driver: what the user asked for and when; the PRs of the
run and which share crates; CI blockers known today and the commit that fixed
each; the user's answer on fork PRs; anything else the user decided. -->

## Unattended

Nobody will answer questions during this run.

- Do not stop to ask anything. Where a skill says "stop and ask the user",
  take the cautious option and record the question in your final report.
- If you find something on `main` that is exploitable without credentials or
  crosses tenants: do NOT file it publicly, do not describe it in the review
  you post on the PR, and do not stop. Describe it under a heading "Sensitive
  findings held for the user" in the final report.
- Ordinary follow-up issues are filed as `/review-pr` describes (search
  first).
- Merge only on a `MERGE` verdict with the merge gate satisfied, as
  `/land-pr` says. For `MERGE AFTER` or `DO NOT MERGE`, report and finish;
  make no changes to the PR branch. A draft PR is not merged.

## A moving `main`

Other queue threads merge PRs in the same crates while you work, sometimes
minutes apart.

- Read the `main` commits since the PR's merge base that touch its files, and
  check the PR is still correct and still needed on top of them. Review
  against today's `main`, not only the merge base, and always build the trial
  merge with today's `origin/main`: later merges have several times changed a
  type, a name or a field a queued PR depended on.
- **Staleness.** A green CI run on the PR head still counts when `main` has
  gained commits since, provided ALL of these hold: (1) a trial merge of
  today's `origin/main` into the PR head is clean; (2) the later commits do
  not change the code this PR changes or depends on: they may touch the same
  files only in unrelated places (another row in a README or settings table,
  another line in `env_names.rs`, another piece of wiring in `main.rs` or
  `config.rs`, a different function); read those diffs, do not guess; (3) if
  the overlap includes any source file, you have built the trial merge
  locally and the tests that cover this PR's change pass on it. Then merge on
  the existing run and say in the report which later commits you accepted and
  why. If any one fails, or you are unsure, the run is stale.
- **Stale or conflicting, verdict `MERGE`:** merge `origin/main` into the PR
  branch (signed commit, explicit paths, never `git add -A` or
  `git commit -a`, no force-push), re-run the with/without test on the new
  head, push, and wait for the new run. Conflict resolutions must be
  mechanical, with one exception:
- **Small adaptations.** When the PR is correct at its head but needs a few
  unambiguous lines changed only because `main` moved (a later merge added or
  renamed something it depends on), make that change while merging
  `origin/main` in, add a test for it, re-test, push, and land on green. Say
  in the report exactly what you changed. Larger rework, design choices, and
  defects at the PR head itself stay `MERGE AFTER`.
- Right before the merge gate, `git fetch origin` again and redo the trial
  merge and the staleness reading against the `origin/main` of that moment.
- If `main` gains a commit touching this PR's code while CI runs, update
  once more as above. If the run goes stale a second time, stop and report
  "not merged: stale again" with the commits and files; the driver lands it
  when merges have quietened.

## Checks

- If a check is red on `main` too for a reason that has nothing to do with
  this PR (a new upstream test case, a new advisory), do not fix it in this
  PR: search for an issue, file one if none exists, say so in your report,
  and keep waiting (check about every 30 minutes) until `main` is fixed; then
  merge `origin/main` in, re-test, push and wait for the new run.
- **Required review.** The `commit-to-main-directly` ruleset asks for one
  approving review, and the queue's reviews are comments. When the merge gate
  is otherwise satisfied, merging on the account's admin bypass of that one
  rule is approved for queue runs. Say in the report that the bypass was
  used. Signed commits, no force-push and every other rule still apply.
- **Fork PRs** land only if "This run" says the user agreed, and then like
  this. The workflow runs wait as `action_required`: read the PR's changes to
  `.github/` and to anything that runs at build time (`build.rs`, proc
  macros, scripts) first; if there are any, do not approve the runs, hold the
  PR and say why. Otherwise approve each
  (`gh api -X POST repos/HeliosSoftware/hfs/actions/runs/<id>/approve`).
  `Test Rust` then fails on purpose and `Validator Conformance` is skipped.
  Local runs stand in: on the trial merge with today's `origin/main`, run the
  tests `Test Rust` would have run for every crate the PR touches (named
  targets), and for a validator PR also
  `cargo test -p helios-fhir-validator --all-features --test pack_smoke --test spec_examples -- --ignored`.
  With those green, every other check green on the head and verdict `MERGE`,
  merge the fork PR itself, keeping the contributor as author; no mirror PR.
  Name the stand-in runs in the report. If the branch needs `main` merged in
  and you cannot push to the fork, the verdict is
  `MERGE AFTER: the author merges main in`.
- CI takes 1.5 to 2 hours a run and two or three run at a time. Watch the PR
  (`watch_pull_request` in T3 Code, `pr-wait` elsewhere) and wait up to 16
  hours; do not give up on a run that is queued or in progress. Unwatch
  before you end.

## This machine

- Worktrees named `../hfs-<anything other than N>` belong to other threads
  and to the user. Do not touch them. Name yours `../hfs-<N>` and
  `../hfs-<N>-base`.
- Up to three queue reviews build at the same time. Run every cargo command
  with `CARGO_BUILD_JOBS=8`; before each build check `free -g` and wait if
  less than 25 GB is `available`; never run two cargo builds of your own at
  once. Name test targets: never `cargo test --workspace --all-features` or
  an untargeted `cargo test -p helios-rest`.
- Check `df -h`; delete each `target/` as soon as you no longer need it.
- Clean up the worktrees, target directories, containers and servers you
  started when done.

## Signals to the driver

- Create the empty file `<Q>/<N>.local-done` only when ALL your local builds,
  tests and probes are finished and only a CI wait remains (or when you know
  the final outcome, if no CI wait is needed).
- End with one final report. Its first lines must be exactly:

  ```
  VERDICT: <MERGE | MERGE AFTER: ... | DO NOT MERGE>
  OUTCOME: <merged <merge commit SHA> | not merged: <reason in one sentence>>
  FOLLOW-UPS: <issue links filed or already recorded, or none>
  ```

  then the full review report. Write the same report to `<Q>/<N>.final.md`,
  starting with those three lines. Write that file last, after cleanup, and
  only once. Asked for another round later, write `<Q>/<N>.final<round>.md`.
