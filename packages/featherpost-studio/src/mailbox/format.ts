import { m } from '@featherpost/i18n/messages';

import { uiLocale } from '../i18n';
export { uiLocale } from '../i18n';

/** JavaScript `Date` 可精确表示的正向 Unix 秒上限（`8.64e15` 毫秒）。 */
export const MAX_SAFE_UNIX_SECS = 8_640_000_000_000;

const FORTY_EIGHT_HOURS_MS = 48 * 60 * 60 * 1000;

const sameDay = (a: Date, b: Date) =>
  a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();

interface Formatters {
  tz: string;
  locale: string;
  time: Intl.DateTimeFormat;
  monthDay: Intl.DateTimeFormat;
  date: Intl.DateTimeFormat;
  full: Intl.DateTimeFormat;
}

/** 节流时区复检间隔（5 秒）：单次渲染 1,000 行只检 1 次，跨时区出行在窗口聚焦/可见或间隔到达后自动刷新。 */
export const TZ_RECHECK_INTERVAL_MS = 5_000;

let cachedFormatters: Formatters | null = null;
let cachedTz: string | null = null;
let tzDirty = true;
let lastTzCheckMs = -Infinity;
let lastEnvTz: string | undefined = readEnvTz();
let tzListenersAttached = false;

let cachedPluralRules: { locale: string; rules: Intl.PluralRules } | null = null;

function readEnvTz(): string | undefined {
  const proc = (globalThis as { process?: { env?: Record<string, string | undefined> } }).process;
  return proc?.env?.TZ;
}

/** 标记系统时区可能已变更（由 `visibilitychange` / `focus` 事件与测试调用）。 */
export function invalidateTimezoneCache(): void {
  tzDirty = true;
}

function ensureTimezoneListeners(): void {
  if (tzListenersAttached) return;
  tzListenersAttached = true;
  if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
    window.addEventListener('focus', invalidateTimezoneCache);
  }
  if (typeof document !== 'undefined' && typeof document.addEventListener === 'function') {
    document.addEventListener('visibilitychange', () => {
      if (!document.hidden) invalidateTimezoneCache();
    });
  }
}

function currentTimeZone(): string {
  ensureTimezoneListeners();
  const envTz = readEnvTz();
  const nowMs = Date.now();
  const envChanged = envTz !== lastEnvTz;
  if (
    cachedTz === null ||
    tzDirty ||
    envChanged ||
    nowMs - lastTzCheckMs >= TZ_RECHECK_INTERVAL_MS
  ) {
    cachedTz = Intl.DateTimeFormat().resolvedOptions().timeZone ?? '';
    lastEnvTz = envTz;
    lastTzCheckMs = nowMs;
    tzDirty = false;
  }
  return cachedTz;
}

/**
 * 按当前系统时区与界面语言惰性缓存 `Intl.DateTimeFormat`。
 * 绝不向选项传入固定 `timeZone`，以始终采用操作系统本地时区；通过 `focus` / `visibilitychange`
 * 与节流复检感知跨时区出行变化，避免 1,000 行列表渲染重复调用 1,000 次 `resolvedOptions()`。
 */
function formatters(): Formatters {
  const tz = currentTimeZone();
  const locale = uiLocale();
  if (!cachedFormatters || cachedFormatters.tz !== tz || cachedFormatters.locale !== locale) {
    cachedFormatters = {
      tz,
      locale,
      time: new Intl.DateTimeFormat(locale, { hour: '2-digit', minute: '2-digit' }),
      monthDay: new Intl.DateTimeFormat(locale, { month: 'numeric', day: 'numeric' }),
      date: new Intl.DateTimeFormat(locale, { year: 'numeric', month: 'numeric', day: 'numeric' }),
      full: new Intl.DateTimeFormat(locale, {
        year: 'numeric',
        month: 'long',
        day: 'numeric',
        weekday: 'short',
        hour: '2-digit',
        minute: '2-digit',
        timeZoneName: 'short',
      }),
    };
  }
  return cachedFormatters;
}

/** 按当前界面语言缓存 `Intl.PluralRules`，避免列表与计数渲染重复构造。 */
export function pluralRules(locale = uiLocale()): Intl.PluralRules {
  if (!cachedPluralRules || cachedPluralRules.locale !== locale) {
    cachedPluralRules = { locale, rules: new Intl.PluralRules(locale) };
  }
  return cachedPluralRules.rules;
}

/**
 * 安全地将正数 Unix 秒转换为 `Date`。
 * `<= 0`（如服务端搜索缺失日期时的兜底 `0`）、非有限值或超出 `Date` 上限时一律返回 `null`，
 * 避免西半球出现 `1969/12/31` 或 `Intl` / `toISOString()` 抛出 `RangeError`。
 */
