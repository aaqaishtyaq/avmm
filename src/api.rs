//! HTTP API (axum).
//!
//! | Method | Path | Purpose |
//! |---|---|---|
//! | GET | `/` | Embedded control-room UI (single page, no external assets) |
//! | GET | `/v1/config` | Public server defaults + UX capability notes for the UI |
//! | GET | `/healthz` | liveness |
//! | GET | `/v1/prereqs` | host prerequisite report (`doctor`) |
//! | POST | `/v1/devices` | create + boot a device (JSON body; 201 when ready, 202 with `"wait": false`) |
//! | GET | `/v1/devices` | list devices |
//! | GET | `/v1/devices/{id}` | device record |
//! | DELETE | `/v1/devices/{id}` | stop + remove the Cuttlefish group and delete the record |
//! | POST | `/v1/devices/{id}/pause` | suspend a running device (`cvd suspend`) |
//! | POST | `/v1/devices/{id}/resume` | resume a paused device (`cvd resume`) |
//! | POST | `/v1/devices/{id}/fork` | fork a device as a fresh independent VM (cold clone) |
//! | POST | `/v1/devices/{id}/apk` | sideload APK(s): multipart `file` parts (repeatable), optional `grant_permissions` |
//! | POST | `/v1/devices/{id}/gms` | install a GMS/GApps bundle: multipart `.zip`/`.apk` upload, or JSON/query `bundle_path` |
//! | GET | `/v1/devices/{id}/gms` | live GMS package readiness (`pm list packages`) + stored install result |
//! | GET | `/v1/devices/{id}/screenshot` | PNG screenshot via `adb exec-out screencap -p` |

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::cuttlefish;
use crate::error::ApiError;
use crate::gms::{self, GmsLiveStatus};
use crate::manager::{
    ApkInstallReport, CreateDeviceRequest, DeviceRecord, DeviceState, ForkDeviceRequest, Manager,
};
use crate::prereqs;
use crate::util::{self, TempWorkspace};

const UI_INDEX_HTML: &str = include_str!("../ui/index.html");
const UI_APP_CSS: &str = include_str!("../ui/app.css");
const UI_APP_JS: &str = include_str!("../ui/app.js");

/// Build the axum router. The body limit is disabled on the router because upload
/// handlers enforce `settings.max_upload_bytes` themselves while streaming parts to disk.
pub fn router(manager: Arc<Manager>) -> Router {
    Router::new()
        .route("/", get(ui_index))
        .route("/assets/app.css", get(ui_css))
        .route("/assets/app.js", get(ui_js))
        .route("/healthz", get(healthz))
        .route("/v1/config", get(get_config))
        .route("/v1/prereqs", get(get_prereqs))
        .route("/v1/devices", post(create_device).get(list_devices))
        .route("/v1/devices/{id}", get(get_device).delete(delete_device))
        .route("/v1/devices/{id}/pause", post(pause_device))
        .route("/v1/devices/{id}/resume", post(resume_device))
        .route("/v1/devices/{id}/fork", post(fork_device))
        .route("/v1/devices/{id}/apk", post(upload_apks))
        .route("/v1/devices/{id}/gms", post(install_gms).get(get_gms))
        .route("/v1/devices/{id}/screenshot", get(screenshot))
        .fallback(fallback)
        .layer(DefaultBodyLimit::disable())
        .with_state(manager)
}

fn static_asset(content_type: &'static str, body: &'static str) -> Response {
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

async fn ui_index() -> Response {
    static_asset("text/html; charset=utf-8", UI_INDEX_HTML)
}

async fn ui_css() -> Response {
    static_asset("text/css; charset=utf-8", UI_APP_CSS)
}

async fn ui_js() -> Response {
    static_asset("text/javascript; charset=utf-8", UI_APP_JS)
}

async fn fallback(method: Method, uri: Uri) -> ApiError {
    ApiError::NotFound(format!("no route for {method} {}", uri.path()))
}

async fn get_config(State(manager): State<Arc<Manager>>) -> Json<Value> {
    let settings = &manager.settings;
    Json(json!({
        "service": "avmm",
        "version": env!("CARGO_PKG_VERSION"),
        "defaults": {
            "build": settings.default_build,
            "gpu_mode": settings.default_gpu_mode,
            "cpus": settings.default_cpus,
            "memory_mb": settings.default_memory_mb,
        },
        "gpu_modes": cuttlefish::GPU_MODES,
        "limits": {
            "max_upload_bytes": settings.max_upload_bytes,
            "max_upload_mb": settings.max_upload_bytes / (1024 * 1024),
        },
        "gms_bundle_configured": settings.gms_bundle.is_some(),
        "platform": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        },
        "fork": {
            "mode": "cold_clone",
            "description": "Fork creates a new Cuttlefish instance group with the same build, resources, custom host/product paths and GMS bundle, then boots it fresh. RAM, installed apps and disk state are not copied: stock cvd can only restore a snapshot into the device's own instance group.",
        },
        "display": {
            "transport": "adb_screencap_poll",
            "description": "Live display is polled from `adb exec-out screencap -p`; it is not WebRTC video streaming.",
        },
    }))
}

