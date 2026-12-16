import assert from 'node:assert/strict';
import test from 'node:test';
import { bindingPatch, controls, options, type Edit } from './agentSettings.logic.ts';

const bindings = { model_providers: ['cloud.team'], risk_profiles: ['balanced'], runtime_profiles: ['fast'] };

test('the five controls expose no writes for locked memory or conflicting channels', () => {
  assert.deepEqual(controls.map(([field]) => field), ['model_provider', 'risk_profile', 'runtime_profile', 'memory.backend', 'channels']);
  for (const field of ['memory.backend', 'channels'] as const) {
    assert.deepEqual(options(field, bindings), []);
    assert.equal(bindingPatch({ alias: 'ember', field, previous: '' }, 'shared', true, bindings), null);
  }
});

test('every override compares the original value on the original agent before replacing it', () => {
  for (const field of ['model_provider', 'risk_profile', 'runtime_profile'] as const) {
    const target: Edit = { alias: 'ember', field, previous: 'original' };
    const next = options(field, bindings)[0]!;
    const path = '/agents/ember/' + field;
    assert.deepEqual(bindingPatch(target, next, true, bindings), [
      { op: 'test', path, value: 'original' },
      { op: 'replace', path, value: next },
    ]);
    if (field !== 'model_provider') assert.equal(bindingPatch(target, next, false, bindings), null);
    assert.equal(bindingPatch(target, 'removed', true, bindings), null);
    assert.equal(bindingPatch({ ...target, alias: 'ember/other' }, next, true, bindings), null);
  }
});
