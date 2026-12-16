import { readFileSync } from "node:fs"
import { sep } from "node:path"

type Env = Record<string, string | undefined>
const append = (root: string, rel: string) => root + (root.endsWith(sep) || (sep === "\\" && root.endsWith("/")) ? "" : sep) + rel.replaceAll("/", sep)
const dir = (h: string | undefined, x: string | undefined, home: string | undefined, b: string, fb: string) =>
  h ? append(h, b) : x ? append(x, "hya") : home ? append(home, `${fb}/hya`) : undefined
const profileNameRe = /^[A-Za-z0-9._-]+$/

export const hyaConfigDir = (e: Env = process.env) => dir(e.HYA_HOME, e.XDG_CONFIG_HOME, e.HOME, "config", ".config")
export const hyaDataDir = (e: Env = process.env) => dir(e.HYA_HOME, e.XDG_DATA_HOME, e.HOME, "data", ".local/share")
export const hyaStateDir = (e: Env = process.env) => dir(e.HYA_HOME, e.XDG_STATE_HOME, e.HOME, "state", ".local/state")
export const hyaCacheDir = (e: Env = process.env) => dir(e.HYA_HOME, e.XDG_CACHE_HOME, e.HOME, "cache", ".cache")
// Mirrors `active_config_path` in crates/hya-app/src/app/config.rs.
export const hyaActiveConfigPath = (e: Env = process.env) => {
  if (e.HYA_CONFIG) return e.HYA_CONFIG
  const cfg = hyaConfigDir(e)
  return cfg ? append(cfg, "config.toml") : undefined
}
// Mirrors `profile_path` validation in crates/hya-app/src/app/config.rs.
export function validateProfileName(name: string): string {
  if (!name || name.startsWith(".") || name.includes("..") || !profileNameRe.test(name)) {
    throw new Error(`invalid profile name ${JSON.stringify(name)}; use ASCII letters, digits, dots, underscores or hyphens`)
  }
  return name
}
// Mirrors `base_profile` in crates/hya-app/src/app/config.rs: reads top-level `profile` from config.toml, else "default".
function readBaseProfile(e: Env): string {
  const cfg = hyaActiveConfigPath(e)
  if (!cfg) return "default"
  let raw: string
  try { raw = readFileSync(cfg, "utf8") } catch (err) {
    if ((err as NodeJS.ErrnoException).code === "ENOENT") return "default"
    throw new Error(`read ${cfg}: ${err instanceof Error ? err.message : String(err)}`)
  }
  let parsed: unknown
  try { parsed = Bun.TOML.parse(raw) } catch (err) {
    throw new Error(`parse ${cfg}: ${err instanceof Error ? err.message : String(err)}`)
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) return "default"
  const profile = (parsed as Record<string, unknown>).profile
  if (profile === undefined) return "default"
  if (typeof profile !== "string") throw new Error(`profile must be a string in ${cfg}`)
  return profile
}
// Mirrors `state_profile` in crates/hya-app/src/app/config.rs, honoring HYA_STATE_PROFILE from the hya launcher first.
export function hyaStateProfile(e: Env = process.env): string {
  const p = e.HYA_STATE_PROFILE || e.HYA_PROFILE || readBaseProfile(e)
  return validateProfileName(p)
}
// Mirrors `profile_state_dir` in crates/hya-backend/src/lib.rs: `default` keeps its state in the state dir itself.
export const hyaProfileStateDir = (e: Env = process.env) => {
  const base = hyaStateDir(e) ?? ".local/state/hya", p = hyaStateProfile(e)
  return p !== "default" ? append(base, `profiles/${p}`) : base
}
