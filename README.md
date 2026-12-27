# avmm

`avmm` is a Rust service that boots Android from official AOSP artifacts using **Cuttlefish** (the **crosvm**-based virtual device platform) and exposes both an HTTP API and a browser operator console to:

- create, pause, resume, fork (cold-clone) and delete virtual Android devices,
- sideload APKs (including split APKs, grouped by manifest package),
- install a GMS/GApps bundle and check Google-services readiness,
- capture screenshots and watch the live display,
- start, pause, resume, fork and inspect devices from the embedded web UI at `/`.

The default build is the latest AOSP release branch, selected for the host architecture:

| Host arch | Default build (`--default-build`) |
|---|---|
| x86_64 | `aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug` |
| aarch64 | `aosp-android-latest-release/aosp_cf_arm64_only_phone-userdebug` |

> **Status:** the service compiles and passes its test suite (unit tests, an end-to-end suite driven
> by fake `cvd`/`adb` scripts, and a browser check of the UI against the same fakes). A real
> Cuttlefish boot has not been exercised in this workspace because the host is macOS. Run
> `avmm doctor` on the Linux/KVM machine that will host devices before relying on it.
>
> See [docs/android-cua-poc.md](docs/android-cua-poc.md) for the earlier Cuttlefish/crosvm/GMS research notes.

## How it works

```text
POST /v1/devices
      │
      ▼
┌──────────────────────────────────────────────────────────────────┐
│ Manager (src/manager/)                                           │
│                                                                  │
│ 1. cvd fetch --default_build=<build> --target_directory=<cache>  │
│    (cached per build with a `.avmm-fetch.json` marker;           │
│     concurrent requests for the same build share one fetch)      │
│ 2. cvd --group_name=avmm_<hex> create --host_path=… \            │
│        --product_path=… --cpus=… --memory_mb=… --gpu_mode=…      │
│ 3. cvd --group_name=… status --print  → find ADB serial          │
│        (0.0.0.0:port is normalized to 127.0.0.1:port)            │
│ 4. adb -s <serial> wait-for-device                               │
│ 5. poll adb -s <serial> shell getprop sys.boot_completed == 1    │
│ 6. optional: install a GMS/GApps bundle, then record readiness   │
└──────────────────────────────────────────────────────────────────┘
      │
      ▼
state persisted atomically to <data_dir>/state.json
```

Every device gets a unique Cuttlefish group name `avmm_<32 hex>`, and all `cvd`/`adb`
invocations share one `HOME` (`<data_dir>/cvd-home`) so Cuttlefish allocates distinct
instance IDs and host ports per device. `cvd` selector flags are always placed before the
subcommand, e.g. `cvd --group_name=avmm_… stop`.