export function toDate(seconds: number | null | undefined): Date | null {
  if (
    typeof seconds !== 'number' ||
    !Number.isFinite(seconds) ||
    seconds <= 0 ||
    seconds > MAX_SAFE_UNIX_SECS
  ) {
    return null;
  }
  const date = new Date(seconds * 1000);
  return Number.isNaN(date.getTime()) ? null : date;
}

/** 列表用：今天只给时刻，昨天给「昨天 HH:MM」，今年给月日，更早给年月日；无效时间返回 `"—"`。 */
export function shortDate(seconds: number | null | undefined, now = new Date()): string {
  const date = toDate(seconds);
  if (!date) return '—';
  const f = formatters();
  if (sameDay(date, now)) return f.time.format(date);
  const yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1);
  if (sameDay(date, yesterday)) return m.mailbox_date_yesterday({ time: f.time.format(date) });
  if (date.getFullYear() === now.getFullYear()) return f.monthDay.format(date);
  return f.date.format(date);
}

export function fullDate(seconds: number | null | undefined): string {
  const date = toDate(seconds);
  return date ? formatters().full.format(date) : '—';
}

export function isoDateTime(seconds: number | null | undefined): string | undefined {
  return toDate(seconds)?.toISOString();
}

export function dateOnly(seconds: number | null | undefined): string {
  const date = toDate(seconds);
  return date ? formatters().date.format(date) : '—';
}

export function clockTime(seconds: number | null | undefined): string {
  const date = toDate(seconds);
  return date ? formatters().time.format(date) : '';
}

/** 本地日历 `YYYY-MM-DD`（用于 `<input type="date">` 与搜索筛选回显）；无效时返回 `""`。 */
export function localIsoDate(seconds: number | null | undefined): string {
  const date = toDate(seconds);
  if (!date) return '';
  const y = String(date.getFullYear()).padStart(4, '0');
  const mo = String(date.getMonth() + 1).padStart(2, '0');
  const d = String(date.getDate()).padStart(2, '0');
  return `${y}-${mo}-${d}`;
}

/**
 * 一次性身份到期文案：
 * - 无效或缺失返回 `""`；
 * - 当天/次日/前一日或剩余正时间 `< 48` 小时时附带具体时刻，避免到期当天只显示日期而与「已过期」并列引发歧义。
 */
export function expiryLabel(expiresAtSeconds: number | null | undefined, now = new Date()): string {
  const date = toDate(expiresAtSeconds);
  if (!date) return '';
  const f = formatters();
  const hm = f.time.format(date);
  if (sameDay(date, now)) return m.mailbox_expiry_today({ time: hm });
  const tomorrow = new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1);
  if (sameDay(date, tomorrow)) return m.mailbox_expiry_tomorrow({ time: hm });
  const yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1);
  if (sameDay(date, yesterday)) return m.mailbox_expiry_yesterday({ time: hm });
  const remainingMs = date.getTime() - now.getTime();
  if (remainingMs > 0 && remainingMs < FORTY_EIGHT_HOURS_MS) {
    return m.mailbox_expiry_date_time({ date: f.date.format(date), time: hm });
  }
  return m.mailbox_expiry_date({ date: f.date.format(date) });
}

/** `"显示名 <addr>"` → 显示名；只有地址时给地址 local part。 */
export function displayName(address: string): string {
  const match = /^\s*"?([^"<]*?)"?\s*<([^>]+)>\s*$/.exec(address);
  if (match) return match[1].trim() || match[2];
  return address.trim();
}

export function addressOnly(address: string): string {
  const match = /<([^>]+)>/.exec(address);
  return (match ? match[1] : address).trim();
}

export function initials(address: string): string {
  const name = displayName(address);
  if (!name) return '?';
  // i18n-lint-allow-cjk: 按名字的书写系统取首字母，是内容识别规则，不是界面文案。
  const cjk = /[㐀-鿿]/.test(name);
  return cjk ? name.slice(0, 1) : name.slice(0, 2).toUpperCase();
}

/**
 * 按当前界面语言的复数规则在两条消息间选一条（ADR-0048：复数在代码里用 `Intl.PluralRules`）。
 * 中文只有 `other`，两条消息可以同文；英文 `one` 用单数。
 */
export function plural(
  count: number,
  messages: { one: (inputs: { count: number }) => string; other: (inputs: { count: number }) => string },
): string {
  const category = pluralRules().select(count);
  return (category === 'one' ? messages.one : messages.other)({ count });
}

export function humanSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(0)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}
