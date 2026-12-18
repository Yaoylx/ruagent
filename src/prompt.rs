//! Human-editable Markdown policy modules; delivery conditions live in code.
use crate::config::workers::WorkersConfig;

/// The worker backends this session's prompt may rely on: whatever the
/// configured profiles provide plus whatever the session's task history
/// already used. One set — the modules never care WHY a backend is in
/// it, so the twelve configured/historical booleans of the legacy shape
/// only re-derived this one answer six times over. Never serialized:
/// the only holder is the context runtime, in memory.
#[derive(Clone, Debug, Default)]
pub(crate) struct Capabilities {
    pub backends: std::collections::BTreeSet<crate::worker::Backend>,
    /// This session IS a source project's dream (§3.2): the dream role
    /// module joins the system prompt, and — being part of the policy
    /// hash — the rebind's prompt change invalidates the prediction
    /// exactly like any other capability change.
    pub dream: bool,
}
impl Capabilities {
    pub(crate) fn configured(workers: &WorkersConfig) -> Self {
        Self {
            backends: workers
                .profiles
                .values()
                .map(crate::worker::Backend::from)
                .collect(),
            dream: false,
        }
    }
}
fn digest(value: &str) -> String {
    crate::persist::sha256_hex(value.as_bytes())
}
#[derive(Clone, Debug)]
pub(crate) struct PolicyBundle {
    pub core: String,
    pub capability: String,
    pub policy_version: String,
    pub capability_version: String,
}
impl PolicyBundle {
    pub(crate) fn stable_text(&self) -> String {
        format!("{}\n{}", self.core, self.capability)
    }
}
pub(crate) fn agent_bundle(capabilities: &Capabilities) -> PolicyBundle {
    let core = [
        include_str!("prompt/agent.md"),
        include_str!("prompt/delegate.md"),
        include_str!("prompt/review.md"),
        include_str!("prompt/keeping.md"),
        include_str!("prompt/communication.md"),
    ]
    .join("\n");
    // The module order is the legacy assembly order — a prompt byte
    // contract — not the enum's declaration order.
    let mut modules = Vec::new();
    let backends = &capabilities.backends;
    use crate::worker::Backend;
    if backends.contains(&Backend::Grok) {
        modules.push(include_str!("prompt/grok.md"));
    }
    if backends.contains(&Backend::Pi) {
        modules.push(include_str!("prompt/pi.md"));
    }
    if backends.contains(&Backend::Generic) {
        modules.push(include_str!("prompt/ga.md"));
    }
    if backends.contains(&Backend::Claude) {
        modules.push(include_str!("prompt/claude.md"));
    }
    if backends.contains(&Backend::Codex) {
        modules.push(include_str!("prompt/codex.md"));
    }
    if backends.contains(&Backend::Antigravity) {
        modules.push(include_str!("prompt/antigravity.md"));
    }
    if capabilities.dream {
        modules.push(include_str!("prompt/dream.md"));
    }
    let capability = modules.join("\n");
    PolicyBundle {
        policy_version: digest(&core),
        capability_version: digest(&capability),
        core,
        capability,
    }
}
pub(crate) use crate::worker::Backend;
const TASK_HEADING: &str = "## Task";
const RESUME_HEADING: &str = "## New Instructions";

/// Claude Code and Codex receive their instructions as a system prompt when
/// the session is created; the other backends receive them in the first
/// message.
pub(crate) fn uses_system_prompt(backend: Backend) -> bool {
    matches!(backend, Backend::Claude | Backend::Codex)
}

/// What a worker needs to know before its first task: working requirements,
/// backend facts, the shared plan directory and the applicable user rules
/// (`rules` is the rendered rules section, empty when no rule applies).
pub(crate) fn worker_instructions(
    backend: Backend,
    rules: &str,
    files_dir: &std::path::Path,
) -> String {
    let facts: String = match backend {
        Backend::Grok => include_str!("prompt/worker-grok.md").into(),
        Backend::Pi => include_str!("prompt/worker-pi.md").into(),
        Backend::Generic => include_str!("prompt/worker-ga.md").into(),
        Backend::Claude => include_str!("prompt/worker-claude.md").into(),
        Backend::Codex => include_str!("prompt/worker-codex.md").into(),
        Backend::Antigravity => include_str!("prompt/worker-antigravity.md").into(),
    };
    let mut sections = vec![
        format!(
            "## General Working Requirements\n{}",
            include_str!("prompt/worker-common.md")
        ),
        format!("## Backend\n{facts}"),
        format!(
            "## Shared Files Directory\n{}\n{}",
            files_dir.display(),
            include_str!("prompt/worker-files.md")
        ),
    ];
    if !rules.is_empty() {
        sections.push(rules.to_owned());
    }
    sections.join("\n")
}

