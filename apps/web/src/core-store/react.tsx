import { createContext, useContext, useSyncExternalStore, type ReactNode } from "react";
import type { DaemonConnection } from "../daemon-client";
import type { CoreState, CoreStore } from "./coreStore";

interface CoreContextValue {
  store: CoreStore;
  connection: DaemonConnection;
}

const CoreContext = createContext<CoreContextValue | null>(null);

export function CoreProvider({ value, children }: { value: CoreContextValue; children: ReactNode }) {
  return <CoreContext.Provider value={value}>{children}</CoreContext.Provider>;
}

export function useCore(): CoreContextValue {
  const value = useContext(CoreContext);
  if (!value) throw new Error("CoreProvider is missing");
  return value;
}

/** ストアの一部を購読する。`selector` は同じ状態に対して同一参照を返すこと。 */
export function useCoreState<T>(selector: (state: CoreState) => T): T {
  const { store } = useCore();
  return useSyncExternalStore(store.subscribe, () => selector(store.getState()));
}
