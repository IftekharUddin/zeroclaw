import { useEffect, useRef, useState } from 'react';
import { Bot, CalendarCheck, CodeXml, Search } from 'lucide-react';
import { useOidcSession } from '@/hooks/useNavAccess';
import { getAgentOptions, getPersonalityFile, PersonalityConflictError, putPersonalityFile, type PersonalityFile } from '@/lib/api';
import { t } from '@/lib/i18n';
import AgentCreation from './AgentCreation';

interface Props {
  onCreated: (alias: string) => void;
  onSetup: () => void;
  restricted?: boolean;
  onProvider?: (provider: string) => void;
  enabled?: boolean;
}

// A UI guide, never a roster alias or a chat session. Drop local requests
// and review state when the signed-in operator changes.
export default function AgentZero(props: Props) {
  const session = useOidcSession();
  return (
    <section className="h-full overflow-y-auto p-4 text-pc-text">
      <div className="mx-auto flex min-h-full max-w-xl flex-col justify-center gap-4 py-5 text-center">
        <Bot aria-hidden className="mx-auto text-pc-accent" size={54} />
        <h2 className="text-2xl font-semibold">{t('zero.welcome')}</h2>
        {props.restricted || (session && !session.admin)
          ? <p>{t('zero.restricted')}</p>
          : <Guide key={session ? JSON.stringify([session.provider, session.principal_id]) : 'paired'} {...props} />}
        <details className="text-sm text-pc-text-secondary">
          <summary className="cursor-pointer">{t('zero.help')}</summary>
          <p className="mt-2">{t('zero.about')}</p>
        </details>
      </div>
    </section>
  );
}

const examples = [
  ['review', CodeXml],
  ['plan', CalendarCheck],
  ['research', Search],
] as const;

function Guide({ onCreated, onSetup, onProvider, enabled }: Props) {
  const [request, setRequest] = useState('');
  const [providers, setProviders] = useState<string[]>();
  const [provider, setProvider] = useState('');
  useEffect(() => { onProvider?.(provider); }, [provider, onProvider]);
  const input = useRef<HTMLTextAreaElement>(null);

  useEffect(() => {
    if (enabled === false) return;
    let active = true;
    const refresh = () => {
      getAgentOptions().then(({ model_providers }) => {
        if (!active) return;
        setProviders(model_providers);
        setProvider((previous) => model_providers.includes(previous) ? previous : model_providers[0] ?? '');
      }).catch(() => { if (active) { setProviders([]); setProvider(''); } });
    };
    refresh();
    window.addEventListener('focus', refresh);
    return () => { active = false; window.removeEventListener('focus', refresh); };
  }, [enabled]);

  return <>
    <p className="text-pc-text-secondary">{t('zero.intro')}</p>
    <div className="rounded-2xl border border-pc-border bg-pc-surface p-3 text-sm focus-within:border-pc-accent">
      <textarea ref={input} aria-label={t('zero.request')} placeholder={t('zero.request')}
        className="w-full resize-y p-2" rows={3} maxLength={4000} value={request}
        onChange={(event) => setRequest(event.target.value)} />
      <div className="flex flex-wrap items-center justify-between gap-2">
        {provider && <select className="max-w-full rounded-lg bg-pc-base p-2" aria-label={t('creation.provider')}
          value={provider} onChange={(event) => setProvider(event.target.value)}>
          {providers?.map((name) => <option key={name}>{name}</option>)}
        </select>}
        {providers?.length === 0 && <button type="button" className="text-pc-accent" onClick={onSetup}>{t('zero.setup')}</button>}
        <AgentCreation mode="suggest" selectedProvider={provider} initialRequest={request} onSetup={onSetup}
          onCreated={onCreated} label={t('zero.submit')} />
      </div>
    </div>
    <p className="text-xs text-pc-text-secondary">{t('zero.notice')}</p>
    <div className="grid gap-2 sm:grid-cols-3">
      {examples.map(([key, Icon]) => (
        <button key={key} type="button" className="flex gap-2 rounded-xl border border-pc-border bg-pc-surface p-3 text-left text-sm hover:border-pc-accent"
          onClick={() => { setRequest(t('zero.' + key + 'Brief')); input.current?.focus(); }}>
          <Icon aria-hidden size={18} className="shrink-0 text-pc-accent" />
          <span>{t('zero.' + key)}<span className="mt-1 block text-xs text-pc-text-secondary">{t('zero.' + key + 'Hint')}</span></span>
        </button>
      ))}
    </div>
    <div className="flex flex-wrap items-center justify-center gap-4 text-sm">
      <AgentCreation mode="manual" onCreated={onCreated} label={t('zero.manual')} onSetup={onSetup} />
      <Refinement />
    </div>
  </>;
}

