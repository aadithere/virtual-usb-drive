# Virtual USB Drive

Mount a folder from one Windows PC as a real drive letter on another Windows PC.
The mounted drive is a WinFsp filesystem, so Explorer, Office, games and any
other app see a normal volume. Files are read from the storage PC on demand and
cached locally.

The same installer is used on both PCs. On first run you choose what the PC
does:

| Role | What it does |
| --- | --- |
| **Storage PC** | Chooses the folders and files to share. Keep the PC on. |
| **Pen drive PC** | Connects, shows the files, and mounts the share as a drive letter. |

There is no central server and no database service. The storage PC serves files
directly from its own disk.

## How it works

```
 Explorer / apps
      |
  WinFsp (kernel driver)
      |
  fs-engine (Rust, user mode)
      |
  local SQLite index + content cache
      |
  HTTP share protocol (LAN, pairing code)
      |
  fs-engine on the storage PC  ->  shared folder on disk
```

* The storage PC runs a small HTTP server over the folders and files that you
  chose. Each chosen item appears at the top of the drive, and nothing else on
  that PC is visible. It keeps no index and no copy of the files.
* The pen drive PC keeps a local index (SQLite) and a cache folder. Opening a
  file downloads it once; later opens read the cache.
* Writes go to a local temp file first, then upload. Background sync retries
  with backoff and keeps a queue.
* If the file changed on the storage PC since the last sync, the local copy is
  kept as `name (conflict copy).ext` and is uploaded under that new name. The
  newer remote file is never overwritten silently.

Cloud folders: OneDrive, Google Drive and Dropbox are supported as *folders that
the provider's desktop app already syncs*. This app does not sign in to those
services and does not use their APIs.

## Requirements