When `snapshot_compatible: true` is requested, `cvd create` additionally receives
`--snapshot_compatible=true --enable_virtiofs=false --enable_usb=false` and must use
`gpu_mode=guest_swiftshader` (selected automatically if `gpu_mode` is omitted; any other
GPU mode is rejected with `400`). Snapshot capture/restore endpoints are not exposed;
`POST /v1/devices/{id}/fork` is a cold clone (see [Fork a device](#fork-a-device)).

Pause/resume uses `cvd --group_name=<group> suspend` / `cvd --group_name=<group> resume`
(crosvm guest suspend). Fork creates a brand-new instance group with a fresh boot.

## Prerequisites

Real device creation requires:

- **Linux** host (x86_64 or arm64) with **`/dev/kvm`** available and usable by the user running `avmm`.
- **Cuttlefish host packages** providing `cvd` on `PATH` (or pass `--cvd-bin`), including the host
  tools/libs Cuttlefish needs (`cvd fetch` downloads host tools and images per build).
- **Android platform-tools** providing `adb` on `PATH` (or pass `--adb-bin`).
- Network access to Google's AOSP artifact storage for `cvd fetch` (multi-GB download on the first
  device creation for a build) and disk space for the cached images plus per-device runtime data.
- Sufficient memory/CPUs: defaults are 2 vCPUs and 4096 MiB guest RAM per device.

Check the host before starting the server:

```sh
cargo run --release -- doctor
```

`doctor` prints a JSON report (`ready`, `platform`, `checks[]`, `notes[]`) and exits `1` if any
required check fails. The same report is available at `GET /v1/prereqs`.

On macOS/Windows `doctor` reports `ready: false` without executing `cvd` or `adb`. The server
can still start for API/UI development, but every device-tool endpoint (create, fork, pause,
resume, delete, installs, GMS status, screenshots) fails fast with `501 unsupported_host`
before spawning anything or persisting a device record. Integration tests explicitly opt into
a test-only fake-tool host policy so shell-script doubles can run on non-Linux hosts.

## Build and run

```sh
cargo build --release

# verify host prerequisites
./target/release/avmm doctor

# start the HTTP API on 127.0.0.1:8787
./target/release/avmm serve --listen 127.0.0.1:8787
```

Example with explicit paths and a default GMS bundle:

```sh
./target/release/avmm \
  --cvd-bin /opt/cuttlefish/bin/cvd \
  --adb-bin "$HOME/Android/Sdk/platform-tools/adb" \
  --data-dir /var/lib/avmm \
  --gms-bundle /srv/gapps/bundle.zip \
  serve --listen 0.0.0.0:8787
```

### CLI options

All options are global (accepted before or after `serve`/`doctor`) and can be supplied through
environment variables.

| Flag | Environment variable | Default | Purpose |
|---|---|---|---|
| `--cvd-bin` | `AVMM_CVD_BIN` | `cvd` | `cvd` executable |
| `--adb-bin` | `AVMM_ADB_BIN` | `adb` | `adb` executable |
| `--data-dir` | `AVMM_DATA_DIR` | `$HOME/.local/share/avmm` | State, artifact cache and temporary uploads |
| `--cvd-home` | `AVMM_CVD_HOME` | `<data-dir>/cvd-home` | Shared `HOME` for all `cvd`/`adb` invocations |
| `--default-build` | `AVMM_DEFAULT_BUILD` | latest AOSP for host arch | Default `<branch>/<target>` |
| `--default-gpu-mode` | `AVMM_GPU_MODE` | `guest_swiftshader` | Default `--gpu_mode` for `cvd create` |
| `--default-cpus` | `AVMM_CPUS` | `2` | Default vCPUs per device |
| `--default-memory-mb` | `AVMM_MEMORY_MB` | `4096` | Default guest memory (MiB) |
| `--fetch-timeout-secs` | `AVMM_FETCH_TIMEOUT_SECS` | `3600` | Timeout for `cvd fetch` |
| `--launch-timeout-secs` | `AVMM_LAUNCH_TIMEOUT_SECS` | `300` | Timeout for `cvd create` |
| `--boot-timeout-secs` | `AVMM_BOOT_TIMEOUT_SECS` | `600` | Max time to wait for ADB + `sys.boot_completed=1` |
| `--command-timeout-secs` | `AVMM_COMMAND_TIMEOUT_SECS` | `300` | Timeout for management/install commands |
| `--max-upload-mb` | `AVMM_MAX_UPLOAD_MB` | `1024` | Cumulative limit for one multipart upload (MiB) |
| `--gms-bundle` | `AVMM_GMS_BUNDLE` | none | Server-local zip/directory used when `POST /gms` has no bundle |
| `--listen` (serve) | `AVMM_LISTEN` | `127.0.0.1:8787` | API bind address |

Logging uses `tracing`; override with `RUST_LOG` (default `avmm=info,warn`), e.g.
`RUST_LOG=avmm=debug`.

### Data directory layout

```text
<data_dir>/
  state.json                         # {"version":1,"devices":[…]}, saved atomically
  artifacts/<build-slug>-<hash>/     # cached `cvd fetch` output, one directory per build
    .avmm-fetch.json                 # written only after a successful fetch
  tmp/                               # upload/provisioning workspaces, cleared on startup
  cvd-home/                          # shared HOME for cvd/adb (.android is created)
```

On startup, leftover `creating` device records are marked `failed` with an explanatory error
("service restarted…"), `running` records are left untouched, and `tmp/` is cleared. A corrupt
`state.json` is a hard startup error rather than silently discarding devices.

## HTTP API

Base URL: `http://127.0.0.1:8787`.

Errors use the JSON envelope:

```json
{ "error": { "code": "bad_request", "message": "…" } }
```

Provisioning failures additionally include `"device_id"` inside `error`. Codes map to statuses:
`bad_request` 400, `not_found` 404, `conflict` 409, `payload_too_large` 413,
`unsupported_host` 501, `provision_failed` / `upstream_error` 502, `internal_error` 500.
`unsupported_host` is returned immediately on non-Linux hosts before any `cvd`/`adb` process
is spawned or device state is written.

| Method | Path | Description |
|---|---|---|
| `GET` | `/` | Embedded browser operator console |
| `GET` | `/assets/app.css`, `/assets/app.js` | Embedded UI assets |
| `GET` | `/healthz` | Liveness (`{"status":"ok","service":"avmm","version":"…"}`) |
| `GET` | `/v1/config` | UI defaults, limits, GPU modes, platform, fork/display descriptions |
| `GET` | `/v1/prereqs` | Host prerequisite report (same as `avmm doctor`) |
| `POST` | `/v1/devices` | Create and boot a device |
| `GET` | `/v1/devices` | List device records (`{"devices":[…]}`) |
| `GET` | `/v1/devices/{id}` | Fetch one device record |
| `DELETE` | `/v1/devices/{id}` | Remove record and stop/remove its Cuttlefish group |
| `POST` | `/v1/devices/{id}/pause` | Suspend a running device (`cvd suspend`) |
| `POST` | `/v1/devices/{id}/resume` | Resume a paused device (`cvd resume`) |
| `POST` | `/v1/devices/{id}/fork` | Cold-clone a running/paused device into a new group |
| `POST` | `/v1/devices/{id}/apk` | Sideload one or more APKs |
| `POST` | `/v1/devices/{id}/gms` | Install a GMS/GApps bundle |
| `GET` | `/v1/devices/{id}/gms` | Live GMS readiness + last stored install result |
| `GET` | `/v1/devices/{id}/screenshot` | PNG screenshot (`image/png`) |

Device states are `creating`, `running`, `paused` and `failed`. Unknown routes return a JSON
`404` with `{"error":{"code":"not_found",…}}`.

### Create a device — `POST /v1/devices`

All fields are optional; server defaults apply.

```json
{
  "name": "pixel-dev",
  "build": "aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug",
  "cpus": 2,
  "memory_mb": 4096,
  "gpu_mode": "guest_swiftshader",
  "snapshot_compatible": false,
  "refresh": false,
  "host_path": "/srv/cuttlefish/gms-image/host",
  "product_path": "/srv/cuttlefish/gms-image/product",
  "gms_bundle": "/srv/gapps",
  "wait": true
}
```

- `build` must be `<branch>/<target>` (safe ASCII characters only; no leading `-` or `..`).
- `gpu_mode` is validated against Cuttlefish's known modes (`guest_swiftshader`, `gfxstream`,
  `auto`, …).
