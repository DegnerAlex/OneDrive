# Change Plan: Remove Path Migration (absolute-path contract)

Source request: user — *"найди все похожие методы связанные с миграцией
путей из контейнера в хост и составь changeplan по их удалению; удали
также использование переменной HOME: путь, выбранный для синхронизации,
должен храниться абсолютным без дополнительных преобразований, и все
манипуляции с файлами должны производиться относительно этого пути"*.

Status: PROPOSED — awaiting approval.

## 1. Contract (what the code must guarantee)

- The sync folder path is chosen by the user via the native directory
  picker and stored **ABSOLUTE and VERBATIM** (`syncDirs` in the store,
  `SyncSettings`, manifest `local_path`).
- NO code component may translate, prefix, or otherwise transform
  stored paths — every file operation (engine walks, executor,
  portal open, tray) uses the stored absolute path as-is.
- The app never reads `HOME`/`$HOME` for path decisions.

## 2. Inventory: path-migration code to DELETE

| # | Item | Location |
|---|---|---|
| M1 | `migrate_container_paths` — rewrites settings `syncDirs` (`/srv/…`, `//sensey/…` → `$HOME/…`) and manifest `local_path` rows; clears the task pool | `commands.rs` (fn + helper imports `Arc/StdMutex` if unused elsewhere) |
| M2 | The `migrate_container_paths(app.handle())` call in the setup hook | `lib.rs` |
| M3 | The `HOME` env read inside the (deleted) migration — plus the compose `HOME=/home/${USER}` env: with M1/M2 gone the APP no longer reads `HOME` for any path decision; the container env stays only as the toolchain/WebKit convenience and the mounts keep the `~/`-style sources with absolute container targets (dev plumbing, not app logic) | `docker-compose.yaml` |
| M4 | The mountinfo path-translation family (`resolve_host_path`, `unescape_mount_path`) — ALREADY removed earlier; verified absent | — |

Verified NOT related (kept): `migrate_kind_column` / `migrate_hash_columns`
(manifest SCHEMA migrations — version upgrades, not path translation);
the localStorage → store migration of unchecked IDs (IDs, not paths).

## 3. Behavior after removal

- A folder chosen natively (`/home/user/…` or any absolute path) is
  stored and used verbatim, both natively and in the dev container (the
  container mounts make the same absolute paths exist).
- No startup rewriting: the first boot after this change uses the
  stored paths as they are. Any legacy `/srv/…` rows (if present) are
  re-picked once by the user via the folder picker.
- `resolve_host_path`/portal translation stays removed: the stored path
  IS the host path (the AppImage and native runs are the same process
  context).

## 4. Files touched

- `src-tauri/src/commands.rs` — delete `migrate_container_paths` (and
  now-unused imports).
- `src-tauri/src/lib.rs` — delete the setup call.
- `docker-compose.yaml` — delete the `HOME=/home/${USER}` env line;
  mounts keep `~/` sources and absolute container targets.

## 5. Tests

- Existing engine tests unaffected (they never called the migration).
- Manual: boot after the change — no `settings: migrated…` /
  `manifest: migrated…` log lines; pick a folder → stored verbatim;
  sync, conflict flows unchanged.