async fn healthz() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "avmm",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn get_prereqs(State(manager): State<Arc<Manager>>) -> Json<prereqs::PrereqReport> {
    Json(prereqs::check(&manager.settings).await)
}

async fn create_device(
    State(manager): State<Arc<Manager>>,
    Json(request): Json<CreateDeviceRequest>,
) -> Result<Response, ApiError> {
    let (record, completed) = manager.create_device(request).await?;
    let status = if completed {
        StatusCode::CREATED
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(record)).into_response())
}

async fn list_devices(State(manager): State<Arc<Manager>>) -> Json<Value> {
    Json(json!({ "devices": manager.list().await }))
}

async fn get_device(
    State(manager): State<Arc<Manager>>,
    Path(id): Path<String>,
) -> Result<Json<DeviceRecord>, ApiError> {
    manager
        .get(&id)
        .await
        .map(Json)
        .ok_or_else(|| ApiError::not_found(&id))
}

async fn delete_device(
    State(manager): State<Arc<Manager>>,
    Path(id): Path<String>,
) -> Result<Json<crate::manager::DeleteReport>, ApiError> {
    Ok(Json(manager.delete_device(&id).await?))
}

// ---------------------------------------------------------------------------
// Pause / resume / fork
// ---------------------------------------------------------------------------

async fn pause_device(
    State(manager): State<Arc<Manager>>,
    Path(id): Path<String>,
) -> Result<Json<DeviceRecord>, ApiError> {
    Ok(Json(manager.pause_device(&id).await?))
}

async fn resume_device(
    State(manager): State<Arc<Manager>>,
    Path(id): Path<String>,
) -> Result<Json<DeviceRecord>, ApiError> {
    Ok(Json(manager.resume_device(&id).await?))
}

/// `POST /v1/devices/{id}/fork` — body is optional JSON `{"name": "...", "wait": false}`.
async fn fork_device(
    State(manager): State<Arc<Manager>>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let body = to_bytes(request.into_body(), 64 * 1024)
        .await
        .map_err(|e| ApiError::BadRequest(format!("failed to read request body: {e}")))?;
    let fork_request: ForkDeviceRequest = if body.iter().all(|b| b.is_ascii_whitespace()) {
        ForkDeviceRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::BadRequest(format!("invalid JSON body: {e}")))?
    };
    let (record, completed) = manager.fork_device(&id, fork_request).await?;
    let status = if completed {
        StatusCode::CREATED
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(record)).into_response())
}

// ---------------------------------------------------------------------------
// APK sideloading
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
struct ApkQuery {
    grant_permissions: Option<bool>,
}

