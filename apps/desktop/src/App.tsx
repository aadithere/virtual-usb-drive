import { useCallback, useEffect, useState } from "react";
import { open, save } from "@tauri-apps/plugin-dialog";
import { invoke } from "@tauri-apps/api/core";
import {
  api,
  Config,
  Entry,
  PendingOp,
  Status,
  formatBytes,
  formatTime,
} from "./api";

type View = "drive" | "storage" | "activity" | "settings";
type Toast = { kind: "ok" | "error"; text: string } | null;

const LETTERS = Array.from({ length: 23 }, (_, i) => String.fromCharCode(68 + i)); // D..Z

export default function App() {
  const [status, setStatus] = useState<Status | null>(null);
  const [config, setConfig] = useState<Config | null>(null);
  const [view, setView] = useState<View>("drive");
  const [toast, setToast] = useState<Toast>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [browserPath, setBrowserPath] = useState("\\");
  const [entries, setEntries] = useState<Entry[]>([]);
  const [recent, setRecent] = useState<Entry[]>([]);
  const [ops, setOps] = useState<PendingOp[]>([]);
  const [log, setLog] = useState("");

  const refresh = useCallback(async () => {
    try {
      const [nextStatus, nextConfig] = await Promise.all([api.status(), api.config()]);
      setStatus(nextStatus);
      setConfig(nextConfig);
    } catch (err) {
      setToast({ kind: "error", text: String(err) });
    }
  }, []);

  useEffect(() => {
    void refresh();
    const id = setInterval(() => void refresh(), 2000);
    return () => clearInterval(id);
  }, [refresh]);

  useEffect(() => {
    if (view !== "drive") return;
    api
      .browse(browserPath)
      .then((reply) => setEntries(reply.entries))
      .catch(() => setEntries([]));
    api
      .recent()
      .then((reply) => setRecent(reply.entries))
      .catch(() => setRecent([]));
  }, [view, browserPath, status?.last_sync_ms]);

  useEffect(() => {
    if (view !== "activity") return;
    const load = () => {
      api
        .ops()
        .then((reply) => setOps(reply.ops))
        .catch(() => setOps([]));
      api
        .logs(200)
        .then((reply) => setLog(reply.log))
        .catch(() => setLog(""));
    };
    load();
    const id = setInterval(load, 3000);
    return () => clearInterval(id);
  }, [view, status?.last_sync_ms]);

  useEffect(() => {
    if (!toast) return;
    const id = setTimeout(() => setToast(null), 6000);
    return () => clearTimeout(id);
  }, [toast]);

  async function act(name: string, fn: () => Promise<unknown>, okText?: string) {
    setBusy(name);
    try {
      await fn();
      if (okText) setToast({ kind: "ok", text: okText });
      await refresh();
    } catch (err) {
      setToast({ kind: "error", text: String(err) });
    } finally {
      setBusy(null);
    }
  }

  if (!status || !config) {
    return (
      <div className="boot">
        <div className="boot-mark">V</div>
        <p>Starting the drive engine…</p>
      </div>
    );
  }

  const needsSetup =
    !config.host_url.trim() &&
    config.share_paths.length === 0 &&
    !config.share_root.trim();
  if (needsSetup) {
    return (
      <SetupWizard config={config} onDone={refresh} status={status} />
    );
  }

  const mounted = status.mounted;
  const disconnected = !status.host.connected;

  return (
    <div className="shell">
      <aside className="sidebar">
        <div className="brand">
          <div className="brand-mark">V</div>
          <div>
            <div className="brand-name">Virtual USB</div>
            <div className="brand-sub">drive over your network</div>
          </div>
        </div>
        <nav>
          {(
            [
              ["drive", "Drive", "drive"],
              ["storage", "Storage PC", "server"],
              ["activity", "Activity", "pulse"],
              ["settings", "Settings", "gear"],
            ] as [View, string, string][]
          ).map(([id, label, icon]) => (
            <button
              key={id}
              className={`nav ${view === id ? "active" : ""}`}
              onClick={() => setView(id)}
            >
              <Icon name={icon} />
              <span>{label}</span>
              {id === "activity" && status.pending > 0 && (
                <span className="nav-badge">{status.pending}</span>
              )}
            </button>
          ))}
        </nav>

        <div className="side-foot">
          <div className={`pill ${status.host.connected ? "ok" : "idle"}`}>
            <span className="dot" />
            {status.host.connected ? "Connected" : "Not connected"}
          </div>
          <div className="side-meta">
            {config.role === "host" ? "This PC shares a folder" : "This PC mounts the share"}
          </div>
          <div className="side-meta dim">engine v{status.version}</div>
        </div>
      </aside>

      <main className="main">
        {view === "drive" && (
          <DriveView
            status={status}
            mounted={!!mounted}
            busy={busy}
            entries={entries}
            recent={recent}
            browserPath={browserPath}
            setBrowserPath={setBrowserPath}
            onRefresh={refresh}
            onMount={(letter) => act("mount", () => api.mount(letter), "Drive mounted")}
            onUnmount={() => act("unmount", () => api.unmount(), "Drive ejected")}
            onDownload={async (entry) => {
              const dest = await save({
                title: "Save this file to this PC",
                defaultPath: entry.name,
              });
              if (typeof dest !== "string" || !dest) return;
              await act(
                "download",
                () => api.download(entry.path, dest),
                `Saved ${entry.name}`,
              );
            }}
          />
        )}
        {view === "storage" && (
          <StorageView
            status={status}
            config={config}
            busy={busy}
            act={act}
          />
        )}
        {view === "activity" && (
          <ActivityView status={status} ops={ops} log={log} act={act} busy={busy} />
        )}
        {view === "settings" && (
          <SettingsView config={config} act={act} busy={busy} refresh={refresh} />
        )}
      </main>

      {disconnected && !mounted && (
        <div className="offline-banner">
          The storage PC is not connected. Files cannot be read or written.
          <button className="ghost small" onClick={() => setView("storage")}>
            Fix connection
          </button>
        </div>
      )}

      {toast && <div className={`toast ${toast.kind}`}>{toast.text}</div>}
    </div>
  );
}

