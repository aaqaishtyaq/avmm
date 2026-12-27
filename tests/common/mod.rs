//! Shared harness for the fake-`cvd` / fake-`adb` end-to-end tests.
//!
//! Real Cuttlefish needs Linux + KVM, so these tests swap `cvd` and `adb` for POSIX shell
//! scripts and exercise the full HTTP API, state persistence, argument construction and
//! multipart uploads against a real axum server on an ephemeral loopback port.

#![allow(dead_code)]

use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use avmm::api;
use avmm::config::Settings;
use avmm::host::HostPolicy;
use avmm::manager::Manager;
use reqwest::StatusCode;
use serde_json::Value;

const FAKE_CVD: &str = r#"#!/bin/sh
# Fake `cvd` for avmm tests. State lives in <root>/fake-state next to the fakes dir.
state="$(cd "$(dirname "$0")/.." && pwd)/fake-state"
mkdir -p "$state"
log="$state/cvd.log"
printf '%s\n' "$*" >> "$log"
fail() { echo "$1" >&2; exit 1; }

cmd="$1"
case "$cmd" in
  help)
    echo "fake cvd help"
    exit 0
    ;;
  fetch)
    shift
    target=""
    build=""
    for a in "$@"; do
      case "$a" in
        --target_directory=*) target="${a#--target_directory=}" ;;
        --default_build=*) build="${a#--default_build=}" ;;
      esac
    done
    [ -n "$target" ] || fail "fetch: missing --target_directory"
    [ -n "$build" ] || fail "fetch: missing --default_build"
    [ -f "$state/fail_fetch" ] && fail "simulated fetch failure"
    mkdir -p "$target/bin" "$target/etc"
    echo "fake host tool" > "$target/bin/launch_cvd"
    chmod +x "$target/bin/launch_cvd"
    echo "{}" > "$target/fetcher_config.json"
    echo "fetch ok"
    exit 0
    ;;
  --group_name=*)
    group="${cmd#--group_name=}"
    sub="$2"
    groups="$state/groups"
    mkdir -p "$groups"
    case "$sub" in
      create)
        [ -f "$state/fail_create" ] && fail "simulated create failure"
        [ -e "$groups/$group" ] && fail "group $group already exists"
        printf '%s\n' "$*" > "$groups/$group"
        echo "create ok"
        exit 0
        ;;
      status)
        [ -e "$groups/$group" ] || fail "no matching instance group: $group"
        echo "[INFO fake-cvd] status for $group"
        printf '{"instances":[{"adb_port":6521,"adb_serial":"0.0.0.0:6521","instance_name":"cvd-1","status":"Running","web_access":"http://127.0.0.1:8888"}]}\n'
        exit 0
        ;;
      stop)
        [ -e "$groups/$group" ] || fail "no matching instance group: $group"
        echo "stop ok, group kept until removed"
        exit 0
        ;;
      suspend)
        [ -e "$groups/$group" ] || fail "no matching instance group: $group"
        [ -f "$state/fail_suspend" ] && fail "simulated suspend failure"
        echo "suspend ok"
        exit 0
        ;;
      resume)
        [ -e "$groups/$group" ] || fail "no matching instance group: $group"
        [ -f "$state/fail_resume" ] && fail "simulated resume failure"
        echo "resume ok"
        exit 0
        ;;
      remove)
        [ -e "$groups/$group" ] || fail "no matching instance group: $group"
        rm -f "$groups/$group"
        echo "remove ok"
        exit 0
        ;;
      *)
        fail "fake cvd: unsupported subcommand $sub"
        ;;
    esac
    ;;
  *)
    fail "fake cvd: unsupported invocation: $* (HOME=$HOME)"
    ;;
esac
"#;

const FAKE_ADB: &str = r#"#!/bin/sh
state="$(cd "$(dirname "$0")/.." && pwd)/fake-state"
mkdir -p "$state"
printf '%s\n' "$*" >> "$state/adb.log"
fail() { echo "$1" >&2; exit 1; }

if [ "$1" = "version" ]; then
  echo "Android Debug Bridge version 1.0.41 (fake)"
  exit 0
fi

[ "$1" = "-s" ] || fail "fake adb: expected -s <serial>, got: $*"
serial="$2"
shift 2

case "$1" in
  wait-for-device)
    exit 0
    ;;
  shell)
    shift
    if [ "$1" = "getprop" ] && [ "$2" = "sys.boot_completed" ]; then
      if [ -f "$state/never_boot" ]; then echo "0"; else echo "1"; fi
      exit 0
    fi
    if [ "$1" = "pm" ] && [ "$2" = "list" ] && [ "$3" = "packages" ]; then
      [ -f "$state/packages" ] && cat "$state/packages"
      exit 0
    fi
    fail "fake adb: unsupported shell command: $*"
    ;;
  install|install-multiple)
    sub="$1"
    shift
    for f in "$@"; do
      case "$f" in
        -*) continue ;;
      esac
      base=$(basename "$f")
      if [ -f "$state/fail_install" ]; then
        echo "Failure [INSTALL_FAILED_INVALID_APK: simulated for $base]"
        exit 1
      fi
      printf '%s %s\n' "$sub" "$base" >> "$state/installed"
    done
    echo "Success"
    exit 0
    ;;
  exec-out)
    if [ "$2" = "screencap" ] && [ "$3" = "-p" ]; then
      printf '\211PNG\r\n\032\nfake-png-bytes'
      exit 0
    fi
    fail "fake adb: unsupported exec-out: $*"
    ;;
  *)
    fail "fake adb: unsupported command: $*"
    ;;
