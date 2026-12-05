import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import React, { act, createElement } from 'react';
import { Window } from 'happy-dom';
import type { AgentContextValue, AgentSessionRuntime, SessionSocket } from './AgentContext.tsx';
import type { WsMessage } from '../types/api.ts';

// Mount the actual chat page in a DOM: this exercises the socket receiver,
// context provider, and final meter element rather than a helper snapshot.
const dom = new Window({ url: 'http://localhost/' });
for (const key of [
  'window', 'document', 'navigator', 'localStorage', 'HTMLElement', 'HTMLInputElement',
  'HTMLTextAreaElement', 'Node', 'Element', 'Event', 'MouseEvent', 'KeyboardEvent',
  'Text', 'MutationObserver', 'ResizeObserver', 'DOMRect', 'Range',
] as const) {
  Object.defineProperty(globalThis, key, {
    configurable: true, writable: true,
    value: key === 'window' ? dom : dom[key as keyof Window],
  });
}
Object.assign(globalThis, {
  React,
  IS_REACT_ACT_ENVIRONMENT: true,
  getComputedStyle: dom.getComputedStyle.bind(dom),
  requestAnimationFrame: dom.requestAnimationFrame.bind(dom),
  cancelAnimationFrame: dom.cancelAnimationFrame.bind(dom),
});
globalThis.fetch = async (input) => {
  const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
  let body: unknown;
  if (url.includes('/api/config/catalog')) body = { providers: [] };
  else if (url.includes('/api/status')) body = { model: 'fixture-model' };
  else if (url.includes('/api/config/prop')) body = { path: '', value: '<unset>' };
  else if (url.includes('/api/config/list')) body = { entries: [] };
  else if (url.endsWith('/api/sessions')) body = { sessions: [] };
  else return new Response('{"error":"not found"}', { status: 404 });
  return new Response(JSON.stringify(body), { headers: { 'content-type': 'application/json' } });
};

const { createRoot } = await import('react-dom/client');
const { MemoryRouter } = await import('react-router-dom');
const { AgentProvider, useAgent } = await import('./AgentContext.tsx');
const { AgentChatInner } = await import('../pages/AgentChat.tsx');
const { DraftContext } = await import('../hooks/useDraft.ts');
const { AuthProvider } = await import('../hooks/useAuth.ts');
const { ChatBudgetProvider, refreshChatBudget } = await import('./ChatBudgetContext.tsx');
const { SettingsModal } = await import('../components/SettingsModal.tsx');

class MeterSocket implements SessionSocket {
  onMessage: ((msg: WsMessage) => void) | null = null;
  onOpen: (() => void) | null = null;
  onClose: ((ev: CloseEvent) => void) | null = null;
  onError: ((ev: Event) => void) | null = null;
  connected = false;
  connect(): void { this.connected = true; this.onOpen?.(); }
  disconnect(): void { this.connected = false; }
  sendMessage(): void {}
  sendApprovalResponse(): void {}
}

