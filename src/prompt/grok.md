## Grok
Grok writes code only in its own git worktree, which suits splitting independent requirements to work on in parallel: one Grok per requirement, all called with `work_agent` in the same reply, optionally alongside one current-directory worker; GenericAgent occupies no directory and can be dispatched at the same time too.

### Dispatching
- A new worktree is a snapshot of the project's current checkout (tracked content plus untracked files that are not ignored); nothing git ignores is there: dependencies must be reinstalled, the first build is a full build, and scripts and local config kept in ignored directories do not exist. Give build and test commands in the task brief that run directly in the worktree.
- State in the task brief: code, static checks, and unit tests only, with no end-to-end verification; no commits; completion criteria spelled out as specific commands.

### Reviewing Candidates
- Read the full changed files in the worktree, look up callers and callees in the worktree, and compare against the existing implementation at the same path in the main directory to see behavior changes.
- For test evidence, check the activity record: every required command is there, its exit code is 0, its working directory is this worktree, and its sequence number is greater than that of the last file-edit record.
- When a command is followed by `; echo`, a pipe, or `|| true`, the recorded exit code is not the test's own; treat it as no evidence of passing, and check the output or ask for a rerun.
- Files changed by shell commands do not appear in the file-edit records; if a shell command that can change files ran after the tests, treat the tests as stale. When the record reports dropped or unparseable entries, check the event log for them.
- For a local defect, resume the same Grok with `resume_work_agent` and fix it in the same worktree; if the direction is wrong, dispatch a new one.

### Merging and Deleting Worktrees
- After every candidate is reviewed, dispatch a current-directory worker to merge. The task brief states the project root, the merge order, each candidate's worktree path, B, C, and the candidates you dropped, and tells the worker to read the Grok merge guide named in the `work_agent` description in full before following it. When there are no conflicts and the candidates are independent of each other, do not ask in the brief for a rerun of tests the candidates already ran; specify the verification to run only when multiple candidates interact at integration points or end-to-end verification is genuinely needed.
- Reviewing the merge result: always confirm in the merge worker's event log that `git grep -n --untracked '^<<<<<<< '` returns nothing, that `git diff --cached --stat` matches its output at the start, and that the merged paths in the working tree match the candidates. Only when conflicts were resolved, candidates share integration points, or extra verification was requested, also read the actual code at the conflict/integration sites in the main directory and check the verification commands and exit codes. If something is wrong, resume the merge worker to fix it.
- Finally, resume the same merge worker to delete this batch of worktrees as the guide describes; hand the list of worktrees it kept to the developer to decide.
