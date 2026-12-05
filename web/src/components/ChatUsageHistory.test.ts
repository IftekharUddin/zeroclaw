import assert from 'node:assert/strict';
import test, { type TestContext } from 'node:test';
import React, { act, createElement } from 'react';
import { Window } from 'happy-dom';
import type { ChatBudgetBalance } from '../contexts/ChatBudgetContext';
import type { UsageRequest } from '../lib/chatUsageHistory';
import type { OidcSession } from '../lib/auth';

const dom = new Window({ url: 'http://localhost/' });
for (const key of ['window', 'document', 'HTMLElement', 'localStorage', 'navigator', 'Event', 'KeyboardEvent'] as const) {
  Object.defineProperty(globalThis, key, { configurable: true, writable: true, value: key === 'window' ? dom : dom[key] });
}
Object.assign(globalThis, { React, IS_REACT_ACT_ENVIRONMENT: true });
const { createRoot } = await import('react-dom/client');
const { ChatUsageHistory } = await import('./ChatUsageHistory.tsx');
const { ChatBudgetProvider } = await import('../contexts/ChatBudgetContext.tsx');
const { AuthProvider } = await import('../hooks/useAuth.ts');
const { AUTH_EVENTS, clearToken, setOidcSession, setToken } = await import('../lib/auth.ts');
const { MemoryRouter } = await import('react-router-dom');

const timestamp = '2026-12-04T12:10:00Z';
const baseRow: UsageRequest = {
  id: 'initial', turn_id: 'turn-two', call_id: 'first', attempt_index: 0, accepted: true,
  recorded_at: timestamp, provider_ref: 'fixture.primary', model: 'initial-model',
  input_tokens: 100, output_tokens: 0, cost_usd: 0, cost_status: 'provider_reported',
};
const balance: ChatBudgetBalance = {
  period: 'month', scope: 'shared', currency: 'USD',
  period_start: '2026-12-01T00:00:00Z', period_end: '2027-01-01T00:00:00Z', as_of: timestamp,
  limit_usd: 10, raw_spend_usd: 8, adjustment_usd: -0.2, effective_spend_usd: 7.8, remaining_usd: 2.2,
  checkpoint_spend_usd: 7.8, reported_request_usd: 0, confirmed_spend_usd: 7.8, estimated_spend_usd: 0, estimated_requests: 0,
  unresolved_requests: 0, partial_requests: 0, pricing_complete: true, coverage_complete: true,
  reconciled: true, active_checkpoints: 1, latest_cutoff: '2026-12-04T11:00:00Z',
  adjustments: [{ id: 'correction', account: 'fixture-account', through: '2026-12-04T11:00:00Z', recorded_at: timestamp,
    reported_usd: 7.8, local_at_entry_usd: 8, adjustment_at_entry_usd: -0.2, supersedes: null, whole_ledger: false, active: true }],
};
const json = (value: unknown, status = 200) => new Response(JSON.stringify(value), { status });
function page(rows: UsageRequest[], next: string | null = null) {
  return json({ requests: rows, next_cursor: next });
}
function button(text: string) {
  const element = [...document.querySelectorAll('button')].find(b => b.textContent === text);
  assert.ok(element, 'Missing button: ' + text);
  return element;
}
async function click(label: string) {
  await act(async () => { button(label).click(); });
}
type Reply = (url: URL, signal: AbortSignal) => Response | Promise<Response>;
async function mount(ctx: TestContext, reply: Reply, withBalance = false) {
  const calls: URL[] = [];
  setOidcSession(null);
  setToken('synthetic-history-pair');
  globalThis.fetch = async (input, init) => {
    const url = new URL(String(input), 'http://localhost');
    if (url.pathname === '/api/auth/methods') return json({ pairing_required: true, oidc: [] });
    calls.push(url);
    assert.ok(init?.signal);
    return reply(url, init.signal);
  };
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  async function chat(id: string | null) {
    const history = createElement(ChatUsageHistory, { conversationId: id, balance: withBalance ? balance : null });
    await act(async () => root.render(createElement(AuthProvider, {
      children: createElement(MemoryRouter, { initialEntries: ['/agent/test'] },
        createElement(ChatBudgetProvider, { children: history })),
    })));
  }
  ctx.after(async () => { await act(async () => root.unmount()); container.remove(); setOidcSession(null); clearToken(); });
  await chat('chat A');
  assert.equal(calls.length, 0, 'closed history makes no reads');
  return { calls, chat };
}

