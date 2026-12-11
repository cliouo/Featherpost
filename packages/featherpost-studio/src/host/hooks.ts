import { useCallback, useRef, useSyncExternalStore } from 'react';

import type { Store } from './store';

/** Shallow equality for multi-field selector objects returned by `useStore(store, selector, shallowEqual)`. */
export function shallowEqual<T>(a: T, b: T): boolean {
  if (Object.is(a, b)) return true;
  if (
    typeof a !== 'object' ||
    a === null ||
    typeof b !== 'object' ||
    b === null
  ) {
    return false;
  }
  const keysA = Object.keys(a as Record<string, unknown>);
  const keysB = Object.keys(b as Record<string, unknown>);
  if (keysA.length !== keysB.length) return false;
  for (let i = 0; i < keysA.length; i++) {
    const key = keysA[i]!;
    if (
      !Object.prototype.hasOwnProperty.call(b, key) ||
      !Object.is(
        (a as Record<string, unknown>)[key],
        (b as Record<string, unknown>)[key],
      )
    ) {
      return false;
    }
  }
  return true;
}

export function useStore<T>(store: Store<T>): T;
export function useStore<T, S>(
  store: Store<T>,
  selector: (state: T) => S,
  isEqual?: (a: S, b: S) => boolean,
): S;
export function useStore<T, S = T>(
  store: Store<T>,
  selector?: (state: T) => S,
  isEqual: (a: S, b: S) => boolean = Object.is,
): T | S {
  const selectorRef = useRef(selector);
  selectorRef.current = selector;
  const isEqualRef = useRef(isEqual);
  isEqualRef.current = isEqual;
  const cacheRef = useRef<{
    store: Store<T>;
    hasValue: boolean;
    state: T | undefined;
    selected: T | S | undefined;
  }>({
    store,
    hasValue: false,
    state: undefined,
    selected: undefined,
  });

  const getSelectedSnapshot = useCallback((): T | S => {
    const nextState = store.getSnapshot();
    const sel = selectorRef.current;
    if (!sel) return nextState;
    const cache = cacheRef.current;
    if (cache.store === store && cache.hasValue && Object.is(cache.state, nextState)) {
      return cache.selected as S;
    }
    const nextSelected = sel(nextState);
    if (
      cache.store === store &&
      cache.hasValue &&
      isEqualRef.current(cache.selected as S, nextSelected)
    ) {
      cache.state = nextState;
      return cache.selected as S;
    }
    cache.store = store;
    cache.hasValue = true;
    cache.state = nextState;
    cache.selected = nextSelected;
    return nextSelected;
  }, [store]);

  return useSyncExternalStore(store.subscribe, getSelectedSnapshot, getSelectedSnapshot);
}

export function useExternal<T>(subscribe: (listener: () => void) => () => void, getSnapshot: () => T): T {
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}