async function mountMeter(budgetMode?: 'paired' | 'open') {
  localStorage.clear();
  if (budgetMode === 'paired') localStorage.setItem('zeroclaw_token', 'synthetic-test-pair');
  if (budgetMode === 'open') localStorage.setItem('zeroclaw_chat_budget_period', 'month');
  localStorage.setItem('zeroclaw_active_session.ops', 'meter-session');
  const socket = new MeterSocket();
  const runtime: AgentSessionRuntime = {
    createSocket: () => socket,
    getMessages: async (sessionId) => ({ session_id: sessionId, session_persistence: true, messages: [] }),
    getState: async (sessionId) => ({ session_id: sessionId, state: 'idle' }),
    delete: async () => ({ deleted: true }),
    rename: async (sessionId, name) => ({ session_id: sessionId, name }),
    mintId: () => 'meter-session',
  };
  const drafts = new Map<string, string>();
  let current: AgentContextValue | undefined;
  function Probe() { current = useAgent(); return null; }
  const container = document.createElement('div');
  document.body.appendChild(container);
  const root = createRoot(container);
  await act(async () => {
    const chat = createElement(AgentProvider, {
        agentAlias: 'ops', sessionRuntime: runtime,
        children: createElement(React.Fragment, null,
          createElement(Probe),
          createElement(DraftContext.Provider, { value: {
            getDraft: (key: string) => drafts.get(key) ?? '',
            setDraft: (key: string, value: string) => { drafts.set(key, value); },
            clearDraft: (key: string) => { drafts.delete(key); },
          } }, createElement(AgentChatInner, { agentAlias: 'ops' }))),
      });
    const screen = budgetMode
      ? createElement(AuthProvider, { children: createElement(ChatBudgetProvider, {
          children: createElement(React.Fragment, null, chat, createElement(SettingsModal, { open: true, onClose() {} })),
        }) }) : chat;
    root.render(createElement(MemoryRouter, { initialEntries: ['/agent/ops'] }, screen));
  });
  assert.ok(socket.onMessage, 'the real AgentProvider installs the receiving callback');
  assert.ok(current?.hydrated, 'chat hydration completes before events are delivered');
  return {
    container,
    async reconnect() { await act(async () => { socket.onOpen?.(); }); },
    async receive(frame: WsMessage) {
      await act(async () => { socket.onMessage?.(frame); });
    },
    async receiveBatch(frames: WsMessage[]) {
      await act(async () => { for (const frame of frames) socket.onMessage?.(frame); });
    },
    async switchSession() {
      await act(async () => { assert.equal(current?.goToSession('next-meter-session'), true); });
    },
    meter(): string | null {
      // AgentChat's visible meter is the span containing the usage label.
      return [...container.querySelectorAll('span')]
        .map((span) => span.textContent ?? '')
        .find((text) => text.includes(' / ') && text.includes('[') && text.includes('%')) ?? null;
    },
    trimMarker(): string | null {
      // The bar draws its trim threshold as a CSS divider, not a text glyph.
      return container.querySelector('[data-context-bar-trim]')
        ?.getAttribute('data-context-bar-trim') ?? null;
    },
    async unmount() { await act(async () => { root.unmount(); }); container.remove(); },
  };
}

function done(overrides: Partial<WsMessage> = {}): WsMessage {
  return {
    type: 'done', full_response: 'fixture answer', last_input_tokens: 180_000,
    input_tokens: 180_000, max_context_tokens: 160_000, model_context_window: 200_000,
    ...overrides,
  };
}
function trim(overrides: Partial<WsMessage> = {}): WsMessage {
  return {
    type: 'history_trimmed', dropped_messages: 4, dropped_turns: 1, kept_turns: 1,
    reason: 'context token budget exceeded', token_budget: 200_000,
    tokens_before: 180_000, tokens_after: 90_000, tokens_after_source: 'calibrated',
    unsatisfiable_floor: true, ...overrides,
  };
}
function assertCount(text: string | null, count: number, denominator = 200_000) {
  assert.ok(text, 'the actual chat meter is present');
  assert.ok(text.includes(`${count.toLocaleString().padStart(7)} / ${denominator.toLocaleString().padStart(7)}`), text);
}