/// The first message of a new worker session. With a system prompt the
/// message is only the assignment under a heading, so an assignment that
/// starts with `/` is not taken for a slash command.
pub(crate) fn first_message(backend: Backend, instructions: &str, assignment: &str) -> String {
    if uses_system_prompt(backend) {
        format!("{TASK_HEADING}\n{assignment}")
    } else {
        format!("{instructions}\n{TASK_HEADING}\n{assignment}")
    }
}

/// What a resumed session has received of the worker instructions and rules.
pub(crate) enum RulesDelivery<'a> {
    /// It has the current rules.
    Delivered,
    /// It has older rules; the current rules section follows.
    Changed(&'a str),
    /// It never received them (a session that was imported or created before
    /// this was recorded); the full instructions follow.
    Missing(&'a str),
}

/// What a resumed session receives of the worker instructions and rules,
/// decided from the hash the task last recorded: unchanged means the
/// session provably has the current rules (no resend), a different hash
/// means they changed since (the current rules resend in full), and no
/// recorded hash means the session may never have received them (the
/// complete instructions resend). A pure decision — the caller owns the
/// hash bookkeeping.
pub(crate) fn rules_delivery<'a>(
    delivered: Option<&str>,
    current_hash: &str,
    rules: &'a str,
    instructions: &'a str,
) -> RulesDelivery<'a> {
    match delivered {
        Some(hash) if hash == current_hash => RulesDelivery::Delivered,
        Some(_) => RulesDelivery::Changed(rules),
        None => RulesDelivery::Missing(instructions),
    }
}

/// The message that resumes a session: the new instruction, preceded by the
/// instructions or the current rules when the session lacks them. A message
/// never starts with the instruction alone for Claude Code and Codex, so an
/// instruction that starts with `/` is not taken for a command.
pub(crate) fn resume_message(backend: Backend, delivery: RulesDelivery, prompt: &str) -> String {
    match delivery {
        RulesDelivery::Missing(instructions) => {
            format!("{instructions}\n{RESUME_HEADING}\n{prompt}")
        }
        RulesDelivery::Changed(rules) if uses_system_prompt(backend) => {
            format!("{}{RESUME_HEADING}\n{prompt}", rules_update(rules))
        }
        RulesDelivery::Changed(rules) => format!("{}{prompt}", rules_update(rules)),
        RulesDelivery::Delivered if uses_system_prompt(backend) => {
            format!("{RESUME_HEADING}\n{prompt}")
        }
        RulesDelivery::Delivered => prompt.to_owned(),
    }
}

pub(crate) fn rules_hash(rules: &str) -> String {
    digest(rules)
}

/// Text placed before a resume instruction when the applicable rules differ
/// from what the session was last given.
fn rules_update(rules: &str) -> String {
    if rules.is_empty() {
        "Applicable user rules and accepted lessons updated. None currently apply.\n\n".into()
    } else {
        format!(
            "Applicable user rules and accepted lessons updated. The complete current set follows:\n{rules}\n\n"
        )
    }
}

const GROK_MERGE_GUIDE: &str = include_str!("prompt/grok-merge.md");
const SESSION_MERGE_GUIDE: &str = include_str!("prompt/session-merge.md");

pub(crate) fn session_merge_guide_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join("session-merge.md")
}

