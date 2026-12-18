import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { start } from './kernel/sync';
import { reportError } from './store/connections';
import { App } from './ui/App';
import { languageReady } from './l10n/t';
import { appearanceReady } from './appearance';
import { ErrorBoundary } from './ui/ErrorBoundary';
import './styles/index.css';
import { t } from './l10n/t';

// Nothing fails silently: an error of the app's code that no code path
// handled is shown. Scripts evaluated from outside the bundle have no file
// of ours; their errors go to the console.
// "ResizeObserver loop completed with undelivered notifications" is the
// browser saying it deferred a resize callback to the next frame; virtua's
// measuring triggers it and nothing is lost.
const ours = (stack: string | undefined) => !!stack && /\/assets\/[^/\s]+\.js/.test(stack);
window.addEventListener('error', event => {
  if (event.message.startsWith('ResizeObserver loop')) return;
  if (/\/assets\/[^/]+\.js$/.test(event.filename)) reportError(t("未处理的错误：{{v0}}", { v0: event.message }));
  else console.error('error outside the app bundle:', event.message, event.filename);
});
window.addEventListener('unhandledrejection', event => {
  const reason = event.reason as { stack?: string } | undefined;
  if (ours(reason?.stack)) reportError(t("未处理的异步错误：{{v0}}", { v0: String(event.reason) }));
  else console.error('rejection outside the app bundle:', event.reason);
});

const root = document.getElementById('root');
if (!root) throw new Error('index.html has no #root');
// Mount after the language and appearance answers land: the app itself
// first renders in the saved choices. What the WebView paints around
// that window — the native startup background — is not controlled here.
// Both answers are fast local commands; even a failure settles the
// stores.
void Promise.all([languageReady, appearanceReady]).then(() => {
  createRoot(root).render(
    <StrictMode>
      <ErrorBoundary>
        <App />
      </ErrorBoundary>
    </StrictMode>,
  );
  void start();
});
