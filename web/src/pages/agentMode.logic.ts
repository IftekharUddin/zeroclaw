export function readPreference(key: string | null) {
  try { return !!key && localStorage.getItem(key) === 'on'; }
  catch { return false; }
}

export function writePreference(key: string | null, enabled: boolean) {
  if (!key) return;
  try {
    if (enabled) localStorage.setItem(key, 'on');
    else localStorage.removeItem(key);
  } catch { /* Storage can be disabled. Keep this session usable. */ }
}

export function restorePanels(scope: string | null): string[] {
  if (!scope) return [];
  try {
    const stored: unknown = JSON.parse(localStorage.getItem('zeroclaw.panels.' + scope) ?? '[]');
    return Array.isArray(stored) ? [...new Set(stored.filter((v): v is string => typeof v === 'string'))].slice(0,4) : [];
  } catch { return []; }
}
