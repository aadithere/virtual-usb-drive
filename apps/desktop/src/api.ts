import { invoke } from "@tauri-apps/api/core";

export type ShareStatus = {
  running: boolean;
  port: number;
  root: string;
  folder: string;
  /** Names of the folders and files this PC shares. */
  items: string[];
  /** Full paths of the shared items. */
  paths: string[];
  url: string;
  code: string;
};

export type HostStatus = {
  url: string;
  connected: boolean;
  name: string;
  files: number;
  bytes: number;
  version: string;
};

export type Status = {
  engine: string;
  version: string;
  role: string;
  provider: string;
  provider_label: string;
  mounted: boolean;
  mount_point: string | null;
  drive_letter: string;
  drive_name: string;
  winfsp_installed: boolean;
  share: ShareStatus;
  host: HostStatus;
  offline_mode: boolean;
  total_bytes: number;
  used_bytes: number;
  free_bytes: number;
  files: number;
  folders: number;
  cached_bytes: number;
  cached_files: number;
  pending: number;
  conflicts: number;
  uploads_active: number;
  downloads_active: number;
  last_sync_ms: number;
  last_error: string | null;
  message: string | null;
  uptime_ms: number;
};

export type Config = {
  role: string;
  provider: string;
  share_root: string;
  /** Folders and files that this PC shares. Each one shows at the top of the drive. */
  share_paths: string[];
  share_port: number;
  pairing_code: string;
  host_url: string;
  host_code: string;
  drive_letter: string;
  drive_name: string;
  volume_size_bytes: number;
  cache_dir: string;
  cache_limit_bytes: number;
  offline_mode: boolean;
  sync_interval_secs: number;
  mount_on_start: boolean;
  control_port: number;
  log_level: string;
};

export type Entry = {
  id: string;
  name: string;
  is_dir: boolean;
  size: number;
  modified_ms: number;
  sync_state: string;
  cache_state: string;
  mime_guess: string | null;
  path: string;
};

export type PendingOp = {
  id: string;
  node_id: string;
  operation: string;
  retry_count: number;
  last_error: string | null;
  name: string;
  parent_id: string;
};

export type Cloud = { kind: string; label: string; name: string; path: string };

/** Call the engine control API through the desktop shell. */
export function call<T>(method: string, path: string, body?: unknown): Promise<T> {
  return invoke<T>("engine_request", { method, path, body: body ?? null });
}

export const api = {
  status: () => call<Status>("GET", "/status"),
  config: () => call<Config>("GET", "/settings"),
  saveConfig: (cfg: Config) => call<{ ok: boolean; warning?: string }>("POST", "/settings", cfg),
  browse: (path: string) =>
    call<{ path: string; entries: Entry[] }>("GET", `/browse?path=${encodeURIComponent(path)}`),
  recent: () => call<{ entries: Entry[] }>("GET", "/recent?limit=8"),
  ops: () => call<{ ops: PendingOp[] }>("GET", "/ops"),
  logs: (lines = 200) => call<{ log: string }>("GET", `/logs?lines=${lines}`),
  clouds: () => call<{ clouds: Cloud[] }>("GET", "/clouds"),
  mount: (letter: string) =>
    call<{ mount_point: string }>("POST", "/mount", { letter }),
  unmount: () => call<{ ok: boolean }>("POST", "/unmount"),
  connect: (url: string, code: string) =>
    call<{ ok: boolean; host: unknown }>("POST", "/connect", { url, code }),
  disconnect: () => call<{ ok: boolean }>("POST", "/disconnect"),
  startShare: () => call<{ ok: boolean; url: string }>("POST", "/share", { action: "start" }),
  stopShare: () => call<{ ok: boolean }>("POST", "/share", { action: "stop" }),
  syncNow: () => call<{ ok: boolean }>("POST", "/sync-now"),
  openShare: () => call<{ ok: boolean }>("POST", "/open-share"),
  download: (path: string, dest: string) =>
    call<{ ok: boolean; bytes: number; dest: string }>("POST", "/download", { path, dest }),
  openCache: () => call<{ ok: boolean }>("POST", "/open-cache"),
};

export function formatBytes(bytes: number): string {
  if (!bytes) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
  const value = bytes / Math.pow(1024, i);
  return `${value >= 10 || i === 0 ? Math.round(value) : value.toFixed(1)} ${units[i]}`;
}

export function formatTime(ms: number): string {
  if (!ms) return "—";
  const date = new Date(ms);
  const now = Date.now();
  const diff = now - ms;
  if (diff >= 0 && diff < 60_000) return "just now";
  if (diff >= 0 && diff < 3_600_000) return `${Math.floor(diff / 60_000)} min ago`;
  if (diff >= 0 && diff < 86_400_000) return `${Math.floor(diff / 3_600_000)} h ago`;
  return date.toLocaleDateString(undefined, { day: "numeric", month: "short" });
}
