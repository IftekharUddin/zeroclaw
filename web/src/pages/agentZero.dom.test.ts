import assert from 'node:assert/strict';
import test from 'node:test';
import React, { act, createElement } from 'react';
import { Window } from 'happy-dom';

const dom = new Window({ url: 'https://zc.example/' });
Object.assign(globalThis, {
  React, IS_REACT_ACT_ENVIRONMENT: true, window: dom, document: dom.document,
  localStorage: dom.localStorage, sessionStorage: dom.sessionStorage,
  HTMLElement: dom.HTMLElement, Node: dom.Node, Event: dom.Event,
});

const { createRoot } = await import('react-dom/client');
const { default: AgentZero } = await import('./AgentZero.tsx');

test('the guide only proposes on request and only creates on approval', async () => {
  const calls: string[] = [];
  globalThis.fetch = async (input, init) => {
    const path = new URL(String(input), dom.location.href).pathname;
    calls.push(path);
    const state = { model_providers: ['fixture.reviewer'], agents: ['agent-zero'],
      runtime_profiles: ['isolated'], risk_profiles: ['restricted'], unassigned_channels: [] };
    if (path === '/api/personality/draft') {
      assert.deepEqual(Object.keys(JSON.parse(String(init?.body))).sort(), ['brief', 'name', 'provider']);
      return Response.json({ name: 'Ember', personality: 'Concise', instructions: 'Check facts' });
    }
    if (path === '/api/quickstart/agents') return Response.json({ alias: 'Ember', profile_installed: true });
    return Response.json(state);
  };
  const host = document.createElement('main');
  const guide = createRoot(host);
  const created: string[] = [];
  const props = { onCreated: (name: string) => created.push(name), onSetup: () => {} };
  async function click(prefix: string) {
    const button = Array.from(host.querySelectorAll('button')).find((b) => b.textContent?.startsWith(prefix));
    assert.ok(button, prefix);
    await act(async () => button.click());
  }
  try {
    await act(async () => guide.render(createElement(AgentZero, { ...props, restricted: true })));
    assert.match(host.textContent ?? '', /Ask an operator/);
    assert.deepEqual(calls, []);
    await act(async () => guide.render(createElement(AgentZero, props)));
    await click('Review code');
    assert.deepEqual(calls, ['/api/config/agent-options']);
    await click('Suggest an agent');
    assert.deepEqual(calls, ['/api/config/agent-options', '/api/quickstart/state', '/api/personality/draft']);
    assert.deepEqual(created, []);
    await click('Approve settings and create agent');
    assert.deepEqual(created, ['Ember']);
    assert.equal(calls[calls.length - 1], '/api/quickstart/agents');
  } finally {
    await act(async () => guide.unmount());
  }
});
