import { createContext, useContext } from "solid-js"
import type { AppStore } from "../state/store"
import type { Controller } from "./controller"
import type { UiHandles } from "./handles"

export type * from "./handles"

export interface AppContextValue { store: AppStore; controller: Controller; server: string; ui: UiHandles }
export const AppContext = createContext<AppContextValue>()
export function useApp(): AppContextValue { const v = useContext(AppContext); if (!v) throw new Error("useApp needs <AppContext.Provider>"); return v }
