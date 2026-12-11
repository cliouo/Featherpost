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

function readInjectedInitialLocale(): string[] | null {
  const globalWindow = (globalThis as { window?: Window }).window;
  const injected = globalWindow?.__FEATHERPOST_INITIAL_LOCALE__;
  if (injected && Array.isArray(injected.effective)) {
    return injected.effective;
  }
  return null;
}

/**
 * 界面语言跟随 daemon 的语言偏好（ADR-0048 决策 8）：
 * 1. 若 Tauri `initialization_script` 已同步注入 `window.__FEATHERPOST_INITIAL_LOCALE__`，
 *    首帧同步套用并立即 resolve `ready`（消除 300ms 白屏等待）；
 * 2. 仍异步订阅 `maild://locale` 并向壳核对一次 `locale.current()`，确保偏好变更实时生效。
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
  if (injected !== null) {
    apply(injected);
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
      if (!pushed && (current.effective !== null || injected === null)) {
        apply(current.effective);
      }
    } catch {
      // 拿不到启动值就停在基础语言或同步注入值，等推送。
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
