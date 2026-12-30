//! 使用真实 CLI 和合成附件密钥核对本地、公开日志和解密后可见的内容。
use std::{fs, process::Command};

use base64::{Engine, engine::general_purpose::STANDARD};
use tempfile::tempdir;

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
    assert_eq!(trace.matches("src/main.rs:").count(), 2);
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
    assert!(!String::from_utf8_lossy(&fs::read(file("sealed")).unwrap()).contains("src/main.rs:"));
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
        ])
        .output()
        .unwrap();
    assert!(decrypted.status.success(), "{decrypted:?}");
    assert_eq!(decrypted.stdout, raw);
    assert!(decrypted.stderr.is_empty());
}
