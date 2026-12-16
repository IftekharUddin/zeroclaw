import { useEffect, useRef, useState } from 'react';
import { apiFetch, generatePersonalityDraft, getQuickstartState, type PersonalityDraft, type QuickstartState } from '@/lib/api';
import { t } from '@/lib/i18n';

const empty = { name: '', personality: '', instructions: '' };
export default function AgentCreation({ onCreated, initialRequest = '', label, mode, selectedProvider, onSetup }: {
  onCreated: (alias: string) => void; initialRequest?: string; label?: string;
  mode?: 'manual' | 'suggest';
  selectedProvider?: string;
  onSetup?: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [choices, setChoices] = useState<QuickstartState>();
  const [brief, setBrief] = useState('');
  const [draft, setDraft] = useState<PersonalityDraft>();
  const [provider, setProvider] = useState('');
  const [risk, setRisk] = useState('');
  const [runtime, setRuntime] = useState('');
  const [channel, setChannel] = useState('');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [committed, setCommitted] = useState(false);
  const epoch = useRef(0);
  useEffect(() => () => { epoch.current++; }, []);

  async function open() {
    const turn = ++epoch.current;
    setBrief(initialRequest);
    setError(''); setDraft(mode === 'manual' ? empty : undefined); setChoices(undefined); setCommitted(false);
    setChannel(''); setBusy(false); setProvider(''); setRisk(''); setRuntime('');
    dialog.current?.showModal();
    try {
      const state = await getQuickstartState();
      if (turn !== epoch.current) return;
      setChoices(state);
      const chosen = selectedProvider && state.model_providers.includes(selectedProvider)
        ? selectedProvider : '';
      setProvider(selectedProvider ? chosen : state.model_providers[0] ?? '');
      setRisk(state.risk_profiles[0] ?? '');
      setRuntime(state.runtime_profiles[0] ?? '');
      if (mode === 'suggest' && chosen) await suggest(initialRequest, chosen, undefined, turn);
    } catch { if (turn === epoch.current) setError(t('creation.setup')); }
  }

  async function suggest(brief: string, provider: string, draft: PersonalityDraft | undefined, turn: number) {
    if (!brief.trim() || brief.trim().length < 8) { setError(t('creation.clarify')); return; }
    if (draft && !window.confirm(t('creation.discard'))) return;
    setBusy(true); setError('');
    try {
      const next = await generatePersonalityDraft(provider, draft?.name ?? '',
        draft ? JSON.stringify({request: brief, previous: draft}) : brief);
      if (turn === epoch.current) setDraft(next);
    } catch { if (turn === epoch.current) setError(t('creation.failed')); }
    finally { if (turn === epoch.current) setBusy(false); }
  }

  async function approve() {
    if (!draft || busy || committed) return;
    setBusy(true); setError('');
    try {
      const result = await apiFetch<{alias:string; profile_installed:boolean}>('/api/quickstart/agents', {
        method: 'POST', body: JSON.stringify({name:draft.name.trim(), personality:draft.personality,
          instructions:draft.instructions, model_provider:provider, risk_profile:risk, runtime_profile:runtime,
          channels: channel ? [channel] : []}),
      });
      setCommitted(true);
      if (!result.profile_installed) setError(t('creation.partial'));
      else dialog.current?.close();
      onCreated(result.alias);
    } catch { setError(t('creation.check')); }
    finally { setBusy(false); }
  }

  function picker(key:string, options:string[], value:string, change:(s:string)=>void) {
    return <label className="grid min-w-0 gap-1">{t('creation.'+key)}
      <select className="w-full min-w-0 rounded-lg bg-pc-base p-2" value={value} onChange={e=>change(e.target.value)}>
        {options.map(v=><option key={v} value={v}>{v || t('creation.web')}</option>)}
      </select></label>;
  }
  return <>
    <button type="button" className="rounded-lg bg-pc-accent px-3 py-2 text-pc-base" disabled={mode === 'suggest' && !initialRequest.trim()} onClick={open}>{label ?? t('creation.start')}</button>
    <dialog ref={dialog} onCancel={e=>{if (busy) e.preventDefault();}} onClose={()=>{epoch.current++;}}
      aria-label={t('creation.start')} className="m-auto max-h-[90dvh] w-[min(94vw,30rem)] overflow-auto rounded-2xl border border-pc-border bg-pc-surface p-5 text-sm text-pc-text backdrop:bg-black/70">
      <h2 className="mb-3 text-lg font-semibold">{t(draft ? 'creation.review':'creation.start')}</h2>
      <fieldset disabled={busy || committed} className="grid min-w-0 gap-2">
        <textarea rows={3} aria-label={t('creation.request')} className="min-w-0 rounded-lg bg-pc-base p-2" value={brief} placeholder={t('creation.request')} onChange={e=>setBrief(e.target.value)} />
        <div className="grid grid-cols-2 items-end gap-3">
          {choices && picker('provider',choices.model_providers,provider,setProvider)}
          <button type="button" disabled={!provider} className="py-2 text-pc-accent disabled:opacity-50" onClick={() => void suggest(brief, provider, draft, epoch.current)}>{t(draft ? 'creation.revise':'creation.suggest')}</button>
        </div>
        {choices && (!provider || !risk || !runtime) && <p>{t('creation.setup')}</p>}
        {!draft && <button type="button" className="py-2" onClick={()=>{setError(''); setDraft(empty);}}>{t('creation.manual')}</button>}
        {draft && <>
          {(['name','personality','instructions'] as const).map(key=><label className="grid min-w-0 gap-1" key={key}>{t('creation.'+key)}
            <textarea rows={key==='name'?1:key==='personality'?2:4} className="min-w-0 rounded-lg bg-pc-base p-2" value={draft[key]} onChange={e=>setDraft({...draft,[key]:e.target.value})}/>
          </label>)}
          {choices && <div className="grid grid-cols-2 items-center gap-2">
            {picker('permissions',choices.risk_profiles,risk,setRisk)}
            {picker('runtime',choices.runtime_profiles,runtime,setRuntime)}
            <p>{t('creation.memory')}</p>
            {picker('channels',['',...choices.unassigned_channels],channel,setChannel)}
          </div>}
          <button type="button" className="rounded-lg bg-pc-accent p-2 text-pc-base disabled:opacity-40"
            disabled={!provider || !risk || !runtime || !draft.personality.trim() || draft.name.trim().toLowerCase() === 'default' || !/^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$/.test(draft.name.trim())}
            onClick={approve}>{t('creation.approve')}</button>
        </>}
      </fieldset>
      {onSetup && !busy && (!provider || !risk || !runtime) && (
        <button type="button" className="text-pc-accent" onClick={() => { dialog.current?.close(); onSetup(); }}>
          {t('zero.setup')}
        </button>
      )}
      <p role="status">{busy ? t('common.loading') : error}</p>
      <button type="button" className="mt-3" disabled={busy} onClick={()=>dialog.current?.close()}>{t(committed?'common.close':'common.cancel')}</button>
    </dialog>
  </>;
}
