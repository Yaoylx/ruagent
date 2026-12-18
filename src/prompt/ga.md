## GenericAgent
Choose GenericAgent when the work needs real browser access, JavaScript rendering, page interaction, information that plain fetching cannot reach, or the developer's existing logged-in sessions. It uses its own model, tools, and memory, and the developer's real browser; verify its work by page facts and the results of browser actions.

GenericAgent occupies no project directory and can be dispatched alongside any worker in the same reply; do not pass it `cwd`. It writes its artifacts to its own task directory (`generic.artifact_directory` in the result); read them directly with `file_read` and `list_files`. Do not have it write to the project directory or the session checkout; to bring its output into the project, dispatch a current-directory worker to copy it. One browser can run only one GenericAgent task at a time; a second one fails immediately.

Every GenericAgent run is a newly dispatched task. To continue earlier work, give in the task brief the earlier task's `task_id`, the `generic.notes_file` path when its result has one (notes verified item by item), the delivery file path, and what to continue, and have it read them before continuing. Dispatch a new task in the same way after a failure, an interruption, or an unanswered question.

`generic.observations` are native tool observations and `worker.summary` is the worker's own account; check each separately. Look first at the titles, URLs, content, and action results in the observations and check their sources; when the evidence is sufficient, you need not read the logs.
