import { kernelRunning, useConnection } from '../store/connections';
import { usePrefs } from '../store/prefs';
import { useSessions } from '../store/sessions';
import { Inspector } from './inspector/Inspector';
import { Main } from './main/Main';
import { QuitDialog } from './QuitDialog';
import { Sidebar } from './sidebar/Sidebar';

export function App() {
  const ready = useConnection(kernelRunning);
  const inspectorOpen = usePrefs(s => s.inspectorOpen);
  const session = useSessions(s => s.selection.kind === 'session' && s.view === 'main');
  return (
    <div className="flex h-full">
      <Sidebar />
      <Main />
      {inspectorOpen && session && ready && <Inspector />}
      <QuitDialog />
    </div>
  );
}
