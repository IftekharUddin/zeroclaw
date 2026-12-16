import { useEffect, useState } from 'react';
import { getToken } from '@/lib/auth';
import { useOidcSession } from '@/hooks/useNavAccess';
import { workspaceScope } from '@/pages/agentWorkspace.logic';
import { readPreference, writePreference } from '@/pages/agentMode.logic';

export function useAgentMode() {
  const session = useOidcSession();
  const token = getToken();
  const principal = session ? JSON.stringify([session.provider,session.principal_id]) : null;
  const [state, set] = useState<{owner:string|null; key:string|null; enabled:boolean; visited:boolean}>();
  const owner = principal ?? token;
  useEffect(() => {
    let current = true;
    void (principal ? Promise.resolve(principal) : workspaceScope(null, token)).catch(()=>null).then(scope => {
      if (!current) return;
      const key = scope ? 'zeroclaw.agent-mode.' + scope : null;
      const enabled = readPreference(key);
      set({owner, key, enabled, visited:enabled});
    });
    return () => { current = false; };
  }, [principal, token, owner]);
  if (!state || owner !== state.owner) return null;
  return {
    enabled:state.enabled, visited:state.visited,
    toggle() {
      writePreference(state.key,!state.enabled);
      set({...state, enabled:!state.enabled, visited:true});
    },
  };
}
