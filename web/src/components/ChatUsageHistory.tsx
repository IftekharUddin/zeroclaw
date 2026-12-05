import { useEffect, useId, useMemo, useRef, useState, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { X } from 'lucide-react';
import { chatBudgetHeadline } from './ChatBudgetCounter';
import { useChatBudget, type ChatBudgetBalance } from '@/contexts/ChatBudgetContext';
import { useFocusTrap } from '@/hooks/useFocusTrap';
import { useOidcSession } from '@/hooks/useNavAccess';
import { ApiError, HttpError, OperatorRequiredError, UnauthorizedError } from '@/lib/api';
import { getToken } from '@/lib/auth';
import { getRequestHistory, groupRequestTurns, historyDollars, type UsageRequest } from '@/lib/chatUsageHistory';
import { getLocale, t } from '@/lib/i18n';

interface HistoryProps {
  conversationId: string | null;
  /** Only supplied by the counter after an authorized shared-balance read. */
  balance?: ChatBudgetBalance | null;
}

export function ChatUsageHistory({ conversationId, balance, children }: HistoryProps & {
  children?: (action: ReactNode) => ReactNode;
}) {
  const session = useOidcSession();
  const token = getToken();
  const canOpen = useChatBudget()?.canReadHistory === true;
  const entry = useRef<HTMLDivElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  // Changing credentials, permissions or chat retires the open drawer in the same render.
  const scope = useMemo(() => ({}), [
    conversationId, canOpen, token, session?.provider, session?.principal_id, session?.csrf_token, session?.features.operator_pages,
  ]);
  const [opened, setOpened] = useState<object | null>(null);
  const action = conversationId && canOpen
    ? <button ref={trigger} type="button" aria-haspopup="dialog" className="text-xs text-pc-accent hover:underline"
      onClick={() => setOpened(scope)}>{t('usage_history.open')}</button>
    : null;

  function close() {
    setOpened(null);
    // A newly available balance can move the launcher into a collapsed counter.
    (trigger.current ?? entry.current?.querySelector('summary'))?.focus();
  }
  return <div ref={entry} className="contents">
    {children ? children(action) : action}
    {conversationId && canOpen && opened === scope && <HistoryDrawer conversationId={conversationId}
      balance={session && !session.features.operator_pages ? null : balance} onClose={close} />}
  </div>;
}

interface RequestListState {
  rows: UsageRequest[];
  next: string | null;
  loading: boolean;
  error: 'unavailable' | 'failed' | 'changed' | null;
}
const initialList: RequestListState = { rows: [], next: null, loading: true, error: null };

const costStatusKeys: Record<UsageRequest['cost_status'], string> = {
  provider_reported: 'usage_history.provider_reported',
  estimated: 'usage_history.estimated',
  partial: 'usage_history.partial',
  unknown: 'usage_history.unknown',
  legacy: 'usage_history.legacy',
};
const pageErrorKeys: Record<NonNullable<RequestListState['error']>, string> = {
  changed: 'usage_history.changed',
  failed: 'usage_history.failed',
  unavailable: 'usage_history.unavailable',
};

function RecordedTime({ at, format }: { at: string; format: Intl.DateTimeFormat }) {
  const time = Date.parse(at);
  return Number.isFinite(time)
    ? <time dateTime={at}>{format.format(time)}</time>
    : <>{t('usage_history.unknown')}</>;
}

function RequestRow({ row, followUp, clock, locale }: {
  row: UsageRequest; followUp: boolean; clock: Intl.DateTimeFormat; locale: string;
}) {
  const retry = row.attempt_index != null && row.attempt_index > 0
    ? t('usage_history.retry').replace('{n}', String(row.attempt_index + 1)) : null;
  const currency = row.cost_usd == null ? '—' : historyDollars(row.cost_usd, locale);
  return <li className="grid gap-2 py-3 sm:grid-cols-[minmax(0,1fr)_minmax(0,1.1fr)] sm:gap-4">
    <div className="min-w-0">
      <p className="text-sm font-medium text-pc-text">
        {t(followUp ? 'usage_history.follow_up' : 'usage_history.model_request')}
        {retry && <> · {retry}</>}
      </p>
      <p className="break-words text-xs text-pc-text-secondary">
        {row.provider_ref ?? t('usage_history.unknown')} / {row.model ?? t('usage_history.unknown')}
      </p>
      <p className="mt-1 text-xs text-pc-text-muted">
        <RecordedTime at={row.recorded_at} format={clock} />
        {row.accepted === false && <> · {t('usage_history.not_accepted')}</>}
      </p>
    </div>
    <dl className="grid grid-cols-[1fr_1fr_1.5fr] gap-2 text-xs tabular-nums">
      <div><dt className="text-pc-text-muted">{t('usage_history.tokens_in')}</dt>
        <dd>{row.input_tokens?.toLocaleString(locale) ?? '—'}</dd></div>
      <div><dt className="text-pc-text-muted">{t('usage_history.tokens_out')}</dt>
        <dd>{row.output_tokens?.toLocaleString(locale) ?? '—'}</dd></div>
      <div><dt className="text-pc-text-muted">{t('usage_history.cost')}</dt>
        <dd>{currency}<span className="block text-pc-text-secondary">{t(costStatusKeys[row.cost_status])}</span></dd></div>
    </dl>
  </li>;
}

function Adjustments({ balance, clock, locale }: { balance: ChatBudgetBalance; clock: Intl.DateTimeFormat; locale: string }) {
  return <section className="mt-5 border-t border-pc-border pt-4">
    <h3 className="text-sm font-semibold">{t(balance.period === 'day' ? 'usage_history.shared_day' : 'usage_history.shared_month')}</h3>
    <p className="mt-1 text-sm font-semibold tabular-nums">{chatBudgetHeadline(balance)}</p>
    <p className="text-xs text-pc-text-secondary">{t('usage_history.as_of')} <RecordedTime at={balance.as_of} format={clock} /></p>
    <h4 className="mt-4 text-sm font-semibold">{t('usage_history.adjustments')}</h4>
    <p className="mt-1 text-xs text-pc-text-secondary">{t('usage_history.adjustment_scope')}</p>
    {balance.adjustments.length === 0
      ? <p className="mt-2 text-sm">{t('usage_history.no_adjustments')}</p>
      : <ul className="divide-y divide-pc-border">{balance.adjustments.map(entry =>
        <li key={entry.id} className="py-3 text-xs">
          <div className="flex flex-wrap items-baseline justify-between gap-2">
            <span className="break-all font-medium">{entry.whole_ledger ? t('usage_history.whole_ledger') : entry.account}</span>
            <span className="tabular-nums">{historyDollars(entry.adjustment_at_entry_usd, locale, true)} · {t('usage_history.spend_adjustment')}</span>
          </div>
          <p className="mt-1 text-pc-text-secondary">{t('usage_history.through')} <RecordedTime at={entry.through} format={clock} /></p>
          <p className="text-pc-text-secondary">{t('usage_history.recorded')} <RecordedTime at={entry.recorded_at} format={clock} />
            {' · '}{t(entry.active ? 'usage_history.active' : 'usage_history.historical')}</p>
        </li>)}</ul>}
  </section>;
}

function HistoryDrawer({ conversationId, balance, onClose }: HistoryProps & { conversationId: string; onClose: () => void }) {
  const locale = getLocale();
  const panel = useRef<HTMLElement>(null);
  const scrollArea = useRef<HTMLDivElement>(null);
  const closeButton = useRef<HTMLButtonElement>(null);
  const title = useId();
  useFocusTrap(panel, { onClose, preventDefaultOnEscape: true });
  useEffect(() => { closeButton.current?.focus(); }, []);

  const [list, setList] = useState(initialList);
  const [query, setQuery] = useState<{ cursor: string | null }>({ cursor: null });
  useEffect(() => {
    const controller = new AbortController();
    getRequestHistory(conversationId, query.cursor, controller.signal).then(page => {
      if (controller.signal.aborted) return;
      if (!page) {
        setList({ ...initialList, loading: false, error: 'unavailable' });
        return;
      }
      setList(prev => {
        const rows = query.cursor === null ? [] : prev.rows;
        const seen = new Set(rows.map(row => row.id));
        const added = page.requests.filter(row => {
          if (seen.has(row.id)) return false;
          seen.add(row.id);
          return true;
        });
        return { rows: [...rows, ...added], next: page.next_cursor ?? null, loading: false, error: null };
      });
    }).catch((error: unknown) => {
      if (controller.signal.aborted) return;
      const status = error instanceof HttpError || error instanceof ApiError ? error.status : null;
      if (error instanceof UnauthorizedError || error instanceof OperatorRequiredError || status === 401 || status === 403 || status === 404) {
        setList({ ...initialList, loading: false, error: 'unavailable' });
      } else if (query.cursor !== null && (status === 400 || status === 409)) {
        setList({ ...initialList, loading: false, error: 'changed' });
      } else {
        setList(prev => ({ ...prev, loading: false, error: 'failed' }));
      }
    });
    return () => controller.abort();
  }, [conversationId, query]);

  function load(cursor: string | null) {
    // Both Retry and Load older can disappear when their request starts.
    scrollArea.current?.focus({ preventScroll: true });
    setList(prev => ({ ...prev, loading: true, error: null }));
    setQuery({ cursor });
  }

  const clock = new Intl.DateTimeFormat(locale, { dateStyle: 'medium', timeStyle: 'long' });
  const amounts = list.rows.flatMap(row => row.cost_usd == null ? [] : [row.cost_usd]);
  const actionClass = 'text-xs font-medium text-pc-accent hover:underline';
  return createPortal(
    <div className="fixed inset-0 z-[200] flex justify-end bg-pc-base/70" onMouseDown={e => { if (e.target === e.currentTarget) onClose(); }}>
      <aside ref={panel} role="dialog" aria-modal="true" aria-labelledby={title}
        className="flex h-full w-full max-w-2xl flex-col border-l border-pc-border bg-pc-base text-pc-text shadow-xl">
        <header className="flex items-center justify-between gap-4 border-b border-pc-border px-5 py-4">
          <h2 id={title} className="text-lg font-semibold">{t('usage_history.title')}</h2>
          <button type="button" ref={closeButton} onClick={onClose} aria-label={t('common.close')}
            className="rounded p-2 text-pc-text-secondary hover:bg-pc-elevated"><X size={18} aria-hidden="true" /></button>
        </header>
        <div ref={scrollArea} role="region" aria-labelledby={title} tabIndex={0}
          className="min-h-0 flex-1 overflow-y-auto px-5 py-4 focus-visible:outline focus-visible:outline-pc-accent focus-visible:-outline-offset-2">
          <h3 className="text-sm font-semibold">{t('usage_history.requests')}</h3>
          <p className="mt-1 text-xs text-pc-text-secondary">{t('usage_history.scope')}</p>
          {list.rows.length > 0 && <>
            <p className="my-3 text-sm">{t('usage_history.shown')} <strong className="tabular-nums">
              {amounts.length === 0 ? '—' : historyDollars(amounts.reduce((sum, usd) => sum + usd, 0), locale)}
            </strong></p>
            {groupRequestTurns(list.rows).map(({ key, rows }) => {
              const first = rows[0]!;
              const firstCall = rows.find(row => row.call_id != null)?.call_id;
              return <section key={key} className="mt-4">
                <h4 className="rounded bg-pc-elevated px-2 py-1 text-xs font-semibold">
                  {first.turn_id == null ? t('usage_history.turn_unknown') : <>{t('usage_history.turn')} · <RecordedTime at={first.recorded_at} format={clock} /></>}
                </h4>
                <ol className="divide-y divide-pc-border">{rows.map(row => <RequestRow key={row.id} row={row} locale={locale} clock={clock}
                  followUp={firstCall != null && row.call_id != null && row.call_id !== firstCall} />)}</ol>
              </section>;
            })}
          </>}
          {list.loading && <p className="mt-3 text-sm" role="status">{t('common.loading')}</p>}
          {list.error && <div className="mt-3 flex flex-wrap items-baseline gap-2 text-sm" role="status">
            {t(pageErrorKeys[list.error])}
            <button type="button" className={actionClass} onClick={() => load(list.next)}>{t('common.retry')}</button>
          </div>}
          {!list.loading && !list.error && (list.rows.length === 0
            ? <p className="mt-3 text-sm">{t('usage_history.empty')}</p>
            : list.next !== null && <button type="button" className={actionClass} onClick={() => load(list.next)}>{t('usage_history.older')}</button>)}
          {balance && (list.rows.length > 0 || (!list.loading && !list.error)) &&
            <Adjustments balance={balance} clock={clock} locale={locale} />}
        </div>
      </aside>
    </div>, document.body,
  );
}
