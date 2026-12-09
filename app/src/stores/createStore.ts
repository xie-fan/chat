import { useRef, useSyncExternalStore } from "react";

export function shallowEqual<T>(a: T, b: T): boolean {
  if (Object.is(a, b)) return true;
  if (typeof a !== "object" || a === null || typeof b !== "object" || b === null) {
    return false;
  }
  if (Array.isArray(a) || Array.isArray(b)) {
    if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
      if (!Object.is(a[i], b[i])) return false;
    }
    return true;
  }
  const objA = a as Record<string, unknown>;
  const objB = b as Record<string, unknown>;
  const keysA = Object.keys(objA);
  const keysB = Object.keys(objB);
  if (keysA.length !== keysB.length) return false;
  for (let i = 0; i < keysA.length; i++) {
    const k = keysA[i];
    if (!Object.prototype.hasOwnProperty.call(objB, k) || !Object.is(objA[k], objB[k])) {
      return false;
    }
  }
  return true;
}

export type StorePatch<S> = Partial<S> | ((s: S) => Partial<S> | void);

export interface Store<S extends object> {
  getState: () => S;
  setState: (patch: StorePatch<S>) => void;
  reset: () => void;
  subscribe: (listener: () => void) => () => void;
  listenerCount: () => number;
  useStore: {
    (): S;
    <T>(selector: (s: S) => T, equalityFn?: (a: T, b: T) => boolean): T;
  };
}

export interface CreateStoreOptions<S extends object> {
  /** Optional transform applied to a patch before merging into state. */
  transformPatch?: (prev: S, patch: Partial<S>) => Partial<S>;
  /** Optional side-effect hook invoked after state changes and before notifying listeners. */
  onChange?: (prev: S, next: S, patch: Partial<S>) => void;
  /** Optional cleanup invoked during reset(). */
  onReset?: () => void;
}

export function createStore<S extends object>(
  initial: () => S,
  options?: CreateStoreOptions<S>,
): Store<S> {
  let state: S = initial();
  const listeners = new Set<() => void>();

  const getState = () => state;

  const subscribe = (listener: () => void) => {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  };

  const listenerCount = () => listeners.size;

  const setState = (patch: StorePatch<S>) => {
    const raw = typeof patch === "function" ? patch(state) : patch;
    if (!raw || typeof raw !== "object") return;
    const p = options?.transformPatch ? options.transformPatch(state, raw) : raw;
    const keys = Object.keys(p) as Array<keyof S>;
    if (keys.length === 0) return;

    let changed = false;
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      if (!Object.is(state[k], p[k])) {
        changed = true;
        break;
      }
    }
    if (!changed) return;

    const prev = state;
    state = { ...state, ...p };
    options?.onChange?.(prev, state, p);
    listeners.forEach((l) => l());
  };

  const reset = () => {
    options?.onReset?.();
    const next = initial();
    state = next;
    listeners.forEach((l) => l());
  };

  function useStore(): S;
  function useStore<T>(selector: (s: S) => T, equalityFn?: (a: T, b: T) => boolean): T;
  function useStore<T>(
    selector?: (s: S) => T,
    equalityFn: (a: T, b: T) => boolean = Object.is,
  ): S | T {
    const sel = selector ?? ((s: S) => s as unknown as T);
    const cacheRef = useRef<{ has: boolean; value: T }>({
      has: false,
      value: undefined as T,
    });
    const getSnapshot = () => {
      const next = sel(state);
      if (cacheRef.current.has && equalityFn(cacheRef.current.value, next)) {
        return cacheRef.current.value;
      }
      cacheRef.current = { has: true, value: next };
      return next;
    };
    return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
  }

  return {
    getState,
    setState,
    reset,
    subscribe,
    listenerCount,
    useStore,
  };
}