- `host_path` / `product_path` let you run with **your own Cuttlefish host tools and guest
  images** instead of `cvd fetch` (for example a GMS-provisioned internal/partner image).
  Paths are server-local directories that must already exist. `product_path` requires
  `host_path` and defaults to `host_path`.
- `refresh: true` re-runs `cvd fetch` for the build even if the cache marker exists.
- `gms_bundle` is a server-local zip file or directory installed after the device boots.
- `wait: true` (default) holds the request until the device is running (or fails), returning
  `201` with the device record or `502` with a `provision_failed` error. `wait: false` returns
  `202` immediately with `state: "creating"` and provisions in the background; poll
  `GET /v1/devices/{id}` until `state` is `running` or `failed`.

On a non-Linux host the request is rejected with `501` (`unsupported_host`) before domain
validation, record creation or tool execution. On provisioning failure the record remains in
`state: "failed"` with `error` set (and any created Cuttlefish group is removed when possible);
`DELETE` it to discard the record.

```sh
# synchronous create (may take many minutes on the first run: fetch + boot)
curl -s -X POST http://127.0.0.1:8787/v1/devices \
  -H 'content-type: application/json' -d '{}' | jq

# asynchronous create
curl -s -X POST http://127.0.0.1:8787/v1/devices \
  -H 'content-type: application/json' \
  -d '{"name":"dev","wait":false,"cpus":4,"memory_mb":6144}' | jq

curl -s http://127.0.0.1:8787/v1/devices/$ID | jq
```

A running device record looks like:

