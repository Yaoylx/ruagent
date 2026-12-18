import type { CandidateState } from '../../protocol/generated/CandidateState';
import { ErrorText } from '../common/ui';
import { t, useT } from '../../l10n/t';

// Same meaning as the kernel's own rule (src/prompt/grok.md).
const READY_NOTE = "ready 只表示有可供审查的固定快照，不表示代码正确、测试通过、已获批准或已经合入。主 agent 读完整文件审查后，派一个当前目录 worker 合入。";

/// Candidate state with its changed paths and the patch file the kernel
/// wrote. No merge button: the main agent reviews and a project worker
/// merges (src/prompt/grok.md). The whole section's content lives in one
/// inset area with a shared height cap that scrolls, so a long changed
/// path list never pushes the panel around.
export function CandidateSection({ candidate }: { candidate: CandidateState }) {
  useT();
  if (candidate.state === 'notApplicable') return null;
  return (
    <section className="border-t border-line px-3 py-3">
      <h3 className="mb-2 text-xs font-medium text-ink-3">{t("候选")}</h3>
      <div className="scroll max-h-48 rounded-xs bg-tile px-3 py-2">
        {candidate.state === 'pending' && <div className="text-sm text-ink-2">{t("正在保存快照")}</div>}
        {candidate.state === 'noChanges' && <div className="text-sm text-ink-2">{t("没有改动（基线")}{candidate.baselineCommit.slice(0, 10)}）</div>}
        {candidate.state === 'failed' && <ErrorText>{t("候选快照失败：")}{candidate.error}</ErrorText>}
        {candidate.state === 'ready' && (
          <div className="flex flex-col gap-2">
            <div className="text-sm text-ink">
              ready · <span className="font-mono text-xs text-ink-3">{candidate.baselineCommit.slice(0, 10)} → {candidate.candidateCommit.slice(0, 10)}</span>
            </div>
            <div className="text-xs leading-body text-warning">{t(READY_NOTE)}</div>
            <div className="selectable font-mono text-xs whitespace-pre-wrap break-words leading-relaxed text-ink-2">
              {candidate.changedPaths.length > 0 ? candidate.changedPaths.join('\n') : t("（这条记录没有改动路径清单）")}
            </div>
            {candidate.patchPath && <div className="selectable font-mono text-2xs break-all text-ink-3">{t("补丁：")}{candidate.patchPath}</div>}
          </div>
        )}
      </div>
    </section>
  );
}
