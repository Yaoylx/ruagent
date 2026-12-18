import { AlertTriangle, FileText } from 'lucide-react';
import { useState } from 'react';
import { openLocalPath } from '../../kernel/client';
import type { KernelConfig } from '../../protocol/generated/KernelConfig';
import { Button, ErrorText } from '../common/ui';
import { t, useT } from '../../l10n/t';

/// Opens config.toml in the default editor; the desktop never edits it.
export function OpenConfigButton({ path, label = t("用编辑器打开 config.toml") }: { path: string; label?: string }) {
  useT();
  const [error, setError] = useState<string | null>(null);
  return (
    <div className="flex flex-col items-start gap-1">
      <Button
        onClick={() => {
          setError(null);
          openLocalPath(path).catch(e => setError(t("打不开 {{v0}}：{{v1}}", { v0: path, v1: String(e) })));
        }}
      >
        <FileText size={13} />
        {label}
      </Button>
      {error && <ErrorText className="text-xs">{error}</ErrorText>}
    </div>
  );
}

/// The session could not be created, or the configuration does not load:
/// the kernel's own text and the files to fix.
export function ConfigError({ message, config }: { message: string; config: KernelConfig | undefined }) {
  useT();
  const project = config?.projectConfigPath;
  const blamesProject = !!project && message.includes(project);
  return (
    <div className="rounded-md bg-error/7 px-4 py-3.5" role="alert">
      <div className="flex items-center gap-2 text-sm font-medium text-error">
        <AlertTriangle size={14} />
        {t("没能开始会话")}
      </div>
      <pre role="alert" className="selectable scroll mt-2 max-h-56 font-mono text-xs leading-relaxed whitespace-pre-wrap text-ink-2">
        {message}
      </pre>
      {config && (
        <div className="mt-3 flex flex-col gap-2 text-xs text-ink-3">
          <div>
            {t("全局配置：")}<span className="selectable font-mono">{config.globalConfigPath}</span>
          </div>
          <div>
            {t("项目配置：")}<span className="selectable font-mono">{config.projectConfigPath}</span>
             {t("（不存在时不读取）")}
          </div>
          <div className="mt-1 flex flex-wrap gap-2">
            <OpenConfigButton path={blamesProject ? config.projectConfigPath : config.globalConfigPath} />
          </div>
        </div>
      )}
    </div>
  );
}