```json
{
  "id": "…",
  "name": "dev",
  "group_name": "avmm_0123456789abcdef0123456789abcdef",
  "state": "running",
  "build": "aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug",
  "host_path": "…/artifacts/…",
  "product_path": "…/artifacts/…",
  "gpu_mode": "guest_swiftshader",
  "cpus": 4,
  "memory_mb": 6144,
  "snapshot_compatible": false,
  "adb_serial": "127.0.0.1:6521",
  "boot_completed": true,
  "group_created": true,
  "gms": null,
  "forked_from": null,
  "gms_bundle": null,
  "created_at": "…", "updated_at": "…", "ready_at": "…",
  "error": null,
  "timings": { "fetch_ms": 123456, "create_ms": 23456, "boot_ms": 34567, "total_ms": 181479 }
}
```

### Delete a device — `DELETE /v1/devices/{id}`

Removes the record, then runs `cvd --group_name=<group> stop` and `cvd --group_name=<group> remove`
when a group was created. The response is `200` with
`{"device_id","deleted":true,"group_name","warnings":[]}`; cleanup problems are reported in
`warnings` and do not prevent record removal. Deleting an unknown id returns `404`.

```sh
curl -s -X DELETE http://127.0.0.1:8787/v1/devices/$ID | jq
```

### Pause and resume — `POST /v1/devices/{id}/pause`, `POST /v1/devices/{id}/resume`

- `pause` requires a `running` device and runs `cvd --group_name=<group> suspend`, which pauses
  the crosvm guest (`crosvm suspend --full`) without tearing it down. On success the record
  becomes `paused` and is returned with `200`. If `cvd` fails the request returns `502` and the
  device stays `running`. Pausing an already `paused` or non-running device → `409`; unknown
  id → `404`.
- `resume` requires a `paused` device and runs `cvd --group_name=<group> resume`. On success
  the record returns to `running` with `200`; on `cvd` failure it stays `paused` and returns
  `502`. Resuming an already `running` or non-paused device → `409`.
- While a device is `paused`, `POST /apk`, `POST /gms`, `GET /gms` and `GET /screenshot` are
  rejected with `409` whose message mentions `paused`; resume first. The guest memory,
  installed apps and disk state are retained across pause/resume because it is the same
  instance group.

```sh
curl -s -X POST http://127.0.0.1:8787/v1/devices/$ID/pause | jq
curl -s -X POST http://127.0.0.1:8787/v1/devices/$ID/resume | jq
```

### Fork a device — `POST /v1/devices/{id}/fork`

**Fork is a cold clone, not a memory snapshot.** Stock `cvd` can only restore a snapshot into
the device's own instance group, so `avmm` cannot duplicate a running guest's RAM or disk.
Fork instead creates a new device in a new Cuttlefish group that copies the source's:

- `build`, `cpus`, `memory_mb`, `gpu_mode`, `snapshot_compatible`,
- custom `host_path` / `product_path` (when the source used custom images, the fork skips
  `cvd fetch` and validates that those directories still exist),