// Keep the existing instructions local, even when they contain private text.
// Only the selected agent's personality file can be changed here.
function Refinement() {
  const dialog = useRef<HTMLDialogElement>(null);
  const [agents, setAgents] = useState<string[]>([]);
  const [target, setTarget] = useState('');
  const [file, setFile] = useState<PersonalityFile>();
  const [addition, setAddition] = useState('');
  const [error, setError] = useState('');
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (!target) return;
    let active = true;
    getPersonalityFile('SOUL.md', target).then((value) => {
      if (!active) return;
      if (value.truncated || value.mtime_ms === null) setError(t('zero.error'));
      else setFile(value);
    }).catch(() => { if (active) setError(t('zero.error')); });
    return () => { active = false; };
  }, [target]);

  async function open() {
    setAgents([]); setError(''); setFile(undefined); setTarget(''); setAddition('');
    dialog.current?.showModal();
    try {
      const options = await getAgentOptions();
      setAgents(options.agents);
      if (!options.agents.length) setError(t('zero.empty'));
    } catch { setError(t('zero.error')); }
  }

  const proposal = [file?.content, addition.trim()].filter(Boolean).join('\n\n');
  async function approve() {
    if (!file || saving || !addition.trim()) return;
    setSaving(true);
    try {
      await putPersonalityFile('SOUL.md', proposal, file.mtime_ms, target);
      dialog.current?.close();
    } catch (e) {
      setError(t(e instanceof PersonalityConflictError ? 'zero.conflict' : 'zero.error'));
    } finally { setSaving(false); }
  }

  return <>
    <button type="button" className="text-pc-accent" onClick={open}>{t('zero.refine')}</button>
    <dialog ref={dialog} aria-label={t('zero.refine')} onCancel={(e) => { if (saving) e.preventDefault(); }}
      className="m-auto max-h-[90dvh] w-[min(94vw,32rem)] overflow-auto rounded-xl border border-pc-border bg-pc-surface p-5 text-left text-pc-text backdrop:bg-black/70">
      <fieldset disabled={saving} className="grid min-w-0 gap-3">
        <select aria-label={t('zero.target')} className="rounded-lg bg-pc-base p-2" value={target}
          onChange={(e) => { setTarget(e.target.value); setFile(undefined); setAddition(''); setError(''); }}>
          <option value="">{t('zero.target')}</option>
          {agents.map((alias) => <option key={alias}>{alias}</option>)}
        </select>
        {file && <>
          <details><summary>{t('zero.before')}</summary><p className="whitespace-pre-wrap break-words">{file.content}</p></details>
          <label className="grid gap-1">{t('zero.change')}
            <textarea className="rounded-lg bg-pc-base p-2" value={addition} onChange={(e) => setAddition(e.target.value)} />
          </label>
          <strong>{t('zero.after')} · {target}</strong>
          <p className="whitespace-pre-wrap break-words">{proposal}</p>
          <button type="button" className="btn-electric p-2" disabled={!addition.trim() || !!error} onClick={approve}>
            {t('zero.apply')} {target}
          </button>
        </>}
        <p role="status">{error}</p>
        <button type="button" onClick={() => dialog.current?.close()}>{t('common.cancel')}</button>
      </fieldset>
    </dialog>
  </>;
}
