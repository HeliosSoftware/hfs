---
name: land-pr
description: Review an HFS pull request and, only if the review verdict is MERGE, see it through CI and merge it. Use when the user says "land PR 1234", "review and merge 1234", "review and merge if ok", or invokes /land-pr with a PR number or URL. One command for /review-pr followed by /babysit-pr with a merge.
---

# Land a pull request

Input: a PR number or URL, plus anything the user adds. Invoking this skill is
the user's explicit request to merge the PR **if and only if** the review
verdict is `MERGE`.

This skill adds no review or CI rules of its own. It runs two skills in order
and decides between them.

## Steps

1. **Review.** Load `/review-pr` and run it in full on the PR, including its
   follow-up issues and its report. Pass along anything the user added
   ("focus on Mongo", "don't post the review").

2. **Decide on the verdict line**, exactly as `/review-pr` wrote it:

   | Verdict | What to do |
   |---|---|
   | `MERGE` | Go to step 3. |
   | `MERGE AFTER: ...` | Stop. Give the report. Do not make the required changes, do not babysit, do not merge. |
   | `DO NOT MERGE` | Stop. Give the report. |

   A verdict that rests on anything untested is not `MERGE`. Do not upgrade a
   verdict to get to step 3.

3. **Babysit and merge.** Load `/babysit-pr` and run it with the merge
   requested. Its merge gate applies unchanged: every check green on the
   current head, no conflicts, no unanswered review comments.

   Stop and report instead of merging if any of these happen while waiting:

   - **The head moves to a commit the review did not cover**, whether pushed
     by someone else or by you to fix CI. A small fix you pushed for a failing
     check: re-run the with/without test from the review on the new head
     before merging. Anything larger, or any commit that is not yours: stop
     and say the review is stale.
   - A new review requests changes, or a comment raises a problem the review
     did not consider.
   - A check fails for a reason caused by the PR and the fix is not small.

4. **Report once**, at the end: the verdict, then either the merge commit SHA
   or the reason it was not merged, then the review report and the follow-up
   issues filed. After a merge, clean up the review worktrees as `/review-pr`
   describes.

## Notes

- One PR per invocation. For several PRs use `/land-pr-queue`, which runs this
  skill once per PR, never as a batch.
- A stacked PR lands only after the PR it depends on has merged.