async fn upload_apks(
    State(manager): State<Arc<Manager>>,
    Path(id): Path<String>,
    Query(query): Query<ApkQuery>,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    // Fail fast on unknown/non-running devices before reading a potentially huge upload.
    let record = manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found(&id))?;
    ensure_running(&record)?;

    let workspace = TempWorkspace::create(&manager.settings.tmp_dir(), "apk").await?;
    let max_bytes = manager.settings.max_upload_bytes;
    let mut total_bytes: u64 = 0;
    let mut grant_permissions = query.grant_permissions.unwrap_or(true);
    let mut files: Vec<PathBuf> = Vec::new();
    let mut index = 0usize;

    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(e) => {
                return Err(ApiError::BadRequest(format!(
                    "invalid multipart upload: {e}"
                )))
            }
        };
        let field_name = field.name().unwrap_or("").to_string();
        let raw_file_name = field.file_name().map(str::to_string);

        match raw_file_name {
            Some(raw_name) => {
                let safe_name = sanitize_upload_name(&raw_name, index, &["apk"])?;
                let dir = workspace.path().join(format!("{index:03}"));
                tokio::fs::create_dir_all(&dir).await.map_err(|e| {
                    ApiError::Internal(format!("failed to create upload dir: {e}"))
                })?;
                let path = dir.join(&safe_name);
                stream_field_to_file(&mut field, &path, &mut total_bytes, max_bytes).await?;
                files.push(path);
                index += 1;
            }
            None => {
                let text = field.text().await.map_err(|e| {
                    ApiError::BadRequest(format!("invalid multipart field '{field_name}': {e}"))
                })?;
                if field_name == "grant_permissions" {
                    grant_permissions = parse_bool(&text).ok_or_else(|| {
                        ApiError::BadRequest(format!(
                            "grant_permissions must be true or false, got '{text}'"
                        ))
                    })?;
                }
            }
        }
    }

    if files.is_empty() {
        return Err(ApiError::BadRequest(
            "no APK files in multipart request (send one or more parts named 'file' with a filename ending in .apk)"
                .to_string(),
        ));
    }

    let report = manager.install_apks(&id, files, grant_permissions).await?;
    Ok(apk_install_response(report))
}

fn apk_install_response(report: ApkInstallReport) -> Response {
    let status = if report.all_ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, Json(report)).into_response()
}

// ---------------------------------------------------------------------------
// GMS bundles
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
struct GmsQuery {
    bundle_path: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct GmsJsonBody {
    bundle_path: Option<String>,
}

/// `POST /v1/devices/{id}/gms`
///
/// Three ways to provide the bundle:
/// 1. `multipart/form-data` with one or more file parts: `.zip` bundles are extracted
///    (only `.apk` entries, safe paths) and `.apk` parts are installed directly.
/// 2. JSON body `{"bundle_path": "<server-local dir or .zip>"}` or `?bundle_path=...`.
/// 3. Nothing → the server's `--gms-bundle` default (if configured).
async fn install_gms(
    State(manager): State<Arc<Manager>>,
    Path(id): Path<String>,
    Query(query): Query<GmsQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    let is_multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().starts_with("multipart/form-data"))
        .unwrap_or(false);

    if is_multipart {
        let record = manager
            .get(&id)
            .await
            .ok_or_else(|| ApiError::not_found(&id))?;
        ensure_running(&record)?;

        let workspace = TempWorkspace::create(&manager.settings.tmp_dir(), "gms-upload").await?;
        let mut multipart = Multipart::from_request(request, &())
            .await
            .map_err(|e| ApiError::BadRequest(format!("invalid multipart request: {e}")))?;
        let max_bytes = manager.settings.max_upload_bytes;
        let mut total_bytes: u64 = 0;
        let mut index = 0usize;
        let mut uploaded = 0usize;

        loop {
            let mut field = match multipart.next_field().await {
                Ok(Some(field)) => field,
                Ok(None) => break,
                Err(e) => {
                    return Err(ApiError::BadRequest(format!(
                        "invalid multipart upload: {e}"
                    )))
                }
            };
            // Only file parts matter; ignore text fields (e.g. an optional "source" label).
            let raw_file_name = field.file_name().map(str::to_string);

            let Some(raw_name) = raw_file_name else {
                let _ = field.text().await;
                continue;
            };

            let safe_name = sanitize_upload_name(&raw_name, index, &["zip", "apk"])?;
            let upload_dir = workspace.path().join("uploads");
            tokio::fs::create_dir_all(&upload_dir)
                .await
                .map_err(|e| ApiError::Internal(format!("failed to create upload dir: {e}")))?;
            let upload_path = upload_dir.join(format!("{index:03}_{safe_name}"));
            stream_field_to_file(&mut field, &upload_path, &mut total_bytes, max_bytes).await?;

            if gms::is_zip_path(&upload_path) {
                let dest = workspace.path().join(format!("zip-{index:03}"));
                let zip_path = upload_path.clone();
                let dest_clone = dest.clone();
                // Extraction is blocking zip/file IO; keep it off the async runtime threads.
                let count = tokio::task::spawn_blocking(move || {
                    gms::extract_gapps_zip(&zip_path, &dest_clone, gms::MAX_EXTRACTED_APK_BYTES)
                })
                .await
                .map_err(|e| ApiError::Internal(format!("zip extraction task failed: {e}")))??;
                if count == 0 {
                    return Err(ApiError::BadRequest(format!(
                        "GMS bundle zip '{safe_name}' contains no .apk files"
                    )));
                }
            } else {
                // A bare .apk part is part of the bundle already.
                let bundle_root = workspace.path().join("apks");
                tokio::fs::create_dir_all(&bundle_root)
                    .await
                    .map_err(|e| ApiError::Internal(format!("failed to create bundle dir: {e}")))?;
                tokio::fs::rename(&upload_path, bundle_root.join(format!("{index:03}_{safe_name}")))
                    .await
                    .map_err(|e| ApiError::Internal(format!("failed to stage uploaded APK: {e}")))?;
            }
            uploaded += 1;
            index += 1;
        }

        if uploaded == 0 {
            return Err(ApiError::BadRequest(
                "no GMS bundle files in multipart request (send .zip or .apk parts with filenames)"
                    .to_string(),
            ));
        }

        let response = manager
            .install_gms_from_dir(&id, workspace.path(), "upload".to_string())
            .await?;
        return Ok(gms_install_response(response));
    }