// One mounted page receives each sequence so stale state and final-frame
// overwrites are observable at the user's actual meter.
test('actual web meter retains a real terminal trim and canonical limits', async () => {
  const mounted = await mountMeter();
  try {
    await mounted.receive(done());
    assertCount(mounted.meter(), 180_000);
    const before = mounted.meter();
    await mounted.receive(trim({ dropped_messages: 0 }));
    assert.equal(mounted.meter(), before, 'a zero-drop floor notice must not change the meter');
    await mounted.receive(trim({ tokens_after: undefined }));
    assert.equal(mounted.meter(), before, 'message-only trimming has no count');

    await mounted.receive(trim());
    assertCount(mounted.meter(), 90_000);
    assert.ok(mounted.trimMarker(), 'the emergency event threshold cannot erase the canonical trim marker');
    const after = mounted.meter();
    await mounted.receive(done({ context_input_tokens: 90_000, context_input_tokens_source: 'calibrated' }));
    assert.equal(mounted.meter(), after, 'done cannot restore the old measured prompt');

    await mounted.receive(done({ last_input_tokens: 70_000 }));
    assertCount(mounted.meter(), 70_000);
    await mounted.receive(done({ last_input_tokens: null }));
    assertCount(mounted.meter(), 0);
    await mounted.receive(done({ last_input_tokens: undefined, input_tokens: 42_000 }));
    assertCount(mounted.meter(), 42_000);
    await mounted.receive(done({ last_input_tokens: undefined, input_tokens: undefined }));
    assertCount(mounted.meter(), 42_000);
    await mounted.receive(done({ last_input_tokens: null, context_input_tokens: 6_000 }));
    assertCount(mounted.meter(), 6_000);

    // With no configured capacity, disabled/unknown budgets remain hidden.
    for (const max_context_tokens of [0, undefined]) {
      await mounted.receive(done({ max_context_tokens, model_context_window: undefined }));
      assert.equal(mounted.meter(), null);
      await mounted.receive(trim());
      assert.equal(mounted.meter(), null, 'a trim must not invent a configured denominator');
    }
    // Known capacity remains visible when proactive trimming is disabled.
    await mounted.receive(done({ max_context_tokens: 0 }));
    await mounted.receive(trim());
    assertCount(mounted.meter(), 90_000);
    assert.equal(mounted.trimMarker(), null, 'disabled trimming has no threshold marker');
  } finally { await mounted.unmount(); }
});

test('actual web meter does not restore pre-trim usage on done', async () => {
  const mounted = await mountMeter();
  try {
    await mounted.receive(done());
    await mounted.receive(trim({ token_budget: 160_000, unsatisfiable_floor: undefined }));
    assertCount(mounted.meter(), 90_000);
    await mounted.receive(done({ context_input_tokens: 90_000, context_input_tokens_source: 'calibrated' }));
    assertCount(mounted.meter(), 90_000);
  } finally { await mounted.unmount(); }
});

test('actual web meter labels derived counts and clears provenance with measured or absent usage', async () => {
  const mounted = await mountMeter();
  try {
    await mounted.receive(done());
    const measured = mounted.meter();
    assert.ok(measured && !measured.includes('~'), measured ?? 'missing meter');
    for (const source of ['calibrated', 'estimate']) {
      await mounted.receive(trim({ tokens_after_source: source }));
      const derived = mounted.meter();
      assert.ok(derived, 'derived meter is present');
      assert.ok(derived.includes('~ 90,000 / 200,000'), derived);
      assert.ok(derived.includes('~45%'), derived);
      assert.equal(derived.length, measured.length, 'source marker reuses the measured separator cells');
      await mounted.receive(trim({ dropped_messages: 0, tokens_after_source: 'provider' }));
      assert.equal(mounted.meter(), derived);
      await mounted.receive(trim({ tokens_after: undefined, tokens_after_source: 'provider' }));
      assert.equal(mounted.meter(), derived);
      await mounted.receive(done({ context_input_tokens: 90_000, context_input_tokens_source: source }));
      assert.equal(mounted.meter(), derived, 'done preserves both derived count and source');
      await mounted.receive(done({ last_input_tokens: 90_000 }));
      assert.ok(!mounted.meter()?.includes('~'), 'same count with measured provenance clears the marker');
    }
    await mounted.receiveBatch([done(), trim()]);
    assert.ok(mounted.meter()?.includes('~45%'), 'batched frames retain count and source together');
    await mounted.receive(done({ last_input_tokens: null }));
    assertCount(mounted.meter(), 0);
    assert.ok(!mounted.meter()?.includes('~'), 'absent usage clears provenance');
    await mounted.receive(trim());
    await mounted.switchSession();
    assertCount(mounted.meter(), 0);
    assert.ok(!mounted.meter()?.includes('~'), 'session reset clears provenance with count');
  } finally { await mounted.unmount(); }
});

// Recorded from websocket_terminal_trim_survives_done_without_changing_usage_or_next_turn.
// Override with a fresh capture to prove both ends on the same revision.
const capturedFrames = process.env.ZEROCLAW_CONTEXT_METER_TEST_FRAMES_PATH
  ?? new URL('./fixtures/context-meter-ws-frames.json', import.meta.url);
