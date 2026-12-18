import { useEffect, useRef } from 'react';
import { OceanEngine } from '../../vendor/ascii-sharks/engine';
import type { SharkSpec } from '../../vendor/ascii-sharks/world';
import { useEffectiveDark } from '../../appearance';

// The roster of ascii-sharks' chat first screen (pages/query.ts HERO_SHARKS in
// https://github.com/stackedlol/ascii-sharks, commit fff1af0).
const HERO_SHARKS: SharkSpec[] = [
  { kind: 'whale', size: 1.05 },
  { kind: 'greathammer', size: 0.95 },
  { kind: 'whale', size: 0.88 },
  { kind: 'thresher', size: 0.85 },
  { kind: 'hammerhead', size: 0.85 },
  { kind: 'tiger', size: 0.78 },
  { kind: 'hammerhead', size: 0.76 },
];

// The stage colours of the two themes (AsciiRenderer's palettes: bg #000, paper 247,246,243).
const STAGE = { dark: '0,0,0', light: '247,246,243' };

/// A plate in the stage colour behind a block of text, fading out around it,
/// so sharks swim past the words, not through them. Fills the nearest
/// positioned ancestor and sits behind its content. The fade is a box-shadow:
/// it is only painted, so it never adds to the scroll range of the area.
export function SharkPlate() {
  const colour = `rgba(${STAGE[useEffectiveDark() ? 'dark' : 'light']},0.94)`;
  return (
    <div
      className="pointer-events-none absolute inset-0 -z-10 rounded-lg"
      aria-hidden="true"
      style={{ background: colour, boxShadow: `0 0 1.5rem 0.5rem ${colour}` }}
    />
  );
}

/// The background of the screens without a session (nothing selected, the
/// start of a new session). Fills the nearest positioned ancestor and sits
/// behind its content. Main mounts it once for all of them, so moving between
/// them keeps the same canvas and engine; leaving them (a session, the
/// settings) unmounts it and stops the engine. A change of the effective
/// appearance — the system under 跟随系统, the pin otherwise — rebuilds
/// the engine with the other theme.
export function SharkBackdrop() {
  const theme = useEffectiveDark() ? 'dark' : 'light';
  const canvas = useRef<HTMLCanvasElement>(null);
  useEffect(() => {
    const engine = new OceanEngine(canvas.current!, HERO_SHARKS, { theme, contain: true });
    return () => engine.destroy();
  }, [theme]);
  return (
    <div className="pointer-events-none absolute inset-0 -z-10 overflow-hidden" aria-hidden="true">
      <canvas ref={canvas} className="block h-full w-full font-mono" />
    </div>
  );
}
