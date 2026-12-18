// Which session's context projection overlay is open. One overlay per
// session, keyed so a switch away never shows the wrong session's page;
// SessionView clears its own key on unmount (the store must not outlive
// the session it overlays).
import { create } from 'zustand';

type OpenState = {
  open: Record<string, boolean>;
  setOpen: (sessionId: string, open: boolean) => void;
  closeSession: (sessionId: string) => void;
};

export const useContextPageOpen = create<OpenState>(set => ({
  open: {},
  setOpen: (sessionId, open) =>
    set(state => ({ open: { ...state.open, [sessionId]: open } })),
  closeSession: sessionId =>
    set(state => {
      if (!(sessionId in state.open)) return state;
      const next = { ...state.open };
      delete next[sessionId];
      return { open: next };
    }),
}));
