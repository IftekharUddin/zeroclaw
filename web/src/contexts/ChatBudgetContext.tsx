import { createContext, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { useMatch } from 'react-router-dom';
import { useAuth } from '@/hooks/useAuth';
import { usePolling } from '@/hooks/usePolling';
import { apiFetch } from '@/lib/api';
import type { components } from '@/lib/api-generated';

export type ChatBudgetBalance = components['schemas']['BudgetBalance'];
export type BudgetPreference = 'off' | 'day' | 'month';
type BalanceView = 'loading' | 'tracking-off' | 'unavailable' | ChatBudgetBalance;

const preferenceKey = 'zeroclaw_chat_budget_period';
const refreshEvent = 'zeroclaw-chat-budget-refresh';

function loadPreference(): BudgetPreference {
  try {
    const value = localStorage.getItem(preferenceKey);
    if (value === 'day' || value === 'month') return value;
  } catch { /* Storage can be unavailable in a private window. */ }
  return 'off';
}

/** A completed chat turn or a successful correction invalidates the shared read. */
export function refreshChatBudget() {
  window.dispatchEvent(new Event(refreshEvent));
}

interface ChatBudgetState {
  canReadHistory: boolean;
  canRead: boolean;
  preference: BudgetPreference;
  select: (period: BudgetPreference) => void;
  balance: BalanceView | null;
}

const ChatBudgetContext = createContext<ChatBudgetState | null>(null);
export const useChatBudget = () => useContext(ChatBudgetContext);

export function ChatBudgetProvider({ children }: { children: ReactNode }) {
  const { session, token, reauthRequired } = useAuth();
  const inChat = useMatch('/agent/:alias') !== null;
  const hasUsageCredential = !reauthRequired && Boolean(session || token);
  const canReadHistory = hasUsageCredential && (session?.features.chat ?? true);
  const canRead = hasUsageCredential && (session?.features.operator_pages ?? true);
  const [preference, setPreference] = useState(loadPreference);
  const enabled = inChat && canRead && preference !== 'off';

  useEffect(() => {
    const onStorage = (event: StorageEvent) => {
      if (event.key === preferenceKey || event.key === null) setPreference(loadPreference());
    };
    window.addEventListener('storage', onStorage);
    return () => window.removeEventListener('storage', onStorage);
  }, []);

  function select(period: BudgetPreference) {
    setPreference(period);
    try {
      localStorage.setItem(preferenceKey, period);
    } catch { /* The selection still applies to this window. */ }
  }

  // Fence late reads across sign-in, period and visibility changes. Only the
  // generation, never a credential or a persisted copy of the balance, is kept.
  const generation = useMemo(() => ({}), [session, token, preference, enabled]);
  const [result, setResult] = useState<{ generation: object; value: BalanceView } | null>(null);
  const poll = useRef<(() => void) | null>(null);

  useEffect(() => {
    if (!enabled) {
      setResult(null);
      return;
    }
    const controller = new AbortController();
    let reading = false;
    let changedDuringRead = false;

    async function read(afterChange: boolean) {
      if (document.hidden || controller.signal.aborted) return;
      if (reading) {
        changedDuringRead ||= afterChange;
        return;
      }
      reading = true;
      try {
        const snapshot = await apiFetch<ChatBudgetBalance | undefined>(
          `/api/cost/balance?period=${preference}`,
          { signal: controller.signal, cache: 'no-store' },
        );
        if (!controller.signal.aborted && !changedDuringRead) {
          const value = snapshot === undefined ? 'tracking-off'
            : snapshot?.scope === 'shared' && snapshot.currency === 'USD' && snapshot.period === preference
              ? snapshot : 'unavailable';
          setResult({ generation, value });
        }
      } catch {
        // A refusal or failed read clears every figure and any expanded action.
        if (!controller.signal.aborted) setResult({ generation, value: 'unavailable' });
      } finally {
        reading = false;
        if (changedDuringRead) {
          changedDuringRead = false;
          void read(false);
        }
      }
    }

    const refresh = () => { void read(true); };
    poll.current = () => { void read(false); };
    window.addEventListener(refreshEvent, refresh);
    return () => {
      controller.abort();
      poll.current = null;
      window.removeEventListener(refreshEvent, refresh);
    };
  }, [enabled, preference, generation]);

  // One visible-page poll serves every pane, including both sides of a split.
  usePolling(() => poll.current?.(), 5_000, [generation], enabled);
  const balance = enabled ? (result?.generation === generation ? result.value : 'loading') : null;
  return (
    <ChatBudgetContext.Provider value={{ canReadHistory, canRead, preference, select, balance }}>
      {children}
    </ChatBudgetContext.Provider>
  );
}