test('real gateway terminal frames reach the actual web meter unchanged', async () => {
  const frames = JSON.parse(await readFile(capturedFrames, 'utf8')) as WsMessage[];
  const terminal = [...frames].reverse().find((frame) => frame.type === 'done');
  const lastTrim = [...frames].reverse().find((frame) => frame.type === 'history_trimmed');
  assert.ok(terminal && lastTrim && typeof lastTrim.tokens_after === 'number');
  assert.notEqual(terminal.last_input_tokens, lastTrim.tokens_after);
  const mounted = await mountMeter();
  try {
    // The first completed turn provides the canonical route snapshot. The
    // captured trim/done sequence then updates the same mounted chat page.
    await mounted.receive(done({ ...terminal, context_input_tokens: undefined, context_input_tokens_source: undefined }));
    for (const frame of frames) await mounted.receive(frame);
    assertCount(mounted.meter(), lastTrim.tokens_after, terminal.model_context_window ?? terminal.max_context_tokens);
    assert.equal(terminal.context_input_tokens, lastTrim.tokens_after);
    assert.equal(terminal.context_input_tokens_source, lastTrim.tokens_after_source);
    const denominator = terminal.model_context_window ?? terminal.max_context_tokens;
    assert.ok(denominator);
    const approximatePercent = `~${(100 * lastTrim.tokens_after / denominator).toFixed(0)}%`;
    assert.ok(mounted.meter()?.includes(approximatePercent), 'captured calibrated count remains approximate');
  } finally { await mounted.unmount(); }
});

test('an amount-free budget risk reaches the visible WebChat notice', async () => {
  const mounted = await mountMeter();
  try {
    await mounted.receive({ type: 'budget_risk', reason: 'unknown_request_cost' });
    assert.ok(document.body.textContent?.includes('The next request has no verified maximum charge.'));
    await mounted.receive({ type: 'budget_risk', reason: 'unrecognized wire data' });
    assert.ok(!document.body.textContent?.includes('unrecognized wire data'));
  } finally { await mounted.unmount(); }
});

test.after(async () => { await dom.happyDOM.close(); });

test('chat renders the selected shared balance after a turn, a correction and reconnect', async () => {
  const corrected = JSON.parse(await readFile(new URL('./fixtures/chat-budget-balance.json', import.meta.url), 'utf8'));
  const beforeCorrection = {
    ...corrected, remaining_usd: 0.4, effective_spend_usd: 9.6,
    confirmed_spend_usd: 0, checkpoint_spend_usd: 0, estimated_spend_usd: 9.6, adjustment_usd: 0,
    latest_cutoff: null, reconciled: false, active_checkpoints: 0, adjustments: [],
  };
  let answer = () => Response.json(beforeCorrection);
  const requests: string[] = [];
  const originalFetch = globalThis.fetch;
  globalThis.fetch = (input, init) => {
    const url = String(input);
    if (!url.includes('/api/cost/balance?')) return originalFetch(input, init);
    requests.push(url);
    return Promise.resolve(answer());
  };
  const mounted = await mountMeter('paired');
  try {
    const select = mounted.container.querySelector('select')!;
    const summary = () => mounted.container.querySelector('details > summary')?.textContent ?? '';
    assert.equal(select.value, 'off');
    assert.equal(requests.length, 0);
    await act(async () => {
      select.value = 'month';
      select.dispatchEvent(new Event('change', { bubbles: true }));
    });
    assert.match(requests[requests.length - 1]!, /period=month$/);
    assert.match(summary(), /Shared instance budget · Monthly \(UTC\).*About \$0\.40 left of \$10/);
    assert.equal(localStorage.getItem('zeroclaw_chat_budget_period'), 'month');

    answer = () => Response.json(corrected);
    await mounted.receive(done({ input_tokens: 12345 }));
    assert.match(summary(), /About \$1\.60 left of \$10/);
    const details = mounted.container.querySelector('details')!;
    await act(async () => {
      details.open = true;
      details.dispatchEvent(new Event('toggle'));
    });
    assert.match(details.textContent!, /Confirmed through[^$]*14:00 UTC\$7\.80/);
    assert.match(details.textContent!, /Estimated since[^$]*14:00 UTC\$0\.60/);
    assert.match(details.textContent!, /Requests with unknown or partial costs0/);

    answer = () => Response.json({ ...corrected, estimated_spend_usd: 0, estimated_requests: 1, remaining_usd: 2.2 });
    await act(async () => { refreshChatBudget(); });
    assert.match(summary(), /About \$2\.20 left/);
    answer = () => Response.json({ ...corrected, estimated_spend_usd: 0, estimated_requests: 0, remaining_usd: 2.2 });
    await act(async () => { refreshChatBudget(); });
    assert.doesNotMatch(summary(), /About/);

    // A 204 and a failed request must evict even an open, previously successful balance.
    answer = () => new Response(null, { status: 204 });
    await act(async () => { refreshChatBudget(); });
    assert.match(mounted.container.textContent!, /Cost tracking is off/);
    assert.doesNotMatch(mounted.container.textContent!, /\$1\.60|\$7\.80/);

    answer = () => Response.json({ ...corrected, pricing_complete: false, unresolved_requests: 2 });
    await mounted.reconnect();
    assert.match(summary(), /Remaining amount uncertain/);
    assert.doesNotMatch(summary(), /\$/);

    answer = () => new Response(null, { status: 403 });
    await act(async () => { document.dispatchEvent(new Event('visibilitychange')); });
    assert.match(mounted.container.textContent!, /Budget unavailable/);
    assert.doesNotMatch(mounted.container.textContent!, /Shared instance budget|\$7\.80/);
  } finally {
    await mounted.unmount();
    globalThis.fetch = originalFetch;
  }
});

