import { useEffect, useMemo, useRef, useState } from 'react';
import AgentZero from './AgentZero';
import AgentCreation from './AgentCreation';
import { controls } from './agentSettings.logic';
import { restorePanels } from './agentMode.logic';
import { MissionPicker, MissionHeader, missionGrid, missionPane } from '@/components/MissionControl';
import { Bot, Pencil, LayoutGrid } from 'lucide-react';
import { AgentProvider } from '@/contexts/AgentContext';
import { useAvailableAgents, useNavAccess, useOidcSession } from '@/hooks/useNavAccess';
import { getToken } from '@/lib/auth';
import { newSessionId } from '@/lib/chatSessions';
import { t } from '@/lib/i18n';
import { AgentChatInner } from './AgentChat';
import AgentSettings from './AgentSettings';
import AgentProfile from './AgentProfile';
import { conversation, visibleRoster, workspaceScope } from './agentWorkspace.logic';

interface Props {
  initialAlias?: string;
  enabled?: boolean;
  onSetup?: () => void;
}

export default function AgentWorkspace(props: Props) {
  // A refreshed cookie with the same principal must not disconnect live chats.
  const signedIn = useOidcSession();
  const provider = signedIn?.provider;
  const principal = signedIn?.principal_id;
  const operator = signedIn?.features.operator_pages;
  const core = signedIn?.features.core_sessions;
  const session = useMemo(() => provider && principal ? {
    provider, principal_id: principal, features: { operator_pages: !!operator, core_sessions: core },
  } : null, [provider, principal, operator, core]);
  const token = getToken();
  const [identity, setIdentity] = useState<{
    session: typeof session; token: typeof token; scope: string | null;
  }>();
  useEffect(() => {
    let current = true;
    workspaceScope(session, token).catch(() => null).then(scope => {
      if (current) setIdentity({ session, token, scope });
    });
    return () => { current = false; };
  }, [session, token]);
  if (!identity || identity.session !== session || identity.token !== token) return null;
  return <Workspace key={identity.scope} {...props} scope={identity.scope} />;
}