* Windows 10 or 11, x64.
* [WinFsp](https://winfsp.dev/rel) on every PC that mounts a drive.
  Direct MSI: `winfsp-2.2.26323.msi`.
* Both PCs on the same local network.
* Allow the app through Windows Firewall on **private** networks. The share
  port is 4747 by default.

## Use it

### 1. Storage PC

1. Install the app and open it.
2. Choose **This PC holds the files**.
3. Add one or more folders, and single files if you want, with **Add folders**
   and **Add files** (or a cloud sync folder). Press **Start sharing**.
4. Open the **Storage PC** tab. Note the **address** (for example
   `192.168.1.20:4747`) and the **pairing code**. You can add or remove shared
   items at any time. Press **Save and restart share** after a change.

### 2. Pen drive PC

1. Install the app and open it. Install WinFsp if the app says it is missing.
2. Choose **This PC needs the drive**.
3. Enter the address and the pairing code, then press **Connect**.
4. On **Drive**, look through the files. The download button on a file saves a
   copy to this PC, with or without a mounted drive.
5. Pick a free letter and press **Mount drive**. Only this PC decides whether to
   mount and which letter to use.
6. The drive appears in Explorer. Files open like on a USB stick, and they stay
   in sync with the storage PC.

Eject the drive before you close the app. Use **Eject** on the Drive tab.

Start the app normally, from the Start menu. Do not use **Run as administrator**:
a drive that an elevated app mounts does not appear for normal programs, even
though the app says it is mounted.

### If it does not install or does not start

Older builds loaded `VCRUNTIME140.dll` from the Visual C++ runtime, and a PC
without that runtime shows **VCRUNTIME140.dll was not found**. Version 0.1.1
and later link the runtime into the engine, so this error is gone. If you have
this error, remove the old copy and install the new one.

To do everything in one step, double-click **`repair.bat`** (it is in the repo
root and attached to the release). It removes the app and WinFsp, installs both
again from the internet, and starts the app. It needs internet access, or these
two files next to it: `winfsp-*.msi` and `Virtual-USB-Drive_*-x64-setup.exe`.

To remove the app only, including a half-finished install, run this in PowerShell
as administrator:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\uninstall.ps1
```

The script stops the app, runs the vendor uninstaller, and removes left-over
files, shortcuts, registry entries, firewall rules and user data. Add
`-KeepUserData` to keep the cache and the pairing settings. WinFsp is not
removed.

On a PC where WinFsp is missing, the app shows **WinFsp is installed** in red on
the first screen. Install WinFsp from https://winfsp.dev/rel and start the app
again.

## Development

Prerequisites: Rust (MSVC toolchain), Node.js 20+, WinFsp (for mounts).

```powershell
# engine only
cargo build -p fs-engine
cargo test

# desktop app (Vite + Tauri)
cd apps\desktop
npm install
npm run tauri dev
```

Or run the helper scripts:

```powershell
.\scripts\dev.ps1      # build engine, start the app in dev mode
.\scripts\build.ps1    # release build and Windows installers (NSIS + MSI)
```

Headless check of the share link (no WinFsp needed):

```bash
bash scripts/share-test.sh
```

The engine also accepts `--data-dir <path>` to use a separate data folder, which
the test uses.

The installer output is in `apps\desktop\src-tauri\target\release\bundle`.

Rust builds need `LIBCLANG_PATH` when `bindgen` cannot find libclang.

`scripts/build.ps1` builds the engine with `-C target-feature=+crt-static` so the
shipped `fs-engine.exe` does not import `VCRUNTIME140.dll`. Keep that flag if you
build by hand; otherwise installer users without the Visual C++ redistributable
cannot start the app.

### Layout

```
crates/fs-engine/           Rust engine: WinFsp volume, cache, sync, share server
  src/share.rs              LAN share server (host role)
  src/client.rs             LAN share client (client role)
  src/sync.rs               pull mirror, push queue, conflict copies
  src/winfs.rs              WinFsp filesystem callbacks
  src/store.rs              local SQLite index
apps/desktop/               Tauri 2 + React + TypeScript UI
  src/App.tsx               setup wizard, drive, storage, activity, settings
  src-tauri/src/main.rs     starts the engine, proxies control API calls
scripts/                    dev and release scripts
```

The UI talks to the engine only through the engine control API on
`127.0.0.1` with a random per-run token. The engine writes
`engine-runtime.json` in its data folder so the app can find the port and token.

Data folder: `%APPDATA%\VirtualUSBDrive\VirtualUSBDrive\data`
(`config.json`, `metadata.sqlite3`, `cache\objects`, `logs\engine.log`).

## Share protocol (v1)

All paths are relative to the shared folder and use `/`. Every request except
`/v1/ping` needs the header `X-Share-Token: <pairing code>`.

| Method | Path | Meaning |
| --- | --- | --- |
| GET | `/v1/ping` | product and version, no token |
| GET | `/v1/info` | share name, file count, total bytes |
| GET | `/v1/list?path=` | folder entries |
| GET | `/v1/stat?path=` | one entry, or 404 |
| GET | `/v1/read?path=` | file bytes |
| PUT | `/v1/write?path=&mtime=` | replace file, set modified time |
| POST | `/v1/mkdir?path=` | create folder |
| POST | `/v1/move?from=&to=` | rename or move |
| POST | `/v1/delete?path=` | delete file or folder tree |

Paths are checked segment by segment; `..`, absolute paths and drive prefixes
are rejected. Uploads land in a temp file and are renamed into place.

The file modified time (milliseconds) is the version token. The pen drive PC
stores it in `remote_version` and refuses to overwrite a different value.

## Known limits (not done)

These parts are honestly incomplete:

1. **Not tested on two separate PCs yet.** The whole path was run on one PC
   with two engine processes: a real WinFsp drive letter mounted, a file was
   read from the share, a text file and a 3 MB file were written through the
   drive and arrived on the storage side with the same checksum, a folder was
   created, a file was deleted on both sides, and the drive ejected cleanly.
   A LAN run between two real machines and Windows Explorer copy of very large
   folders are still untested.
2. **No encryption.** The share uses plain HTTP with a pairing code, on a LAN.
   Do not expose port 4747 to the internet.
3. **No TLS and no NAT traversal.** Both PCs must be on the same network.
4. **Deletes win.** A delete is pushed without a version check. If a file was
   changed on the storage PC after the last sync, the delete still removes it.
   Uploads do have the conflict-copy guard.
5. **Host-side renames look like delete + create** to clients, because the
   protocol is path-based and carries no file ids.
6. **Case-sensitive names collide.** Two files that differ only by letter case
   on a case-sensitive share cannot both appear on Windows.
7. **No multi-PC edits at the same time.** Two pen drive PCs can mount the same
   share, but there is no locking between them.
8. **No per-folder permissions.** Anyone with the address and code can read and
   write the whole share.
9. **Cloud providers are folders only.** No OAuth, no API access. The provider's
   own desktop app must be installed and syncing. Google Drive's virtual drive
   (`G:\My Drive`) is not auto-detected; choose it with **Choose…**.
10. **Windows x64 only.** No ARM64 build and no other operating systems.
11. **No background service.** The drive is mounted only while the app runs.
