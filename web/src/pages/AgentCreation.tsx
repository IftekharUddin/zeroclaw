import { useEffect, useRef, useState } from 'react';
import { apiFetch, generatePersonalityDraft, getQuickstartState, type PersonalityDraft, type QuickstartState } from '@/lib/api';
import { t } from '@/lib/i18n';

const empty = { name: '', personality: '', instructions: '' };
export default function AgentCreation({ onCreated, initialRequest = '', label }: {
  onCreated: (alias: string) => void; initialRequest?: string; label?: string;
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
    setError(''); setDraft(undefined); setChoices(undefined); setCommitted(false);
    setChannel(''); setBusy(false); setProvider(''); setRisk(''); setRuntime('');
    dialog.current?.showModal();
    try {
      const state = await getQuickstartState();
      if (turn !== epoch.current) return;
      setChoices(state);
      setProvider(state.model_providers[0] ?? '');
      setRisk(state.risk_profiles[0] ?? '');
      setRuntime(state.runtime_profiles[0] ?? '');
    } catch { if (turn === epoch.current) setError(t('creation.setup')); }
  }

  async function suggest() {
    if (!brief.trim() || brief.trim().length < 8) { setError(t('creation.clarify')); return; }
    if (draft && !window.confirm(t('creation.discard'))) return;
    const turn = epoch.current;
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
    return <label className="grid gap-1">{t('creation.'+key)}
      <select className="rounded-lg bg-pc-base p-2" value={value} onChange={e=>change(e.target.value)}>
        {options.map(v=><option key={v} value={v}>{v || t('creation.web')}</option>)}
      </select></label>;
  }
  return <>
    <button type="button" className="rounded-lg bg-pc-accent px-3 py-2 text-pc-base" onClick={open}>{label ?? t('creation.start')}</button>
    <dialog ref={dialog} onCancel={e=>{if (busy) e.preventDefault();}} onClose={()=>{epoch.current++;}}
      aria-label={t('creation.start')} className="m-auto max-h-[90dvh] w-[min(94vw,30rem)] overflow-auto rounded-2xl border border-pc-border bg-pc-surface p-5 text-sm text-pc-text backdrop:bg-black/70">
      <h2 className="mb-4 text-lg font-semibold">{t(draft ? 'creation.review':'creation.start')}</h2>
      <fieldset disabled={busy || committed} className="grid gap-3">
        <textarea aria-label={t('creation.request')} className="rounded-lg bg-pc-base p-3" value={brief} placeholder={t('creation.request')} onChange={e=>setBrief(e.target.value)} />
        {choices && picker('provider',choices.model_providers,provider,setProvider)}
        {choices && (!provider || !risk || !runtime) && <p>{t('creation.setup')}</p>}
        <div className="flex gap-4">
          <button type="button" disabled={!provider} className="text-pc-accent disabled:opacity-50" onClick={suggest}>{t(draft ? 'creation.revise':'creation.suggest')}</button>
          {!draft && <button type="button" onClick={()=>setDraft(empty)}>{t('creation.manual')}</button>}
        </div>
        {draft && <>
          {(['name','personality','instructions'] as const).map(key=><label className="grid gap-1" key={key}>{t('creation.'+key)}
            <textarea rows={key==='name'?1:3} className="rounded-lg bg-pc-base p-2" value={draft[key]} onChange={e=>setDraft({...draft,[key]:e.target.value})}/>
          </label>)}
          {choices && <>
            {picker('permissions',choices.risk_profiles,risk,setRisk)}
            {picker('runtime',choices.runtime_profiles,runtime,setRuntime)}
            <p>{t('creation.memory')}</p>
            {picker('channels',['',...choices.unassigned_channels],channel,setChannel)}
          </>}
          <button type="button" className="rounded-lg bg-pc-accent p-2 text-pc-base disabled:opacity-40"
            disabled={!provider || !risk || !runtime || !draft.personality.trim() || !/^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$/.test(draft.name.trim())}
            onClick={approve}>{t('creation.approve')}</button>
        </>}
      </fieldset>
      <p role="status">{busy ? t('common.loading') : error}</p>
      <button type="button" className="mt-3" disabled={busy} onClick={()=>dialog.current?.close()}>{t(committed?'common.close':'common.cancel')}</button>
    </dialog>
  </>;
}
