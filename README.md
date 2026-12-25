# BolierplateTauri

Boilerplate for **containerized Tauri application development**.

The whole dev loop — the frontend (Vite dev server) and the native part (Rust / `cargo tauri dev`) — runs in Docker containers, so the host needs neither a Rust toolchain nor Node.js: just Docker and Docker Compose. The webview window is forwarded to the host (Wayland / X11), so the app opens as a regular window on your desktop.

## What's inside

| Component | Description |
|---|---|
| `docker/frontend/Dockerfile` | Node.js 22 + pnpm, build tools (gcc, make, etc.). Runs the Vite dev server on port `1422`. |
| `docker/application/Dockerfile` | Rust toolchain + `tauri-cli`, Tauri system dependencies (WebKitGTK etc.), Node.js 22 + pnpm. Runs `cargo tauri dev`. |
| `docker-compose.yaml` | Two services (`frontend`, `application`): GUI passthrough (Wayland/X11), D-Bus, GPU (`/dev/dri`), FUSE for the AppImage bundler, persistent cargo-registry volume. |
| `docker-compose.nvidia.yaml` | Override for hosts with NVIDIA GPUs (requires the [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html)). |
| `docker-compose.amd.yaml` | Override for AMD hosts: adds `/dev/kfd` + `render` group for ROCm/OpenCL compute. Vulkan (RADV) and OpenCL (Mesa) already work out of the box via `/dev/dri` in the base file. |
| `application/` | The Tauri application source, mounted into the containers as `/srv`. |

## Requirements

- Linux (Wayland or X11 session)
- Docker + Docker Compose v2
- For NVIDIA GPUs — NVIDIA Container Toolkit; on AMD/Intel nothing extra is needed (`/dev/dri` covers Vulkan via RADV and OpenCL via Mesa)

## Quick start

```bash
# 1. Scaffold a Tauri project into the application/ directory
docker compose build
docker compose run --rm application create-tauri-app /srv

# 2. Start the dev environment
docker compose up
```

`application` depends on `frontend` — the Vite dev server comes up first, then Tauri opens a window on the host.

### With an NVIDIA GPU

```bash
docker compose -f docker-compose.yaml -f docker-compose.nvidia.yaml up
```

### With an AMD GPU

Vulkan (RADV) and OpenCL (Mesa) work with the base `docker compose up` — no override needed. For ROCm/OpenCL *compute* workloads add the AMD override (mounts `/dev/kfd`, adds the `render` group):

```bash
docker compose -f docker-compose.yaml -f docker-compose.amd.yaml up
```

If your GPU is not supported by the installed ROCm version (e.g. RDNA2 consumer cards), uncomment `HSA_OVERRIDE_GFX_VERSION` in `docker-compose.amd.yaml`.

## Implementation notes

- **`network_mode: host`** — frontend and Tauri talk to the host directly; HMR and the dev server work without port forwarding.
- **GDK_BACKEND=x11** — WebKitGTK does not receive file drops on native Wayland, so the webview runs under XWayland.
- **APPIMAGE_EXTRACT_AND_RUN=1** — `linuxdeploy` (the AppImage bundler) is itself an AppImage and cannot mount squashfs without FUSE.
- **Host D-Bus session** — the opener plugin ("Search" in the selection menu) opens URLs in the *host's* default browser.
- **`cargo-registry` volume** — persistent cargo registry: `gen/android` references crates by absolute paths, which must survive across `docker compose run` sessions.
- **UID/GID** — passed via build args (`${UID:-1000}`) so files created in the container belong to your user on the host.

## License

Apache License 2.0 — © 2026 Alex Degner (alex@ergofox.me)