- `gms_bundle` (validated to still exist, and installed during the new device's provisioning),
- source's fetched-artifact cache (`artifacts/…`, reused without another download).

The fork then boots **fresh**: RAM contents, installed apps (including sideloaded APKs and any
GMS packages already installed on the source), user data and disk state are **not copied**.
The source device is left untouched. The new record has `forked_from` set to the source id.

Allowed from `running` or `paused` sources only; `creating`/`failed` → `409`, unknown → `404`.
The optional JSON body is `{"name": "…", "wait": true}` (empty body allowed). `name` defaults
to `"<source name> fork"`; `wait: true` (default) returns `201` with the fully provisioned
record once the clone is running, `wait: false` returns `202` with `state: "creating"` and
provisions in the background.

```sh
curl -s -X POST http://127.0.0.1:8787/v1/devices/$ID/fork \
  -H 'content-type: application/json' -d '{"name":"clone-a"}' | jq

# asynchronous fork
curl -s -X POST http://127.0.0.1:8787/v1/devices/$ID/fork \
  -H 'content-type: application/json' -d '{"wait":false}' | jq
```

`GET /v1/config` reports this explicitly as
`"fork":{"mode":"cold_clone","description":"…"}`.

### Sideload APKs — `POST /v1/devices/{id}/apk`

`multipart/form-data` with one or more file parts whose filenames end in `.apk` (any field name is
accepted; `file` is conventional). The device must be `running`.

- Uploaded files are streamed to a temporary workspace (limit `--max-upload-mb`), and client
  filenames are sanitized to a flat basename (`[A-Za-z0-9._+-]`, leading dots removed).
- Each APK's binary `AndroidManifest.xml` is parsed for its package name.
- Files for the **same package** are grouped: one file → `adb install -r [-g] <apk>`;
  several files (split APKs) → `adb install-multiple -r [-g] <apk>…`.
- `-g` grants runtime permissions. It is on by default and can be controlled with the query
  parameter `?grant_permissions=false` or a multipart text field `grant_permissions=false`
  (the form field wins). Values `true/false/1/0/yes/no/on/off` are accepted.
- Every group is attempted in first-seen order. The workspace is removed when the request ends.

Response `200` when every group succeeded, `502` otherwise, with the same report body:

```json
{
  "device_id": "…",
  "grant_permissions": true,
  "all_ok": true,
  "outcomes": [
    {
      "package": "com.example.app",
      "files": ["app-base.apk", "app-config.apk"],
      "method": "install-multiple",
      "success": true,
      "output": "Success"
    }
  ],
  "error": null
}
```

On partial/total install failure `all_ok` is `false`, `error` summarizes the failing groups,
and per-group results remain in `outcomes`. Invalid filenames/extension or missing files →
`400`; unknown device → `404`; non-running device → `409`; oversized upload → `413`.

```sh
curl -s -X POST "http://127.0.0.1:8787/v1/devices/$ID/apk" \
  -F "file=@app-base.apk" -F "file=@app-config.arm64_v8a.apk" | jq

# keep the app's requested runtime-permission state instead of granting everything
curl -s -X POST "http://127.0.0.1:8787/v1/devices/$ID/apk?grant_permissions=false" \
  -F "file=@app.apk" | jq
```

### GMS/GApps — `POST /v1/devices/{id}/gms` and `GET /v1/devices/{id}/gms`

See [GMS support and limitations](#gms-support-and-limitations). Three ways to supply the bundle:

1. **Upload** — `multipart/form-data` with `.zip` and/or `.apk` file parts. Zip bundles are
   extracted safely (only `.apk` entries, path traversal and `__MACOSX` skipped, 8 GiB extracted
   cap); an uploaded zip with no APKs → `400`. `source` is `"upload"`.
2. **Server-local path** — JSON body `{"bundle_path": "/path/to/dir-or.zip"}` or query
   `?bundle_path=…`. The path must exist on the server; `source` is `"path:<absolute path>"`.
3. **Server default** — no bundle in the request falls back to `--gms-bundle`, if configured;
   otherwise `400`.

The bundle's APKs are grouped by manifest package and installed with `-r -g`, ordered so
`com.google.android.gms` (GMS core) goes first, then `com.google.android.gsf`, then
`com.android.vending` (Play Store), then remaining packages. Every group is attempted.
Afterwards `adb shell pm list packages` is queried and readiness is evaluated: **ready** means
`com.google.android.gms`, `com.google.android.gsf` and `com.android.vending` are all present.

`POST` returns `200` when all install commands succeeded (`installed: true`), otherwise `502`
(`installed: false`, with details in `outcomes` and `error`). The result is stored on the device
record (`gms` field). The device must be running (`409` otherwise).

```sh
# upload a GApps-style zip (or bare APKs)
curl -s -X POST "http://127.0.0.1:8787/v1/devices/$ID/gms" \
  -F "file=@gapps.zip" | jq

# install from a server-local directory or zip
curl -s -X POST "http://127.0.0.1:8787/v1/devices/$ID/gms" \
  -H 'content-type: application/json' -d '{"bundle_path":"/srv/gapps"}' | jq

# live readiness (pm list packages) + stored result
curl -s "http://127.0.0.1:8787/v1/devices/$ID/gms" | jq
```

`GET /v1/devices/{id}/gms` returns `ready`, `expected_packages`, `detected_packages`,
`missing_packages`, `total_packages_on_device`, `note`, and `stored` (the last `GmsStatus`
from `POST`, or `null`).

Expected packages:

- `com.google.android.gms` (Google Play services / GMS core)
- `com.google.android.gsf` (Google Services Framework)
- `com.android.vending` (Google Play Store)

### Screenshot — `GET /v1/devices/{id}/screenshot`

Runs `adb -s <serial> exec-out screencap -p` on a running device and returns `image/png`
(`Cache-Control: no-store`). Non-PNG output is treated as an upstream error. Paused device
→ `409` mentioning `paused`; other non-running device → `409`; unknown device → `404`.
This per-frame `screencap` capture is also what powers the live display in the UI.

```sh
curl -s "http://127.0.0.1:8787/v1/devices/$ID/screenshot" -o screen.png
```

### Web UI — `GET /`

Opening `http://127.0.0.1:8787/` in a browser loads an embedded operator console (no external
assets or CDN). It polls `GET /v1/devices` and shows:

- a device rail with state, resources and fork provenance, plus **Start VM**;
- a central display bay with the live screen and **Pause**, **Resume**, **Fork VM**, **Delete**
  actions for the selected device;
- an inspector with **Details**, **Install** (APK/GMS upload, install results, live GMS
  readiness check) and **Activity** tabs;
- a host-requirements popover backed by `GET /v1/prereqs`, inline validation, confirm dialogs
  for Start/Fork/Delete, toasts and an activity log.

Fork and Start dialogs surface the cold-clone and snapshot constraints before submitting; the
Fork dialog states that RAM, installed apps and disk state are not copied.

The displayed screen is `GET /v1/devices/{id}/screenshot` polled roughly every 1.5 s while the
selected device is `running`; it is not WebRTC video streaming (`GET /v1/config` reports
`"display":{"transport":"adb_screencap_poll","description":"…"}`). When a device is `paused`,
polling stops (no screenshot requests are issued) and the UI keeps the last frame under a
translucent paused overlay with a **Resume** action; polling resumes after resume. While no
frame has been captured, a transparent placeholder is shown.

The shell is responsive: a fixed-height three-column desktop layout at ≥1180 px with each
column scrolling independently, a two-column tablet layout with a sticky rail, and a
single-column mobile layout ordered stage → rail → inspector. Dialogs use native `<dialog>`,
tabs support Arrow/Home/End keys, and motion respects `prefers-reduced-motion`.

## GMS support and limitations

Android's **Google Mobile Services are not part of AOSP** and there is no publicly available
official GMS-provisioned Cuttlefish image. `avmm` supports GMS in two ways, and is explicit about
what each can deliver:

1. **Bring your own GMS-baked image (recommended for real Google services).** Pass
   `host_path` and `product_path` at create time pointing to a Cuttlefish host-tools directory
   and guest-image directory that already contain GMS (typically a partner/internal build).
   `cvd fetch` is skipped and those paths are passed to `cvd create`. Whether Play services,
   Play Store, Play Integrity and sign-in actually work depends on that image's provisioning;
   `avmm` does not modify it. `avmm doctor` and `GET /v1/prereqs` still report the platform's
   expected GMS package list.
2. **Install a GApps bundle (`POST /gms`, `gms_bundle`).** APKs extracted from a GApps zip (or
   supplied directory) are installed like ordinary apps with `adb install-multiple -r -g`.
   This is useful for experiments and makes the GMS packages visible to `pm list packages`, but
   **user-installed APKs do not receive privileged/system permissions, proper GSF backing or
   Play Integrity attestation**, so Google services may be partially functional or fail. The
   API response includes this caveat in its `note` field.

All GMS installs are persisted in `state.json` as part of the device record.

## Testing

```sh
cargo test
```

- **62 unit tests** (60 on Linux; two non-Linux host-guard tests) cover `cvd` argument
  construction (including suspend/resume selectors) and `status --print` parsing (including
  log-prefixed and array/object output), ADB serial normalization, the binary AXML manifest
  parser, APK split grouping, GMS zip extraction safety and ordering, uploaded-filename
  sanitization and multipart staging, device create/fork validation (GPU/snapshot rules,
  resource bounds, custom paths, GMS bundles), host-policy decisions, prerequisite reporting,
  paused-device guards, fork naming, install-result summaries, command timeouts and state
  persistence.
- **9 end-to-end tests** (8 on Linux, plus a non-Linux guard test; `tests/fake_e2e.rs`) start
  the real HTTP router with a `Manager` on an ephemeral port and point
  `--cvd-bin`/`--adb-bin` at fake shell scripts that simulate `cvd`
  fetch/create/status/stop/remove/suspend/resume and `adb` wait/getprop/pm/install/screencap.
  They exercise create/delete and state persistence/restart recovery, APK sideload grouping
  and failure reporting, GMS bundles from upload and server-local paths, async create,
  screenshots, caching and failure cleanup, pause/resume (including paused-state `409` guards
  and upstream failure leaving state unchanged), cold-clone fork from running and paused
  sources (with `forked_from`, copied config and source untouched), the embedded UI routes
  plus `GET /v1/config`, and fail-fast rejection on non-Linux hosts without spawning tools.
- During development the UI was also exercised in headless Chrome against the real binary with
  the same fake `cvd`/`adb` scripts (65 browser checks covering lifecycle controls, dialog
  validation, upload/GMS flows, live frame rendering and polling stop on pause, tabs, toasts,
  activity log, responsive layouts and desktop fixed-height shell).

The fake-binary tests validate avmm's orchestration and API contract, not real Cuttlefish,
crosvm, Android boot behavior or GMS functionality. The UI browser checks likewise ran
against fake ADB output, not a real device. Run against a real Linux/KVM host with `cvd` and
`adb` installed to verify the full stack, including whether `cvd suspend`/`cvd resume` behave
as expected for the selected build and GPU mode.

## Source layout

| File | Responsibility |
|---|---|
| `src/lib.rs` | Library module wiring and crate docs (used by `main` and integration tests) |
| `src/main.rs` | CLI entrypoint, tracing, `serve` (`axum::serve`) and `doctor` |
| `src/config.rs` | clap definitions, environment variables, `Settings` |
| `src/cuttlefish.rs` | `cvd` validations, argument builders (incl. suspend/resume), status parsing, `Cvd` runner |
| `src/adb.rs` | ADB commands (wait, getprop, install, list packages, screenshot) |
| `src/apk.rs` | Binary `AndroidManifest.xml` parser and APK install grouping |
| `src/device.rs` | Persisted device model, API request/report shapes, shared validation and running guards |
| `src/gms.rs` | GMS package constants, GApps zip extraction, install ordering, readiness types |
| `src/host.rs` | Host policy guard: Linux-only in production, explicit test-fakes opt-in for integration tests |
| `src/upload.rs` | Reusable multipart upload staging: size budget, streaming to disk, filename sanitization |
| `src/manager/mod.rs` | Device lifecycle (create/pause/resume/fork/delete), locking, state persistence |
| `src/manager/provision.rs` | Provisioning phases: artifact cache/fetch, `cvd create`, ADB serial, boot, optional GMS |
| `src/manager/install.rs` | APK sideloading and GMS bundle install batches, install summary, readiness |
| `src/api.rs` | Axum HTTP handlers, embedded UI assets, JSON/multipart request parsing |
| `src/prereqs.rs` | `doctor` / `/v1/prereqs` host checks |
| `src/command.rs` | Subprocess runner with timeouts and captured output |
| `src/error.rs` | API error variants mapped to HTTP statuses and JSON envelopes |
| `src/util.rs` | Time/hash helpers, temp workspaces, path utilities |
| `ui/index.html` | Embedded operator console markup |
| `ui/app.css` | Embedded console styles (responsive shell, dark display bay) |
| `ui/app.js` | Embedded console client (API polling, live screenshots, dialogs, uploads) |
| `tests/common/mod.rs` | Fake `cvd`/`adb` harness, synthetic APK/AXML/zip builders |
| `tests/fake_e2e.rs` | End-to-end HTTP API and UI-route tests |
| `docs/android-cua-poc.md` | Research notes on crosvm/Cuttlefish, latest AOSP and GMS |

## Not included in this iteration

- **True snapshot/fork of a live guest.** Pause/resume keeps the same crosvm guest, but fork is
  a cold clone that boots a fresh device from the same configuration and images; RAM, installed
  apps and disk state are not copied because stock `cvd` cannot restore a snapshot into another
  instance group. Snapshot capture/restore endpoints are not exposed.
- **WebRTC/video display streaming.** The UI polls `adb exec-out screencap -p` as PNG frames,
  which is not real-time video/audio or touch input.
- Shell/input APIs and log export.
- Authentication/authorization on the HTTP API — bind to loopback or put it behind an
  authenticating proxy (the UI has no login either).
- Automatic GMS image licensing/provisioning.
