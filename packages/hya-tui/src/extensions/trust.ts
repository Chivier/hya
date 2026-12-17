import { loadPreferences, preferencesPath } from "../config/tuiConfig"
import { extensionManager } from "./manager"

export async function setExtensionTrust(id: string, trusted: boolean, save: (p: { extensionTrusted: Record<string, boolean> }) => void) { if (extensionManager.list().some((e) => e.id === id)) await extensionManager.setTrusted(id, trusted); save({ extensionTrusted: { ...(loadPreferences(preferencesPath(process.env)).preferences.extensionTrusted ?? {}), [id]: trusted } }) }