test('pages one chat by opaque cursor and joins a multi-call turn across the boundary', async ctx => {
  const followUp = { ...baseRow, id: 'follow', call_id: 'second', model: 'follow-model',
    input_tokens: 50, output_tokens: null, cost_usd: 0.001, cost_status: 'partial' } satisfies UsageRequest;
  const retry = { ...followUp, id: 'retry', attempt_index: 1, accepted: false, model: 'timeout-model',
    input_tokens: null, cost_usd: null, cost_status: 'unknown' } satisfies UsageRequest;
  const recovery = { ...followUp, id: 'recovery', attempt_index: 2, provider_ref: 'fixture.fallback', model: 'fallback-model',
    output_tokens: 12, cost_usd: 0.000000001, cost_status: 'estimated' } satisfies UsageRequest;
  const old = { ...baseRow, id: 'old', turn_id: null, call_id: null, model: 'older-model', attempt_index: null,
    cost_usd: null, cost_status: 'legacy' } satisfies UsageRequest;
  const { calls } = await mount(ctx, url => {
    assert.equal(url.pathname, '/api/sessions/chat%20A/usage/requests');
    assert.equal(url.searchParams.get('limit'), '25');
    return url.searchParams.has('cursor') ? page([followUp, baseRow, old]) : page([recovery, retry, followUp], 'a+/=%');
  }, true);
  await click('View usage history');
  const scrolling = document.querySelector<HTMLElement>('[role=dialog] [role=region]');
  assert.ok(scrolling && scrolling.tabIndex === 0, 'the request list is keyboard-scrollable');
  button('Load older requests').focus();
  await click('Load older requests');
  assert.equal(document.activeElement, scrolling, 'paging keeps keyboard focus in the open list');
  assert.equal(calls[1]?.searchParams.get('cursor'), 'a+/=%');
  const groups = [...document.querySelectorAll('[role=dialog] section')].filter(s => s.querySelector('ol'));
  assert.equal(groups.length, 2);
  const rows = [...groups[0]!.querySelectorAll('li')].map(li => li.textContent);
  assert.equal(rows.length, 4, 'each physical request appears exactly once');
  assert.match(rows[0]!, /initial-model.*Tokens out0.*\$0\.00Provider-reported/);
  assert.match(rows[1]!, /Follow-up request.*follow-model.*Tokens out—.*\$0\.001Partial/);
  assert.match(rows[2]!, /Retry \(attempt 2\).*timeout-model.*Attempt not accepted.*Tokens in—.*Tokens out—.*USD\)—Unknown/);
  assert.match(rows[3]!, /Retry \(attempt 3\).*fixture.fallback \/ fallback-model.*E-9Estimated/);
  assert.match(groups[1]!.textContent!, /Turn unavailable.*older-model.*Historical/);
  assert.doesNotMatch(document.body.textContent!, /Load older requests/);
  const adjustments = document.querySelector('[role=dialog] section:last-child')!;
  assert.match(adjustments.textContent!, /Shared monthly budget.*\$2\.20.*fixture-account.*-\$0\.20.*spend adjustment at entry/);
  assert.deepEqual([...adjustments.querySelectorAll('time')].map(el => el.dateTime), [timestamp, balance.latest_cutoff, timestamp]);
  assert.equal(calls.length, 2, 'authorized corrections reuse the counter snapshot');
});

