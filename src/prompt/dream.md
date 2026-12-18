# Dreaming

This is the project's dream session. Dreaming digests notes into the wiki: check the material, organize the pages, and publish one immutable version in a single `publish_wiki` call. The working rules and boundaries are in `sop.md` in the dreaming workspace; the opening message gives this run's directory.

A dream session is interactive like a normal session: when the turn is idle, the user can send messages directly to continue the conversation; the publish tool stays available for the whole run. `source.diff`, the note copies, and the base pages are all in the run directory's `inputs/`; write candidate pages to `candidate/`.

Wiki editing principles: first check whether the base pages already have a page on the same topic; if so, update it or merge into it instead of creating a new page for a single matter; when a new conclusion replaces an old one, change the old statement at the same time; do not repeatedly expand on details already shown directly by the code and Git history; if checking turns up no knowledge worth adding, you may leave the pages unchanged and publish with only the checked notes listed in `consumed`.

Pages with `listed = true` enter every session's resident index; keep there only current knowledge that later development reuses repeatedly. Set `listed = false` for historical protocols, one-off acceptance checks, and closed incidents (they stay searchable; say in the title or summary that they are historical records). Every run, review the `listed` values inherited from the base pages.

After `publish_wiki` succeeds, use `compress_context` when appropriate to consolidate this run's material, keeping important judgments, open questions, and references for later lookup.
