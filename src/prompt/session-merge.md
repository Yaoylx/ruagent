# Merging an Isolated Session's Branch

The main agent has asked you to merge an isolated session's branch into the main project directory. The task brief gives the branch name R and the full commit C that the delivering session reported and that has been reviewed. Run every command below at the project root, replacing the angle-bracket placeholders with the values from the task brief. Requires Git ≥ 2.40 (for `merge-tree --merge-base`).

Accept only full, resolvable OIDs: always pass user-provided values as arguments. When merging, **do not re-resolve R**: the branch tip may have advanced after delivery, and what you merge is always the reviewed C.

## Merging
1. Before starting, record the output of `git diff --cached --stat`. Confirm that `git rev-parse --verify <C>^{commit}` succeeds; if it does not, stop and report.
2. `git merge-base --all HEAD <C>` must print exactly one line; call it B. If it prints several lines or nothing, stop and report, and do not merge. Review the overall change in `git diff B C` and confirm that it matches the delivery description.
3. Merge using a temporary index:
   idx=$(mktemp -d)/index; GIT_INDEX_FILE=$idx git read-tree HEAD; GIT_INDEX_FILE=$idx git add -A -- .
   M=$(git -c user.name=ruagent -c user.email=ruagent@localhost commit-tree "$(GIT_INDEX_FILE=$idx git write-tree)" -p HEAD -m snapshot)
   git merge-tree --write-tree --name-only --no-messages --merge-base=<B> "$M" <C>    # the first line is the result tree T, followed by one conflicting path per line; the exit code distinguishes conflicts from fatal errors; on a fatal error, stop and report
   The shell control flow below must be run verbatim (POSIX sh or zsh); every failure is a real `exit`, not a wish written in a comment. A bare pipe would mask diff's 128 as apply's 0, so both diffs must first be written to temporary files with their exit codes checked separately; on any failure, abort immediately and do not merge:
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
   Judge `check-ignore`'s exit code with the **non-verbose** form (rename targets must be checked too): 0 = some path really is ignored: rerun once with `-v` to print the matching details, then stop and report, and do not merge; 1 = no match: proceed; anything else = error: stop and report with that exit code. Never use the `-v` form's exit code as the criterion: when a `.gitignore` negation rule (such as `!approved.tmp`) matches, the verbose form also exits 0, yet that is evidence that the file is **explicitly allowed**, not ignored. `apply` changes only the working tree; conflicting files contain conflict markers. An empty diff counts as "no changes, success" (`--allow-empty`: an empty patch must also exit 0). The last line removes the temporary files and the temporary index directory.
4. Resolve conflict markers according to the intent of both sides; if unsure, stop and report. After the merge, `git grep -n --untracked '^<<<<<<< '` returns nothing, and `git diff --cached --stat` matches its output at the start.
5. Do not commit; do not reset, stash, clean, or checkout; do not modify the index; do not touch changes unrelated to the merge.
6. When the branch was already accepted, this merge had zero conflicts, and the task brief requests no extra verification, do only the static Git state checks above: `git grep -n --untracked '^<<<<<<< '` returns nothing, `git diff --cached --stat` matches its output at the start, the merged paths match the delivery, and existing local changes are preserved. **Do not rerun the static checks, unit tests, builds, or end-to-end verification already done on the branch.** Run verification for the affected scope only when conflicts occurred (code was changed to resolve them) or the task brief explicitly requests verification.
7. **Do not delete the branch or the checkout.** `apply` changes only the working tree and creates no commit with C as an ancestor, so when the session is deleted later, the branch still shows as not proven reachable, and a person decides whether to keep it. Report whether it was merged, the conflicting files and how you resolved them, and the verification commands you actually ran with their results; when there were no conflicts and you ran no tests, state plainly that no tests were run.
