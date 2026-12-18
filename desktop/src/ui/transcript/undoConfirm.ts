import type { UndoOffer } from '../../protocol/generated/UndoOffer';

/// Pure confirmation logic of the undo two-step. The state is the exact
/// offer OBJECT the first click armed (identity, not the id string):
/// every store update — another turn starting or finishing on any device,
/// the offer disappearing and reappearing, a verdict flip — rebuilds the
/// offer object, so identity equality is only true while nothing at all
/// changed since the arm. No effect and no render timing can widen or
/// narrow that window: the click handler reads the LIVE offer and the
/// comparison is object identity.
export type UndoConfirmStep =
  /// Nothing may happen: no live offer, or the kernel's verdict is a
  /// refusal. Any armed state is invalid.
  | { action: 'none' }
  /// First click on this exact offer: arm it, send nothing.
  | { action: 'arm'; pending: UndoOffer }
  /// Second click on the unchanged offer object: submit, pinned to the
  /// id this object carries — never to whatever a newer render saw.
  | { action: 'submit'; targetTurnId: string };

export function undoConfirmStep(pending: UndoOffer | null, liveOffer: UndoOffer | null | undefined): UndoConfirmStep {
  if (!liveOffer || liveOffer.verdict.state !== 'available') return { action: 'none' };
  if (pending !== null && pending === liveOffer) {
    return { action: 'submit', targetTurnId: liveOffer.turnId };
  }
  return { action: 'arm', pending: liveOffer };
}

/// Whether the button shows its confirm label: only while the armed offer
/// is still the exact object on screen.
export function undoConfirming(pending: UndoOffer | null, offer: UndoOffer | null | undefined): boolean {
  return pending !== null && offer != null && pending === offer;
}