test('empty, failed and stale pages have distinct recovery paths', async ctx => {
  const responses = [json({}, 503), page([baseRow], 'old'), json({}, 409), page([])];
  const { calls } = await mount(ctx, () => responses.shift()!);
  await click('View usage history');
  assert.match(document.body.textContent!, /Could not load/);
  await click('Retry');
  await click('Load older requests');
  assert.match(document.body.textContent!, /History changed/);
  assert.doesNotMatch(document.body.textContent!, /initial-model/);
  await click('Retry');
  assert.match(document.body.textContent!, /No requests recorded for this chat/);
  assert.deepEqual(calls.map(url => url.searchParams.get('cursor')), [null, null, 'old', null]);
});

test('late responses, a refused chat and a new principal cannot reveal the previous rows or balance', async ctx => {
  let finish!: (response: Response) => void;
  let oldSignal!: AbortSignal;
  const { calls, chat } = await mount(ctx, (url, signal) => {
    if (url.pathname.includes('chat%20A')) {
      oldSignal = signal;
      return new Promise<Response>(resolve => { finish = resolve; });
    }
    return url.pathname.includes('foreign') ? json({ error: 'sensitive fixture text' }, 404) : page([baseRow]);
  }, true);
  await click('View usage history');
  await chat('foreign');
  assert.ok(oldSignal.aborted);
  await click('View usage history');
  await act(async () => finish(page([{ ...baseRow, model: 'private-model' }])));
  assert.match(document.body.textContent!, /Usage history is unavailable for this chat/);
  assert.doesNotMatch(document.body.textContent!, /private-model|sensitive fixture text|fixture-account/);
  const scoped: OidcSession = {
    kind: 'oidc', provider: 'fixture', principal_id: 'viewer', display_name: 'Viewer', admin: false,
    expires_at: 2_000_000_000, csrf_token: 'synthetic', features: { chat: true, operator_pages: false },
  };
  await act(async () => setOidcSession(scoped));
  assert.equal(document.querySelector('[role=dialog]'), null);
  await chat('own');
  await click('View usage history');
  assert.match(document.body.textContent!, /initial-model/);
  assert.doesNotMatch(document.body.textContent!, /fixture-account|Balance adjustments|Remaining/);
  await act(async () => setOidcSession({ ...scoped, principal_id: 'another-viewer' }));
  assert.equal(document.querySelector('[role=dialog]'), null);
  assert.doesNotMatch(document.body.textContent!, /initial-model/);
  await chat(null);
  assert.equal(document.querySelector('button'), null);
  assert.ok(calls.every(url => url.pathname.endsWith('/usage/requests')));
});

test('reauthentication retires the current drawer and aborts a pending continuation', async ctx => {
  let pending!: AbortSignal;
  let finish!: (response: Response) => void;
  const { calls } = await mount(ctx, (url, signal) => {
    if (!url.searchParams.has('cursor')) return page([baseRow], 'older');
    pending = signal;
    return new Promise<Response>(resolve => { finish = resolve; });
  });
  const scoped: OidcSession = {
    kind: 'oidc', provider: 'fixture', principal_id: 'viewer', display_name: 'Viewer', admin: false,
    expires_at: Math.floor(Date.now() / 1000) + 3600, csrf_token: 'synthetic',
    features: { chat: true, operator_pages: false },
  };
  await act(async () => setOidcSession(scoped));
  await click('View usage history');
  await click('Load older requests');
  await act(async () => { window.dispatchEvent(new Event(AUTH_EVENTS.reauth)); });
  assert.ok(pending.aborted);
  assert.equal(document.querySelector('[role=dialog], button'), null);
  await act(async () => finish(page([{ ...baseRow, model: 'late-model' }])));
  await act(async () => setOidcSession({ ...scoped }));
  assert.ok(button('View usage history'));
  assert.equal(document.querySelector('[role=dialog]'), null);
  assert.equal(calls.length, 2, 'resuming the sign-in does not reopen a stale page');
});
