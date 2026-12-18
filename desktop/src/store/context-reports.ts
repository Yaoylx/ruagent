import type { ContextReportResult } from '../protocol/generated/ContextReportResult';

export type ReportTicket = { generation: number; epoch: string | null; seq: number; retryFailed: boolean };
export type ContextReport = {
  generation: number;
  epoch: string | null;
  seq: number;
  needed: boolean;
  dirty: boolean;
  retryFailed: boolean;
  loading: boolean;
  inFlight?: ReportTicket;
  value?: ContextReportResult;
  error?: string;
};

// Specific to context/report: an invalidated in-flight request must finish before
// a single trailing request starts. No other kernel requests use this state.
// The report on show stays until the new one replaces it, within one epoch: a
// step event at every step would otherwise blank the whole view each time.
export function invalidateReport(old: ContextReport | undefined, epoch: string | null, seq: number): ContextReport {
  return {
    generation: (old?.generation ?? 0) + 1, epoch, seq,
    needed: old?.needed ?? false, dirty: true, retryFailed: old?.retryFailed ?? false, loading: old?.loading ?? false,
    inFlight: old?.inFlight,
    value: old?.epoch === epoch ? old?.value : undefined,
  };
}
export function needReport(old: ContextReport | undefined, needed: boolean, epoch: string | null, seq: number): ContextReport {
  return { ...invalidateReport(old, epoch, seq), needed, dirty: needed };
}
export function beginReport(old: ContextReport): { state: ContextReport; ticket?: ReportTicket } {
  if (!old.needed || !old.dirty || old.inFlight) return { state: old };
  const ticket = { generation: old.generation, epoch: old.epoch, seq: old.seq, retryFailed: old.retryFailed };
  return { state: { ...old, inFlight: ticket, dirty: false, retryFailed: false, loading: true, error: undefined }, ticket };
}
export function finishReport(
  old: ContextReport, ticket: ReportTicket,
  result: { value: ContextReportResult } | { error: string },
): ContextReport {
  if (old.inFlight?.generation !== ticket.generation) return old;
  const next = { ...old, inFlight: undefined, loading: false };
  if (!old.needed || old.generation !== ticket.generation || old.epoch !== ticket.epoch || old.seq !== ticket.seq) return next;
  return { ...next, value: undefined, error: undefined, ...result };
}