// ---------------------------------------------------------------- setup

function SetupWizard({
  config,
  status,
  onDone,
}: {
  config: Config;
  status: Status;
  onDone: () => Promise<void>;
}) {
  const [role, setRole] = useState<"host" | "client" | null>(null);
  const [items, setItems] = useState<string[]>([]);
  const [provider, setProvider] = useState("folder");
  const [clouds, setClouds] = useState<{ kind: string; label: string; path: string }[]>([]);
  const [url, setUrl] = useState("");
  const [code, setCode] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    api
      .clouds()
      .then((reply) => setClouds(reply.clouds))
      .catch(() => setClouds([]));
  }, []);

  async function addFolders() {
    const picked = await open({
      directory: true,
      multiple: true,
      title: "Choose the folders to share",
    });
    if (Array.isArray(picked)) addItems(picked);
    else if (typeof picked === "string") addItems([picked]);
  }

  async function addFiles() {
    const picked = await open({
      directory: false,
      multiple: true,
      title: "Choose the files to share",
    });
    if (Array.isArray(picked)) addItems(picked);
    else if (typeof picked === "string") addItems([picked]);
  }

  function addItems(paths: string[]) {
    setItems((prev) => [...prev, ...paths.filter((p) => p.trim() && !prev.includes(p))]);
  }

  function removeItem(path: string) {
    setItems((prev) => prev.filter((p) => p !== path));
  }

  async function startHost() {
    if (items.length === 0) {
      setError("Choose at least one folder or file to share.");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await api.saveConfig({
        ...config,
        role: "host",
        share_root: items[0] ?? "",
        share_paths: items,
        provider,
      });
      await onDone();
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  }

  async function connectClient() {
    if (!url.trim() || !code.trim()) {
      setError("Enter the address and the code from the storage PC.");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await api.saveConfig({ ...config, role: "client" });
      await api.connect(url.trim(), code.trim());
      await onDone();
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="setup">
      <div className="setup-inner">
        <div className="brand setup-brand">
          <div className="brand-mark">V</div>
          <div>
            <div className="brand-name">Virtual USB</div>
            <div className="brand-sub">one app on each PC</div>
          </div>
        </div>

        {!role && (
          <>
            <h1>What does this PC do?</h1>
            <p className="lead">
              Install this app on the PC that holds the files and on the PC that should see a new
              drive.
            </p>
            <div className="role-grid">
              <button className="role-card" onClick={() => setRole("host")}>
                <Icon name="server" big />
                <strong>This PC holds the files</strong>
                <span>
                  Share a folder. It can be a normal folder, or a OneDrive, Google Drive or Dropbox
                  folder that the cloud app already syncs.
                </span>
                <em>Storage PC</em>
              </button>
              <button className="role-card" onClick={() => setRole("client")}>
                <Icon name="drive" big />
                <strong>This PC needs the drive</strong>
                <span>
                  Mount the shared folder as a real drive letter, like a USB pen drive. Files open
                  from the network.
                </span>
                <em>Pen drive PC</em>
              </button>
            </div>
            <p className="fineprint">
              WinFsp is required to mount a drive on Windows.{" "}
              <span className={status.winfsp_installed ? "ok-text" : "bad-text"}>
                {status.winfsp_installed ? "WinFsp is installed." : "WinFsp is not installed yet."}
              </span>{" "}
              <button
                className="link"
                onClick={() =>
                  void invoke("open_external", {
                    url: "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi",
                  })
                }
              >
                Download WinFsp
              </button>
            </p>
          </>
        )}

        {role === "host" && (
          <>
            <button className="back" onClick={() => setRole(null)}>
              ← Back
            </button>
            <h1>Share a folder from this PC</h1>
            <p className="lead">
              The other PC reads and writes this folder over your local network. This PC must stay
              on.
            </p>

            <div className="field">
              <label>Folders and files to share</label>
              <SharedItemList items={items} onRemove={removeItem} />
              <div className="row">
                <button className="ghost" onClick={addFolders}>
                  <Icon name="folder" /> Add folders
                </button>
                <button className="ghost" onClick={addFiles}>
                  <Icon name="file" /> Add files
                </button>
              </div>
              <p className="hint">
                Each one shows as an item at the top of the drive on the pen drive PC. Choose only
                what the other PC should see.
              </p>
            </div>

            <div className="field">
              <label>Where do the files live?</label>
              <div className="chips">
                {[
                  ["folder", "Folder on this PC"],
                  ["onedrive", "OneDrive"],
                  ["googledrive", "Google Drive"],
                  ["dropbox", "Dropbox"],
                ].map(([id, label]) => (
                  <button
                    key={id}
                    className={`chip ${provider === id ? "on" : ""}`}
                    onClick={() => {
                      setProvider(id);
                      const cloud = clouds.find((c) => c.kind === id);
                      if (cloud) setItems([cloud.path]);
                    }}
                  >
                    {label}
                  </button>
                ))}
              </div>
              <p className="hint">
                For OneDrive, Google Drive and Dropbox, use the folder that the provider's desktop
                app already syncs. This app does not sign in to those services.
              </p>
            </div>

            <button className="primary wide" disabled={busy} onClick={startHost}>
              {busy ? "Starting…" : "Start sharing"}
            </button>
          </>
        )}

        {role === "client" && (
          <>
            <button className="back" onClick={() => setRole(null)}>
              ← Back
            </button>
            <h1>Connect to the storage PC</h1>
            <p className="lead">
              Open the app on the storage PC and copy the address and the code from the Storage PC
              tab.
            </p>
            <div className="field">
              <label>Address</label>
              <input
                value={url}
                placeholder="192.168.1.20:4747"
                onChange={(e) => setUrl(e.target.value)}
              />
            </div>
            <div className="field">
              <label>Pairing code</label>
              <input
                value={code}
                placeholder="ABC123"
                className="code-input"
                onChange={(e) => setCode(e.target.value.toUpperCase())}
              />
            </div>
            <p className="fineprint">
              WinFsp is required to mount the drive.{" "}
              <span className={status.winfsp_installed ? "ok-text" : "bad-text"}>
                {status.winfsp_installed ? "WinFsp is installed." : "WinFsp is not installed yet."}
              </span>
            </p>
            <button className="primary wide" disabled={busy} onClick={connectClient}>
              {busy ? "Connecting…" : "Connect"}
            </button>
          </>
        )}

        {error && <div className="error-line">{error}</div>}
      </div>
    </div>
  );
}

// ---------------------------------------------------------------- drive

function DriveView({
  status,
  mounted,
  busy,
  entries,
  recent,
  browserPath,
  setBrowserPath,
  onRefresh,
  onMount,
  onUnmount,
  onDownload,
}: {
  status: Status;
  mounted: boolean;
  busy: string | null;
  entries: Entry[];
  recent: Entry[];
  browserPath: string;
  setBrowserPath: (path: string) => void;
  onRefresh: () => Promise<void>;
  onMount: (letter: string) => void;
  onUnmount: () => void;
  onDownload: (entry: Entry) => void;
}) {
  const [letter, setLetter] = useState(status.drive_letter);
  const usedPct = status.total_bytes
    ? Math.min(100, (status.used_bytes / status.total_bytes) * 100)
    : 0;
  const ready = status.winfsp_installed && status.host.connected;
  // The pen drive PC decides whether to mount the drive, and which letter.
  const canMount = status.role !== "host";
  const segments = browserPath.split("\\").filter(Boolean);
  const [search, setSearch] = useState("");

  const shown = entries.filter((entry) =>
    search.trim() ? entry.name.toLowerCase().includes(search.trim().toLowerCase()) : true,
  );

  return (
    <>
      <header className="page-head">
        <div>
          <h1>{status.drive_name}</h1>
          <p>
            {status.role === "host"
              ? `Shared from this PC: ${
                  status.share.items.length > 0
                    ? status.share.items.join(", ")
                    : "no folder yet"
                }`
              : `From the storage PC (${status.host.name || "shared folder"})`}
          </p>
        </div>
        <div className="head-actions">
          <button className="ghost" onClick={() => void onRefresh()}>
            <Icon name="refresh" /> Refresh
          </button>
        </div>
      </header>

      <section className={`drive-card ${mounted ? "live" : ""}`}>
        <div className="drive-left">
          <div className="drive-badge">
            <Icon name="drive" big />
          </div>
          <div>
            <div className="drive-letter">{mounted ? status.mount_point : `${letter}:`}</div>
            <div className="drive-state">
              {mounted ? "Mounted — appears in Explorer" : "Not mounted"}
            </div>
          </div>
        </div>

        <div className="drive-stats">
          <div>
            <span>Used</span>
            <strong>{formatBytes(status.used_bytes)}</strong>
          </div>
          <div>
            <span>Free</span>
            <strong>{formatBytes(status.free_bytes)}</strong>
          </div>
          <div>
            <span>Files</span>
            <strong>{status.files.toLocaleString()}</strong>
          </div>
          <div>
            <span>Pending</span>
            <strong>{status.pending}</strong>
          </div>
        </div>

        <div className="drive-actions">
          {!canMount ? (
            <span className="pill idle">
              <span className="dot" />
              Mounting is done on the pen drive PC
            </span>
          ) : (
            <>
              {!mounted && (
                <select
                  className="letter-select"
                  value={letter}
                  onChange={(e) => setLetter(e.target.value)}
                >
                  {LETTERS.map((l) => (
                    <option key={l} value={l}>
                      {l}:
                    </option>
                  ))}
                </select>
              )}
              <button
                className={mounted ? "ghost" : "primary"}
                disabled={busy !== null || (!mounted && !ready)}
                onClick={() => (mounted ? onUnmount() : onMount(letter))}
              >
                {busy === "mount" || busy === "unmount"
                  ? "Working…"
                  : mounted
                    ? "Eject"
                    : "Mount drive"}
              </button>
            </>
          )}
        </div>

        <div className="capacity">
          <div className="capacity-bar">
            <div style={{ width: `${usedPct}%` }} />
          </div>
          <span>
            {formatBytes(status.used_bytes)} of {formatBytes(status.total_bytes)} used ·{" "}
            {formatBytes(status.cached_bytes)} cached locally
          </span>
        </div>

        {canMount && !mounted && !ready && (
          <div className="readiness">
            <Check ok={status.winfsp_installed} label="WinFsp driver" />
            <Check ok={status.host.connected} label="Storage PC reachable" />
            {!status.winfsp_installed && (
              <button
                className="link"
                onClick={() =>
                  void invoke("open_external", {
                    url: "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi",
                  })
                }
              >
                Get WinFsp
              </button>
            )}
          </div>
        )}
      </section>

      {status.last_error && <div className="notice bad">{status.last_error}</div>}

      <div className="grid two">
        <section className="panel">
          <div className="panel-head">
            <h2>Files</h2>
            <input
              className="search"
              placeholder="Filter this folder"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
            />
          </div>
          <div className="crumbs">
            <button className="crumb" onClick={() => setBrowserPath("\\")}>
              {status.drive_name}
            </button>
            {segments.map((segment, index) => {
              const path = "\\" + segments.slice(0, index + 1).join("\\");
              return (
                <span key={path}>
                  <span className="crumb-sep">/</span>
                  <button className="crumb" onClick={() => setBrowserPath(path)}>
                    {segment}
                  </button>
                </span>
              );
            })}
          </div>
          <p className="hint list-hint">
            Open a folder to see what is inside. Use the download button to save a file to this
            PC.
          </p>
          <div className="list">
            {browserPath !== "\\" && (
              <button
                className="row-item parent"
                onClick={() =>
                  setBrowserPath("\\" + segments.slice(0, -1).join("\\"))
                }
              >
                <Icon name="folder" />
                <span>Up one folder</span>
              </button>
            )}
            {shown.length === 0 && (
              <div className="empty">
                {status.host.connected
                  ? "This folder is empty."
                  : "Connect the storage PC to list files."}
              </div>
            )}
            {shown.map((entry) => (
              <div key={entry.id} className="row-item">
                <button
                  className="row-main"
                  title={entry.is_dir ? "Open folder" : entry.path}
                  onClick={() => entry.is_dir && setBrowserPath(entry.path)}
                >
                  <Icon name={entry.is_dir ? "folder" : "file"} />
                  <span className="row-name">{entry.name}</span>
                </button>
                <span className="row-meta">
                  {entry.is_dir ? "Folder" : formatBytes(entry.size)}
                </span>
                <span className="row-meta dim">{formatTime(entry.modified_ms)}</span>
                <StateDot state={entry.sync_state} />
                {!entry.is_dir && (
                  <button
                    className="icon-btn"
                    title="Download this file to this PC"
                    disabled={busy === "download"}
                    onClick={() => onDownload(entry)}
                  >
                    <Icon name="download" />
                  </button>
                )}
              </div>
            ))}
          </div>
        </section>

        <div className="stack">
          <section className="panel">
            <div className="panel-head">
              <h2>Recent</h2>
            </div>
            <div className="list">
              {recent.length === 0 && <div className="empty">No files yet.</div>}
              {recent.map((entry) => (
                <div key={entry.id} className="row-item static">
                  <Icon name="file" />
                  <span className="row-name">{entry.name}</span>
                  <span className="row-meta">{formatBytes(entry.size)}</span>
                  <span className="row-meta dim">{formatTime(entry.modified_ms)}</span>
                  <button
                    className="icon-btn"
                    title="Download this file to this PC"
                    disabled={busy === "download"}
                    onClick={() => onDownload(entry)}
                  >
                    <Icon name="download" />
                  </button>
                </div>
              ))}
            </div>
          </section>

          <section className="panel tight">
            <h2>Sync</h2>
            <p className="muted">
              {status.pending === 0
                ? "Everything is saved on the storage PC."
                : `${status.pending} change${status.pending === 1 ? "" : "s"} waiting to upload.`}
            </p>
            <div className="mini-row">
              <span>Cached files</span>
              <strong>{status.cached_files}</strong>
            </div>
            <div className="mini-row">
              <span>Last sync</span>
              <strong>{status.last_sync_ms ? formatTime(status.last_sync_ms) : "—"}</strong>
            </div>
            <div className="mini-row">
              <span>Conflicts</span>
              <strong>{status.conflicts}</strong>
            </div>
          </section>
        </div>
      </div>
    </>
  );
}

function SharedItemList({
  items,
  onRemove,
}: {
  items: string[];
  onRemove: (path: string) => void;
}) {
  if (items.length === 0) {
    return (
      <div className="list shared">
        <div className="empty">Nothing chosen yet. Add folders or single files.</div>
      </div>
    );
  }
  return (
    <div className="list shared">
      {items.map((item) => {
        const name = item.split(/[\\/]/).filter(Boolean).pop() ?? item;
        const looksLikeFile = name.includes(".");
        return (
          <div key={item} className="row-item static">
            <Icon name={looksLikeFile ? "file" : "folder"} />
            <span className="row-name" title={item}>
              {name}
            </span>
            <span className="row-meta dim">{item}</span>
            <button
              className="icon-btn"
              title="Remove from the shared items"
              onClick={() => onRemove(item)}
            >
              <Icon name="x" />
            </button>
          </div>
        );
      })}
    </div>
  );
}

function Check({ ok, label }: { ok: boolean; label: string }) {
  return (
    <span className={`check ${ok ? "ok" : ""}`}>
      <span className="check-dot">{ok ? "✓" : "!"}</span>
      {label}
    </span>
  );
}

function StateDot({ state }: { state: string }) {
  const cls =
    state === "synced" ? "ok" : state === "conflict" ? "bad" : state === "pending" ? "warn" : "idle";
  return <span className={`state-dot ${cls}`} title={state} />;
}

// ---------------------------------------------------------------- storage

function StorageView({
  status,
  config,
  busy,
  act,
}: {
  status: Status;
  config: Config;
  busy: string | null;
  act: (name: string, fn: () => Promise<unknown>, ok?: string) => Promise<void>;
}) {
  const isHost = config.role === "host";
  const [items, setItems] = useState<string[]>(
    config.share_paths.length > 0
      ? config.share_paths
      : config.share_root.trim()
        ? [config.share_root]
        : [],
  );
  const [provider, setProvider] = useState(config.provider);
  const [port, setPort] = useState(String(config.share_port));
  const [url, setUrl] = useState(config.host_url);
  const [code, setCode] = useState(config.host_code);

  function addItems(paths: string[]) {
    setItems((prev) => [...prev, ...paths.filter((p) => p.trim() && !prev.includes(p))]);
  }

  function removeItem(path: string) {
    setItems((prev) => prev.filter((p) => p !== path));
  }

  async function addFolders() {
    const picked = await open({
      directory: true,
      multiple: true,
      title: "Choose the folders to share",
    });
    if (Array.isArray(picked)) addItems(picked);
    else if (typeof picked === "string") addItems([picked]);
  }

  async function addFiles() {
    const picked = await open({
      directory: false,
      multiple: true,
      title: "Choose the files to share",
    });
    if (Array.isArray(picked)) addItems(picked);
    else if (typeof picked === "string") addItems([picked]);
  }

  async function saveShare() {
    await act(
      "share",
      () =>
        api.saveConfig({
          ...config,
          role: "host",
          share_root: items[0] ?? "",
          share_paths: items,
          provider,
          share_port: Number(port) || 4747,
        }),
      "Share settings saved",
    );
  }

  if (isHost) {
    return (
      <>
        <header className="page-head">
          <div>
            <h1>Storage PC</h1>
            <p>This PC shares a folder. Keep it on while the other PC uses the drive.</p>
          </div>
          <div className="head-actions">
            <span className={`pill ${status.share.running ? "ok" : "idle"}`}>
              <span className="dot" />
              {status.share.running ? "Sharing" : "Stopped"}
            </span>
          </div>
        </header>

        <section className="panel">
          <h2>Connection details</h2>
          <div className="copy-row">
            <span className="copy-label">Address</span>
            <code>{status.share.url}</code>
            <button className="ghost small" onClick={() => void copy(status.share.url)}>
              Copy
            </button>
          </div>
          <div className="copy-row">
            <span className="copy-label">Pairing code</span>
            <code className="big-code">{status.share.code || "—"}</code>
            <button className="ghost small" onClick={() => void copy(status.share.code)}>
              Copy
            </button>
          </div>
          <div className="copy-row">
            <span className="copy-label">Port</span>
            <code>{status.share.port}</code>
          </div>
          <p className="hint">
            Enter these two values on the other PC. Windows may ask to allow this app on private
            networks — allow it, or the other PC cannot connect.
          </p>
        </section>

        <section className="panel">
          <h2>Folders and files this PC shares</h2>
          <SharedItemList items={items} onRemove={removeItem} />
          <div className="row">
            <button className="ghost" onClick={addFolders}>
              <Icon name="folder" /> Add folders
            </button>
            <button className="ghost" onClick={addFiles}>
              <Icon name="file" /> Add files
            </button>
          </div>
          <p className="hint">
            The pen drive PC sees only these items, at the top of the drive. Choose and change them
            here; nothing else on this PC is shared.
          </p>
          <div className="chips">
            {[
              ["folder", "Folder"],
              ["onedrive", "OneDrive"],
              ["googledrive", "Google Drive"],
              ["dropbox", "Dropbox"],
            ].map(([id, label]) => (
              <button
                key={id}
                className={`chip ${provider === id ? "on" : ""}`}
                onClick={() => setProvider(id)}
              >
                {label}
              </button>
            ))}
          </div>
          <div className="row narrow">
            <label className="inline-label">Port</label>
            <input value={port} onChange={(e) => setPort(e.target.value)} />
          </div>
          <div className="row">
            <button className="primary" disabled={busy !== null} onClick={saveShare}>
              {busy === "share" ? "Saving…" : "Save and restart share"}
            </button>
            <button className="ghost" onClick={() => act("open", () => api.openShare())}>
              Open folder
            </button>
          </div>
          <p className="hint">
            {items.length > 0
              ? `Sharing ${items.length} item${items.length === 1 ? "" : "s"}.`
              : "No folder or file is shared yet."}
          </p>
        </section>

        <section className="panel tight">
          <h2>Files on the storage PC</h2>
          <div className="mini-row">
            <span>Files</span>
            <strong>{status.host.files.toLocaleString()}</strong>
          </div>
          <div className="mini-row">
            <span>Total size</span>
            <strong>{formatBytes(status.host.bytes)}</strong>
          </div>
          <div className="mini-row">
            <span>Volume seen by the other PC</span>
            <strong>
              {status.drive_name} ({status.drive_letter}:)
            </strong>
          </div>
        </section>
      </>
    );
  }

  return (
    <>
      <header className="page-head">
        <div>
          <h1>Storage PC</h1>
          <p>The PC that holds the files you mount here.</p>
        </div>
        <div className="head-actions">
          <span className={`pill ${status.host.connected ? "ok" : "idle"}`}>
            <span className="dot" />
            {status.host.connected ? "Connected" : "Not connected"}
          </span>
        </div>
      </header>

      {status.host.connected ? (
        <section className="panel">
          <h2>Connected</h2>
          <div className="mini-row">
            <span>Shared folder</span>
            <strong>{status.host.name || "—"}</strong>
          </div>
          <div className="mini-row">
            <span>Address</span>
            <strong className="mono">{status.host.url}</strong>
          </div>
          <div className="mini-row">
            <span>Files</span>
            <strong>{status.host.files.toLocaleString()}</strong>
          </div>
          <div className="mini-row">
            <span>Total size</span>
            <strong>{formatBytes(status.host.bytes)}</strong>
          </div>
          <div className="row">
            <button
              className="ghost"
              disabled={busy !== null}
              onClick={() => act("disconnect", () => api.disconnect(), "Disconnected")}
            >
              Disconnect
            </button>
            <button className="ghost" onClick={() => act("sync", () => api.syncNow())}>
              Sync now
            </button>
          </div>
        </section>
      ) : (
        <section className="panel">
          <h2>Connect</h2>
          <div className="field">
            <label>Address</label>
            <input value={url} placeholder="192.168.1.20:4747" onChange={(e) => setUrl(e.target.value)} />
          </div>
          <div className="field">
            <label>Pairing code</label>
            <input
              value={code}
              placeholder="ABC123"
              className="code-input"
              onChange={(e) => setCode(e.target.value.toUpperCase())}
            />
          </div>
          <button
            className="primary"
            disabled={busy !== null}
            onClick={() =>
              act("connect", async () => {
                await api.saveConfig({ ...config, role: "client" });
                await api.connect(url.trim(), code.trim());
              }, "Connected to the storage PC")
            }
          >
            {busy === "connect" ? "Connecting…" : "Connect"}
          </button>
        </section>
      )}

      <section className="panel tight">
        <h2>How it works</h2>
        <p className="muted">
          Files stay on the storage PC. This PC keeps a cache of the files you open, so the second
          open is fast. Writes go to the storage PC through the same link.
        </p>
      </section>
    </>
  );
}

// ---------------------------------------------------------------- activity

function ActivityView({
  status,
  ops,
  log,
  act,
  busy,
}: {
  status: Status;
  ops: PendingOp[];
  log: string;
  act: (name: string, fn: () => Promise<unknown>, ok?: string) => Promise<void>;
  busy: string | null;
}) {
  return (
    <>
      <header className="page-head">
        <div>
          <h1>Activity</h1>
          <p>Uploads, deletes and engine messages.</p>
        </div>
        <div className="head-actions">
          <button className="ghost" disabled={busy !== null} onClick={() => act("sync", () => api.syncNow())}>
            <Icon name="refresh" /> Sync now
          </button>
        </div>
      </header>

      <div className="stats-row">
        <div className="stat">
          <span>Pending</span>
          <strong>{status.pending}</strong>
        </div>
        <div className="stat">
          <span>Uploading</span>
          <strong>{status.uploads_active}</strong>
        </div>
        <div className="stat">
          <span>Downloading</span>
          <strong>{status.downloads_active}</strong>
        </div>
        <div className="stat">
          <span>Conflicts</span>
          <strong>{status.conflicts}</strong>
        </div>
      </div>

      <section className="panel">
        <h2>Queue</h2>
        <div className="list">
          {ops.length === 0 && <div className="empty">The queue is empty.</div>}
          {ops.map((op) => (
            <div key={op.id} className="row-item static">
              <Icon name={op.operation === "delete" ? "trash" : "upload"} />
              <span className="row-name">{op.name || op.node_id.slice(0, 8)}</span>
              <span className="row-meta">{op.operation}</span>
              <span className="row-meta dim">
                {op.retry_count > 0 ? `${op.retry_count} retries` : "queued"}
              </span>
              {op.last_error && <span className="row-meta bad-text">{op.last_error}</span>}
            </div>
          ))}
        </div>
      </section>

      <section className="panel">
        <div className="panel-head">
          <h2>Engine log</h2>
          <button className="ghost small" onClick={() => act("cache", () => api.openCache())}>
            Open cache folder
          </button>
        </div>
        <pre className="log">{log || "No log lines yet."}</pre>
      </section>
    </>
  );
}

// ---------------------------------------------------------------- settings

function SettingsView({
  config,
  act,
  busy,
  refresh,
}: {
  config: Config;
  act: (name: string, fn: () => Promise<unknown>, ok?: string) => Promise<void>;
  busy: string | null;
  refresh: () => Promise<void>;
}) {
  const [form, setForm] = useState<Config>(config);
  const [resetArmed, setResetArmed] = useState(false);

  function update<K extends keyof Config>(key: K, value: Config[K]) {
    setForm((prev) => ({ ...prev, [key]: value }));
  }

  return (
    <>
      <header className="page-head">
        <div>
          <h1>Settings</h1>
          <p>Drive name, letter, cache and sync behaviour.</p>
        </div>
      </header>

      <section className="panel">
        <h2>Drive</h2>
        <div className="form-grid">
          <div className="field">
            <label>Drive name</label>
            <input value={form.drive_name} onChange={(e) => update("drive_name", e.target.value)} />
          </div>
          <div className="field">
            <label>Current letter</label>
            <input value={form.drive_letter} maxLength={1} onChange={(e) => update("drive_letter", e.target.value.toUpperCase())} />
          </div>
          <div className="field">
            <label>Volume size (GB)</label>
            <input
              type="number"
              min={1}
              value={Math.round(form.volume_size_bytes / 1073741824)}
              onChange={(e) => update("volume_size_bytes", Math.max(1, Number(e.target.value)) * 1073741824)}
            />
          </div>
          <div className="field">
            <label>Cache limit (GB)</label>
            <input
              type="number"
              min={0}
              value={Math.round(form.cache_limit_bytes / 1073741824)}
              onChange={(e) => update("cache_limit_bytes", Math.max(0, Number(e.target.value)) * 1073741824)}
            />
          </div>
        </div>
      </section>

      <section className="panel">
        <h2>Sync</h2>
        <div className="form-grid">
          <div className="field">
            <label>Sync interval (seconds)</label>
            <input
              type="number"
              min={2}
              value={form.sync_interval_secs}
              onChange={(e) => update("sync_interval_secs", Math.max(2, Number(e.target.value)))}
            />
          </div>
        </div>
        <label className="toggle-row">
          <input
            type="checkbox"
            checked={form.offline_mode}
            onChange={(e) => update("offline_mode", e.target.checked)}
          />
          <span>
            <strong>Offline mode</strong>
            <em>Only files already cached can be read. Nothing is sent to the storage PC.</em>
          </span>
        </label>
        <label className="toggle-row">
          <input
            type="checkbox"
            checked={form.mount_on_start}
            onChange={(e) => update("mount_on_start", e.target.checked)}
          />
          <span>
            <strong>Mount when the app starts</strong>
            <em>The drive appears as soon as the engine is running.</em>
          </span>
        </label>
        <button
          className="primary"
          disabled={busy !== null}
          onClick={() => act("save", () => api.saveConfig(form), "Settings saved")}
        >
          {busy === "save" ? "Saving…" : "Save settings"}
        </button>
      </section>

      <section className="panel tight">
        <h2>This PC</h2>
        <div className="mini-row">
          <span>Role</span>
          <strong>{config.role === "host" ? "Storage PC" : "Pen drive PC"}</strong>
        </div>
        {resetArmed ? (
          <div className="row">
            <button
              className="danger"
              disabled={busy !== null}
              onClick={() =>
                act(
                  "reset",
                  async () => {
                    await api.saveConfig({
                      ...form,
                      role: "client",
                      share_root: "",
                      host_url: "",
                      host_code: "",
                    });
                    await refresh();
                  },
                  "Setup cleared",
                )
              }
            >
              Yes, clear setup
            </button>
            <button className="ghost" onClick={() => setResetArmed(false)}>
              Cancel
            </button>
          </div>
        ) : (
          <button className="ghost" onClick={() => setResetArmed(true)}>
            Change setup
          </button>
        )}
      </section>
    </>
  );
}

// ---------------------------------------------------------------- helpers

async function copy(text: string) {
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // clipboard may be blocked; the value stays visible
  }
}

