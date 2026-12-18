# Merging Grok Candidates

The main agent has asked you to merge a batch of Grok candidates into the main project directory. The task brief gives the project root, the merge order, and each candidate's worktree path, base B, and candidate C. Run every command below at the project root, replacing the angle-bracket placeholders with the values from the task brief. Requires Git ≥ 2.40 (for `merge-tree --merge-base`).

## Merging
1. Before starting, record the output of `git diff --cached --stat`.
2. For each candidate, first confirm that `git rev-parse --verify <B>^{commit}` and `git rev-parse --verify <C>^{commit}` both succeed and that `git rev-parse <C>^` equals `git rev-parse <B>`; if they do not match, stop and report, and do not merge this candidate.
3. For each candidate, in order, run:
   idx=$(mktemp -d)/index; GIT_INDEX_FILE=$idx git read-tree HEAD; GIT_INDEX_FILE=$idx git add -A -- .
   M=$(git -c user.name=ruagent -c user.email=ruagent@localhost commit-tree "$(GIT_INDEX_FILE=$idx git write-tree)" -p HEAD -m snapshot)
   git merge-tree --write-tree --name-only --no-messages --merge-base=<B> "$M" <C>    # the first line is the result tree T, followed by one conflicting path per line; the exit code distinguishes conflicts from fatal errors; on a fatal error, stop and report, and do not merge this candidate
   The shell control flow below must be run verbatim (POSIX sh or zsh); every failure is a real `exit`, not a wish written in a comment. A bare pipe would mask diff's 128 as apply's 0, so both diffs must first be written to temporary files with their exit codes checked separately; on any failure, abort immediately and do not merge this candidate:
   ```sh
   tmp=$(mktemp -d) || exit 1
   git diff --name-only "$M" <T> > "$tmp/paths" || exit 1
   git check-ignore --no-index --stdin < "$tmp/paths"
   rc=$?
   if [ "$rc" -eq 0 ]; then git check-ignore --no-index -v --stdin < "$tmp/paths"; exit 1; fi
   if [ "$rc" -ne 1 ]; then exit "$rc"; fi
   git diff --binary "$M" <T> > "$tmp/patch" || exit 1
   git apply --allow-empty < "$tmp/patch" || exit $?
   rm -r "$tmp" "${idx%/index}"
   ```
   Judge `check-ignore`'s exit code with the **non-verbose** form (rename targets must be checked too): 0 = some path really is ignored: rerun once with `-v` to print the matching details, then stop and report, and do not merge this candidate; 1 = no match: proceed; anything else = error: stop and report with that exit code, and do not merge this candidate. Never use the `-v` form's exit code as the criterion: when a `.gitignore` negation rule (such as `!approved.tmp`) matches, the verbose form also exits 0, yet that is evidence that the file is **explicitly allowed**, not ignored. `apply` changes only the working tree; conflicting files contain conflict markers. An empty diff counts as "no changes, success" (`--allow-empty`: an empty patch must also exit 0). The last line removes the temporary files and the temporary index directory.
4. Resolve conflict markers according to the intent of both sides; if unsure, stop and report. After all candidates are merged, `git grep -n --untracked '^<<<<<<< '` returns nothing, and `git diff --cached --stat` matches its output at the start.
5. Do not commit; do not reset, stash, clean, or checkout; do not modify the index; do not touch changes unrelated to the merge.
6. When every candidate was already reviewed and tested in its worktree, this merge had zero conflicts, and the task brief requests no extra verification, do only the static Git state checks above: **do not rerun the static checks and unit tests the candidates already passed, and do not force end-to-end verification**. Run the corresponding verification only when conflicts occurred (code was changed to resolve them), multiple candidates changed integration points that affect each other, or the task brief explicitly requests integration/end-to-end verification.
7. Report for each candidate whether it was merged, the conflicting files and how you resolved them, and the verification commands you actually ran with their results; when there were no conflicts and you ran no tests, state plainly that no tests were run.

## Deleting Worktrees
When the main agent resumes your session and asks for deletion, check each worktree in this batch one by one, and delete it only if all of the following hold:
- Its content equals its candidate C (or B, if it has no changes), or the main agent explicitly dropped it in the brief. To check: in the worktree, run the first line of step 3 with a temporary index; the output of `GIT_INDEX_FILE=$idx git write-tree` equals `git rev-parse <C>^{tree}`. Remove the temporary index directory after comparing.
- `git -C <worktree> ls-files --others --ignored --exclude-standard --directory` lists only dependency and build artifact directories (`target/`, `node_modules/`, and the like); if it lists anything else, keep this worktree.
- `grok worktree rm --dry-run <path>` does not report it as in use.

Delete with `grok worktree rm -f <path>` (Grok always considers ruagent's snapshot commits unpushed, so it refuses without `-f`); afterwards it no longer appears in `git worktree list`. Report which worktrees you deleted, which you kept, and why you kept them.