test('an open dashboard with an old operator preference skips the credentialed balance and setting', async () => {
  const originalFetch = globalThis.fetch;
  let reads = 0;
  globalThis.fetch = (input, init) => {
    const url = String(input);
    if (url.endsWith('/health')) return Promise.resolve(Response.json({ require_pairing: false }));
    if (url.includes('/api/cost/balance?')) {
      reads++;
      return Promise.resolve(new Response(null, { status: 401 }));
    }
    return originalFetch(input, init);
  };
  const mounted = await mountMeter('open');
  try {
    assert.doesNotMatch(mounted.container.textContent!, /Show remaining budget in chat|Budget unavailable|View usage history/);
    assert.equal(reads, 0);
  } finally {
    await mounted.unmount();
    globalThis.fetch = originalFetch;
  }
});

test('a delayed shared balance preserves the open conversation history and its keyboard return', async () => {
  const originalFetch = globalThis.fetch;
  const fixture = await readFile(new URL('./fixtures/chat-budget-balance.json', import.meta.url), 'utf8');
  let finishBalance!: (response: Response) => void;
  let historyReads = 0;
  globalThis.fetch = (input, init) => {
    const url = String(input);
    if (url.includes('/api/cost/balance?')) return new Promise(resolve => { finishBalance = resolve; });
    if (url.includes('/usage/requests?')) {
      historyReads++;
      return Promise.resolve(Response.json({ requests: [], next_cursor: null }));
    }
    return originalFetch(input, init);
  };
  const mounted = await mountMeter('paired');
  try {
    const select = mounted.container.querySelector('select')!;
    await act(async () => {
      select.value = 'month';
      select.dispatchEvent(new Event('change', { bubbles: true }));
    });
    const trigger = mounted.container.querySelector<HTMLButtonElement>('button[aria-haspopup="dialog"]')!;
    assert.equal(trigger.textContent, 'View usage history');
    trigger.focus();
    await act(async () => trigger.click());
    const panel = document.querySelector<HTMLElement>('aside[role=dialog]')!;
    assert.match(panel.textContent!, /No requests recorded/);
    await act(async () => finishBalance(new Response(fixture)));
    assert.equal(document.querySelector('aside[role=dialog]'), panel);
    assert.match(panel.textContent!, /Balance adjustments/);
    assert.equal(historyReads, 1);
    await act(async () => panel.querySelector('button')!.click());
    assert.equal(document.activeElement, mounted.container.querySelector('details > summary'));
  } finally {
    await mounted.unmount();
    globalThis.fetch = originalFetch;
  }
});