function Icon({ name, big }: { name: string; big?: boolean }) {
  const size = big ? 28 : 18;
  const common = {
    width: size,
    height: size,
    viewBox: "0 0 24 24",
    fill: "none",
    stroke: "currentColor",
    strokeWidth: 1.6,
    strokeLinecap: "round" as const,
    strokeLinejoin: "round" as const,
  };
  switch (name) {
    case "server":
      return (
        <svg {...common}>
          <rect x="3" y="4" width="18" height="7" rx="2" />
          <rect x="3" y="13" width="18" height="7" rx="2" />
          <path d="M7 7.5h.01M7 16.5h.01" />
        </svg>
      );
    case "drive":
      return (
        <svg {...common}>
          <rect x="3" y="7" width="18" height="10" rx="2.5" />
          <path d="M6.5 12h.01M17.5 12h.01" />
          <path d="M12 9.5v5" />
        </svg>
      );
    case "folder":
      return (
        <svg {...common}>
          <path d="M3 7.5A1.5 1.5 0 0 1 4.5 6h4l2 2h7.5A1.5 1.5 0 0 1 19.5 9.5v7A1.5 1.5 0 0 1 18 18H4.5A1.5 1.5 0 0 1 3 16.5z" />
        </svg>
      );
    case "file":
      return (
        <svg {...common}>
          <path d="M6 3.5h7l4 4v13H6z" />
          <path d="M13 3.5v4h4" />
        </svg>
      );
    case "pulse":
      return (
        <svg {...common}>
          <path d="M3 12h4l2-5 3 10 2.5-5H21" />
        </svg>
      );
    case "gear":
      return (
        <svg {...common}>
          <circle cx="12" cy="12" r="3" />
          <path d="M12 3v2M12 19v2M3 12h2M19 12h2M5.6 5.6l1.4 1.4M17 17l1.4 1.4M18.4 5.6 17 7M7 17l-1.4 1.4" />
        </svg>
      );
    case "refresh":
      return (
        <svg {...common}>
          <path d="M20 12a8 8 0 1 1-2.3-5.7" />
          <path d="M20 4v4h-4" />
        </svg>
      );
    case "upload":
      return (
        <svg {...common}>
          <path d="M12 16V4" />
          <path d="m7 9 5-5 5 5" />
          <path d="M4 17v3h16v-3" />
        </svg>
      );
    case "download":
      return (
        <svg {...common}>
          <path d="M12 4v10" />
          <path d="m7 10 5 5 5-5" />
          <path d="M4 18v2h16v-2" />
        </svg>
      );
    case "x":
      return (
        <svg {...common}>
          <path d="M6 6l12 12M18 6 6 18" />
        </svg>
      );
    case "trash":
      return (
        <svg {...common}>
          <path d="M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13" />
        </svg>
      );
    default:
      return (
        <svg {...common}>
          <circle cx="12" cy="12" r="8" />
        </svg>
      );
  }
}