    // Non-multipart: optional JSON body, query parameter, then server default.
    let body = to_bytes(request.into_body(), 1024 * 1024)
        .await
        .map_err(|e| ApiError::BadRequest(format!("failed to read request body: {e}")))?;
    let json_path = if body.iter().any(|b| !b.is_ascii_whitespace()) {
        let parsed: GmsJsonBody = serde_json::from_slice(&body)
            .map_err(|e| ApiError::BadRequest(format!("invalid JSON body: {e}")))?;
        parsed.bundle_path
    } else {
        None
    };

    let requested = json_path
        .or(query.bundle_path)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let (bundle_path, source) = match requested {
        Some(raw) => {
            let path = util::absolutize(FsPath::new(&raw));
            let source = format!("path:{}", path.display());
            (path, source)
        }
        None => match &manager.settings.gms_bundle {
            Some(path) => (path.clone(), format!("path:{}", path.display())),
            None => {
                return Err(ApiError::BadRequest(
                    "no GMS bundle specified: upload a .zip/.apk with multipart/form-data, pass ?bundle_path=<server-local dir or .zip> (or JSON {\"bundle_path\": ...}), or start the server with --gms-bundle"
                        .to_string(),
                ))
            }
        },
    };

    let response = manager.install_gms_from_path(&id, &bundle_path, source).await?;
    Ok(gms_install_response(response))
}

fn gms_install_response(response: gms::GmsInstallResponse) -> Response {
    let status = if response.status.installed {
        StatusCode::OK
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, Json(response)).into_response()
}

async fn get_gms(
    State(manager): State<Arc<Manager>>,
    Path(id): Path<String>,
) -> Result<Json<GmsLiveStatus>, ApiError> {
    Ok(Json(manager.gms_status(&id).await?))
}

// ---------------------------------------------------------------------------
// Screenshot
// ---------------------------------------------------------------------------

async fn screenshot(
    State(manager): State<Arc<Manager>>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let png = manager
        .screenshot(&id, manager.settings.command_timeout)
        .await?;
    let mut response = Response::new(Body::from(png));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn ensure_running(record: &DeviceRecord) -> Result<(), ApiError> {
    if record.state == DeviceState::Paused {
        return Err(ApiError::Conflict(format!(
            "device '{}' is paused; resume it first",
            record.id
        )));
    }
    if record.state != DeviceState::Running || !record.boot_completed {
        return Err(ApiError::Conflict(format!(
            "device '{}' is not running (state: {})",
            record.id,
            record.state.as_str()
        )));
    }
    if record.adb_serial.is_none() {
        return Err(ApiError::Conflict(format!(
            "device '{}' has no ADB serial yet",
            record.id
        )));
    }
    Ok(())
}

fn parse_bool(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Sanitize a client-supplied filename: strip any path components, keep only
/// `[A-Za-z0-9._+-]`, remove leading dots, require one of `allowed_exts`, and cap length.
fn sanitize_upload_name(raw: &str, index: usize, allowed_exts: &[&str]) -> Result<String, ApiError> {
    let unified = raw.replace('\\', "/");
    let base = unified.rsplit('/').next().unwrap_or("").trim();
    if base.is_empty() {
        return Err(ApiError::BadRequest(
            "upload part has an empty filename".to_string(),
        ));
    }
    let mut name: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+') {
                c
            } else {
                '_'
            }
        })
        .collect();
    while name.starts_with('.') {
        name.remove(0);
    }
    if name.is_empty() {
        let ext = allowed_exts.first().copied().unwrap_or("bin");
        name = format!("upload_{index}.{ext}");
    }

    let ext = FsPath::new(&name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !allowed_exts.iter().any(|allowed| *allowed == ext) {
        let expected = allowed_exts
            .iter()
            .map(|e| format!(".{e}"))
            .collect::<Vec<_>>()
            .join(" or ");
        return Err(ApiError::BadRequest(format!(
            "unsupported upload filename '{raw}': expected {expected}"
        )));
    }

    if name.len() > 120 {
        let stem_len = name.len() - ext.len() - 1;
        let stem: String = name[..stem_len].chars().take(120 - ext.len() - 1).collect();
        name = format!("{stem}.{ext}");
    }
    Ok(name)
}

