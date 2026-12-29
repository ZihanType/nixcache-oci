//! 只有 age 密文进入私有配置仓库。备份口令始终由用户在本机输入。
#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
use std::io::{IsTerminal, stdin};

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use age::{
    decrypt, encrypt,
    scrypt::{Identity, Recipient},
    secrecy::SecretString,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use nixcache_ghcr::canonical_repository;
use rpassword::prompt_password;
use zeroize::Zeroizing;

use super::{KEY_NAME, Key, Result, random, write_new};
use crate::{credentials, inputs::Inputs, options::args::auth::github};

const SERVICE: &str = "org.nixos.nixcache.artifacts";

fn decode(encoded: &[u8]) -> Result<Key> {
    let bytes = Zeroizing::new(
        STANDARD
            .decode(encoded.trim_ascii())
            .map_err(|_| "附件密钥编码错误")?,
    );
    let mut key = Key::default();
    if bytes.len() != key.len() {
        return Err("附件密钥长度错误".into());
    }
    key.copy_from_slice(&bytes);
    Ok(key)
}

pub(super) fn selected(ctx: &Inputs, backup: Option<&Path>, silent_only: bool) -> Result<Key> {
    match (&ctx.artifact_key_file, ctx.artifact_key_stored, backup) {
        (Some(file), false, None) => decode(&Zeroizing::new(fs::read(file)?)),
        (None, true, None) if silent_only => silent(),
        (None, true, None) => load(),
        (None, false, Some(path)) if !silent_only => local(Some(path)),
        _ => Err("请明确指定唯一的附件密钥来源".into()),
    }
}

fn password(confirm: bool) -> Result<SecretString> {
    #[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
    if !stdin().is_terminal() {
        // macOS 无控制终端时用系统隐藏对话框，结果只进入此进程的匿名管道。
        let script = r#"on run argv
            set answer to text returned of (display dialog "请设置或输入 artifact-key.age 的备份密码。请妥善保管，其他机器导入时需要它。" default answer "" with hidden answer with title "NixCache 加密备份" buttons {"取消", "继续"} default button "继续" cancel button "取消")
            if answer is "" then error number -128
            if item 1 of argv is "confirm" then
                set repeated to text returned of (display dialog "请再次输入相同的备份密码。" default answer "" with hidden answer with title "NixCache 确认密码" buttons {"取消", "确认"} default button "确认" cancel button "取消")
                considering case
                    if repeated is not answer then error number -128
                end considering
            end if
            return answer
        end run"#;
        let output = Command::new("/usr/bin/osascript")
            .args(["-e", script, if confirm { "confirm" } else { "open" }])
            .output()?;
        if !output.status.success() {
            return Err("已取消、两次密码不一致或系统对话框不可用".into());
        }
        let mut value = String::from_utf8(output.stdout).map_err(|_| "无法读取备份密码")?;
        if value.ends_with('\n') {
            value.pop();
        }
        if value.is_empty() {
            return Err("备份密码不能为空".into());
        }
        return Ok(SecretString::from(value));
    }
    let value = Zeroizing::new(prompt_password("请输入加密备份密码：")?);
    if value.is_empty() {
        return Err("备份密码不能为空".into());
    }
    if confirm && value != Zeroizing::new(prompt_password("请再次输入备份密码：")?) {
        return Err("两次密码不一致".into());
    }
    Ok(SecretString::from(value.as_str()))
}

fn pipe(mut command: Command, key: &Key) -> Result<()> {
    let encoded = Zeroizing::new(STANDARD.encode(key.as_ref()));
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let result = child
        .stdin
        .take()
        .ok_or("无法打开密钥输入管道")?
        .write_all(encoded.as_bytes());
    let status = child.wait()?;
    result?;
    if !status.success() {
        return Err("凭据写入失败，已保留加密备份".into());
    }
    Ok(())
}

fn save(key: &Key) -> Result<()> {
    let encoded = Zeroizing::new(STANDARD.encode(key.as_ref()));
    credentials::save(SERVICE, KEY_NAME, encoded.as_bytes())
}

fn load() -> Result<Key> {
    let value = credentials::load(SERVICE, KEY_NAME)
        .map_err(|_| "无法访问本机密钥，请用 --backup 指定加密备份")?;
    decode(&value)
}

pub(super) fn silent() -> Result<Key> {
    let value = credentials::load_silently(SERVICE, KEY_NAME)
        .map_err(|_| "无法无交互读取本机附件密钥，已停止")?;
    decode(&value)
}

fn publish(repo: &str, key: &Key, token: &str) -> Result<()> {
    let repo = canonical_repository(repo)?;
    let list = github(token)
        .args([
            "secret", "list", "--repo", &repo, "--json", "name", "--jq", ".[].name",
        ])
        .output()?;
    if !list.status.success() {
        return Err("无法确认目标仓库的 Secret 状态".into());
    }
    if String::from_utf8(list.stdout)?
        .lines()
        .any(|name| name == KEY_NAME)
    {
        return Err("目标仓库已存在附件密钥，拒绝覆盖".into());
    }
    let mut gh = github(token);
    gh.args(["secret", "set", KEY_NAME, "--repo", &repo]);
    pipe(gh, key)
}

fn from_backup(data: &[u8], password: SecretString) -> Result<Key> {
    let decoded = Zeroizing::new(
        decrypt(&Identity::new(password), data).map_err(|_| "备份密码错误或备份损坏")?,
    );
    decode(&decoded)
}

pub(super) fn initialize(repo: &str, backup: &Path, token: &str) -> Result<()> {
    canonical_repository(repo)?;
    if backup.try_exists()? || load().is_ok() {
        return Err("备份或本机密钥已存在，拒绝重新生成".into());
    }
    let password = password(true)?;
    let key = Key::new(random()?);
    let encoded = Zeroizing::new(STANDARD.encode(key.as_ref()));
    let encrypted = encrypt(&Recipient::new(password.clone()), encoded.as_bytes())?;
    write_new(backup, &encrypted)?;
    if from_backup(&fs::read(backup)?, password)? != key {
        return Err("加密备份回读失败".into());
    }
    eprintln!("加密备份已回读验证。");
    save(&key)?;
    if load()? != key {
        return Err("本机凭据回读失败".into());
    }
    eprintln!("本机凭据已回读验证。");
    publish(repo, &key, token)?;
    eprintln!("已写入目标仓库的附件 Secret。");
    Ok(())
}

pub(super) fn local(backup: Option<&Path>) -> Result<Key> {
    match backup {
        Some(path) => from_backup(&fs::read(path)?, password(false)?),
        None => load(),
    }
}

pub(super) fn import(backup: &Path, publish_to: Option<(&str, &str)>) -> Result<()> {
    let key = local(Some(backup))?;
    if let Ok(existing) = load()
        && existing != key
    {
        return Err("本机已有另一把附件密钥，拒绝覆盖".into());
    }
    save(&key)?;
    if let Some((repo, token)) = publish_to {
        publish(repo, &key, token)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_backup_requires_the_original_password() {
        let key = Key::new([23; 32]);
        let password = SecretString::from("fixture-only");
        let encrypted = encrypt(
            &Recipient::new(password.clone()),
            STANDARD.encode(key.as_ref()).as_bytes(),
        )
        .unwrap();
        assert!(from_backup(&encrypted, SecretString::from("wrong")).is_err());
        assert!(from_backup(&encrypted, password).unwrap() == key);
    }
}
