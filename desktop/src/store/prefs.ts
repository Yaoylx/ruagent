import { create } from 'zustand';
import { createJSONStorage, persist } from 'zustand/middleware';

/// Interface preferences, the only thing the desktop stores besides the
/// window state (plan §11); kept in the WebView's localStorage.
export type Prefs = {
  notifications: boolean;
  inspectorOpen: boolean;
  sidebarNarrow: boolean;
  collapsedProjects: string[];
};

export const usePrefs = create<Prefs>()(
  persist((): Prefs => ({ notifications: true, inspectorOpen: true, sidebarNarrow: false, collapsedProjects: [] }), {
    name: 'ruagent-desktop-prefs',
    storage: createJSONStorage(() => localStorage),
  }),
);

export function toggleProject(key: string) {
  usePrefs.setState(state => ({
    collapsedProjects: state.collapsedProjects.includes(key)
      ? state.collapsedProjects.filter(k => k !== key)
      : [...state.collapsedProjects, key],
  }));
}
