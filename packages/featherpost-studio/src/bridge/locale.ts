import { applyEffectiveLocales } from '@featherpost/i18n';

import type { LocaleBridge, UiLocale } from './types';

declare global {
  interface Window {
    __FEATHERPOST_INITIAL_LOCALE__?: UiLocale;
  }
}

export interface LocaleFollower {
  /** 第一次拿到 daemon 的偏好列表（启动注入、启动值或推送）并已切换语言时完成；拿不到就一直挂着。 */
  ready: Promise<void>;
  /** 取消订阅。 */
  stop(): void;
}

interface InjectedInitialLocale {
  present: boolean;
  effective: string[] | null;
}

function readInjectedInitialLocale(): InjectedInitialLocale {
  const globalWindow = (globalThis as { window?: Window }).window;
  if (!globalWindow || !('__FEATHERPOST_INITIAL_LOCALE__' in globalWindow)) {
    return { present: false, effective: null };
  }
  const injected = globalWindow.__FEATHERPOST_INITIAL_LOCALE__;
  if (injected && Array.isArray(injected.effective)) {
    return { present: true, effective: injected.effective };
  }
  return { present: true, effective: null };
}

function readSystemFallbackLocales(): string[] {
  const nav = (
    globalThis as {
      navigator?: { languages?: readonly string[]; language?: string };
    }
  ).navigator;
  if (!nav) return [];
  if (Array.isArray(nav.languages)) {
    const tags = nav.languages.filter(
      (tag): tag is string => typeof tag === 'string' && tag.trim().length > 0,
    );
    if (tags.length > 0) return tags;
  }
  if (typeof nav.language === 'string' && nav.language.trim().length > 0) {
    return [nav.language];
  }
  return [];
}

/**
 * 界面语言跟随 daemon 的语言偏好（ADR-0048 决策 8）：
 * 1. 若 Tauri `initialization_script` 已同步注入 `window.__FEATHERPOST_INITIAL_LOCALE__`
 *    且带有效列表，首帧同步套用并立即 resolve `ready`（消除 300ms 白屏等待）；
 * 2. 非 macOS 壳在后台尚未上线时可能注入 `{ effective: null }`：先做一次本地 `locale.current()`
 *    核对，若仍为 `null`，以系统语言（`navigator.languages` / `navigator.language`）安全回落并
 *    立即放行首帧，同时保持订阅 `maild://locale`，后台上线后 `locale_preference.toml` 立即覆盖；
 * 3. 始终异步订阅 `maild://locale` 并向壳核对一次 `locale.current()`，确保偏好变更实时生效。
 */
export function followDaemonLocale(locale: LocaleBridge): LocaleFollower {
  let pushed = false;
  let stopped = false;
  let unsubscribe: (() => void) | null = null;
  let markReady!: () => void;
  const ready = new Promise<void>((resolve) => {
    markReady = resolve;
  });
  const apply = (effective: string[] | null) => {
    applyEffectiveLocales(effective ?? []);
    if (effective !== null) markReady();
  };
  const injected = readInjectedInitialLocale();
  if (injected.effective !== null) {
    apply(injected.effective);
  }
  void (async () => {
    const stop = await locale.subscribe((next) => {
      pushed = true;
      apply(next.effective);
    });
    if (stopped) return stop();
    unsubscribe = stop;
    try {
      const current = await locale.current();
      if (!pushed) {
        if (current.effective !== null) {
          apply(current.effective);
        } else if (injected.present && injected.effective === null) {
          applyEffectiveLocales(readSystemFallbackLocales());
          markReady();
        } else if (injected.effective === null) {
          apply(current.effective);
        }
      }
    } catch {
      // 拿不到启动值时：若壳已显式注入空初始态（非 macOS 冷启离线），回落系统语言立即放行首帧，
      // 仍保留推送订阅等 daemon 上线后即时覆盖。
      if (!pushed && injected.present && injected.effective === null) {
        applyEffectiveLocales(readSystemFallbackLocales());
        markReady();
      }
    }
  })().catch(() => {});
  return {
    ready,
    stop() {
      stopped = true;
      unsubscribe?.();
      unsubscribe = null;
    },
  };
}

/** 首帧前最多等这么久：本地 IPC 读缓存只要几毫秒；后台还没连上时不让窗口一直空白。 */
export const STARTUP_LOCALE_TIMEOUT_MS = 300;

/** 等启动语言就绪或超时，二者先到为准；用于在首帧前切好语言，避免英文用户先看到一帧中文。 */
export function startupLocale(follower: LocaleFollower | null, timeoutMs = STARTUP_LOCALE_TIMEOUT_MS): Promise<void> {
  if (!follower) return Promise.resolve();
  return Promise.race([follower.ready, new Promise<void>((resolve) => setTimeout(resolve, timeoutMs))]);
}
