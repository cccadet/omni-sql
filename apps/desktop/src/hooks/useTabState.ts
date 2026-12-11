import { useCallback, useRef, useState, type SetStateAction } from "react";

export type TabStateSetter<T> = (value: SetStateAction<T>, tabId?: string) => void;

/**
 * State kept separately for each editor tab. The value returned is the active
 * tab's; the setter targets the active tab unless a tab id is given, so async
 * work can write to the tab that started it after the user switches tabs.
 */
export function useTabState<T>(activeTabId: string, initial: T): [T, TabStateSetter<T>, (liveTabIds: ReadonlySet<string>) => void] {
  const [values, setValues] = useState<ReadonlyMap<string, T>>(() => new Map());
  const activeRef = useRef(activeTabId);
  activeRef.current = activeTabId;
  const initialRef = useRef(initial);

  const set = useCallback<TabStateSetter<T>>((value, tabId = activeRef.current) => {
    setValues((previous) => {
      const current = previous.has(tabId) ? previous.get(tabId) as T : initialRef.current;
      const next = typeof value === "function" ? (value as (current: T) => T)(current) : value;
      if (Object.is(next, current) && previous.has(tabId)) return previous;
      return new Map(previous).set(tabId, next);
    });
  }, []);

  /** Drops values of closed tabs. */
  const prune = useCallback((liveTabIds: ReadonlySet<string>) => {
    setValues((previous) => {
      if ([...previous.keys()].every((id) => liveTabIds.has(id))) return previous;
      return new Map([...previous].filter(([id]) => liveTabIds.has(id)));
    });
  }, []);

  return [values.has(activeTabId) ? values.get(activeTabId) as T : initial, set, prune];
}
