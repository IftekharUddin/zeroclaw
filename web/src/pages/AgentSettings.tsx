import { useEffect, useRef, useState } from 'react';
import { Cpu, Database, Radio, Settings2, ShieldCheck } from 'lucide-react';
import { entryAsStringArray, memoryBackendDisplay } from '@/lib/agents';
import { getQuickstartState, listProps, patchConfig, type QuickstartState } from '@/lib/api';
import { t } from '@/lib/i18n';
import { bindingPatch, controls, options, type Edit, type Setting } from './agentSettings.logic';

const icons = { model_provider: Cpu, risk_profile: ShieldCheck, runtime_profile: Settings2, 'memory.backend': Database, channels: Radio };

async function readSettings(alias: string) {
  const prefix = 'agents.' + alias;
  const [agent, memory, bindings] = await Promise.all([
    listProps(prefix),
    listProps('memory').catch(() => null),
    getQuickstartState().catch(() => undefined),
  ]);
  const values = new Map<Setting, string>();
  for (const [field] of controls) {
    const entry = agent.entries.find(e => e.path === prefix + '.' + field && !e.is_secret);
    if (!entry) continue;
    const value = typeof entry.value === 'string' ? entry.value : '';
    if (field === 'channels') {
      values.set(field, entryAsStringArray(entry).join(', ') || t('agentSettings.webOnly'));
    } else if (field === 'memory.backend') {
      const inherited = memory?.entries.find(e => e.path === 'memory.backend')?.value;
      const fallback = typeof inherited === 'string' && inherited ? inherited : memory ? 'sqlite' : '';
      values.set(field, memoryBackendDisplay(value, fallback, t('agent.memory_backend_inherited')).label);
    } else {
      values.set(field, value);
    }
  }
  return { values, bindings };
}

export default function AgentSettings({ alias }: { alias: string }) {
  const [settings, setSettings] = useState<Awaited<ReturnType<typeof readSettings>>>();
  const [attempt, refresh] = useState(0);
  const [failure, fail] = useState('');
  const [status, report] = useState('');
  const [edit, open] = useState<Edit>();
  const dialog = useRef<HTMLDialogElement>(null);
  const [busy, saving] = useState(false);

  useEffect(() => {
    let current = true;
    fail('');
    readSettings(alias).then(result => {
      if (current) setSettings(result);
    }).catch(err => {
      if (current) { setSettings(undefined); fail(String(err)); }
    });
    return () => { current = false; };
  }, [alias, attempt]);

  useEffect(() => {
    if (edit) dialog.current?.showModal();
    else dialog.current?.close();
  }, [edit]);

  async function save(target: Edit, value: string, approved: boolean) {
    saving(true);
    fail('');
    try {
      const available = await getQuickstartState();
      const ops = bindingPatch(target, value, approved, available);
      if (!ops) throw new Error(t('agentSettings.failed'));
      const result = await patchConfig(ops);
      if (!result.saved) throw new Error(t('agentSettings.failed'));
      report([t('agentSettings.saved'), ...(result.warnings ?? []).map(w => w.message)].join(' '));
      setSettings(undefined);
      open(undefined);
      refresh(n => n + 1);
    } catch (err) {
      fail(String(err));
    } finally {
      saving(false);
    }
  }

  return <>
    <div className="grid shrink-0 grid-cols-6 border-b border-pc-border bg-pc-surface p-1 sm:grid-cols-5">
      {controls.map(([field, label]) => {
        const Icon = icons[field];
        const value = settings?.values.get(field);
        return (
          <button key={field} disabled={value === undefined} aria-haspopup="dialog"
            onClick={() => { report(''); open({ alias, field, previous: value ?? '' }); }}
            className="col-span-2 flex min-w-0 items-center justify-center gap-2 rounded-lg px-1 py-2 text-start hover:bg-pc-accent/10 disabled:opacity-60 nth-4:col-span-3 last:col-span-3 sm:col-span-1 sm:nth-4:col-span-1 sm:last:col-span-1">
            <Icon size={15} className="shrink-0 text-pc-accent" />
            <span className="min-w-0 text-xs font-medium">{t(label)}
              <span className="block truncate text-pc-text-secondary" title={value}>
                {value === undefined ? t(settings || failure ? 'agentSettings.unavailable' : 'common.loading') : value || t('agentSettings.unset')}
              </span>
            </span>
          </button>
        );
      })}
    </div>
    {status && <p role="status" className="p-2 text-xs">{status}</p>}
    {!edit && failure && <p role="alert">{failure} <button onClick={() => refresh(n => n + 1)}>{t('common.retry')}</button></p>}
    <dialog ref={dialog} onCancel={e => busy ? e.preventDefault() : open(undefined)} aria-labelledby="agent-setting-title"
      className="m-auto w-[min(25rem,94vw)] rounded-xl border border-pc-border bg-pc-surface p-5 text-pc-text backdrop:bg-black/60">
      {edit && <BindingForm key={edit.field} target={edit} bindings={settings?.bindings} busy={busy} error={failure}
        cancel={() => open(undefined)} save={save} />}
    </dialog>
  </>;
}

function BindingForm({ target, bindings, busy, error, cancel, save }: {
  target: Edit; bindings?: QuickstartState; busy: boolean; error: string;
  cancel: () => void; save: (target: Edit, value: string, approved: boolean) => Promise<void>;
}) {
  const { field, previous } = target;
  const [value, choose] = useState(previous);
  const [approved, approve] = useState(false);
  const choices = options(field, bindings);
  const label = controls.find(([key]) => key === field)![1];
  const elevated = field !== 'model_provider';
  return (
    <form className="space-y-4" onSubmit={e => { e.preventDefault(); void save(target, value, approved); }}>
      <h2 id="agent-setting-title" className="break-words text-lg font-semibold">{t(label)} · {target.alias}</h2>
      <p className="break-words text-pc-text-secondary">{previous || t('agentSettings.unset')}</p>
      {choices.some(choice => choice !== previous) ? <>
        <select aria-label={t(label)} disabled={busy} value={value} className="w-full rounded-lg border border-pc-border bg-pc-base p-3"
          onChange={e => { choose(e.target.value); approve(false); }}>
          {!choices.includes(previous) && <option value={previous} disabled>{previous || t('agentSettings.unset')}</option>}
          {choices.map(choice => <option key={choice} value={choice}>{choice}</option>)}
        </select>
        {elevated && value !== previous && <label className="flex items-center gap-2">
          <input type="checkbox" required checked={approved} disabled={busy} onChange={e => approve(e.target.checked)} />
          {t('agentSettings.confirm')}
        </label>}
      </> : <p>{t(field === 'channels' ? 'agentSettings.channels' : field === 'memory.backend' ? 'agentSettings.memory' : 'agentSettings.readOnly')}</p>}
      {error && <p role="alert" className="text-status-error">{error}</p>}
      <div className="flex justify-end gap-3">
        <button type="button" disabled={busy} onClick={cancel}>{t('common.cancel')}</button>
        {value !== previous && <button disabled={busy || (elevated && !approved)} className="rounded-lg bg-pc-accent px-4 py-2 text-pc-base disabled:opacity-50">{t('common.save')}</button>}
      </div>
    </form>
  );
}
