//! The trusted session-deletion dialog's text composition, dependency
//! free so `rustc --test` exercises it directly. Everything visible is
//! built from the kernel's own delete report — user data is verbatim.
//! Frame text is bilingual through crate::lang; the language is an
//! explicit parameter so tests pin it deterministically.

use crate::lang::tr_in;
use crate::ui_prefs::Language;

/// What the kernel report says about the session being deleted, already
/// parsed out of its JSON. Field semantics follow the kernel's
/// DeleteReport/DeleteCheckoutReport.
pub struct DeleteFacts {
    pub kind: &'static str,
    pub title: String,
    /// (state, path, branch, tip, target line, ahead, proven, unproven reason)
    pub isolated: Option<IsolatedFacts>,
}

pub struct IsolatedFacts {
    pub present: bool,
    pub branch: String,
    pub tip: Option<String>,
    /// Display line about the merge target and ahead count, already
    /// composed by the caller from kernel facts.
    pub target_line: Option<String>,
    pub proven: bool,
    pub unproven_reason: Option<String>,
    pub dirty: Vec<String>,
    pub dirty_total: usize,
    pub ignored: Vec<String>,
    pub ignored_total: usize,
}

pub struct Composed {
    /// Button labels, exact: matching the click is by these strings,
    /// never by position.
    pub confirm: String,
    pub keep_branch: Option<String>,
    pub delete_branch: Option<String>,
    pub cancel: String,
    pub heading: String,
    pub message: String,
    /// True when the dialog is the three-way branch choice.
    pub branch_choice: bool,
}

/// Button label KEYS, single source of truth for the click matching:
/// compose() translates them into the effective language and decide()
/// matches against the translated label on the SAME Composed — the two
/// never disagree because they share one source string.
pub const CONFIRM_PLAIN: &str = "删除";
pub const CONFIRM_DIRTY: &str = "丢弃并删除";
pub const KEEP_BRANCH: &str = "只删目录和会话，保留分支";
pub const DELETE_BRANCH: &str = "连分支一起彻底删掉";
pub const CANCEL: &str = "取消";

/// Compose the dialog for one kernel delete report. Unproven branches
/// (unmerged, or dirty without proof) get the three-way choice; plain,
/// ready and proven-dirty sessions get one confirm button.
pub fn compose(language: Language, facts: &DeleteFacts) -> Composed {
    let tr = |key: &str| tr_in(language, key, &[]);
    let mut lines = vec![tr_in(language, "会话：{{v0}}", &[&facts.title])];
    let mut branch_choice = false;
    let mut confirm = tr(CONFIRM_PLAIN);
    if let Some(isolated) = &facts.isolated {
        lines.push(tr_in(
            language,
            "检出：{{v0}}，分支 {{v1}}",
            &[
                &tr(if isolated.present { "存在" } else { "已不存在" }),
                &isolated.branch,
            ],
        ));
        match (&isolated.tip, &isolated.target_line) {
            (Some(tip), Some(target)) => {
                lines.push(tr_in(language, "分支 tip {{v0}}；{{v1}}", &[tip, target]))
            }
            (Some(tip), None) => lines.push(tr_in(
                language,
                "分支 tip {{v0}}；主目录没有合入目标",
                &[tip],
            )),
            (None, _) => lines.push(tr("分支已不存在")),
        }
        if isolated.proven {
            lines.push(tr("分支已证明合入主目录"));
        } else if let Some(reason) = &isolated.unproven_reason {
            lines.push(tr_in(language, "未证明合入：{{v0}}", &[reason]));
        }
        if isolated.dirty_total > 0 {
            lines.push(tr_in(
                language,
                "未提交/未跟踪内容（共 {{v0}} 项）：",
                &[&isolated.dirty_total.to_string()],
            ));
            for entry in isolated.dirty.iter().take(20) {
                lines.push(format!("  {entry}"));
            }
        }
        if isolated.ignored_total > 0 {
            lines.push(tr_in(
                language,
                "被忽略的内容（共 {{v0}} 项，删除时一并丢失）：",
                &[&isolated.ignored_total.to_string()],
            ));
            for entry in isolated.ignored.iter().take(20) {
                lines.push(format!("  {entry}"));
            }
        }
        branch_choice = isolated.tip.is_some() && !isolated.proven;
        if facts.kind == "dirty" {
            confirm = tr(CONFIRM_DIRTY);
        }
        lines.push(String::new());
        lines.push(tr(
            "确认丢弃覆盖该目录下所有未提交、已暂存和被忽略的文件，包括确认之后才出现的，永久删除，没有隐藏备份。",
        ));
        if branch_choice {
            lines.push(tr("彻底删掉后无法再通过分支找回这些提交。"));
        }
        // The digest binds paths and status codes, not file bytes.
        lines.push(tr("确认按当前的状态清单生效：同一个脏文件再编辑一次不改变确认。"));
    } else {
        lines.push(String::new());
        lines.push(tr("会话内容永久删除，没有隐藏备份。"));
    }
    let heading = if branch_choice {
        tr_in(language, "删除会话《{{v0}}》——分支未证明已合入", &[&facts.title])
    } else {
        tr_in(language, "删除会话《{{v0}}》？", &[&facts.title])
    };
    Composed {
        confirm,
        keep_branch: branch_choice.then(|| tr(KEEP_BRANCH)),
        delete_branch: branch_choice.then(|| tr(DELETE_BRANCH)),
        cancel: tr(CANCEL),
        heading,
        message: lines.join("\n"),
        branch_choice,
    }
}

