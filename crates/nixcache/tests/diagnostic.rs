//! 使用真实 CLI 和合成附件密钥核对本地、公开日志和解密后可见的内容。
use std::{fs, process::Command};

use base64::{Engine, engine::general_purpose::STANDARD};
use tempfile::tempdir;

#[test]
fn invalid_log_levels_are_argument_errors_even_in_actions() {
    for args in [
        vec!["list", "--log-level="],
        vec!["list", "--log-level", "1"],
        vec!["list", "--log-level", "private-module=trace"],
        vec!["--log-level=off", "list", "--log-level", "debug"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_nixcache"))
            .env("GITHUB_ACTIONS", "true")
            .args(&args)
            .args(["--repo", "owner/cache", "--all", "--github-token-stdin"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap().trim(),
            "命令行参数无效"
        );
    }
}

#[test]
fn log_level_only_changes_local_runtime_messages() {
    let directory = tempdir().unwrap();
    let invoke = |ci: bool, level: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nixcache"));
        cmd.current_dir(directory.path())
            .env("GITHUB_ACTIONS", ci.to_string())
            .env("RUST_LOG", "trace")
            .args([
                "list",
                "--repo",
                "owner/cache",
                "--flake-path",
                "private-input",
                "--attributes",
                "private-attribute",
                "--github-token-file",
                "missing-token",
            ]);
        // 路径解析失败发生在执行 Nix 或访问注册表之前。
        #[cfg(feature = "test-ghcr")]
        cmd.args(["--test-ghcr-port", "1"]);
        if let Some(level) = level {
            cmd.args(["--log-level", level]);
        }
        let result = cmd.output().unwrap();
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(result.stdout.is_empty());
        String::from_utf8(result.stderr).unwrap()
    };

    let failure = invoke(false, None);
    assert!(failure.contains("src/list.rs:"));
    for level in ["off", "error", "warn"] {
        assert_eq!(invoke(false, Some(level)), failure);
    }
    for level in ["info", "debug", "trace"] {
        let output = invoke(false, Some(level));
        let log = output.strip_suffix(&failure).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert!(log.contains("+08:00") && log.contains("INFO"));
        assert!(log.contains("ThreadId") && log.contains("查询 Flake 输出"));
        assert!(!log.contains("private") && !log.contains('\x1b'));
    }
    let public = invoke(true, None);
    assert_eq!(public.trim(), "GHCR 缓存操作失败");
    assert_eq!(invoke(true, Some("trace")), public);
}

#[test]
fn private_trace_survives_sealing_without_reaching_public_output() {
    let directory = tempdir().unwrap();
    let file = |name: &str| directory.path().join(name);
    let key = STANDARD.encode([21u8; 32]);
    fs::write(file("key"), &key).unwrap();
    let invoke = |ci: bool, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nixcache"))
            .current_dir(directory.path())
            .env("GITHUB_ACTIONS", ci.to_string())
            .env("GITHUB_REPOSITORY", "owner/ci")
            .env("GITHUB_RUN_ID", "101")
            .env("GITHUB_RUN_ATTEMPT", "2")
            .arg("artifact")
            .args(args)
            .args([
                "--repo",
                "owner/cache",
                "--run-repository",
                "owner/ci",
                "--run-id",
                "101",
                "--run-attempt",
                "2",
                "--artifact-key-file",
                "key",
            ])
            .output()
            .unwrap()
    };

    let missing = [
        "seal",
        "diagnostic",
        "private-missing",
        "out",
        "--diagnostic-output",
        "trace",
    ];
    let public = invoke(true, &missing);
    assert_eq!(public.status.code(), Some(1));
    assert!(public.stdout.is_empty());
    let warning = String::from_utf8(public.stderr).unwrap();
    assert_eq!(warning.trim(), "附件或凭据操作失败");
    let trace = fs::read_to_string(file("trace")).unwrap();
    assert!(trace.contains("src/artifact.rs:"));
    assert_eq!(trace.matches("src/command.rs:").count(), 2);
    assert!(!trace.contains(&key));

    let local = invoke(false, &missing[..4]);
    assert_eq!(local.status.code(), Some(1));
    assert_eq!(String::from_utf8(local.stderr).unwrap(), trace);

    let seal = invoke(
        true,
        &[
            "seal",
            "diagnostic",
            "trace",
            "sealed",
            "--diagnostic-output",
            "clean",
        ],
    );
    assert!(seal.status.success(), "{seal:?}");
    assert!(!file("clean").exists());
    assert!(
        !String::from_utf8_lossy(&fs::read(file("sealed")).unwrap()).contains("src/command.rs:")
    );
    let open = invoke(true, &["open", "diagnostic", "sealed", "plain"]);
    assert!(open.status.success(), "{open:?}");
    assert_eq!(fs::read_to_string(file("plain")).unwrap(), trace);

    // 解密到管道时保留原始字节，不能经文本日志追加换行或转义非 UTF-8 内容。
    let raw = b"\x00\xff\nplain";
    fs::write(file("binary"), raw).unwrap();
    assert!(
        invoke(true, &["seal", "diagnostic", "binary", "binary.enc"])
            .status
            .success()
    );
    let decrypted = Command::new(env!("CARGO_BIN_EXE_nixcache"))
        .current_dir(directory.path())
        .env("GITHUB_ACTIONS", "false")
        .args([
            "artifact",
            "decrypt",
            "binary.enc",
            "--artifact-key-file",
            "key",
            "--log-level",
            "trace",
        ])
        .output()
        .unwrap();
    assert!(decrypted.status.success(), "{decrypted:?}");
    assert_eq!(decrypted.stdout, raw);
    assert!(decrypted.stderr.is_empty());
}

