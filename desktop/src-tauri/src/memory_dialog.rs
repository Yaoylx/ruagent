//! The trusted memory-confirmation dialog's text composition, dependency
//! free so `rustc --test` exercises it directly. Everything visible is built
//! here from the kernel's own memory/show record — user data is verbatim,
//! never re-translated. The frame text is bilingual through crate::lang:
//! the language comes from the shell's own ui-prefs, never from WebView
//! input (the trust boundary is unchanged: only WHICH language is a shell
//! decision, WHAT the dialog says never crosses the WebView boundary).

use crate::lang::tr_in;
use crate::ui_prefs::Language;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MemoryActionKind {
    Accept,
    Reject,
    Revoke,
}

pub struct Composed {
    pub verb: String,
    pub heading: String,
    pub message: String,
    pub cancel: String,
}

/// Compose the dialog for one memory/show record. `kind`/`title`/`reference`
/// are kernel record data — verbatim, never re-translated.
pub fn compose(
    language: Language,
    action: MemoryActionKind,
    kind: &str,
    title: &str,
    reference: &str,
) -> Composed {
    let tr = |key: &str| tr_in(language, key, &[]);
    let scope = tr(if reference.starts_with("global:") { "全局" } else { "项目" });
    let (verb, heading, effect) = match action {
        MemoryActionKind::Accept => (
            tr("接受"),
            tr("接受这条经验提案？"),
            tr("接受后它成为长期经验，之后的回合会用到。"),
        ),
        MemoryActionKind::Reject => (
            tr("拒绝"),
            tr("拒绝这条经验提案？"),
            tr("拒绝后提案失效，不会成为经验。"),
        ),
        MemoryActionKind::Revoke => (
            tr("撤销规则"),
            tr("撤销这条长期规则？"),
            tr("撤销后这条规则不再生效。"),
        ),
    };
    let message = [
        tr_in(language, "记忆范围：{{v0}}", &[&scope]),
        tr_in(language, "记忆种类：{{v0}}", &[kind]),
        tr_in(language, "记忆条目：{{v0}}", &[title]),
        tr_in(language, "记忆引用：{{v0}}", &[reference]),
        String::new(),
        effect,
    ]
    .join("\n");
    Composed { verb, heading, message, cancel: tr("取消") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_title_is_verbatim_never_retranslated() {
        // even when the title itself looks like a template or holds format
        // syntax, it passes through byte-exact — it is data.
        let hostile = "接受这条经验提案？ {{v0}} %s";
        let c = compose(Language::Zh, MemoryActionKind::Accept, "rule", hostile, "project:r");
        assert!(c.message.contains(&format!("记忆条目：{hostile}")), "{}", c.message);
    }

    #[test]
    fn reject_and_revoke_are_distinct_actions() {
        let reject = compose(Language::Zh, MemoryActionKind::Reject, "rule", "t", "project:r");
        let revoke = compose(Language::Zh, MemoryActionKind::Revoke, "rule", "t", "project:r");
        assert_ne!(reject.verb, revoke.verb);
        assert_ne!(reject.heading, revoke.heading);
        assert!(reject.heading.contains("拒绝"), "{}", reject.heading);
        assert!(revoke.heading.contains("撤销"), "{}", revoke.heading);
    }

    #[test]
    fn scope_follows_reference_prefix() {
        let global = compose(Language::Zh, MemoryActionKind::Accept, "rule", "t", "global:x");
        let project = compose(Language::Zh, MemoryActionKind::Accept, "rule", "t", "project:x");
        assert!(global.message.contains("记忆范围：全局"), "{}", global.message);
        assert!(project.message.contains("记忆范围：项目"), "{}", project.message);
    }

    #[test]
    fn english_compose_translates_the_frame_but_not_the_data() {
        let c = compose(
            Language::En,
            MemoryActionKind::Accept,
            "rule",
            "保持中文标题",
            "global:x",
        );
        assert_eq!(c.verb, "Accept");
        assert_eq!(c.cancel, "Cancel");
        assert_eq!(c.heading, "Accept this experience proposal?");
        assert!(c.message.contains("Scope: global"), "{}", c.message);
        // user data verbatim in either language
        assert!(c.message.contains("Entry: 保持中文标题"), "{}", c.message);
        assert!(c.message.contains("Reference: global:x"), "{}", c.message);
    }

    #[test]
    fn english_reject_and_revoke_are_distinct() {
        let reject = compose(Language::En, MemoryActionKind::Reject, "rule", "t", "project:r");
        let revoke = compose(Language::En, MemoryActionKind::Revoke, "rule", "t", "project:r");
        assert_eq!(reject.verb, "Reject");
        assert_eq!(revoke.verb, "Revoke");
        assert_ne!(reject.heading, revoke.heading);
    }

    #[test]
    fn accept_effect_is_present_and_cancel_is_chinese() {
        let c = compose(Language::Zh, MemoryActionKind::Accept, "rule", "t", "global:x");
        assert!(c.message.contains("接受后它成为长期经验"), "{}", c.message);
        assert_eq!(c.cancel, "取消");
        assert_eq!(c.verb, "接受");
    }
}
