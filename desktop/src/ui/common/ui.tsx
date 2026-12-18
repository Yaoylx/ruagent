import * as RadixDialog from '@radix-ui/react-dialog';
import { ChevronRight, LoaderCircle } from 'lucide-react';
import { useEffect, useState, type ButtonHTMLAttributes, type ReactNode, type Ref } from 'react';
import { t, useT, useLanguage } from '../../l10n/t';

const cx = (...parts: (string | false | null | undefined)[]) => parts.filter(Boolean).join(' ');
export { cx };

type Variant = 'primary' | 'secondary' | 'ghost' | 'danger';
const VARIANTS: Record<Variant, string> = {
  primary: 'bg-accent text-accent-ink hover:opacity-90',
  secondary: 'bg-tile-hover text-ink hover:bg-tile-active',
  ghost: 'text-ink-2 hover:bg-tile-hover hover:text-ink',
  danger: 'bg-error/12 text-error hover:bg-error/18',
};

export function Button({
  variant = 'secondary',
  busy = false,
  className,
  children,
  disabled,
  ...rest
}: ButtonHTMLAttributes<HTMLButtonElement> & { variant?: Variant; busy?: boolean }) {
  useT();
  return (
    <button
      type="button"
      {...rest}
      disabled={disabled || busy}
      className={cx(
        'inline-flex h-7 shrink-0 items-center justify-center gap-1.5 rounded-xs px-2.5 text-sm font-medium whitespace-nowrap transition-colors disabled:pointer-events-none disabled:opacity-45',
        VARIANTS[variant],
        className,
      )}
    >
      {busy && <LoaderCircle size={13} className="animate-spin" />}
      {children}
    </button>
  );
}

export function IconButton({
  label,
  className,
  children,
  ref,
  ...rest
}: ButtonHTMLAttributes<HTMLButtonElement> & { label: string; ref?: Ref<HTMLButtonElement> }) {
  useT();
  return (
    <button
      type="button"
      aria-label={label}
      title={label}
      ref={ref}
      {...rest}
      className={cx(
        'inline-flex size-7 shrink-0 items-center justify-center rounded-xs text-ink-3 transition-colors hover:bg-tile-hover hover:text-ink disabled:opacity-40',
        className,
      )}
    >
      {children}
    </button>
  );
}

export function Spinner({ label }: { label?: string }) {
  useT();
  return (
    <span className="inline-flex items-center gap-2 text-sm text-ink-3">
      <LoaderCircle size={14} className="animate-spin" />
      {label}
    </span>
  );
}

/// An error in place, with the original text (never swallowed).
export function ErrorText({ children, className }: { children: ReactNode; className?: string }) {
  useT();
  return (
    <div role="alert" className={cx('selectable text-sm leading-body whitespace-pre-wrap text-error', className)}>
      {children}
    </div>
  );
}

export function Disclosure({
  summary,
  children,
  defaultOpen = false,
  className,
}: {
  summary: ReactNode;
  children: ReactNode;
  defaultOpen?: boolean;
  className?: string;
}) {
  useT();
  const [open, setOpen] = useState(defaultOpen);
  return (
    <div className={className}>
      <button
        type="button"
        onClick={() => setOpen(!open)}
        aria-expanded={open}
        className="flex max-w-full items-center gap-1 rounded-2xs text-start text-sm text-ink-3 hover:text-ink"
      >
        <ChevronRight size={13} className={cx('shrink-0 transition-transform', open ? 'rotate-90' : '')} />
        <span className="min-w-0 truncate">{summary}</span>
      </button>
      {open && <div className="mt-1.5">{children}</div>}
    </div>
  );
}

export function Pre({ children, className }: { children: ReactNode; className?: string }) {
  useT();
  return (
    <pre
      className={cx(
        'selectable scroll max-h-80 rounded-xs bg-code px-3 py-2 font-mono text-xs leading-relaxed whitespace-pre-wrap break-words text-ink-2',
        className,
      )}
    >
      {children}
    </pre>
  );
}

export function useNow(intervalMs: number) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), intervalMs);
    return () => clearInterval(timer);
  }, [intervalMs]);
  return now;
}

// Number, unit and date formatting follow the UI language choice —
// never the system locale, which the picker deliberately overrides.
const activeLocale = () => (useLanguage.getState().language === 'zh' ? 'zh-Hans' : 'en-US');
const relativeFormat = () => new Intl.RelativeTimeFormat(activeLocale(), { numeric: 'auto' });
export function relativeTime(at: number, now: number): string {
  const seconds = Math.round((at - now) / 1000);
  const abs = Math.abs(seconds);
  if (abs < 45) return t("刚刚");
  if (abs < 3600) return relativeFormat().format(Math.round(seconds / 60), 'minute');
  if (abs < 86400) return relativeFormat().format(Math.round(seconds / 3600), 'hour');
  if (abs < 86400 * 30) return relativeFormat().format(Math.round(seconds / 86400), 'day');
  return new Date(at).toLocaleDateString(activeLocale());
}

const unitFormat = (unit: 'second' | 'minute' | 'hour') =>
  new Intl.NumberFormat(activeLocale(), { style: 'unit', unit, unitDisplay: 'short' });
export function duration(ms: number): string {
  const seconds = Math.round(ms / 1000);
  if (seconds < 60) return unitFormat('second').format(seconds);
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) {
    const rem = seconds % 60;
    return rem === 0
      ? unitFormat('minute').format(minutes)
      : `${unitFormat('minute').format(minutes)} ${unitFormat('second').format(rem)}`;
  }
  const hours = Math.floor(minutes / 60);
  const remMin = minutes % 60;
  return remMin === 0
    ? unitFormat('hour').format(hours)
    : `${unitFormat('hour').format(hours)} ${unitFormat('minute').format(remMin)}`;
}

export function Dialog({
  open,
  onOpenChange,
  title,
  description,
  children,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  description?: ReactNode;
  children: ReactNode;
}) {
  useT();
  return (
    <RadixDialog.Root open={open} onOpenChange={onOpenChange}>
      <RadixDialog.Portal>
        <RadixDialog.Overlay className="fixed inset-0 z-40 bg-[var(--ds-scrim)]" />
        <RadixDialog.Content className="fixed top-1/2 left-1/2 z-50 w-[440px] max-w-[calc(100vw-48px)] -translate-x-1/2 -translate-y-1/2 rounded-lg bg-raised p-5 shadow-dialog focus:outline-none">
          <RadixDialog.Title className="text-base font-semibold text-ink">{title}</RadixDialog.Title>
          {description && (
            <RadixDialog.Description asChild>
              <div className="mt-2 text-sm leading-body text-ink-2">{description}</div>
            </RadixDialog.Description>
          )}
          <div className="mt-4">{children}</div>
        </RadixDialog.Content>
      </RadixDialog.Portal>
    </RadixDialog.Root>
  );
}

export function EmptyState({ title, children, action }: { title: string; children?: ReactNode; action?: ReactNode }) {
  useT();
  return (
    <div className="flex flex-col items-center justify-center gap-2 px-8 py-12 text-center">
      <div className="text-base font-medium text-ink">{title}</div>
      {children && <div className="max-w-sm text-sm leading-body text-ink-3">{children}</div>}
      {action && <div className="mt-2">{action}</div>}
    </div>
  );
}