function Workspace({ scope, initialAlias, enabled, onSetup }: Props & { scope: string | null }) {
  const { agents, error, retry, loading } = useAvailableAgents(true);
  const { operatorPages } = useNavAccess();
  const aliases = visibleRoster(agents);
  const [selected, select] = useState(initialAlias);
  const [provider, setProvider] = useState('');
  const guideValues = [provider || t('agentSettings.unset'), t('mode.tools'), t('mode.static'), t('mode.memory'), t('creation.web')];
  const [mission, grid] = useState(false);
  const [expanded, expand] = useState(false);
  const [selection, setSelection] = useState(() => restorePanels(scope));
  const allowed = selection.filter(a => aliases.includes(a));
  const panels = allowed.length ? allowed : aliases.slice(0, 1);
  const guide = !!onSetup && !mission && !selected;
  const visible = mission ? panels : aliases;
  const active = guide ? undefined : selected && visible.includes(selected) ? selected : visible[0];
  const shown = mission && !expanded ? panels : active ? [active] : [];
  function choose(alias?: string) {
    grid(false); expand(false); select(alias);
  }
  function created(alias: string) { retry(); choose(alias); }
  function pick(next: string[]) {
    setSelection(next);
    if (scope) {
      try { localStorage.setItem('zeroclaw.panels.' + scope, JSON.stringify(next)); }
      catch { /* Private browsing may disable storage. */ }
    }
  }
  useEffect(() => {
    if (enabled && initialAlias) choose(initialAlias);
  }, [enabled, initialAlias]);
  const [visited, setVisited] = useState<string[]>([]);
  const [editing, edit] = useState(false);

  useEffect(() => {
    window.addEventListener('focus', retry);
    return () => window.removeEventListener('focus', retry);
  }, [retry]);
  useEffect(() => {
    const allowed = visibleRoster(agents);
    setVisited(prev => Array.from(new Set([...prev, ...shown]))
      .filter(alias => allowed.includes(alias)));
  }, [agents, active, mission, selection, expanded]);
  useEffect(() => edit(false), [active]);

  return (
    <div className="flex h-full min-h-0 flex-col bg-pc-base text-sm text-pc-text md:flex-row">
      <nav aria-label={t('nav.agents')} className="flex shrink-0 gap-1 overflow-auto border-b border-pc-border bg-pc-surface p-2 md:w-48 md:flex-col md:border-b-0 md:border-e">
        <h2 className="hidden p-3 text-xs uppercase tracking-widest text-pc-text-muted md:block">{t('nav.agents')}</h2>
        <button type="button" disabled={!aliases.length} aria-pressed={mission}
          className="flex shrink-0 items-center gap-2 rounded-lg p-3 aria-pressed:bg-pc-accent/15 aria-pressed:text-pc-accent"
          onClick={() => { grid(true); expand(false); if (!allowed.length && active) pick([active]); }}>
          <LayoutGrid size={16}/>{t('workspace.mission')}
        </button>
        {onSetup && <button type="button" aria-pressed={guide} onClick={() => choose()}
          className="flex shrink-0 items-center gap-2 rounded-lg p-3 text-start aria-pressed:bg-pc-accent/15 aria-pressed:text-pc-accent">
          <Bot size={18}/><span>{t('mode.guide')}<small className="hidden md:block">{t('mode.guideRole')}</small></span>
        </button>}
        {aliases.map(alias => (
          <button key={alias} type="button" aria-pressed={!mission && active === alias} onClick={() => choose(alias)}
            className="flex shrink-0 items-center gap-2 rounded-lg p-3 hover:bg-pc-accent/5 aria-pressed:bg-pc-accent/15 aria-pressed:text-pc-accent">
            <Bot size={18} /><span className="truncate">{alias}</span>
          </button>
        ))}
        {operatorPages && <div className="shrink-0 whitespace-nowrap">
          <AgentCreation onCreated={created} label={t('agents_list.new_agent')} />
        </div>}
      </nav>
      <section className="flex min-h-0 min-w-0 flex-1 flex-col">
        {error && <div role="alert" className="p-4">{error} <button onClick={retry}>{t('common.retry')}</button></div>}
        {!active && !guide && !error && <p className="m-auto p-6">{t(loading ? 'common.loading' : 'agents_list.available_empty')}</p>}
        {active && operatorPages && <AgentSettings key={active} alias={active} />}
        {onSetup && <div hidden={!guide} className="min-h-0 flex-1">
          <div className="grid grid-cols-3 border-b border-pc-border p-2 text-center text-xs md:grid-cols-5">
            {controls.map(([key,label], index)=><span key={key} className="p-1">{t(label)}<small className="block truncate text-pc-text-muted">{guideValues[index]}</small></span>)}
          </div>
          <div className="h-[calc(100%-6rem)] md:h-[calc(100%-4rem)]">
            <AgentZero enabled={enabled} onProvider={setProvider} restricted={!operatorPages} onSetup={onSetup} onCreated={created}/>
          </div>
        </div>}
        {mission && <MissionPicker agents={aliases} selected={panels} onChange={next=>{pick(next);expand(false);}} />}
        <div hidden={guide} className={guide ? 'hidden' : mission ? missionGrid(shown.length) : 'min-h-0 flex-1'}>
          {Array.from(new Set([...shown, ...visited])).filter(a => aliases.includes(a)).map(alias => (
            <div key={alias} hidden={!shown.includes(alias)}
              onFocusCapture={() => select(alias)} onPointerDown={() => select(alias)}
              className={!shown.includes(alias) ? 'hidden' : mission ? missionPane(shown.indexOf(alias),shown.length,active===alias) : 'flex h-full flex-col'}>
              <div className="flex items-center border-b border-pc-border">
                <div className="min-w-0 flex-1">{mission ?
                  <MissionHeader alias={alias} expanded={expanded} toggle={()=>{select(alias); expand(!expanded);}}/> :
                  <h2 className="flex h-12 items-center gap-2 px-4 font-semibold"><Bot className="text-pc-accent" size={18}/>{alias}</h2>}
                </div>
                {operatorPages && <button className="p-2" aria-label={t('agentWorkspace.edit')+' '+alias}
                  onClick={() => {select(alias);edit(true);}}><Pencil size={16} /></button>}
              </div>
              <div className="min-h-0 flex-1"><Conversation alias={alias} scope={scope} /></div>
            </div>
          ))}
        </div>
      </section>
      {guide && <aside className="hidden w-64 border-s border-pc-border bg-pc-surface p-5 lg:block">
        <h2>{t('agentWorkspace.profile')}</h2><Bot className="mx-auto my-6 text-pc-accent" size={48}/>
        <h3 className="text-center font-semibold">{t('mode.guide')}</h3>
        <p className="mt-6 text-pc-text-secondary">{t('mode.guideInfo')}</p>
      </aside>}
      {operatorPages && active && <AgentProfile key={active} alias={active} editing={editing} edit={edit} />}
    </div>
  );
}

function Conversation({ alias, scope }: { alias: string; scope: string | null }) {
  const id = useRef<string | null>(null);
  if (!id.current) id.current = conversation(scope, alias, newSessionId);
  return (
    <AgentProvider agentAlias={alias} initialSessionId={id.current}>
      <AgentChatInner agentAlias={alias} simplified />
    </AgentProvider>
  );
}
