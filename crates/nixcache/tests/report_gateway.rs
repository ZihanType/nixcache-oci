//! 运行真实 CLI，用隔离的 cf、gh 替身验证身份边界、退出码与报告文件。
use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

use nixcache_core::timestamp;
use serde_json::{Value, from_slice};
use tempfile::{TempDir, tempdir};
use time::UtcDateTime;

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
}

fn project() -> TempDir {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join(".env"), "CLOUDFLARE_API_TOKEN=unrelated").unwrap();
    fs::write(dir.path().join("cloudflare.config.ts"), "throw Error()").unwrap();
    script(&dir.path().join("gh"), r#"echo '{"artifacts":[]}'"#);
    dir
}

fn report(dir: &Path, kind: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nixcache"));
    cmd.env_clear()
        .env("PATH", dir)
        .env("PROJECT", dir)
        .current_dir(dir)
        .args(["report", kind, "--days", "1", "--html", "stats.html"]);
    cmd
}

fn json(output: &Output) -> Value {
    let result = from_slice(&output.stdout).unwrap();
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("private-marker"));
    }
    result
}

#[test]
fn delegates_identity_and_sql_to_noninteractive_cf_outside_project() {
    let dir = project();
    let path = dir.path();
    script(&path.join("gh"), "exit 1");
    script(
        &path.join("cf"),
        r#"
test "$#" = 5
test "$1 $2 $3 $4" = 'analytics-engine sql query --body'
case "$5" in
    *Asia/Shanghai*'SUM(_sample_interval)'*'FROM nixcache_gateway'*'FORMAT JSON') ;;
    *) exit 1 ;;
esac
test "$CI" = true
test ! -t 0
test ! -f .env
test ! -f cloudflare.config.ts
test "$CLOUDFLARE_AUTH_PROFILE" = fixture
test "$CLOUDFLARE_ACCOUNT_ID" = explicit-account
test "$CLOUDFLARE_API_TOKEN" = private-marker
echo private-marker >&2
echo '{"data":[{"day":"2026-12-24","source":"private","method":"GET","category":"archive","outcome":"redirect","requests":"2","millis":"9"}]}'
"#,
    );
    let out = report(path, "worker")
        .env("CLOUDFLARE_AUTH_PROFILE", "fixture")
        .env("CLOUDFLARE_ACCOUNT_ID", "explicit-account")
        .env("CLOUDFLARE_API_TOKEN", "private-marker")
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success());
    let data = json(&out);
    assert_eq!(data["worker"][0]["redirect"], 2.0);
    assert_eq!(data["worker"][0]["meanMs"], 4.5);
    let page = fs::read_to_string(path.join("stats.html")).unwrap();
    assert!(page.contains(r#""requests":2.0"#));
    assert!(!page.contains("private-marker"));
}

#[test]
fn empty_success_is_distinct_from_absent_and_failed() {
    let dir = project();
    let path = dir.path();
    script(&path.join("cf"), r#"echo '{"data":[]}'"#);
    let out = report(path, "worker").arg("--json").output().unwrap();
    assert!(out.status.success());
    let data = json(&out);
    assert!(data["worker"].as_array().unwrap().is_empty());
    assert!(data["issues"].as_array().unwrap().is_empty());
    assert!(path.join("stats.html").is_file());
    let terminal = report(path, "worker").output().unwrap();
    assert!(terminal.status.success());
    assert!(String::from_utf8_lossy(&terminal.stdout).contains("没有网关请求记录"));
    script(&path.join("cf"), r#": > "$PROJECT/called"; exit 1"#);
    for kind in ["uploads", "reuse", "retention"] {
        let out = report(path, kind).arg("--json").output().unwrap();
        assert!(out.status.success());
        assert!(json(&out).get("worker").is_none());
        assert!(!path.join("called").exists());
    }
}

#[test]
fn failure_preserves_last_worker_page_and_reports_safe_diagnostics() {
    let dir = project();
    let path = dir.path();
    let page = path.join("stats.html");
    let missing = report(path, "worker").arg("--json").output().unwrap();
    assert!(!missing.status.success());
    assert!(json(&missing)["issues"].to_string().contains("未找到 cf"));
    assert!(!page.exists());
    fs::write(&page, "last good report").unwrap();
    for body in [
        "echo 'No authentication token found. private-marker' >&2; exit 1",
        "echo 'private-marker' >&2; exit 1",
        "echo 'private-marker'",
        r#"echo '{"data":[{"day":"private-marker","method":"GET","category":"archive","source":"private","outcome":"redirect","requests":1,"millis":4}]}'"#,
        r#"echo '{"data":[{"day":"2026-12-24","method":"GET","category":"archive","source":"private","outcome":"redirect","requests":1,"millis":"NaN"}]}'"#,
        r#"echo '{"data":[{}]}'"#,
    ] {
        script(&path.join("cf"), body);
        let out = report(path, "worker").arg("--json").output().unwrap();
        assert!(!out.status.success());
        let data = json(&out);
        assert_eq!(data.get("worker"), Some(&Value::Null));
        assert!(!data["issues"].as_array().unwrap().is_empty());
        assert_eq!(fs::read_to_string(&page).unwrap(), "last good report");
    }
}

#[test]
fn overview_still_exports_available_data_when_cf_fails() {
    let dir = project();
    let path = dir.path();
    script(
        &path.join("cf"),
        "echo 'No authentication token found. private-marker' >&2; exit 1",
    );
    script(
        &path.join("gh"),
        &r#"
if test "$1" = api; then
    echo '{"artifacts":[{"name":"nixcache-upload-report-attempt-1","created_at":"$MEASURED_AT","expired":false,"workflow_run":{"id":1}}]}'
else
    for last do :; done
    echo '{"measuredAt":"$MEASURED_AT","uploads":{"bytes":12345,"complete":true}}' > "$last/upload-report.json"
fi
"#.replace("$MEASURED_AT", &timestamp::seconds_z(UtcDateTime::now())),
    );
    let out = report(path, "overview").arg("--json").output().unwrap();
    assert!(out.status.success());
    let data = json(&out);
    assert_eq!(data.get("worker"), Some(&Value::Null));
    assert_eq!(data["uploads"][0]["bytes"], 12345);
    assert!(data["issues"].to_string().contains("cf auth login"));
    let page = fs::read_to_string(path.join("stats.html")).unwrap();
    assert!(page.contains("cf auth login"));
    assert!(page.contains("12345"));
    assert!(!page.contains("private-marker"));
}
