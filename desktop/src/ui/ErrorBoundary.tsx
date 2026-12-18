import { Component, type ErrorInfo, type ReactNode } from 'react';
import { Button, Pre } from './common/ui';
import { t, useLanguage } from '../l10n/t';

/// A rendering failure is shown with its text and component stack, never
/// as an empty window.
export class ErrorBoundary extends Component<{ children: ReactNode }, { error: Error | null; stack: string }> {
  state = { error: null as Error | null, stack: '' };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    this.setState({ error, stack: `${error.stack ?? ''}\n${info.componentStack ?? ''}` });
  }

  // Class components cannot hook: one store subscription for the
  // boundary's lifetime, so the fallback follows a language switch.
  private unsubscribeLanguage: (() => void) | null = null;

  componentDidMount() {
    this.unsubscribeLanguage = useLanguage.subscribe(() => {
      if (this.state.error) this.forceUpdate();
    });
  }

  componentWillUnmount() {
    this.unsubscribeLanguage?.();
  }

  render() {
    const { error, stack } = this.state;
    if (!error) return this.props.children;
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 px-10">
        <div className="text-base font-semibold text-error">{t("界面出错了")}</div>
        <div className="selectable max-w-2xl text-center text-sm text-ink-2">{error.message}</div>
        <Pre className="max-h-80 w-full max-w-3xl">{stack}</Pre>
        <Button onClick={() => location.reload()}>{t("重新载入界面")}</Button>
      </div>
    );
  }
}
