---
name: land-pr-queue
description: Land several HFS pull requests in one go, each through its own /land-pr run in its own thread and worktrees. Use when the user says "land all open PRs", "land every open PR up to #1234", "land PRs 12, 13 and 14", "land all of <author>'s PRs", "run the land-pr queue", or invokes /land-pr-queue. Selects the PRs, starts one /land-pr per PR (three local reviews at a time), keeps a ledger, and reports what merged, what did not and why.
---

# Land a queue of pull requests

Input: a selection of PRs ("all open", "up to and including #N", a list, an
author, a label), plus anything the user adds. Invoking this skill is the
user's request to run `/land-pr` on **each** selected PR: every PR gets its
own review, its own CI run and its own merge decision.

This skill adds no review or merge rules. It selects, schedules and keeps
books. `/land-pr`, `/review-pr` and `/babysit-pr` do the work, changed only by
the queue rules in [`queue-rules.md`](queue-rules.md).

## Hard rules

- **Never batch.** No integration branch, no merge train, no shared CI run.
  One PR, one thread, one review, one merge.
- **Each PR in its own top-level thread and its own worktrees**
  (`../hfs-<N>`, `../hfs-<N>-base`, as `/review-pr` creates them). The driver
  (you) reviews nothing itself and builds nothing.
- **At most three PRs in their local build phase at a time.** CI waits may
  overlap without limit. Lower the number if the user says so, or if
  `free -g` shows less than 25 GB available with a slot to fill.
- **Drafts are not landed.** List them as skipped.
- **Fork PRs need the user's answer, once per queue run.** `Test Rust`
  refuses fork PRs by design, so a fork PR cannot satisfy the normal merge
  gate. Ask whether to land them without `Test Rust` (local test runs stand
  in), and start the rest of the queue while you wait for the answer.
- **A stacked PR is started only after the PR it depends on has merged.**
- A PR that already has a thread working on it (search threads for the
  number) is not given a second one: send the request to that thread, or ask.

## 1. Select

```bash
gh pr list --state open --limit 200 \
  --json number,title,author,isDraft,isCrossRepository,mergeable,headRefName,baseRefName
```

Apply the user's filter. Split the result into: queue (oldest first), fork
PRs (held for the answer above), drafts (skipped), out of range. A PR whose
`baseRefName` is not `main` is stacked: order it after its parent. A
`CONFLICTING` PR stays in the queue; say so in its launch message.

Then check, before starting anything:

- **`main` CI.** `gh run list --branch main --limit 10`. If a required check
  is red on `main` for a reason unrelated to any PR (a new upstream FHIRPath
  test case, a new advisory), no PR needing a new run can land until it is
  fixed. Tell the user first; reviews can still start.
- **Headroom.** `free -g` (25 GB available per review slot), `df -h` on the
  volume holding the worktrees.
- **Leftovers.** `git worktree list` for `../hfs-<N>` paths of the selected
  PRs. They belong to someone: find the owner before starting that PR.

Tell the user the plan in one message (queue, held, skipped) and start. Do
not wait for confirmation: the invocation is the request.

## 2. Set up the books

The queue directory is `../land-pr-results/` beside the main checkout and the
ledger is `../land-pr-ledger.md`. Both live outside the repository and are
never committed.

- Copy [`queue-rules.md`](queue-rules.md) to
  `../land-pr-results/queue-rules-<YYYY-MM-DD>.md` and fill in the section
  "This run": what the user asked, PRs in the same crates, CI blockers known
  today, the user's answer on fork PRs, anything the user added. The copy is
  what the threads read; edit it when the user decides something mid-run.
- Append one line to the ledger for every event: start of the run with the
  full queue, each launch, each local-done, each merge with its SHA, each
  non-merge with its reason, each user decision. The ledger is how a
  restarted driver picks the run up again, so write the line before you act
  on the event.

## 3. Drive

For each PR, oldest first, while fewer than three are in their local phase:

**In T3 Code:** `t3_thread_launch`, full access, project root (no
`workspaceStrategy`: `/review-pr` makes the worktrees), title
`land-pr #<N> <a few words>`, and this message:

```text
Run the /land-pr skill on pull request #<N> of HeliosSoftware/hfs (<url>), "<title>".

Before anything else, read <absolute path of the dated rules copy> in full and
follow it: this is an unattended queue run (N = <N>), and that file overrides
the skills wherever they say to stop and ask.

<Anything specific to this PR: conflicting with main, a PR merged today in the
same area, the heaviest crate it compiles, the thread that wrote it.>
```

**Everywhere else:** there are no threads. Run `/land-pr` on each PR in turn
in background subagents with the same message, each in its own worktrees, at
most three at once.

A thread signals through two files, not through its status:

- `<N>.local-done`: its local builds are finished and only CI remains. The
  slot is free: start the next PR.
- `<N>.final.md`: its report. First three lines are `VERDICT:`, `OUTCOME:`,
  `FOLLOW-UPS:`.

Wait on those files with `scripts/queue-wait` (absolute path), as one
background command, and end the turn; do not poll thread status, which reads
as idle while a thread is parked on a PR watch.

```bash
queue-wait <queue dir> <max seconds> <N>...   # the PRs still in their local phase
```

It exits when one of them has a `local-done` or `final.md`, or at the cap,
and prints the first lines of every final report written since the run
started. On each wake: write the ledger, start the next PR, wait again. When
every local phase is done, wait on the PRs that have no `final.md` yet.

Things that go wrong:

- **A thread ends without a `final.md`** (model limit, server error, a
  question it should not have asked). Read the thread, then send it a message
  to continue from where it stopped. Do not start a second thread for the PR.
- **The same check fails on two PRs.** It is probably `main` or the runners,
  not the PRs. Look once, centrally: `gh run list --branch main`, and whether
  the runs overlapped on the Docker host. File or find the issue, tell the
  threads through the rules copy, tell the user.
- **PRs in one crate make each other stale.** Expected; the rules let a
  thread merge on an existing green run when the later commits are unrelated.
  A thread that reports "not merged: stale again" is landed by sending it one
  more round when merges in that crate have quietened.
- **A thread reports "Sensitive findings held for the user".** Do not file
  them. Carry them into the final summary, without the detail, and point the
  user at the report file.

## 4. Report

When every selected PR has a final report, one message:

| PR | Verdict | Outcome | Follow-ups |
|---|---|---|---|

then: PRs not merged and what each needs, sensitive findings held, CI
problems met, and anything decided mid-run that the user may want made
permanent. Check that no `../hfs-<N>` worktree of this run is left
(`git worktree list`), and remove what a dead thread left behind only after
checking nothing has it open.

## Notes

- The driver thread lives for hours. If it is restarted, read the ledger and
  the result files, list the threads titled `land-pr #`, and continue; never
  restart a PR that has a thread.
- A mid-run answer from the user ("yes, land the fork PRs") goes into the
  dated rules copy and the ledger before the affected threads start.
- Asked to "land PR 1234" (one PR): that is `/land-pr`, not this skill.