/// Stream a multipart field to `path`, enforcing the cumulative `max_bytes` limit.
async fn stream_field_to_file(
    field: &mut axum::extract::multipart::Field<'_>,
    path: &FsPath,
    total_bytes: &mut u64,
    max_bytes: u64,
) -> Result<(), ApiError> {
    use tokio::io::AsyncWriteExt;

    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| ApiError::Internal(format!("failed to create {}: {e}", path.display())))?;
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                *total_bytes = total_bytes
                    .checked_add(chunk.len() as u64)
                    .ok_or_else(|| ApiError::PayloadTooLarge("upload is too large".to_string()))?;
                if *total_bytes > max_bytes {
                    return Err(ApiError::PayloadTooLarge(format!(
                        "upload exceeds the configured limit of {} MiB",
                        max_bytes / (1024 * 1024)
                    )));
                }
                file.write_all(&chunk).await.map_err(|e| {
                    ApiError::Internal(format!("failed to write {}: {e}", path.display()))
                })?;
            }
            Ok(None) => break,
            Err(e) => {
                return Err(ApiError::BadRequest(format!(
                    "failed while reading upload: {e}"
                )))
            }
        }
    }
    file.flush().await.map_err(|e| {
        ApiError::Internal(format!("failed to flush {}: {e}", path.display()))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_upload_name_strips_paths_and_requires_ext() {
        assert_eq!(
            sanitize_upload_name("base.apk", 0, &["apk"]).unwrap(),
            "base.apk"
        );
        assert_eq!(
            sanitize_upload_name("../../evil/base.apk", 0, &["apk"]).unwrap(),
            "base.apk"
        );
        assert_eq!(
            sanitize_upload_name("C:\\Users\\me\\app split (1).APK", 0, &["apk"]).unwrap(),
            "app_split__1_.APK"
        );
        assert_eq!(
            sanitize_upload_name(".hidden.apk", 0, &["apk"]).unwrap(),
            "hidden.apk"
        );
        assert_eq!(
            sanitize_upload_name("...", 3, &["apk"]).unwrap(),
            "upload_3.apk"
        );
        assert_eq!(
            sanitize_upload_name("gapps.zip", 0, &["zip", "apk"]).unwrap(),
            "gapps.zip"
        );
        let long = format!("{}.apk", "a".repeat(300));
        let safe = sanitize_upload_name(&long, 0, &["apk"]).unwrap();
        assert!(safe.len() <= 120);
        assert!(safe.ends_with(".apk"));
    }

    #[test]
    fn sanitize_upload_name_rejects_wrong_extensions() {
        for bad in ["base.apk.exe", "notes.txt", "base", "base.apks", ""] {
            let err = sanitize_upload_name(bad, 0, &["apk"]).unwrap_err();
            assert!(matches!(err, ApiError::BadRequest(_)), "for '{bad}': {err:?}");
        }
        // A .zip is not accepted where only .apk is allowed.
        assert!(sanitize_upload_name("gapps.zip", 0, &["apk"]).is_err());
    }

    #[test]
    fn parse_bool_accepts_common_spellings() {
        for t in ["true", "TRUE", "1", "yes", "on", " true "] {
            assert_eq!(parse_bool(t), Some(true), "{t}");
        }
        for f in ["false", "False", "0", "no", "off"] {
            assert_eq!(parse_bool(f), Some(false), "{f}");
        }
        assert_eq!(parse_bool("maybe"), None);
        assert_eq!(parse_bool(""), None);
    }
}
