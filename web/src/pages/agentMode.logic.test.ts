import assert from 'node:assert/strict';
import test from 'node:test';
import { readPreference, writePreference, restorePanels } from './agentMode.logic.ts';

test('only explicit opt-in persists and it is isolated from existing settings and other users', () => {
  const data = new Map([['standard', 'unchanged'], ['other', 'true']]);
  Object.defineProperty(globalThis, 'localStorage', { configurable:true, value:{
    getItem:(k:string)=>data.get(k), setItem:(k:string,v:string)=>data.set(k,v), removeItem:(k:string)=>data.delete(k),
  }});
  try {
    assert.equal(readPreference('account'), false);
    for (let i=0;i<3;i++) {
      writePreference('account', true);
      assert.equal(readPreference('account'), true);
      assert.equal(readPreference('other'), false);
      writePreference('account', false);
      assert.equal(readPreference('account'), false);
    }
    assert.equal(data.get('standard'), 'unchanged');
    data.set('zeroclaw.panels.account','["A","B","A",null,"C","D","E"]');
    assert.deepEqual(restorePanels('account'), ['A','B','C','D']);
    assert.deepEqual(restorePanels('other'), []);
  } finally { Reflect.deleteProperty(globalThis,'localStorage'); }
});

test('missing storage keeps the default and never prevents switching', () => {
  writePreference(null,true);
  writePreference('unavailable',true);
  assert.equal(readPreference('unavailable'),false);
  assert.deepEqual(restorePanels('unavailable'),[]);
});
