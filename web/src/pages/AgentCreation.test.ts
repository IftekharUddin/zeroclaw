import assert from 'node:assert/strict';
import test from 'node:test';
import React, { act, createElement } from 'react';
import { Window } from 'happy-dom';

const dom = new Window({ url: 'https://zc.example/agents' });
Object.assign(globalThis, {
  React, window: dom, document: dom.document, localStorage: dom.localStorage,
  IS_REACT_ACT_ENVIRONMENT: true,
});
const { createRoot } = await import('react-dom/client');
const { default: AgentCreation } = await import('./AgentCreation.tsx');
const { t } = await import('../lib/i18n.ts');

async function mount(context: test.TestContext, installed = true) {
  const host = document.createElement('div');
  document.body.appendChild(host);
  const root = createRoot(host);
  const writes: Record<string, unknown>[] = [];
  const drafts: Record<string, unknown>[] = [];
  const created: string[] = [];
  context.mock.method(globalThis, 'fetch', async (path: string, init: RequestInit) => {
    if (path.endsWith('/api/quickstart/state')) {
      return Response.json({
        model_providers: ['model.fixture'], risk_profiles: ['limited'],
        runtime_profiles: ['isolated'], unassigned_channels: ['chat.fixture'],
      });
    }
    const data = JSON.parse(String(init.body));
    if (path.endsWith('/api/personality/draft')) {
      drafts.push(data);
      return Response.json({ name: 'reviewer', personality: 'Precise', instructions: 'Revision ' + drafts.length });
    }
    assert.ok(path.endsWith('/api/quickstart/agents'));
    writes.push(data);
    return Response.json({ alias: data.name, profile_installed: installed });
  });
  await act(async () => {
    root.render(createElement(AgentCreation, { onCreated: (name) => created.push(name) }));
  });
  context.after(async () => {
    await act(async () => root.unmount());
    host.remove();
  });
  const button = (key: string) => {
    const node = Array.from(host.querySelectorAll('button')).find((b) => b.textContent === t(key));
    assert.ok(node, key);
    return node;
  };
  const click = (key: string) => act(async () => { button(key).click(); });
  const edit = (index: number, value: string) => act(async () => {
    const field = host.querySelectorAll('textarea')[index]!;
    Object.getOwnPropertyDescriptor(dom.HTMLTextAreaElement.prototype, 'value')!.set!.call(field, value);
    field.dispatchEvent(new dom.Event('input', { bubbles: true }) as unknown as Event);
  });
  await click('creation.start');
  return { host, button, click, edit, drafts, writes, created };
}

test('manual approval needs only name and personality and never generates a draft', async (context) => {
  const ui = await mount(context);
  await ui.click('creation.manual');
  await ui.edit(1, 'tester');
  assert.ok(ui.button('creation.approve').disabled);
  await ui.edit(2, 'Methodical');
  await ui.click('creation.approve');
  assert.deepEqual(ui.drafts, []);
  assert.deepEqual(ui.created, ['tester']);
  assert.deepEqual(ui.writes, [{
    name: 'tester', personality: 'Methodical', instructions: '', model_provider: 'model.fixture',
    risk_profile: 'limited', runtime_profile: 'isolated', channels: [],
  }]);
});

test('clarify and revise a proposal without writing on cancellation', async (context) => {
  const ui = await mount(context);
  await ui.edit(0, 'Help');
  await ui.click('creation.suggest');
  assert.ok(ui.host.textContent?.includes(t('creation.clarify')));
  assert.equal(ui.drafts.length, 0);
  await ui.edit(0, 'Review a Rust pull request');
  await ui.click('creation.suggest');
  await ui.edit(2, 'Concise');
  await ui.edit(0, 'Also check for regressions');
  Object.assign(dom, { confirm: () => true });
  await ui.click('creation.revise');
  assert.equal(ui.drafts.length, 2);
  assert.equal(JSON.parse(String(ui.drafts[1]!.brief)).previous.personality, 'Concise');
  assert.equal(ui.host.querySelectorAll('textarea')[3]?.value, 'Revision 2');
  await ui.click('common.cancel');
  assert.deepEqual(ui.writes, []);
  assert.deepEqual(ui.created, []);
});

test('partial profile installation reports the created agent and prevents duplicate approval', async (context) => {
  const ui = await mount(context, false);
  await ui.edit(0, 'Review a Rust pull request');
  await ui.click('creation.suggest');
  await ui.edit(2, 'Brief and careful');
  await ui.click('creation.approve');
  assert.deepEqual(ui.created, ['reviewer']);
  assert.equal(ui.writes[0]?.personality, 'Brief and careful');
  assert.ok(ui.host.textContent?.includes(t('creation.partial')));
  assert.ok(ui.host.querySelector('fieldset')?.disabled);
  await ui.click('creation.approve');
  assert.equal(ui.writes.length, 1);
});
