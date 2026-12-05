import { apiFetch } from './api';
import type { components } from './api-generated';

export type RequestHistoryPage = components['schemas']['RequestHistoryPage'];
export type UsageRequest = RequestHistoryPage['requests'][number];

export function getRequestHistory(conversationId: string, cursor: string | null, signal: AbortSignal) {
  const query = new URLSearchParams({ limit: '25' });
  if (cursor !== null) query.set('cursor', cursor);
  return apiFetch<RequestHistoryPage>(
    `/api/sessions/${encodeURIComponent(conversationId)}/usage/requests?${query}`,
    { signal, cache: 'no-store' },
  );
}

/** The API pages newest first. Keep that turn order, but read each turn's calls forwards. */
export function groupRequestTurns(requests: UsageRequest[]) {
  const groups = new Map<string, UsageRequest[]>();
  for (const row of requests) {
    // A legacy row without a turn cannot be joined to a neighboring request.
    const key = row.turn_id == null ? `row/${row.id}` : `turn/${row.turn_id}`;
    const group = groups.get(key);
    if (group) group.push(row);
    else groups.set(key, [row]);
  }
  return Array.from(groups, ([key, rows]) => ({ key, rows: rows.reverse() }));
}

export function historyDollars(amount: number, locale: string, signed = false): string {
  const magnitude = Math.abs(amount);
  // Keep sub-cent usage visible, including values below the fixed decimal precision.
  return new Intl.NumberFormat(locale, {
    style: 'currency', currency: 'USD', signDisplay: signed ? 'exceptZero' : 'auto',
    minimumFractionDigits: 2, maximumFractionDigits: 6,
    notation: magnitude > 0 && magnitude < 0.000001 ? 'scientific' : 'standard',
  }).format(amount);
}
