import { existsSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { CLAUDE_OAUTH_TYPE } from "./oauth";

export type TransportMode = "auto" | "sdk" | "messages";
export type ResolvedTransport = "sdk" | "messages";

export interface BundleConfig {
  transport: TransportMode;
  claude_executable?: string;
}

const DEFAULT_ANTHROPIC_HOSTS = new Set(["api.anthropic.com"]);
const SDK_ALIASES = new Set(["claude-sdk", "anthropic-sdk"]);
export const CLAUDE_OAUTH_ENDPOINT_ERROR = "Claude OAuth credentials require the default Anthropic base_url";

/**
 * Resolve the host's default user bundle config path for `hya/provider-anthropic`:
 * `$XDG_CONFIG_HOME/hya/bundles/hya/provider-anthropic.toml`, or
 * `~/.config/hya/bundles/hya/provider-anthropic.toml`.
 */
export function defaultBundleConfigPath(
  env: Record<string, string | undefined> = process.env,
): string {
  const configHome = env.XDG_CONFIG_HOME?.trim() || join(env.HOME?.trim() || homedir(), ".config");
  return join(configHome, "hya", "bundles", "hya", "provider-anthropic.toml");
}

/**
 * Resolve the config file path for `hya/provider-anthropic`.
 * Checks `HYA_BUNDLE_CONFIG_FILE`, then `HYA_BUNDLE_CONFIG_PATH`, then
 * {@link defaultBundleConfigPath}.
 */
export function bundleConfigPath(env: Record<string, string | undefined> = process.env): string {
  const hostFile = env.HYA_BUNDLE_CONFIG_FILE?.trim();
  if (hostFile) return hostFile;
  const legacyPath = env.HYA_BUNDLE_CONFIG_PATH?.trim();
  if (legacyPath) return legacyPath;
  return defaultBundleConfigPath(env);
}

/**
 * Parse a flat TOML bundle config file (handling comments and quoted strings).
 */
export function parseBundleConfigToml(raw: string): BundleConfig {
  const fields = Bun.TOML.parse(raw) as Record<string, unknown>;
  const transport = typeof fields.transport === "string"
    ? fields.transport.toLowerCase() : fields.transport;
  if (transport !== undefined && transport !== "auto" && transport !== "sdk" && transport !== "messages") {
    throw new Error("Invalid transport");
  }
  const executable = fields.claude_executable;
  if (executable !== undefined && (typeof executable !== "string" || !executable.trim())) {
    throw new Error("Invalid claude_executable");
  }
  const trimmedExecutable = typeof executable === "string" ? executable.trim() : undefined;
  return trimmedExecutable !== undefined
    ? { transport: transport ?? "auto", claude_executable: trimmedExecutable }
    : { transport: transport ?? "auto" };
}

export function loadBundleConfig(env: Record<string, string | undefined> = process.env): BundleConfig {
  const hostFile = env.HYA_BUNDLE_CONFIG_FILE?.trim() || undefined;
  const legacyPath = env.HYA_BUNDLE_CONFIG_PATH?.trim() || undefined;
  const defaultPath = defaultBundleConfigPath(env);
  const path = hostFile ?? legacyPath ?? defaultPath;
  let raw: string;
  try {
    raw = readFileSync(path, "utf8");
  } catch (err) {
    const code = (err as NodeJS.ErrnoException).code;
    // Hya host unconditionally exports HYA_BUNDLE_CONFIG_FILE pointing at the default user
    // bundle config path even before the user creates that file. Only ENOENT at that default
    // path (with no explicit HYA_BUNDLE_CONFIG_PATH override) falls back to defaults.
    // Missing custom HYA_BUNDLE_CONFIG_FILE paths, missing HYA_BUNDLE_CONFIG_PATH files,
    // non-ENOENT read errors, and parse errors always throw so a missing custom SDK config
    // never silently falls back to Messages.
    const isDefaultPath = resolve(path) === resolve(defaultPath);
    if (code === "ENOENT" && isDefaultPath && legacyPath === undefined) {
      return { transport: "auto" };
    }
    const detail = err instanceof Error ? err.message : String(err);
    throw new Error(`Cannot read Anthropic bundle configuration at ${path}: ${detail}`);
  }
  try {
    return parseBundleConfigToml(raw);
  } catch (err) {
    const detail = err instanceof Error ? err.message : String(err);
    throw new Error(`Cannot parse Anthropic bundle configuration at ${path}: ${detail}`);
  }
}

export function isDefaultAnthropicUrl(baseUrl: string): boolean {
  const trimmed = baseUrl.trim();
  if (!trimmed) return true;
  try {
    const url = new URL(trimmed);
    if (url.protocol !== "https:") return false;
    if (!DEFAULT_ANTHROPIC_HOSTS.has(url.hostname.toLowerCase())) return false;
    if (url.port && url.port !== "443") return false;
    if (url.username || url.password || url.search || url.hash) return false;
    const normalizedPath = url.pathname.replace(/\/+$/, "");
    return normalizedPath === "" || normalizedPath === "/v1";
  } catch {
    return false;
  }
}

export interface CredentialLike {
  token?: string | null;
  oauth_type?: string | null;
}

/**
 * Determine whether a wire credential represents a Claude subscription OAuth token
 * (tagged with `oauth_type = "claude-plan"`, or an Anthropic OAuth access token `sk-ant-oat*`).
 */
export function isOAuthCredential(credential: CredentialLike | null | undefined): boolean {
  const type = credential?.oauth_type;
  if (type != null && type !== CLAUDE_OAUTH_TYPE) {
    throw new Error("Unsupported Anthropic credential oauth_type; expected claude-plan");
  }
  return type === CLAUDE_OAUTH_TYPE || Boolean(credential?.token?.startsWith("sk-ant-oat"));
}

export function hasAmbientClaudeOAuth(env: Record<string, string | undefined>): boolean {
  return Boolean(env.CLAUDE_CODE_OAUTH_TOKEN?.trim()) ||
    isOAuthCredential({ token: env.ANTHROPIC_API_KEY?.trim() }) ||
    isOAuthCredential({ token: env.ANTHROPIC_AUTH_TOKEN?.trim() });
}

export interface TransportSelectionInput {
  kind: string;
  baseUrl: string;
  hasCredential: boolean;
  isOAuth?: boolean;
  config?: BundleConfig;
}

/**
 * Select between `sdk` (`@anthropic-ai/claude-agent-sdk`) and `messages` (direct HTTP/SSE).
 *
 * Rules:
 * - Claude OAuth requires `sdk` and the default Anthropic URL.
 * - `sdk` when `kind` is `"claude-sdk"` or `"anthropic-sdk"`.
 * - `sdk` when bundle config explicitly sets `transport = "sdk"`.
 * - `messages` when bundle config explicitly sets `transport = "messages"`.
 * - Otherwise (`transport = "auto"`):
 *   - `sdk` when there is NO API key credential AND
 *     `baseUrl` is the default Anthropic URL (`https://api.anthropic.com` or
 *     `https://api.anthropic.com/v1` or empty).
 *   - `messages` when an API key is provided OR a custom non-default `base_url` is configured.
 */
export function selectTransport(input: TransportSelectionInput): ResolvedTransport {
  const mode = input.config?.transport ?? "auto";
  if (input.isOAuth) {
    if (mode === "messages") {
      throw new Error('Claude OAuth credentials require the SDK and cannot use transport = "messages"');
    }
    if (!isDefaultAnthropicUrl(input.baseUrl)) {
      throw new Error(CLAUDE_OAUTH_ENDPOINT_ERROR);
    }
    return "sdk";
  }

  const kind = input.kind.trim().toLowerCase();
  if (SDK_ALIASES.has(kind) || mode === "sdk") {
    if (!input.hasCredential && !isDefaultAnthropicUrl(input.baseUrl) && hasAmbientClaudeOAuth(process.env)) {
      throw new Error(CLAUDE_OAUTH_ENDPOINT_ERROR);
    }
    return "sdk";
  }
  if (mode === "messages") return "messages";
  if (!input.hasCredential && isDefaultAnthropicUrl(input.baseUrl)) {
    return "sdk";
  }
  return "messages";
}

export interface ExecutableResolverDeps {
  env?: Record<string, string | undefined>;
  which?: (name: string) => string | null;
  exists?: (path: string) => boolean;
}

/**
 * Resolve `pathToClaudeCodeExecutable` at runtime in precedence order:
 * 1. Bundle config `claude_executable`
 * 2. `CLAUDE_CODE_EXECUTABLE` env var
 * 3. `Bun.which("claude")`
 */
export function resolveClaudeExecutable(
  config: BundleConfig,
  deps?: ExecutableResolverDeps,
): string | undefined {
  const env = deps?.env ?? process.env;
  const which = deps?.which ?? ((name: string) => Bun.which(name));
  const exists = deps?.exists ?? existsSync;

  const fromConfig = config.claude_executable?.trim();
  if (fromConfig && exists(fromConfig)) {
    return fromConfig;
  }
  const fromEnv = env.CLAUDE_CODE_EXECUTABLE?.trim();
  if (fromEnv && exists(fromEnv)) {
    return fromEnv;
  }
  const found = which("claude");
  return found ?? undefined;
}
