//! End-to-end API tests against fake `cvd` / `adb` scripts (no Linux/KVM required).

mod common;

use std::time::Duration;

use avmm::device::DeviceState;
use avmm::manager::Manager;
use common::*;
use reqwest::StatusCode;
use serde_json::{json, Value};

fn cvd_lines(env: &TestEnv) -> Vec<String> {
    env.cvd_log().lines().map(str::to_string).collect()
}

fn adb_lines(env: &TestEnv) -> Vec<String> {
    env.adb_log().lines().map(str::to_string).collect()
}

fn adb_install_lines(env: &TestEnv) -> Vec<String> {
    env.adb_log()
        .lines()
        .filter(|l| l.contains(" install ") || l.contains(" install-multiple "))
        .map(str::to_string)
        .collect()
}

fn assert_error_envelope(value: &Value, code: &str) {
    assert_eq!(value["error"]["code"], code, "unexpected error body: {value}");
    assert!(
        value["error"]["message"].as_str().map(|m| !m.is_empty()).unwrap_or(false),
        "error message missing: {value}"
    );
}

#[tokio::test]
async fn create_list_delete_and_state_persistence() {
    let env = TestEnv::start().await;

    // healthz
    let (status, health) = env.get_json("/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["service"], "avmm");

    // prereqs / doctor (fake cvd + adb are found and runnable; Linux+KVM depends on host)
    let (status, prereqs) = env.get_json("/v1/prereqs").await;
    assert_eq!(status, StatusCode::OK);
    let checks = prereqs["checks"].as_array().expect("checks array");
    let names: Vec<&str> = checks.iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec!["linux", "kvm", "cvd", "adb", "data_dir", "cvd_home", "gms_bundle"]
    );
    let cvd_check = checks.iter().find(|c| c["name"] == "cvd").unwrap();
    assert_eq!(cvd_check["ok"], true, "cvd check failed: {cvd_check}");
    let adb_check = checks.iter().find(|c| c["name"] == "adb").unwrap();
    assert_eq!(adb_check["ok"], true, "adb check failed: {adb_check}");
    assert!(adb_check["detail"]
        .as_str()
        .unwrap()
        .contains("Android Debug Bridge version 1.0.41 (fake)"));
    assert_eq!(checks.iter().find(|c| c["name"] == "data_dir").unwrap()["ok"], true);
    assert_eq!(prereqs["platform"]["os"], std::env::consts::OS);
    assert!(prereqs["platform"]["default_build"]
        .as_str()
        .unwrap()
        .starts_with("aosp-android-latest-release/aosp_cf_"));
    assert!(prereqs["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("GMS")));

    // ---------------- create #1 with defaults ----------------
    let first = env.create_device(json!({})).await;
    let id1 = first["id"].as_str().unwrap().to_string();
    let group1 = first["group_name"].as_str().unwrap().to_string();
    let host1 = first["host_path"].as_str().unwrap().to_string();

    assert_eq!(first["state"], "running");
    assert_eq!(first["boot_completed"], true);
    assert_eq!(first["group_created"], true);
    assert_eq!(first["error"], Value::Null);
    assert_eq!(first["build"], "aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug");
    assert_eq!(first["gpu_mode"], "guest_swiftshader");
    assert_eq!(first["cpus"], 2);
    assert_eq!(first["memory_mb"], 4096);
    assert_eq!(first["snapshot_compatible"], false);
    assert_eq!(first["adb_serial"], "127.0.0.1:6521", "0.0.0.0 serial should be normalized to loopback");
    assert_eq!(first["product_path"].as_str().unwrap(), host1);
    assert_eq!(first["artifacts_dir"].as_str().unwrap(), host1);
    assert!(
        host1.starts_with(&env.settings.data_dir.join("artifacts").display().to_string()),
        "unexpected artifacts dir: {host1}"
    );
    // group name: avmm_<32 hex>, valid cvd group name
    assert!(group1.starts_with("avmm_"), "{group1}");
    assert_eq!(group1.len(), "avmm_".len() + 32, "{group1}");
    assert!(group1["avmm_".len()..].chars().all(|c| c.is_ascii_hexdigit()));
    for field in ["created_at", "updated_at", "ready_at"] {
        assert!(first[field].as_str().map(|s| !s.is_empty()).unwrap_or(false), "{field} missing: {first}");
    }
    for field in ["fetch_ms", "create_ms", "boot_ms", "total_ms"] {
        assert!(first["timings"][field].is_number(), "timings.{field} missing: {first}");
    }

    // cvd invocations for device #1
    let log = cvd_lines(&env);
    let fetch_lines: Vec<&String> = log.iter().filter(|l| l.starts_with("fetch ")).collect();
    assert_eq!(fetch_lines.len(), 1, "expected one fetch, log: {log:?}");
    assert_eq!(
        *fetch_lines[0],
        format!(
            "fetch --default_build=aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug --target_directory={host1}"
        )
    );
    let create1 = log
        .iter()
        .find(|l| l.starts_with(&format!("--group_name={group1} create")))
        .unwrap_or_else(|| panic!("no create line for {group1}: {log:?}"));
    assert_eq!(
        *create1,
        format!(
            "--group_name={group1} create --host_path={host1} --product_path={host1} --cpus=2 --memory_mb=4096 --gpu_mode=guest_swiftshader"
        ),
        "unexpected create args (selector must precede `create`, no snapshot flags by default)"
    );
    assert!(log.contains(&format!("--group_name={group1} status --print")));

    // adb invocations for device #1 (serial normalized to 127.0.0.1)
    let alog = adb_lines(&env);
    assert!(alog.contains(&"-s 127.0.0.1:6521 wait-for-device".to_string()), "{alog:?}");
    assert!(alog.contains(&"-s 127.0.0.1:6521 shell getprop sys.boot_completed".to_string()), "{alog:?}");

    // fetch side effects: artifacts + marker in the shared cache dir
    assert!(std::path::Path::new(&host1).join("bin/launch_cvd").is_file());
    let marker_path = std::path::Path::new(&host1).join(".avmm-fetch.json");
    let marker: Value = serde_json::from_str(&std::fs::read_to_string(&marker_path).unwrap()).unwrap();
    assert_eq!(marker["build"], "aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug");

    // ---------------- create #2: same build → cache hit, custom resources ----------------
    let second = env.create_device(json!({
        "name": "second",
        "cpus": 4,
        "memory_mb": 6144,
        "gpu_mode": "gfxstream"
    }))
    .await;
    let id2 = second["id"].as_str().unwrap().to_string();
    let group2 = second["group_name"].as_str().unwrap().to_string();
    assert_eq!(second["state"], "running");
    assert_eq!(second["name"], "second");
    assert_eq!(second["cpus"], 4);
    assert_eq!(second["memory_mb"], 6144);
    assert_eq!(second["gpu_mode"], "gfxstream");
    assert_eq!(second["host_path"].as_str().unwrap(), host1);
    assert_ne!(group2, group1);
    let log = cvd_lines(&env);
    assert_eq!(
        log.iter().filter(|l| l.starts_with("fetch ")).count(),
        1,
        "second device with same build must reuse cached artifacts: {log:?}"
    );
    assert!(log.contains(&format!(
        "--group_name={group2} create --host_path={host1} --product_path={host1} --cpus=4 --memory_mb=6144 --gpu_mode=gfxstream"
    )));

    // ---------------- create #3: snapshot-compatible flags ----------------
    let third = env.create_device(json!({"snapshot_compatible": true})).await;
    let id3 = third["id"].as_str().unwrap().to_string();
    let group3 = third["group_name"].as_str().unwrap().to_string();
    assert_eq!(third["state"], "running");
    assert_eq!(third["snapshot_compatible"], true);
    assert_eq!(third["gpu_mode"], "guest_swiftshader");
    let log = cvd_lines(&env);
    let create3 = log
        .iter()
        .find(|l| l.starts_with(&format!("--group_name={group3} create")))
        .unwrap();
    assert!(
        create3.ends_with(
            "--cpus=2 --memory_mb=4096 --gpu_mode=guest_swiftshader --snapshot_compatible=true --enable_virtiofs=false --enable_usb=false"
        ),
        "snapshot flags missing: {create3}"
    );
    assert_eq!(
        log.iter().filter(|l| l.starts_with("fetch ")).count(),
        1,
        "snapshot device with same build must reuse cached artifacts"
    );

    // ---------------- validation errors (no new records created) ----------------
    let bad_requests: Vec<(Value, &str)> = vec![
        (json!({"build": "not-a-build"}), "invalid build"),
        (json!({"build": "branch/target;rm -rf /"}), "invalid build"),
        (json!({"snapshot_compatible": true, "gpu_mode": "gfxstream"}), "snapshot_compatible"),
        (json!({"cpus": 0}), "cpus"),
        (json!({"cpus": 1000}), "cpus"),
        (json!({"memory_mb": 1}), "memory_mb"),
        (json!({"gpu_mode": "bogus"}), "gpu_mode"),
        (json!({"host_path": "/definitely/missing/avmm-host"}), "host_path"),
        (json!({"product_path": "/tmp"}), "product_path requires host_path"),
        (json!({"gms_bundle": "/definitely/missing/avmm-gapps.zip"}), "gms_bundle"),
    ];
    for (body, needle) in &bad_requests {
        let res = env
            .client
            .post(env.url("/v1/devices"))
            .json(body)
            .send()
            .await
            .unwrap();
        let (status, value) = json_body(res).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body {body}: {value}");
        assert_error_envelope(&value, "bad_request");
        assert!(
            value["error"]["message"].as_str().unwrap().contains(needle),
            "body {body}: expected '{needle}' in {value}"
        );
    }

    // ---------------- list + get ----------------
    let (status, list) = env.get_json("/v1/devices").await;
    assert_eq!(status, StatusCode::OK);
    let devices = list["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 3);
    let ids: Vec<&str> = devices.iter().map(|d| d["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec![id1.as_str(), id2.as_str(), id3.as_str()]);

    let (status, fetched) = env.get_json(&format!("/v1/devices/{id2}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["name"], "second");
    let (status, missing) = env.get_json("/v1/devices/does-not-exist").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error_envelope(&missing, "not_found");

    // ---------------- delete #2: stop + remove group, record gone ----------------
    let (status, deleted) = env.delete_device(&id2).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["device_id"], id2);
    assert_eq!(deleted["group_name"], group2);
    assert_eq!(deleted["warnings"], json!([]));

    let log = cvd_lines(&env);
    let stop_idx = log
        .iter()
        .position(|l| *l == format!("--group_name={group2} stop"))
        .expect("stop was not invoked");
    let remove_idx = log
        .iter()
        .position(|l| *l == format!("--group_name={group2} remove"))
        .expect("remove was not invoked");
    assert!(stop_idx < remove_idx, "stop must precede remove: {log:?}");

    let (status, _missing) = env.get_json(&format!("/v1/devices/{id2}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, deleted_again) = env.delete_device(&id2).await;
    assert_error_envelope(&deleted_again, "not_found");
    let (_, list) = env.get_json("/v1/devices").await;
    assert_eq!(list["devices"].as_array().unwrap().len(), 2);

    // ---------------- persisted state ----------------
    let state_path = env.settings.state_file();
    let state: Value = serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["version"], 1);
    let persisted_ids: Vec<&str> = state["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap())
        .collect();
    assert_eq!(persisted_ids, vec![id1.as_str(), id3.as_str()]);

    // A fresh manager over the same data dir sees the same running devices.
    let reloaded = Manager::init(env.settings.clone()).await.unwrap();
    let reloaded_devices = reloaded.list().await;
    assert_eq!(reloaded_devices.len(), 2);
    let r1 = reloaded.get(&id1).await.expect("device 1 reloaded");
    assert_eq!(r1.state, DeviceState::Running);
    assert_eq!(r1.error, None);
    assert_eq!(r1.adb_serial.as_deref(), Some("127.0.0.1:6521"));
    assert_eq!(r1.name, None);
    assert!(reloaded.get(&id2).await.is_none());
    let r3 = reloaded.get(&id3).await.expect("device 3 reloaded");
    assert!(r3.snapshot_compatible);
    assert_eq!(r3.gms, None);
}

#[tokio::test]
async fn sideload_apks_groups_splits_and_reports_failures() {
    let env = TestEnv::start().await;
    let device = env.create_device(json!({})).await;
    let id = device["id"].as_str().unwrap().to_string();

    // 1. Single APK → `adb install -r -g <apk>`
    let (status, body) = json_body(
        env.upload_apks(&id, "", &[("hello-base.apk", apk_zip("com.example.hello", None))], None)
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["device_id"], id);
    assert_eq!(body["all_ok"], true);
    assert_eq!(body["grant_permissions"], true);
    assert_eq!(body["error"], Value::Null);
    let outcomes = body["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["package"], "com.example.hello");
    assert_eq!(outcomes[0]["method"], "install");
    assert_eq!(outcomes[0]["success"], true);
    assert_eq!(outcomes[0]["files"], json!(["hello-base.apk"]));
    assert!(outcomes[0]["output"].as_str().unwrap().contains("Success"));

    let installs = adb_install_lines(&env);
    assert_eq!(installs.len(), 1, "{installs:?}");
    assert!(
        installs[0].starts_with("-s 127.0.0.1:6521 install -r -g "),
        "{}",
        installs[0]
    );
    assert!(installs[0].ends_with("/hello-base.apk"), "{}", installs[0]);
    assert!(installs[0].contains("/data/tmp/apk-"), "{}", installs[0]);
    // The upload workspace is removed after the request.
    assert_eq!(
        std::fs::read_dir(env.settings.tmp_dir()).unwrap().count(),
        0,
        "temporary upload workspace was not cleaned up"
    );

    // 2. Split APK set (same package, two files) → a single `install-multiple`
    let (status, body) = json_body(
        env.upload_apks(
            &id,
            "",
            &[
                ("hello-base.apk", apk_zip("com.example.hello", None)),
                ("hello-config.apk", apk_zip("com.example.hello", Some("config.arm64_v8a"))),
            ],
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let outcomes = body["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["package"], "com.example.hello");
    assert_eq!(outcomes[0]["method"], "install-multiple");
    assert_eq!(outcomes[0]["files"], json!(["hello-base.apk", "hello-config.apk"]));
    let installs = adb_install_lines(&env);
    let split_line = installs.last().unwrap();
    assert!(
        split_line.starts_with("-s 127.0.0.1:6521 install-multiple -r -g "),
        "{split_line}"
    );
    assert!(
        split_line.contains("/hello-base.apk") && split_line.ends_with("/hello-config.apk"),
        "{split_line}"
    );

    // 3. grant_permissions via query string
    let (status, body) = json_body(
        env.upload_apks(
            &id,
            "?grant_permissions=false",
            &[("solo.apk", apk_zip("com.example.solo", None))],
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["grant_permissions"], false);
    let installs = adb_install_lines(&env);
    let solo_line = installs.last().unwrap();
    assert!(
        solo_line.starts_with("-s 127.0.0.1:6521 install -r "),
        "{solo_line}"
    );
    assert!(!solo_line.contains(" -g "), "{solo_line}");

    // 4. grant_permissions as a multipart form field overrides the query string
    let (status, body) = json_body(
        env.upload_apks(
            &id,
            "?grant_permissions=true",
            &[("field.apk", apk_zip("com.example.field", None))],
            Some("false"),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["grant_permissions"], false);
    let installs = adb_install_lines(&env);
    assert!(
        installs.last().unwrap().starts_with("-s 127.0.0.1:6521 install -r "),
        "{}",
        installs.last().unwrap()
    );
    assert!(!installs.last().unwrap().contains(" -g "));

    // 5. Invalid grant_permissions value → 400
    let (status, body) = json_body(
        env.upload_apks(
            &id,
            "",
            &[("x.apk", apk_zip("com.example.x", None))],
            Some("maybe"),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error_envelope(&body, "bad_request");
    assert!(body["error"]["message"].as_str().unwrap().contains("grant_permissions"));

    // 6. Two different packages in one request → two groups, two installs (in order)
    let (status, body) = json_body(
        env.upload_apks(
            &id,
            "",
            &[
                ("a.apk", apk_zip("com.example.aaa", None)),
                ("b.apk", apk_zip("com.example.bbb", None)),
            ],
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let outcomes = body["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0]["package"], "com.example.aaa");
    assert_eq!(outcomes[0]["method"], "install");
    assert_eq!(outcomes[1]["package"], "com.example.bbb");
    assert_eq!(outcomes[1]["method"], "install");

    // 7. Mixed: split group first-seen, then another package
    let (status, body) = json_body(
        env.upload_apks(
            &id,
            "",
            &[
                ("gms-base.apk", apk_zip("com.example.splitty", None)),
                ("other.apk", apk_zip("com.example.other", None)),
                ("gms-extra.apk", apk_zip("com.example.splitty", Some("config.en"))),
            ],
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let outcomes = body["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0]["package"], "com.example.splitty");
    assert_eq!(outcomes[0]["method"], "install-multiple");
    assert_eq!(outcomes[0]["files"], json!(["gms-base.apk", "gms-extra.apk"]));
    assert_eq!(outcomes[1]["package"], "com.example.other");
    assert_eq!(outcomes[1]["method"], "install");

    // 8. Wrong extension → 400, nothing installed
    let install_count_before = adb_install_lines(&env).len();
    let (status, body) = json_body(
        env.upload_apks(&id, "", &[("notes.txt", b"hello".to_vec())], None)
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error_envelope(&body, "bad_request");
    assert!(body["error"]["message"].as_str().unwrap().contains("unsupported upload filename"));
    assert_eq!(adb_install_lines(&env).len(), install_count_before);

    // 9. No files at all → 400
    let (status, body) = json_body(env.upload_apks(&id, "", &[], Some("true")).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error_envelope(&body, "bad_request");
    assert!(body["error"]["message"].as_str().unwrap().contains("no APK files"));

    // 10. Unknown device → 404
    let (status, body) = json_body(
        env.upload_apks(
            "no-such-device",
            "",
            &[("hello.apk", apk_zip("com.example.hello", None))],
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error_envelope(&body, "not_found");

    // 11. Path traversal in the client filename is neutralized
    let (status, body) = json_body(
        env.upload_apks(
            &id,
            "",
            &[("../../evil.apk", apk_zip("com.example.evil", None))],
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcomes"][0]["files"], json!(["evil.apk"]));
    let installs = adb_install_lines(&env);
    let evil_line = installs.last().unwrap();
    assert!(evil_line.ends_with("/evil.apk"), "{evil_line}");
    assert!(!evil_line.contains(".."), "{evil_line}");
    assert!(!env.root().join("evil.apk").exists());
    assert!(!env.settings.data_dir.join("evil.apk").exists());
    // Still only flat temporary workspaces under data/tmp.
    assert_eq!(std::fs::read_dir(env.settings.tmp_dir()).unwrap().count(), 0);

    // 12. adb failure → 502 with per-group detail; installs continue for other groups
    env.touch("fail_install");
    let (status, body) = json_body(
        env.upload_apks(
            &id,
            "",
            &[
                ("fail.apk", apk_zip("com.example.fail", None)),
                ("also.apk", apk_zip("com.example.also", None)),
            ],
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["all_ok"], false);
    let outcomes = body["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0]["success"], false);
    assert_eq!(outcomes[1]["success"], false);
    let error = body["error"].as_str().expect("error string");
    assert!(error.contains("com.example.fail"), "{error}");
    assert!(error.contains("INSTALL_FAILED_INVALID_APK"), "{error}");
    env.untouch("fail_install");

    // Service still healthy after a failed install
    let (status, _) = env.get_json("/healthz").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn gms_bundle_install_readiness_and_local_paths() {
    let env = TestEnv::start().await;
    let device = env.create_device(json!({})).await;
    let id = device["id"].as_str().unwrap().to_string();

    // Before any GMS bundle: live check reports all expected packages missing
    let (status, live) = env.get_json(&format!("/v1/devices/{id}/gms")).await;
    assert_eq!(status, StatusCode::OK, "{live}");
    assert_eq!(live["ready"], false);
    assert_eq!(live["detected_packages"], json!([]));
    assert_eq!(live["missing_packages"], json!(EXPECTED_GMS));
    assert_eq!(live["stored"], Value::Null);
    assert_eq!(live["total_packages_on_device"], 0);
    assert!(live["note"].as_str().unwrap().contains("ordinary user apps"));

    // Bundle with scrambled order, a split GMS core package and a non-APK file
    let bundle = zip_with_entries(&[
        ("readme.txt", b"not an apk".to_vec()),
        ("system/priv-app/Phonesky/Phonesky.apk", apk_zip("com.android.vending", None)),
        ("system/priv-app/GmsCore/GmsCore.apk", apk_zip("com.google.android.gms", None)),
        (
            "system/priv-app/GmsCore/GmsCore-extra.apk",
            apk_zip("com.google.android.gms", Some("config.arm64_v8a")),
        ),
        (
            "system/priv-app/GoogleServicesFramework/GoogleServicesFramework.apk",
            apk_zip("com.google.android.gsf", None),
        ),
        ("product/app/Other/Other.apk", apk_zip("com.example.other", None)),
    ]);
    env.write_state(
        "packages",
        &packages_file(&[
            "com.google.android.gms",
            "com.google.android.gsf",
            "com.android.vending",
            "com.example.other",
        ]),
    );

    let (status, body) = json_body(env.upload_gms_zip(&id, "gapps.zip", bundle).await).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["device_id"], id);
    assert_eq!(body["installed"], true);
    assert_eq!(body["ready"], true);
    assert_eq!(body["source"], "upload");
    assert_eq!(body["detected_packages"], json!(EXPECTED_GMS));
    assert_eq!(body["missing_packages"], json!([]));
    assert_eq!(body["expected_packages"], json!(EXPECTED_GMS));
    assert_eq!(body["error"], Value::Null);
    assert!(body["note"].as_str().unwrap().contains("do not get privileged permissions"));
    assert!(body["updated_at"].as_str().unwrap().contains('T'));

    let outcomes = body["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 4, "outcomes: {outcomes:?}");
    assert_eq!(outcomes[0]["package"], "com.google.android.gms");
    assert_eq!(outcomes[0]["method"], "install-multiple");
    assert_eq!(outcomes[0]["files"].as_array().unwrap().len(), 2);
    assert_eq!(outcomes[1]["package"], "com.google.android.gsf");
    assert_eq!(outcomes[1]["method"], "install");
    assert_eq!(outcomes[2]["package"], "com.android.vending");
    assert_eq!(outcomes[2]["method"], "install");
    assert_eq!(outcomes[3]["package"], "com.example.other");
    assert_eq!(outcomes[3]["method"], "install");
    for outcome in outcomes {
        assert_eq!(outcome["success"], true, "{outcome}");
    }

    // adb: GMS core installed first (as install-multiple, with -g), then GSF, Play Store, other
    let installs = adb_install_lines(&env);
    assert_eq!(installs.len(), 4, "{installs:?}");
    assert!(
        installs[0].starts_with("-s 127.0.0.1:6521 install-multiple -r -g "),
        "{}",
        installs[0]
    );
    assert!(
        installs[0].contains("GmsCore.apk") && installs[0].contains("GmsCore-extra.apk"),
        "{}",
        installs[0]
    );
    assert!(
        installs[1].starts_with("-s 127.0.0.1:6521 install -r -g ") && installs[1].contains("GoogleServicesFramework.apk"),
        "{}",
        installs[1]
    );
    assert!(installs[2].contains("Phonesky.apk"), "{}", installs[2]);
    assert!(installs[3].contains("Other.apk"), "{}", installs[3]);

    // The `pm list packages` readiness query happens after all installs
    let alog = adb_lines(&env);
    let last_install_idx = alog
        .iter()
        .rposition(|l| l.contains(" install ") || l.contains(" install-multiple "))
        .unwrap();
    let pm_idx = alog
        .iter()
        .rposition(|l| l == "-s 127.0.0.1:6521 shell pm list packages")
        .expect("pm list packages was not invoked");
    assert!(last_install_idx < pm_idx, "{alog:?}");

    // GET live status: ready + stored status reflected in the device record
    let (status, live) = env.get_json(&format!("/v1/devices/{id}/gms")).await;
    assert_eq!(status, StatusCode::OK, "{live}");
    assert_eq!(live["ready"], true);
    assert_eq!(live["detected_packages"], json!(EXPECTED_GMS));
    assert_eq!(live["missing_packages"], json!([]));
    assert_eq!(live["total_packages_on_device"], 4);
    assert_eq!(live["stored"]["source"], "upload");
    assert_eq!(live["stored"]["installed"], true);
    assert_eq!(live["stored"]["ready"], true);
    let (_, device_after) = env.get_json(&format!("/v1/devices/{id}")).await;
    assert_eq!(device_after["state"], "running");
    assert_eq!(device_after["gms"]["source"], "upload");
    assert_eq!(device_after["gms"]["ready"], true);

    // Local directory bundle via JSON body
    let local_dir = env.root().join("local-bundle");
    std::fs::create_dir_all(local_dir.join("nested")).unwrap();
    std::fs::write(local_dir.join("a.apk"), apk_zip("com.google.android.gms", None)).unwrap();
    std::fs::write(
        local_dir.join("nested/b.apk"),
        apk_zip("com.android.vending", None),
    )
    .unwrap();
    std::fs::write(local_dir.join("ignored.txt"), b"not an apk").unwrap();
    let res = env
        .client
        .post(env.url(&format!("/v1/devices/{id}/gms")))
        .json(&json!({"bundle_path": local_dir.display().to_string()}))
        .send()
        .await
        .unwrap();
    let (status, body) = json_body(res).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["installed"], true);
    assert_eq!(body["source"], format!("path:{}", local_dir.display()));
    let outcomes = body["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 2, "only .apk files should be installed: {outcomes:?}");
    assert_eq!(outcomes[0]["package"], "com.google.android.gms");
    assert_eq!(outcomes[1]["package"], "com.android.vending");

    // Local zip bundle via query parameter (empty body)
    let local_zip = env.root().join("local.zip");
    std::fs::write(
        &local_zip,
        zip_with_entries(&[
            ("gsf.apk", apk_zip("com.google.android.gsf", None)),
            ("../escape.apk", apk_zip("com.example.escape", None)),
        ]),
    )
    .unwrap();
    let res = env
        .client
        .post(env.url(&format!("/v1/devices/{id}/gms")))
        .query(&[("bundle_path", local_zip.to_str().unwrap())])
        .send()
        .await
        .unwrap();
    let (status, body) = json_body(res).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["installed"], true);
    assert_eq!(body["source"], format!("path:{}", local_zip.display()));
    let outcomes = body["outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 1, "unsafe zip entry must be skipped: {outcomes:?}");
    assert_eq!(outcomes[0]["package"], "com.google.android.gsf");
    assert!(!env.root().join("escape.apk").exists(), "zip traversal escaped the workspace");

    // No bundle specified and no server default → 400
    let res = env
        .client
        .post(env.url(&format!("/v1/devices/{id}/gms")))
        .send()
        .await
        .unwrap();
    let (status, body) = json_body(res).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error_envelope(&body, "bad_request");
    assert!(body["error"]["message"].as_str().unwrap().contains("no GMS bundle specified"));

    // Missing local path → 400
    let res = env
        .client
        .post(env.url(&format!("/v1/devices/{id}/gms")))
        .json(&json!({"bundle_path": "/definitely/missing/avmm-bundle.zip"}))
        .send()
        .await
        .unwrap();
    let (status, body) = json_body(res).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error_envelope(&body, "bad_request");

    // Zip with no APKs → 400
    let (status, body) = json_body(
        env.upload_gms_zip(&id, "empty.zip", zip_with_entries(&[("readme.txt", b"nope".to_vec())]))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("no .apk files"));

    // Failed installs → 502 report; live readiness reflects the device state (no packages)
    env.write_state("packages", "");
    env.touch("fail_install");
    let failed_zip = zip_with_entries(&[
        ("GmsCore.apk", apk_zip("com.google.android.gms", None)),
        ("Phonesky.apk", apk_zip("com.android.vending", None)),
    ]);
    let (status, body) = json_body(env.upload_gms_zip(&id, "gapps.zip", failed_zip).await).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["installed"], false);
    assert_eq!(body["ready"], false);
    assert_eq!(body["missing_packages"], json!(EXPECTED_GMS));
    assert_eq!(body["outcomes"].as_array().unwrap().len(), 2);
    assert!(body["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|o| o["success"] == false));
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("com.google.android.gms"), "{error}");
    assert!(error.contains("INSTALL_FAILED_INVALID_APK"), "{error}");
    env.untouch("fail_install");
    // The failed status is persisted on the record
    let (_, device_after) = env.get_json(&format!("/v1/devices/{id}")).await;
    assert_eq!(device_after["gms"]["installed"], false);
    assert_eq!(device_after["gms"]["ready"], false);

    // ---------------- create-time gms_bundle (server-local dir) ----------------
    env.write_state("packages", &packages_file(&EXPECTED_GMS));
    let with_gms = env
        .create_device(json!({"name": "gms-local", "gms_bundle": local_dir.display().to_string()}))
        .await;
    assert_eq!(with_gms["state"], "running");
    assert_eq!(with_gms["error"], Value::Null);
    assert_eq!(with_gms["gms"]["installed"], true);
    assert_eq!(with_gms["gms"]["ready"], true);
    assert_eq!(with_gms["gms"]["source"], format!("path:{}", local_dir.display()));
    assert_eq!(with_gms["gms"]["outcomes"].as_array().unwrap().len(), 2);

    // A missing create-time gms bundle is rejected up-front
    let res = env
        .client
        .post(env.url("/v1/devices"))
        .json(&json!({"gms_bundle": "/definitely/missing/avmm-bundle"}))
        .send()
        .await
        .unwrap();
    let (status, body) = json_body(res).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("gms_bundle"));

    // ---------------- server default --gms-bundle, used at create + POST /gms ----------------
    let env2 = TestEnv::start_with(|root, settings| {
        let bundle = root.join("default-bundle");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("gms.apk"), apk_zip("com.google.android.gms", None)).unwrap();
        std::fs::write(bundle.join("gsf.apk"), apk_zip("com.google.android.gsf", None)).unwrap();
        std::fs::write(bundle.join("vending.apk"), apk_zip("com.android.vending", None)).unwrap();
        settings.gms_bundle = Some(bundle);
    })
    .await;
    env2.write_state("packages", &packages_file(&EXPECTED_GMS));
    let dev2 = env2.create_device(json!({})).await;
    assert_eq!(dev2["state"], "running");
    assert_eq!(dev2["gms"]["installed"], true);
    assert_eq!(dev2["gms"]["ready"], true);
    assert_eq!(dev2["gms"]["outcomes"].as_array().unwrap().len(), 3);
    assert_eq!(
        dev2["gms"]["source"],
        format!("path:{}", env2.root().join("default-bundle").display())
    );

    // POST /gms with no body falls back to the server default bundle
    let id2 = dev2["id"].as_str().unwrap();
    let res = env2
        .client
        .post(env2.url(&format!("/v1/devices/{id2}/gms")))
        .send()
        .await
        .unwrap();
    let (status, body) = json_body(res).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["installed"], true);
    assert_eq!(
        body["source"],
        format!("path:{}", env2.root().join("default-bundle").display())
    );
    let (_, prereqs) = env2.get_json("/v1/prereqs").await;
    let gms_check = prereqs["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "gms_bundle")
        .unwrap();
    assert_eq!(gms_check["ok"], true, "{gms_check}");
    assert_eq!(gms_check["required"], false);
}

#[tokio::test]
async fn screenshot_async_create_and_failure_paths() {
    let env = TestEnv::start().await;
    let device = env.create_device(json!({})).await;
    let id = device["id"].as_str().unwrap().to_string();

    // ---------------- screenshot ----------------
    let res = env
        .client
        .get(env.url(&format!("/v1/devices/{id}/screenshot")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "image/png");
    let png = res.bytes().await.unwrap();
    assert_eq!(&png[..], b"\x89PNG\r\n\x1a\nfake-png-bytes");
    assert!(adb_lines(&env).contains(&"-s 127.0.0.1:6521 exec-out screencap -p".to_string()));
    let res = env
        .client
        .get(env.url("/v1/devices/no-such-device/screenshot"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // ---------------- async create (wait=false) ----------------
    let res = env
        .client
        .post(env.url("/v1/devices"))
        .json(&json!({"wait": false, "name": "async"}))
        .send()
        .await
        .unwrap();
    let (status, created) = json_body(res).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    assert_eq!(created["state"], "creating");
    assert_eq!(created["name"], "async");
    let async_id = created["id"].as_str().unwrap().to_string();

    let mut finished = Value::Null;
    for _ in 0..200 {
        let (status, value) = env.get_json(&format!("/v1/devices/{async_id}")).await;
        assert_eq!(status, StatusCode::OK);
        if value["state"] != "creating" {
            finished = value;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(finished["state"], "running", "async device never became running: {finished}");
    assert_eq!(finished["boot_completed"], true);
    assert!(finished["timings"]["total_ms"].is_number());
    assert_eq!(finished["adb_serial"], "127.0.0.1:6521");

    // ---------------- cvd create failure → 502 provision_failed ----------------
    env.touch("fail_create");
    let res = env
        .client
        .post(env.url("/v1/devices"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    let (status, err) = json_body(res).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{err}");
    assert_eq!(err["error"]["code"], "provision_failed");
    assert!(
        err["error"]["message"].as_str().unwrap().contains("simulated create failure"),
        "{err}"
    );
    let failed_id = err["error"]["device_id"].as_str().expect("device_id in error").to_string();
    let (status, failed) = env.get_json(&format!("/v1/devices/{failed_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(failed["state"], "failed");
    assert!(failed["error"].as_str().unwrap().contains("simulated create failure"));
    assert_eq!(failed["group_created"], false);
    assert_eq!(failed["host_path"].as_str().unwrap(), device["host_path"].as_str().unwrap());
    assert!(failed["timings"]["fetch_ms"].is_number());
    assert!(failed["timings"]["create_ms"].is_null());
    assert!(failed["timings"]["boot_ms"].is_null());
    assert!(failed["adb_serial"].is_null());

    // Non-running devices reject APK uploads / GMS / screenshots with 409 conflict
    let (status, conflict) = json_body(
        env.upload_apks(&failed_id, "", &[("a.apk", apk_zip("com.example.a", None))], None)
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_error_envelope(&conflict, "conflict");
    let res = env
        .client
        .get(env.url(&format!("/v1/devices/{failed_id}/screenshot")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let res = env
        .client
        .post(env.url(&format!("/v1/devices/{failed_id}/gms")))
        .json(&json!({"bundle_path": env.root().display().to_string()}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let (status, live) = env.get_json(&format!("/v1/devices/{failed_id}/gms")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{live}");

    // DELETE failed record succeeds without touching cvd (no group was created)
    let log_before = cvd_lines(&env).len();
    let (status, deleted) = env.delete_device(&failed_id).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["warnings"], json!([]));
    let log_after = cvd_lines(&env);
    assert_eq!(log_after.len(), log_before, "delete of never-created group must not invoke cvd");
    env.untouch("fail_create");

    // ---------------- boot timeout → failed + group cleaned up ----------------
    let env2 = TestEnv::start_with(|_, settings| {
        settings.boot_timeout = Duration::from_millis(700);
    })
    .await;
    env2.touch("never_boot");
    let res = env2
        .client
        .post(env2.url("/v1/devices"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    let (status, err) = json_body(res).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{err}");
    assert_eq!(err["error"]["code"], "provision_failed");
    assert!(
        err["error"]["message"].as_str().unwrap().contains("sys.boot_completed"),
        "{err}"
    );
    let failed_id = err["error"]["device_id"].as_str().unwrap().to_string();
    let (_, failed) = env2.get_json(&format!("/v1/devices/{failed_id}")).await;
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["group_created"], false, "group should have been cleaned up: {failed}");
    assert_eq!(failed["adb_serial"], "127.0.0.1:6521");
    assert!(failed["timings"]["create_ms"].is_number());
    assert!(failed["timings"]["boot_ms"].is_null());
    assert!(failed["timings"]["total_ms"].is_null());
    let group = failed["group_name"].as_str().unwrap().to_string();
    assert!(
        env2.cvd_log().lines().any(|l| l == format!("--group_name={group} remove")),
        "expected cleanup `cvd remove`: {}",
        env2.cvd_log()
    );
    // The failed fake group was really removed
    assert!(!env2.state_dir().join("groups").join(&group).exists());

    // DELETE the cleaned-up failed record: no extra cvd commands, no warnings
    let log_before = cvd_lines(&env2).len();
    let (status, deleted) = env2.delete_device(&failed_id).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["warnings"], json!([]));
    assert_eq!(cvd_lines(&env2).len(), log_before);

    // Server recovers: a new device boots normally using the cached artifacts
    env2.untouch("never_boot");
    let ok = env2.create_device(json!({})).await;
    assert_eq!(ok["state"], "running");
    assert_eq!(
        cvd_lines(&env2).iter().filter(|l| l.starts_with("fetch ")).count(),
        1,
        "failed first attempt should still have populated the artifact cache"
    );

    // ---------------- fetch failure → 502, cache marker not left behind ----------------
    let env3 = TestEnv::start().await;
    env3.touch("fail_fetch");
    let res = env3
        .client
        .post(env3.url("/v1/devices"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    let (status, err) = json_body(res).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{err}");
    assert_eq!(err["error"]["code"], "provision_failed");
    assert!(err["error"]["message"].as_str().unwrap().contains("simulated fetch failure"), "{err}");
    let artifacts_dir = env3
        .settings
        .artifacts_dir_for("aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug");
    assert!(
        !artifacts_dir.join(".avmm-fetch.json").exists(),
        "failed fetch must not leave a cache marker"
    );
    env3.untouch("fail_fetch");
    let recovered = env3.create_device(json!({})).await;
    assert_eq!(recovered["state"], "running");
    assert_eq!(
        cvd_lines(&env3).iter().filter(|l| l.starts_with("fetch ")).count(),
        2,
        "fetch must be retried after a failure"
    );
}

#[tokio::test]
async fn pause_resume_fork_and_persistence() {
    let env = TestEnv::start().await;
    let src = env
        .create_device(json!({
            "name": "primary",
            "cpus": 4,
            "memory_mb": 6144,
            "gpu_mode": "gfxstream"
        }))
        .await;
    let src_id = src["id"].as_str().unwrap().to_string();
    let src_group = src["group_name"].as_str().unwrap().to_string();
    let src_host = src["host_path"].as_str().unwrap().to_string();
    assert_eq!(src["forked_from"], Value::Null);
    assert_eq!(src["gms_bundle"], Value::Null);

    // ---------------- pause ----------------
    let res = env
        .client
        .post(env.url(&format!("/v1/devices/{src_id}/pause")))
        .send()
        .await
        .unwrap();
    let (status, paused) = json_body(res).await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["state"], "paused");
    assert_eq!(paused["boot_completed"], true);
    assert_eq!(paused["adb_serial"], "127.0.0.1:6521");
    assert_eq!(paused["error"], Value::Null);
    assert!(
        cvd_lines(&env).contains(&format!("--group_name={src_group} suspend")),
        "expected `cvd suspend`: {}",
        env.cvd_log()
    );

    // Paused devices reject adb-backed operations with 409 and a clear message.
    let res = env
        .client
        .get(env.url(&format!("/v1/devices/{src_id}/screenshot")))
        .send()
        .await
        .unwrap();
    let (status, err) = json_body(res).await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert_error_envelope(&err, "conflict");
    assert!(err["error"]["message"].as_str().unwrap().contains("paused"), "{err}");

    let (status, err) = json_body(
        env.upload_apks(
            &src_id,
            "",
            &[("a.apk", apk_zip("com.example.a", None))],
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert_error_envelope(&err, "conflict");
    assert!(err["error"]["message"].as_str().unwrap().contains("paused"), "{err}");

    let res = env
        .client
        .post(env.url(&format!("/v1/devices/{src_id}/gms")))
        .json(&json!({"bundle_path": env.root().display().to_string()}))
        .send()
        .await
        .unwrap();
    let (status, err) = json_body(res).await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert_error_envelope(&err, "conflict");

    let (status, err) = env.get_json(&format!("/v1/devices/{src_id}/gms")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert_error_envelope(&err, "conflict");

    // Pausing again → conflict.
    let (status, err) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{src_id}/pause")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert_error_envelope(&err, "conflict");
    assert!(err["error"]["message"].as_str().unwrap().contains("already paused"));

    // Resume failure → 502 upstream_error, device stays paused.
    env.touch("fail_resume");
    let (status, err) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{src_id}/resume")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{err}");
    assert_error_envelope(&err, "upstream_error");
    assert!(
        err["error"]["message"].as_str().unwrap().contains("simulated resume failure"),
        "{err}"
    );
    let (_, still) = env.get_json(&format!("/v1/devices/{src_id}")).await;
    assert_eq!(still["state"], "paused");
    env.untouch("fail_resume");

    // Paused state survives a manager reload.
    let reloaded = Manager::init(env.settings.clone()).await.unwrap();
    let reloaded_record = reloaded.get(&src_id).await.expect("device persisted");
    assert_eq!(reloaded_record.state, DeviceState::Paused);
    assert_eq!(reloaded_record.forked_from, None);

    // Resume → running and adb works again.
    let (status, resumed) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{src_id}/resume")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["state"], "running");
    assert!(cvd_lines(&env).contains(&format!("--group_name={src_group} resume")));
    let res = env
        .client
        .get(env.url(&format!("/v1/devices/{src_id}/screenshot")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Resume when running → conflict.
    let (status, err) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{src_id}/resume")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert_error_envelope(&err, "conflict");
    assert!(err["error"]["message"].as_str().unwrap().contains("not paused"));

    // ---------------- fork (cold clone) ----------------
    let res = env
        .client
        .post(env.url(&format!("/v1/devices/{src_id}/fork")))
        .json(&json!({"name": "fork-1"}))
        .send()
        .await
        .unwrap();
    let (status, fork) = json_body(res).await;
    assert_eq!(status, StatusCode::CREATED, "{fork}");
    let fork_id = fork["id"].as_str().unwrap().to_string();
    let fork_group = fork["group_name"].as_str().unwrap().to_string();
    assert_eq!(fork["name"], "fork-1");
    assert_eq!(fork["state"], "running");
    assert_eq!(fork["forked_from"], src_id);
    assert_eq!(fork["build"], src["build"]);
    assert_eq!(fork["cpus"], 4);
    assert_eq!(fork["memory_mb"], 6144);
    assert_eq!(fork["gpu_mode"], "gfxstream");
    assert_eq!(fork["snapshot_compatible"], false);
    assert_eq!(fork["host_path"], src["host_path"]);
    assert_eq!(fork["product_path"], src["product_path"]);
    assert_eq!(fork["artifacts_dir"], src["artifacts_dir"]);
    assert_eq!(fork["gms_bundle"], Value::Null);
    assert_ne!(fork["group_name"], src_group);
    assert!(fork_group.starts_with("avmm_"));
    let log = cvd_lines(&env);
    assert!(
        log.contains(&format!(
            "--group_name={fork_group} create --host_path={src_host} --product_path={src_host} --cpus=4 --memory_mb=6144 --gpu_mode=gfxstream"
        )),
        "missing fork create args: {log:?}"
    );
    assert_eq!(
        log.iter().filter(|l| l.starts_with("fetch ")).count(),
        1,
        "fork must reuse the cached artifacts and not fetch again: {log:?}"
    );
    // Source device is untouched by the fork.
    let (_, src_after) = env.get_json(&format!("/v1/devices/{src_id}")).await;
    assert_eq!(src_after["state"], "running");
    assert_eq!(src_after["forked_from"], Value::Null);

    // Fork of a paused device with wait=false → 202 creating, then running.
    let (status, _) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{src_id}/pause")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let res = env
        .client
        .post(env.url(&format!("/v1/devices/{src_id}/fork")))
        .json(&json!({"wait": false}))
        .send()
        .await
        .unwrap();
    let (status, accepted) = json_body(res).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(accepted["state"], "creating");
    assert_eq!(accepted["name"], "primary fork");
    assert_eq!(accepted["forked_from"], src_id);
    let async_fork_id = accepted["id"].as_str().unwrap().to_string();

    let mut finished = Value::Null;
    for _ in 0..200 {
        let (_, value) = env.get_json(&format!("/v1/devices/{async_fork_id}")).await;
        if value["state"] != "creating" {
            finished = value;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(finished["state"], "running", "async fork never become running: {finished}");
    assert_eq!(finished["forked_from"], src_id);
    assert_eq!(finished["cpus"], 4);

    // ---------------- pause failures + deleting a paused fork ----------------
    env.touch("fail_suspend");
    let (status, err) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{fork_id}/pause")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{err}");
    assert_error_envelope(&err, "upstream_error");
    assert!(
        err["error"]["message"].as_str().unwrap().contains("simulated suspend failure"),
        "{err}"
    );
    let (_, unchanged) = env.get_json(&format!("/v1/devices/{fork_id}")).await;
    assert_eq!(unchanged["state"], "running", "failed pause must not change state");
    env.untouch("fail_suspend");

    let (status, paused_fork) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{fork_id}/pause")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{paused_fork}");
    assert_eq!(paused_fork["state"], "paused");
    let (status, deleted) = env.delete_device(&fork_id).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["warnings"], json!([]));
    let log = cvd_lines(&env);
    assert!(log.contains(&format!("--group_name={fork_group} stop")));
    assert!(log.contains(&format!("--group_name={fork_group} remove")));
    let (status, _) = env.get_json(&format!("/v1/devices/{fork_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // ---------------- fork error paths ----------------
    let (status, err) = json_body(
        env.client
            .post(env.url("/v1/devices/no-such-device/fork"))
            .json(&json!({}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{err}");
    assert_error_envelope(&err, "not_found");

    let res = env
        .client
        .post(env.url(&format!("/v1/devices/{src_id}/fork")))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    let (status, err) = json_body(res).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_error_envelope(&err, "bad_request");
    assert!(err["error"]["message"].as_str().unwrap().contains("invalid JSON"));

    env.touch("fail_create");
    let res = env
        .client
        .post(env.url("/v1/devices"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    let (status, err) = json_body(res).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{err}");
    assert_error_envelope(&err, "provision_failed");
    let failed_id = err["error"]["device_id"].as_str().unwrap().to_string();
    env.untouch("fail_create");
    let (status, err) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{failed_id}/fork")))
            .json(&json!({}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert_error_envelope(&err, "conflict");
    assert!(err["error"]["message"].as_str().unwrap().contains("failed"));
    let (status, err) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{failed_id}/pause")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert_error_envelope(&err, "conflict");
}

#[tokio::test]
async fn fork_preserves_snapshot_custom_paths_and_gms_bundle() {
    let env = TestEnv::start().await;

    // Snapshot-compatible device → fork copies the crosvm snapshot flags.
    let snap = env
        .create_device(json!({"name": "snap", "snapshot_compatible": true}))
        .await;
    assert_eq!(snap["snapshot_compatible"], true);
    let snap_id = snap["id"].as_str().unwrap();
    let (status, snap_fork) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{snap_id}/fork")))
            .json(&json!({"wait": false}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{snap_fork}");
    assert_eq!(snap_fork["snapshot_compatible"], true);
    assert_eq!(snap_fork["gpu_mode"], "guest_swiftshader");
    let snap_fork_id = snap_fork["id"].as_str().unwrap().to_string();
    let mut snap_fork_done = Value::Null;
    for _ in 0..200 {
        let (_, value) = env.get_json(&format!("/v1/devices/{snap_fork_id}")).await;
        if value["state"] != "creating" {
            snap_fork_done = value;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(snap_fork_done["state"], "running", "{snap_fork_done}");
    let snap_fork_group = snap_fork_done["group_name"].as_str().unwrap();
    let log = cvd_lines(&env);
    let snap_fork_create = log
        .iter()
        .find(|l| l.starts_with(&format!("--group_name={snap_fork_group} create")))
        .unwrap_or_else(|| panic!("missing create line for snapshot fork: {log:?}"));
    assert!(
        snap_fork_create
            .ends_with("--snapshot_compatible=true --enable_virtiofs=false --enable_usb=false"),
        "{snap_fork_create}"
    );

    // Custom host/product image paths and GMS bundle → carried over to the fork.
    let custom_host = env.root().join("custom-host");
    std::fs::create_dir_all(&custom_host).unwrap();
    let gms_dir = env.root().join("gapps");
    std::fs::create_dir_all(&gms_dir).unwrap();
    std::fs::write(
        gms_dir.join("GmsCore.apk"),
        apk_zip("com.google.android.gms", None),
    )
    .unwrap();
    env.write_state("packages", &packages_file(&EXPECTED_GMS));
    let src = env
        .create_device(json!({
            "name": "byo",
            "host_path": custom_host.display().to_string(),
            "gms_bundle": gms_dir.display().to_string()
        }))
        .await;
    assert_eq!(src["host_path"], custom_host.display().to_string());
    assert_eq!(src["product_path"], custom_host.display().to_string());
    assert_eq!(src["artifacts_dir"], Value::Null);
    assert_eq!(src["gms_bundle"], gms_dir.display().to_string());
    assert_eq!(src["gms"]["installed"], true);

    let fetch_count = cvd_lines(&env)
        .iter()
        .filter(|l| l.starts_with("fetch "))
        .count();
    assert_eq!(fetch_count, 1, "only the snapshot device should have fetched");
    let src_id = src["id"].as_str().unwrap();
    let (status, fork) = json_body(
        env.client
            .post(env.url(&format!("/v1/devices/{src_id}/fork")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{fork}");
    assert_eq!(fork["forked_from"], src_id);
    assert_eq!(fork["host_path"], custom_host.display().to_string());
    assert_eq!(fork["product_path"], custom_host.display().to_string());
    assert_eq!(fork["artifacts_dir"], Value::Null);
    assert_eq!(fork["gms_bundle"], gms_dir.display().to_string());
    assert_eq!(
        fork["gms"]["installed"], true,
        "fork should reinstall the configured GMS bundle: {fork}"
    );
    assert_eq!(fork["gms"]["outcomes"][0]["package"], "com.google.android.gms");
    let fork_group = fork["group_name"].as_str().unwrap();
    let log = cvd_lines(&env);
    assert!(log.contains(&format!(
        "--group_name={fork_group} create --host_path={} --product_path={} --cpus=2 --memory_mb=4096 --gpu_mode=guest_swiftshader",
        custom_host.display(),
        custom_host.display()
    )));
    assert_eq!(
        log.iter().filter(|l| l.starts_with("fetch ")).count(),
        fetch_count,
        "fork of a custom-image device must not run cvd fetch"
    );
}

#[tokio::test]
async fn ui_routes_and_config() {
    let env = TestEnv::start().await;

    let res = env.client.get(env.url("/")).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(res.headers()["cache-control"], "no-cache");
    let html = res.text().await.unwrap();
    assert!(html.contains("avmm"));
    assert!(html.contains("/assets/app.css"));
    assert!(html.contains("/assets/app.js"));
    assert!(html.contains("id=\"start-dialog\""));
    assert!(!html.contains("https://"), "UI must not reference external HTTPS assets");
    assert!(!html.contains("http://cdn"), "UI must not reference external HTTP assets");

    let res = env
        .client
        .get(env.url("/assets/app.css"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "text/css; charset=utf-8");
    let css = res.text().await.unwrap();
    assert!(css.contains("--paper"));
    assert!(css.contains(".phone"));
    assert!(css.contains("prefers-reduced-motion"));

    let res = env
        .client
        .get(env.url("/assets/app.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "text/javascript; charset=utf-8");
    let js = res.text().await.unwrap();
    for needle in ["/v1/devices", "/screenshot", "/fork", "/pause", "/resume", "/v1/config"] {
        assert!(js.contains(needle), "app.js missing {needle}");
    }

    let (status, config) = env.get_json("/v1/config").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(config["service"], "avmm");
    assert_eq!(config["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(config["defaults"]["build"], env.settings.default_build);
    assert_eq!(config["defaults"]["gpu_mode"], "guest_swiftshader");
    assert_eq!(config["defaults"]["cpus"], 2);
    assert_eq!(config["defaults"]["memory_mb"], 4096);
    let modes = config["gpu_modes"].as_array().unwrap();
    assert!(modes.contains(&json!("guest_swiftshader")));
    assert!(modes.contains(&json!("gfxstream")));
    assert_eq!(config["gms_bundle_configured"], false);
    assert_eq!(config["fork"]["mode"], "cold_clone");
    assert!(config["fork"]["description"].as_str().unwrap().contains("not copied"));
    assert_eq!(config["display"]["transport"], "adb_screencap_poll");
    assert_eq!(config["platform"]["os"], std::env::consts::OS);
    assert_eq!(config["limits"]["max_upload_bytes"], 64 * 1024 * 1024);

    // Unknown routes return the API error envelope instead of an empty 404.
    let (status, err) = env.get_json("/v1/does-not-exist").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error_envelope(&err, "not_found");
}

#[tokio::test]
async fn restart_marks_in_flight_devices_failed() {
    let env = TestEnv::start().await;
    let device = env.create_device(json!({})).await;
    let id = device["id"].as_str().unwrap().to_string();

    // Simulate a server crash while a device was still being provisioned.
    let state_path = env.settings.state_file();
    let mut state: Value = serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["version"], 1);
    state["devices"][0]["state"] = json!("creating");
    state["devices"][0]["group_created"] = json!(true);
    std::fs::write(&state_path, serde_json::to_string_pretty(&state).unwrap()).unwrap();

    let manager = Manager::init(env.settings.clone()).await.unwrap();
    let devices = manager.list().await;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id, id);
    assert_eq!(devices[0].state, DeviceState::Failed);
    assert!(
        devices[0].error.as_deref().unwrap().contains("service restarted"),
        "{:?}",
        devices[0].error
    );

    // The Failed state is persisted immediately by init.
    let persisted: Value = serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(persisted["devices"][0]["state"], "failed");
    assert_eq!(persisted["devices"][0]["group_created"], true);

    // Running devices survive restarts untouched.
    let mut state: Value = persisted;
    state["devices"][0]["state"] = json!("running");
    state["devices"][0]["group_created"] = json!(true);
    state["devices"][0]["error"] = Value::Null;
    std::fs::write(&state_path, serde_json::to_string_pretty(&state).unwrap()).unwrap();
    let manager = Manager::init(env.settings.clone()).await.unwrap();
    let devices = manager.list().await;
    assert_eq!(devices[0].state, DeviceState::Running);
    assert_eq!(devices[0].error, None);

    // A corrupt state file is a hard error instead of silently losing devices.
    std::fs::write(&state_path, "{not json").unwrap();
    assert!(Manager::init(env.settings.clone()).await.is_err());

    // Missing state file → empty start.
    std::fs::remove_file(&state_path).unwrap();
    let manager = Manager::init(env.settings.clone()).await.unwrap();
    assert!(manager.list().await.is_empty());
}

#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn host_guard_rejects_device_operations_before_spawning_tools() {
    use avmm::host::HostPolicy;

    let env = TestEnv::start_with(|_, settings| {
        settings.host_policy = HostPolicy::LinuxOnly;
    })
    .await;

    // Health/doctor still work, but neither fake binary is executed on non-Linux.
    let (status, prereqs) = env.get_json("/v1/prereqs").await;
    assert_eq!(status, StatusCode::OK);
    for name in ["cvd", "adb"] {
        let check = prereqs["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap();
        assert_eq!(check["ok"], false, "{check}");
        assert!(check["detail"].as_str().unwrap().contains("not executed"), "{check}");
    }
    assert_eq!(env.cvd_log(), "");
    assert_eq!(env.adb_log(), "");

    // Create is rejected with 501 before validation, persistence or tool execution.
    let res = env
        .client
        .post(env.url("/v1/devices"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    let (status, body) = json_body(res).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_error_envelope(&body, "unsupported_host");
    assert!(body["error"]["message"].as_str().unwrap().contains("requires Linux"));
    let (_, list) = env.get_json("/v1/devices").await;
    assert_eq!(list["devices"], json!([]));

    // Other device-tool actions fail fast with the same guard, before device lookup.
    for (method, path) in [
        (reqwest::Method::POST, "/v1/devices/nope/pause"),
        (reqwest::Method::POST, "/v1/devices/nope/resume"),
        (reqwest::Method::POST, "/v1/devices/nope/fork"),
        (reqwest::Method::DELETE, "/v1/devices/nope"),
        (reqwest::Method::GET, "/v1/devices/nope/screenshot"),
        (reqwest::Method::GET, "/v1/devices/nope/gms"),
        (reqwest::Method::POST, "/v1/devices/nope/gms"),
    ] {
        let res = env
            .client
            .request(method, env.url(path))
            .send()
            .await
            .unwrap();
        let (status, body) = json_body(res).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{path}: {body}");
        assert_error_envelope(&body, "unsupported_host");
    }

    assert!(!env.state_file("cvd.log").exists());
    assert!(!env.state_file("adb.log").exists());
    assert!(!env.settings.state_file().exists());
}
