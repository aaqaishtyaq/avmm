//! Streaming multipart upload staging shared by the APK and GMS endpoints.
//!
//! Handlers choose which file extensions are accepted and interpret text fields;
//! this module enforces the cumulative upload budget, sanitizes client filenames
//! and writes each file part into `<workspace>/uploads/<index>/<name>`.

use std::path::{Path, PathBuf};

use axum::extract::multipart::{Field, Multipart};

use crate::error::ApiError;

/// Bytes accepted for one multipart request, tracked across all file parts.
pub struct UploadBudget {
    max_bytes: u64,
    used_bytes: u64,
}

impl UploadBudget {
    pub fn new(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
        }
    }

    pub fn account(&mut self, bytes: usize) -> Result<(), ApiError> {
        self.used_bytes = self
            .used_bytes
            .checked_add(bytes as u64)
            .ok_or_else(|| too_large(self.max_bytes))?;
        if self.used_bytes > self.max_bytes {
            return Err(too_large(self.max_bytes));
        }
        Ok(())
    }
}

fn too_large(max_bytes: u64) -> ApiError {
    ApiError::PayloadTooLarge(format!(
        "upload exceeds the configured limit of {} MiB",
        max_bytes / (1024 * 1024)
    ))
}

/// A file part saved under the request workspace.
#[derive(Debug, Clone)]
pub struct StagedFile {
    /// Zero-based part index, also used to isolate each file in its own directory.
    pub index: usize,
    /// Sanitized basename of the uploaded file.
    pub file_name: String,
    pub path: PathBuf,
}

/// One field from a multipart request after staging file parts to disk.
#[derive(Debug)]
pub enum UploadPart {
    File(StagedFile),
    Text { name: String, value: String },
}

/// Streams fields from a multipart request into a workspace.
pub struct UploadStaging {
    uploads_dir: PathBuf,
    allowed_exts: &'static [&'static str],
    budget: UploadBudget,
    next_index: usize,
}

impl UploadStaging {
    pub fn new(workspace: &Path, max_bytes: u64, allowed_exts: &'static [&'static str]) -> Self {
        Self {
            uploads_dir: workspace.join("uploads"),
            allowed_exts,
            budget: UploadBudget::new(max_bytes),
            next_index: 0,
        }
    }

    /// Read the next multipart field. File fields are validated and written to disk;
    /// text fields are returned to the caller for interpretation.
    pub async fn next_part(&mut self, multipart: &mut Multipart) -> Result<Option<UploadPart>, ApiError> {
        let mut field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => return Ok(None),
            Err(e) => {
                return Err(ApiError::BadRequest(format!(
                    "invalid multipart upload: {e}"
                )))
            }
        };
        let field_name = field.name().unwrap_or("").to_string();
        let Some(raw_file_name) = field.file_name().map(str::to_string) else {
            let value = field.text().await.map_err(|e| {
                ApiError::BadRequest(format!("invalid multipart field '{field_name}': {e}"))
            })?;
            return Ok(Some(UploadPart::Text {
                name: field_name,
                value,
            }));
        };

        let index = self.next_index;
        let file_name = sanitize_upload_name(&raw_file_name, index, self.allowed_exts)?;
        let dir = self.uploads_dir.join(format!("{index:03}"));
        tokio::fs::create_dir_all(&dir).await.map_err(|e| {
            ApiError::Internal(format!("failed to create upload dir {}: {e}", dir.display()))
        })?;
        let path = dir.join(&file_name);
        stream_field_to_file(&mut field, &path, &mut self.budget).await?;
        self.next_index += 1;
        Ok(Some(UploadPart::File(StagedFile {
            index,
            file_name,
            path,
        })))
    }
}

pub fn parse_bool(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Sanitize a client-supplied filename: strip any path components, keep only
/// `[A-Za-z0-9._+-]`, remove leading dots, require one of `allowed_exts`, and cap length.
pub fn sanitize_upload_name(
    raw: &str,
    index: usize,
    allowed_exts: &[&str],
) -> Result<String, ApiError> {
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

    let ext = Path::new(&name)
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

/// Stream a multipart field to `path`, charging each chunk to `budget`.
async fn stream_field_to_file(
    field: &mut Field<'_>,
    path: &Path,
    budget: &mut UploadBudget,
) -> Result<(), ApiError> {
    use tokio::io::AsyncWriteExt;

    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| ApiError::Internal(format!("failed to create {}: {e}", path.display())))?;
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                budget.account(chunk.len())?;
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
    fn upload_budget_accumulates_and_caps() {
        let mut budget = UploadBudget::new(10);
        assert!(budget.account(4).is_ok());
        assert!(budget.account(6).is_ok());
        let err = budget.account(1).unwrap_err();
        assert!(matches!(err, ApiError::PayloadTooLarge(_)), "got {err:?}");
    }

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