/// The decision a dialog click maps to, matched strictly by the custom
/// labels. Anything else — cancel, close, an unrecognized value — is no
/// decision and no request is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Confirm,
    KeepBranch,
    DeleteBranch,
    Cancelled,
}

pub fn decide(composed: &Composed, clicked: &str) -> Decision {
    if composed.branch_choice {
        // The three-way dialog shows no plain confirm button; only the
        // two branch labels are decisions.
        if Some(clicked) == composed.keep_branch.as_deref() {
            return Decision::KeepBranch;
        }
        if Some(clicked) == composed.delete_branch.as_deref() {
            return Decision::DeleteBranch;
        }
        return Decision::Cancelled;
    }
    if clicked == composed.confirm {
        return Decision::Confirm;
    }
    Decision::Cancelled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isolated(tip: Option<&str>, proven: bool) -> DeleteFacts {
        DeleteFacts {
            kind: "unmerged",
            title: "测试会话".into(),
            isolated: Some(IsolatedFacts {
                present: true,
                branch: "refs/heads/ruagent/abc".into(),
                tip: tip.map(str::to_owned),
                target_line: Some("主目录 main 在 def，领先 3 个提交".into()),
                proven,
                unproven_reason: (!proven).then(|| "分支的提交尚未合入主目录当前分支".into()),
                dirty: vec![],
                dirty_total: 0,
                ignored: vec![".env".into()],
                ignored_total: 1,
            }),
        }
    }

    #[test]
    fn unproven_branch_gets_three_way_choice() {
        let composed = compose(Language::Zh, &isolated(Some("abc123"), false));
        assert!(composed.branch_choice);
        assert_eq!(composed.keep_branch.as_deref(), Some(KEEP_BRANCH));
        assert_eq!(composed.delete_branch.as_deref(), Some(DELETE_BRANCH));
        assert!(
            composed.message.contains("无法再通过分支找回"),
            "{}",
            composed.message
        );
        assert!(
            composed.message.contains("refs/heads/ruagent/abc"),
            "{}",
            composed.message
        );
    }

    #[test]
    fn proven_or_plain_gets_single_confirm() {
        let mut facts = isolated(Some("abc123"), true);
        let composed = compose(Language::Zh, &facts);
        assert!(!composed.branch_choice);
        facts.isolated = None;
        let plain = compose(Language::Zh, &facts);
        assert_eq!(plain.confirm, CONFIRM_PLAIN);
        assert!(!plain.branch_choice);
    }

    #[test]
    fn clicks_match_by_label_only() {
        let composed = compose(Language::Zh, &isolated(Some("abc123"), false));
        assert_eq!(decide(&composed, KEEP_BRANCH), Decision::KeepBranch);
        assert_eq!(decide(&composed, DELETE_BRANCH), Decision::DeleteBranch);
        assert_eq!(decide(&composed, CANCEL), Decision::Cancelled);
        assert_eq!(decide(&composed, "Yes"), Decision::Cancelled);
        assert_eq!(decide(&composed, ""), Decision::Cancelled);
        // The confirm label of a two-button dialog decides nothing here.
        assert_eq!(decide(&composed, CONFIRM_PLAIN), Decision::Cancelled);
    }

    /// The proven-dirty chain (needs_choice == false in the kernel):
    /// a dirty checkout whose branch is proven merged offers NO branch
    /// choice — only the single discard confirm — and the strict label
    /// decision therefore never produces KeepBranch/DeleteBranch, so
    /// the confirm payload carries no `branch` key at all. Kernel-side
    /// a stray branch choice there is INVALID_PARAMS; the dialog chain
    /// can never emit one.
    #[test]
    fn dirty_proven_is_plain_confirm_never_a_branch_choice() {
        let mut facts = isolated(Some("abc123"), true);
        facts.kind = "dirty";
        facts.isolated.as_mut().unwrap().dirty = vec!["?? dirty.txt".into()];
        facts.isolated.as_mut().unwrap().dirty_total = 1;
        facts.isolated.as_mut().unwrap().unproven_reason = None;
        let composed = compose(Language::Zh, &facts);
        assert!(
            !composed.branch_choice,
            "a proven branch never offers the three-way choice, dirty or not"
        );
        assert!(composed.keep_branch.is_none());
        assert!(composed.delete_branch.is_none());
        assert_eq!(composed.confirm, CONFIRM_DIRTY);
        assert_eq!(decide(&composed, CONFIRM_DIRTY), Decision::Confirm);
        assert_ne!(decide(&composed, CONFIRM_DIRTY), Decision::KeepBranch);
        // A stray label matching nothing cancels; neither branch decision
        // is reachable from this dialog at all.
        assert_eq!(decide(&composed, KEEP_BRANCH), Decision::Cancelled);
        assert_eq!(decide(&composed, DELETE_BRANCH), Decision::Cancelled);
        assert!(
            composed.message.contains("永久删除"),
            "the dirty discard copy is present: {}",
            composed.message
        );
    }

    #[test]
    fn dirty_report_warns_about_ignored_files() {
        let mut facts = isolated(Some("abc123"), true);
        facts.kind = "dirty";
        facts.isolated.as_mut().unwrap().dirty = vec!["?? dirty.txt".into()];
        facts.isolated.as_mut().unwrap().dirty_total = 1;
        let composed = compose(Language::Zh, &facts);
        assert_eq!(composed.confirm, CONFIRM_DIRTY);
        assert!(composed.message.contains(".env"), "{}", composed.message);
        assert!(
            composed.message.contains("没有隐藏备份"),
            "{}",
            composed.message
        );
    }
}