esac
"#;

fn make_settings(root: &Path) -> Settings {
    let fakes = root.join("fakes");
    std::fs::create_dir_all(&fakes).unwrap();
    let cvd = fakes.join("cvd");
    let adb = fakes.join("adb");
    std::fs::write(&cvd, FAKE_CVD).unwrap();
    std::fs::write(&adb, FAKE_ADB).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cvd, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&adb, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    Settings {
        cvd_bin: cvd.display().to_string(),
        adb_bin: adb.display().to_string(),
        data_dir: root.join("data"),
        cvd_home: root.join("cvd-home"),
        default_build: "aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug".to_string(),
        default_gpu_mode: "guest_swiftshader".to_string(),
        default_cpus: 2,
        default_memory_mb: 4096,
        fetch_timeout: Duration::from_secs(20),
        launch_timeout: Duration::from_secs(20),
        boot_timeout: Duration::from_secs(15),
        command_timeout: Duration::from_secs(20),
        max_upload_bytes: 64 * 1024 * 1024,
        gms_bundle: None,
        host_policy: HostPolicy::TestFakes,
    }
}

pub struct TestEnv {
    tmp: tempfile::TempDir,
    pub settings: Settings,
    pub base_url: String,
    pub client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl TestEnv {
    pub async fn start() -> Self {
        Self::start_with(|_, _| {}).await
    }

    /// Build a fresh environment; `build(root, settings)` may adjust settings and create
    /// server-local files (e.g. a GMS bundle directory) under `root`.
    pub async fn start_with(build: impl FnOnce(&Path, &mut Settings)) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("fake-state")).unwrap();
        let mut settings = make_settings(&root);
        build(&root, &mut settings);
        let manager: Arc<Manager> = Manager::init(settings.clone()).await.expect("manager init");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let app = api::router(manager);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        Self {
            tmp,
            settings,
            base_url: format!("http://{addr}"),
            client,
            server,
        }
    }

    pub fn root(&self) -> &Path {
        self.tmp.path()
    }

    pub fn state_dir(&self) -> PathBuf {
        self.root().join("fake-state")
    }

    pub fn state_file(&self, name: &str) -> PathBuf {
        self.state_dir().join(name)
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    pub fn cvd_log(&self) -> String {
        std::fs::read_to_string(self.state_file("cvd.log")).unwrap_or_default()
    }

    pub fn adb_log(&self) -> String {
        std::fs::read_to_string(self.state_file("adb.log")).unwrap_or_default()
    }

    pub fn touch(&self, name: &str) {
        std::fs::write(self.state_file(name), b"1").unwrap();
    }

    pub fn untouch(&self, name: &str) {
        let _ = std::fs::remove_file(self.state_file(name));
    }

    pub fn write_state(&self, name: &str, content: &str) {
        std::fs::write(self.state_file(name), content).unwrap();
    }

    pub async fn create_device(&self, body: Value) -> Value {
        let res = self
            .client
            .post(self.url("/v1/devices"))
            .json(&body)
            .send()
            .await
            .expect("POST /v1/devices");
        let status = res.status();
        let text = res.text().await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "create failed: {text}");
        serde_json::from_str(&text).expect("create response JSON")
    }

    pub async fn get_json(&self, path: &str) -> (StatusCode, Value) {
        let res = self.client.get(self.url(path)).send().await.unwrap();
        let status = res.status();
        let text = res.text().await.unwrap();
        let value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("GET {path}: invalid JSON ({status}): {e}: {text}"));
        (status, value)
    }

    pub async fn delete_device(&self, id: &str) -> (StatusCode, Value) {
        let res = self
            .client
            .delete(self.url(&format!("/v1/devices/{id}")))
            .send()
            .await
            .unwrap();
        let status = res.status();
        let text = res.text().await.unwrap();
        (status, serde_json::from_str(&text).expect("delete JSON"))
    }

    /// POST multipart to `/v1/devices/{id}/apk`.
    pub async fn upload_apks(
        &self,
        id: &str,
        query: &str,
        files: &[(&str, Vec<u8>)],
        grant_field: Option<&str>,
    ) -> reqwest::Response {
        let mut form = reqwest::multipart::Form::new();
        if let Some(grant) = grant_field {
            form = form.text("grant_permissions", grant.to_string());
        }
        for (name, bytes) in files {
            form = form.part(
                "file",
                reqwest::multipart::Part::bytes(bytes.clone()).file_name(name.to_string()),
            );
        }
        self.client
            .post(self.url(&format!("/v1/devices/{id}/apk{query}")))
            .multipart(form)
            .send()
            .await
            .unwrap()
    }

    pub async fn upload_gms_zip(&self, id: &str, zip_name: &str, zip: Vec<u8>) -> reqwest::Response {
        let form = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(zip).file_name(zip_name.to_string()),
        );
        self.client
            .post(self.url(&format!("/v1/devices/{id}/gms")))
            .multipart(form)
            .send()
            .await
            .unwrap()
    }

    pub fn installed_lines(&self) -> Vec<String> {
        std::fs::read_to_string(self.state_file("installed"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub async fn json_body(res: reqwest::Response) -> (StatusCode, Value) {
    let status = res.status();
    let text = res.text().await.unwrap();
    let value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("invalid JSON from {status}: {e}: {text}"));
    (status, value)
}

// ---------------------------------------------------------------------------
// Synthetic APK / AXML builders
// ---------------------------------------------------------------------------

fn le16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn le32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// Minimal UTF-8 string pool chunk (test strings are short).
fn string_pool(strings: &[&str]) -> Vec<u8> {
    let mut data = Vec::new();
    let mut offsets = Vec::new();
    for s in strings {
        offsets.push(data.len() as u32);
        let units: Vec<u16> = s.encode_utf16().collect();
        assert!(units.len() < 0x80 && s.len() < 0x80);
        data.push(units.len() as u8);
        data.push(s.len() as u8);
        data.extend_from_slice(s.as_bytes());
        data.push(0);
    }
    while data.len() % 4 != 0 {
        data.push(0);
    }
    let header_size: usize = 28;
    let strings_start = header_size + offsets.len() * 4;
    let size = strings_start + data.len();
    let mut out = Vec::new();
    le16(&mut out, 0x0001); // RES_STRING_POOL_TYPE
    le16(&mut out, header_size as u16);
    le32(&mut out, size as u32);
    le32(&mut out, strings.len() as u32);
    le32(&mut out, 0); // styleCount
    le32(&mut out, 0x100); // UTF-8 flag
    le32(&mut out, strings_start as u32);
    le32(&mut out, 0); // stylesStart
    for o in &offsets {
        le32(&mut out, *o);
    }
    out.extend_from_slice(&data);
    out
}

fn start_element(name_idx: u32, attrs: &[(u32, u32)]) -> Vec<u8> {
    let size = 36 + 20 * attrs.len();
    let mut out = Vec::new();
    le16(&mut out, 0x0102); // RES_XML_START_ELEMENT_TYPE
    le16(&mut out, 16); // headerSize
    le32(&mut out, size as u32);
    le32(&mut out, 1); // lineNumber
    le32(&mut out, 0xFFFF_FFFF); // comment
    le32(&mut out, 0xFFFF_FFFF); // attrExt.ns
    le32(&mut out, name_idx);
    le16(&mut out, 20); // attributeStart
    le16(&mut out, 20); // attributeSize
    le16(&mut out, attrs.len() as u16);
    le16(&mut out, 0); // idIndex
    le16(&mut out, 0); // classIndex
    le16(&mut out, 0); // styleIndex
    for (name, value) in attrs {
        le32(&mut out, 0xFFFF_FFFF); // no namespace
        le32(&mut out, *name);
        le32(&mut out, *value); // rawValue
        le16(&mut out, 8); // typedValue.size
        out.push(0); // res0
        out.push(0x03); // TYPE_STRING
        le32(&mut out, *value); // typedValue.data
    }
    out
}

/// Binary AndroidManifest.xml with `<manifest package="..." [split="..."]>`.
pub fn axml_manifest(package: &str, split: Option<&str>) -> Vec<u8> {
    let mut strings = vec!["package", package, "manifest"];
    let mut attrs = vec![(0u32, 1u32)];
    if let Some(split) = split {
        strings.push("split");
        strings.push(split);
        attrs.push((3, 4));
    }
    let pool = string_pool(&strings);
    let element = start_element(2, &attrs);
    let total = 8 + pool.len() + element.len();
    let mut out = Vec::new();
    le16(&mut out, 0x0003); // RES_XML_TYPE
    le16(&mut out, 8);
    le32(&mut out, total as u32);
    out.extend_from_slice(&pool);
    out.extend_from_slice(&element);
    out
}

pub fn apk_zip(package: &str, split: Option<&str>) -> Vec<u8> {
    zip_with_entries(&[("AndroidManifest.xml", axml_manifest(package, split))])
}

pub fn zip_with_entries(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored);
    for (name, data) in entries {
        writer.start_file(*name, opts).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

pub const EXPECTED_GMS: [&str; 3] = [
    "com.google.android.gms",
    "com.google.android.gsf",
    "com.android.vending",
];

pub fn packages_file(packages: &[&str]) -> String {
    let mut s = String::new();
    for p in packages {
        s.push_str("package:");
        s.push_str(p);
        s.push('\n');
    }
    s
}