/// The merge guide of isolated-session branches is written for every
/// session, not only when one exists: the guide must already be there
/// when the first isolated session is created by any client.
pub(crate) fn write_session_merge_guide(home: &std::path::Path) -> std::io::Result<()> {
    let path = session_merge_guide_path(home);
    match std::fs::read_to_string(&path) {
        Ok(existing) if existing == SESSION_MERGE_GUIDE => Ok(()),
        Ok(_) => crate::persist::atomic_write(&path, SESSION_MERGE_GUIDE),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::persist::atomic_write(&path, SESSION_MERGE_GUIDE)
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn grok_merge_guide_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join("grok-merge.md")
}

pub(crate) fn write_grok_merge_guide(home: &std::path::Path) -> std::io::Result<()> {
    let path = grok_merge_guide_path(home);
    match std::fs::read_to_string(&path) {
        Ok(existing) if existing == GROK_MERGE_GUIDE => Ok(()),
        Ok(_) => crate::persist::atomic_write(&path, GROK_MERGE_GUIDE),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::persist::atomic_write(&path, GROK_MERGE_GUIDE)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capabilities(backends: &[Backend]) -> Capabilities {
        Capabilities {
            backends: backends.iter().copied().collect(),
            dream: false,
        }
    }

    #[test]
    fn grok_module_loads_only_when_configured_or_used() {
        let default_bundle = agent_bundle(&Capabilities::default());
        assert!(!default_bundle.capability.contains("## Grok"));

        let grok_bundle = agent_bundle(&capabilities(&[Backend::Grok]));
        assert!(grok_bundle.capability.contains("## Grok"));
    }

    /// T7: the rendered capability text is byte-identical to the
    /// pre-refactor booleans for every combination — the set is exactly
    /// the union the configured/historical disjunctions computed.
    /// Digests recorded against the baseline implementation.
    #[test]
    fn capability_digests_match_the_baseline_constants() {
        let bundle = agent_bundle(&Capabilities::default());
        assert_eq!(
            bundle.policy_version,
            "fdf21819227474eb7334c6d252b4fc6c334ce6d19040da109b9c6f9309bec240"
        );
        let cases: Vec<(&str, Capabilities)> = vec![
            (
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                Capabilities::default(),
            ),
            (
                "17cf97adbafa041ba10c8a0ee35d957802689478370c7263eef792531fa45e6e",
                capabilities(&[Backend::Pi]),
            ),
            (
                "8a7b00056fd0ac3fe6663534ccba7a6a1845ad753f2a6530e7451a274aee3dba",
                capabilities(&[Backend::Pi, Backend::Grok]),
            ),
            (
                "ef6fbf1c54a5b49dbe20829432eefeacaab7e23eebf025706b153fdcb0adbcbc",
                capabilities(&[
                    Backend::Grok,
                    Backend::Pi,
                    Backend::Generic,
                    Backend::Claude,
                    Backend::Codex,
                    Backend::Antigravity,
                ]),
            ),
            (
                "b88bd4bfbece956129c3de09f104703c04c9dc875cbb66256c78d45f01284204",
                Capabilities {
                    backends: Default::default(),
                    dream: true,
                },
            ),
            (
                "675be7a7c2e41676613d69ee247e2b81c74269d6b765ab0326115d6ab1a6bee3",
                Capabilities {
                    backends: [
                        Backend::Pi,
                        Backend::Claude,
                        Backend::Generic,
                        Backend::Codex,
                    ]
                    .into_iter()
                    .collect(),
                    dream: true,
                },
            ),
        ];
        for (expected, caps) in cases {
            assert_eq!(
                agent_bundle(&caps).capability_version,
                expected,
                "the capability bytes for {caps:?} are a prompt contract"
            );
        }
    }

    /// P1/A5: the three redelivery decisions of a resumed worker
    /// session — unchanged rules send nothing, changed rules resend the
    /// whole section under the update heading, and a session without a
    /// recorded hash receives the complete instructions.
    #[test]
    fn rules_delivery_covers_unchanged_changed_and_missing() {
        let rules =
            "[project:k:u0001 scope=project:k applies=only when publishing]\nverbatim words";
        let instructions = format!("## General Working Requirements\nx\n{rules}");
        let hash = rules_hash(rules);
        for backend in [Backend::Pi, Backend::Claude] {
            // Unchanged: nothing resends — the instruction alone.
            let message = resume_message(
                backend,
                rules_delivery(Some(&hash), &hash, rules, &instructions),
                "do the work",
            );
            assert!(
                !message.contains("Applicable user rules and accepted lessons updated")
                    && !message.contains("## General Working Requirements"),
                "an unchanged hash resends nothing: {message}"
            );
            assert!(message.contains("do the work"));
            // Changed: the current rules resend in full under the update
            // heading, applies note included.
            let message = resume_message(
                backend,
                rules_delivery(Some("stale-hash"), &hash, rules, &instructions),
                "do the work",
            );
            assert!(
                message.contains("Applicable user rules and accepted lessons updated"),
                "a changed hash announces the update: {message}"
            );
            assert!(
                message.contains("applies=only when publishing"),
                "the resend carries the full current rules: {message}"
            );
            // Missing: the complete instructions resend.
            let message = resume_message(
                backend,
                rules_delivery(None, &hash, rules, &instructions),
                "do the work",
            );
            assert!(
                message.contains("## General Working Requirements"),
                "a missing hash resends the complete instructions: {message}"
            );
        }
    }

    #[test]
    fn merge_guide_is_written_and_rewritten_when_stale() {
        let dir = std::env::temp_dir().join(format!("ruagent-ut-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = grok_merge_guide_path(&dir);
        assert!(!path.exists());

        write_grok_merge_guide(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), GROK_MERGE_GUIDE);

        std::fs::write(&path, "stale").unwrap();
        write_grok_merge_guide(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), GROK_MERGE_GUIDE);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
