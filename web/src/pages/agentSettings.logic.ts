import type { PatchOp, QuickstartState } from '../lib/api';

export const controls = [
  ['model_provider', 'agentSettings.provider'],
  ['risk_profile', 'acp.permissions'],
  ['runtime_profile', 'agentSettings.runtime'],
  ['memory.backend', 'nav.memory'],
  ['channels', 'agent.section.channels'],
] as const;
export type Setting = typeof controls[number][0];
type Bindings = Pick<QuickstartState, 'model_providers' | 'risk_profiles' | 'runtime_profiles'>;

export function options(field: Setting, state?: Bindings): string[] {
  if (!state) return [];
  switch (field) {
    case 'model_provider': return state.model_providers;
    case 'risk_profile': return state.risk_profiles;
    case 'runtime_profile': return state.runtime_profiles;
    // Memory is locked at creation. A per-agent patch cannot atomically
    // establish that another agent has not claimed a channel.
    case 'channels':
    case 'memory.backend': return [];
  }
}

export interface Edit {
  alias: string;
  field: Setting;
  previous: string;
}

export function bindingPatch(edit: Edit, next: string, approved: boolean, state: Bindings): PatchOp[] | null {
  const { alias, field, previous } = edit;
  if (!/^[a-zA-Z0-9_-]+$/.test(alias) || !next || previous === next || !options(field, state).includes(next)) return null;
  if (field !== 'model_provider' && !approved) return null;
  const path = `/agents/${alias}/${field}`;
  return [
    { op: 'test', path, value: previous },
    { op: 'replace', path, value: next },
  ];
}
