// Pure delete-outcome → notice mapping (tested in tests/deleteSession.test.ts).
import type { SessionDeleteResult } from '../protocol/generated/SessionDeleteResult';
import { t } from '../l10n/t';

export interface DeleteNotice {
  kind: 'retainedBranch' | 'leftover' | 'warning';
  text: string;
  command?: string;
}

/// The notices a confirmed deletion leaves behind — ALL of them: a
/// retained branch, a leftover directory and every warning can coexist
/// in one outcome (the kernel can both retain the branch AND fail to
/// sweep the trash directory AND fail to remove the upstream config),
/// and dropping any of them would silently hide work the user must do.
/// Pure so the copy/quoting rules can be tested without a kernel: a
/// retained branch carries a shell-runnable cleanup command ONLY when
/// both the tip oid and the real project root are known, and the root
/// is POSIX-shell single-quoted.
export function deleteNoticesOf(
  result: SessionDeleteResult | undefined,
  projectRoot: string | undefined,
): DeleteNotice[] {
  if (!result) return [];
  const quote = (value: string) => `'${value.replaceAll("'", "'\\''")}'`;
  const notices: DeleteNotice[] = [];
  if (result.retainedBranch) {
    const branch = result.retainedBranch;
    const tip = branch.tip ?? null;
    notices.push({
      kind: 'retainedBranch',
      text: t("会话和检出已删除，分支保留：{{v0}}（tip {{v1}}）：{{v2}}", { v0: branch.name, v1: tip ?? t('未知'), v2: branch.reason }),
      ...(tip && projectRoot
        ? { command: `git -C ${quote(projectRoot)} update-ref --no-deref -d ${branch.name} ${tip}` }
        : {}),
    });
  }
  if (result.leftover) {
    notices.push({
      kind: 'leftover',
      text: t("会话已删除，残留内容在 {{v0}}", { v0: result.leftover }),
    });
  }
  for (const warning of result.warnings ?? []) {
    notices.push({ kind: 'warning', text: t("警告：{{v0}}", { v0: warning }) });
  }
  return notices;
}
