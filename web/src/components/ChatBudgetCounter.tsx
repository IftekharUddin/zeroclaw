import { useState, type ReactNode } from 'react';
import { useChatBudget, refreshChatBudget, type ChatBudgetBalance } from '@/contexts/ChatBudgetContext';
import { getLocale, t } from '@/lib/i18n';

function money(value: number): string {
  const formatter = new Intl.NumberFormat(getLocale(), {
    style: 'currency', currency: 'USD', minimumFractionDigits: Number.isInteger(value) ? 0 : 2,
  });
  if (value > 0 && value < 0.01) return `<${formatter.format(0.01)}`;
  return formatter.format(value);
}

function utcTime(timestamp: string): string {
  return new Intl.DateTimeFormat(getLocale(), {
    month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit',
    hourCycle: 'h23', timeZone: 'UTC', timeZoneName: 'short',
  }).format(new Date(timestamp));
}

export function chatBudgetHeadline(balance: ChatBudgetBalance): string {
  if (balance.limit_usd == null) return t('budget.no_limit');
  if (!balance.pricing_complete || !balance.coverage_complete || balance.unresolved_requests > 0
    || balance.remaining_usd == null || !Number.isFinite(balance.remaining_usd)) {
    return t('budget.uncertain');
  }
  const overLimit = balance.remaining_usd < 0;
  let key = overLimit ? 'budget.over' : 'budget.remaining';
  if (balance.estimated_requests > 0) key = overLimit ? 'budget.about_over' : 'budget.about_remaining';
  return t(key)
    .replace('{amount}', money(Math.abs(balance.remaining_usd)))
    .replace('{limit}', money(balance.limit_usd));
}

function Detail({ label, children }: { label: string; children: ReactNode }) {
  return <div className="flex flex-wrap items-baseline justify-between gap-x-4">
    <dt className="text-pc-text-secondary">{label}</dt>
    <dd className="font-mono tabular-nums">{children}</dd>
  </div>;
}

export function ChatBudgetCounter({ children }: { children?: (balance: ChatBudgetBalance) => ReactNode }) {
  const budget = useChatBudget();
  const [expanded, setExpanded] = useState(false);
  if (!budget?.balance) return null;
  const balance = budget.balance;
  if (typeof balance === 'string') {
    const stateKey = balance === 'loading' ? 'budget.loading'
      : balance === 'tracking-off' ? 'budget.tracking_off' : 'budget.unavailable';
    return <div className="text-xs text-pc-text-secondary" role="status">
      {t(stateKey)}
      {balance === 'unavailable' && <button type="button" className="ms-2 underline"
        onClick={refreshChatBudget}>{t('common.retry')}</button>}
    </div>;
  }

  const cutoff = balance.latest_cutoff;
  const singleCheckpoint = balance.active_checkpoints === 1 && cutoff != null;
  // With several accounts, a request outside the corrected scope might even
  // predate its cutoff. Only a whole-ledger checkpoint supports "since then".
  const wholeLedger = singleCheckpoint && balance.adjustments.some(a => a.active && a.whole_ledger);
  const confirmedAtCutoff = singleCheckpoint && balance.reported_request_usd === 0;
  const confirmedLabel = confirmedAtCutoff
    ? t('budget.confirmed_through').replace('{time}', utcTime(cutoff)) : t('budget.confirmed');
  const estimatedLabel = wholeLedger
    ? t('budget.estimated_since').replace('{time}', utcTime(cutoff))
    : t(balance.reconciled ? 'budget.estimated_uncovered' : 'budget.estimated_period');

  return (
    <details className="min-w-0 rounded-md border border-pc-border px-2 py-1 text-xs text-pc-text"
      open={expanded} onToggle={event => setExpanded(event.currentTarget.open)}>
      <summary className="cursor-pointer rounded-sm py-1 focus-visible:outline focus-visible:outline-2 focus-visible:outline-pc-accent">
        <span className="text-pc-text-secondary">{t(balance.period === 'day' ? 'budget.shared_day' : 'budget.shared_month')}</span>
        {' · '}<strong className="font-medium tabular-nums">{chatBudgetHeadline(balance)}</strong>
      </summary>
      {expanded && <div className="border-t border-pc-border py-2">
        <p className="mb-2 text-pc-text-secondary">{t('budget.shared_explanation')}</p>
        <dl className="grid gap-1">
          <Detail label={confirmedLabel}>{money(balance.confirmed_spend_usd)}</Detail>
          <Detail label={estimatedLabel}>{money(balance.estimated_spend_usd)}</Detail>
          <Detail label={t('budget.unknown_requests')}>{balance.unresolved_requests.toLocaleString(getLocale())}</Detail>
          {cutoff && !confirmedAtCutoff && <Detail label={t('budget.latest_cutoff')}>{utcTime(cutoff)}</Detail>}
          <Detail label={t('budget.resets')}>{utcTime(balance.period_end)}</Detail>
        </dl>
        {!balance.reconciled && <p className="mt-2 text-pc-text-secondary">{t('budget.no_correction')}</p>}
        {!balance.coverage_complete && <p className="mt-2 text-pc-text-secondary">{t('budget.incomplete')}</p>}
        {children?.(balance)}
      </div>}
    </details>
  );
}