#[test]
fn capture_seals_failed_log_proxy_and_observed_evidence_without_changing_status() {
    let dir = tempdir().unwrap();
    let file = |name: &str| dir.path().join(name);
    let key = STANDARD.encode([29u8; 32]);
    fs::write(file("key"), &key).unwrap();
    fs::write(file("log"), "private external output").unwrap();
    fs::write(
        file("capture-failure.json"),
        r#"{"stage":"reconcile","unproven":3}"#,
    )
    .unwrap();
    fs::write(file("nixcache-proxy.private"), "private retry").unwrap();
    fs::write(file("id"), "private-identity").unwrap();
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nixcache"))
            .current_dir(dir.path())
            .env("GITHUB_ACTIONS", "true")
            .env("GITHUB_REPOSITORY", "owner/ci")
            .env("GITHUB_RUN_ID", "101")
            .env("GITHUB_RUN_ATTEMPT", "2")
            .args(args)
            .args([
                "--system",
                "x86_64-linux",
                "--repo",
                "owner/cache",
                "--run-repository",
                "owner/ci",
                "--run-id",
                "101",
                "--run-attempt",
                "2",
                "--input-id-file",
                "id",
                "--artifact-key-file",
                "key",
            ])
            .output()
            .unwrap()
    };
    for duplicate in [false, true] {
        let result = invoke(&[
            "capture",
            "--build-session",
            ".",
            "--build-json",
            "absent",
            "--output-receipt",
            "receipt",
            "--diagnostic-key-file",
            "key",
            "--diagnostic-repo",
            "owner/cache",
            "--sealed-diagnostic-output",
            "./capture.enc",
            "--diagnostic-log",
            "log",
        ]);
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty());
        let message = String::from_utf8(result.stderr).unwrap();
        assert!(
            !message.contains("private")
                && !message.contains("reconcile")
                && !message.contains(&key)
        );
        assert_eq!(message.contains("无法加密附带诊断"), duplicate, "{message}");
    }
    assert!(file("nixcache-proxy.private").exists());
    assert!(file("nixcache-proxy.pending").exists());
    let open = invoke(&["artifact", "open", "diagnostic", "capture.enc", "plain"]);
    assert!(open.status.success(), "{open:?}");
    let plain = fs::read_to_string(file("plain")).unwrap();
    for item in [
        "private external output",
        "private retry",
        "src/command.rs:",
        r#""captureFailure":{"stage":"reconcile","unproven":3}"#,
    ] {
        assert!(plain.contains(item));
    }
    assert!(!plain.contains(&key));
}
