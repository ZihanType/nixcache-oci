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
use nixcache_core::Repository;
use rpassword::prompt_password;
use zeroize::Zeroizing;

use super::{ArtifactError, KEY_NAME, Key, Result, random, write_new};
use crate::{
    credentials::{self, CredentialError, attachment::LockedVault},
    inputs::{ArtifactSource, Inputs},
    options::args::auth::github,
};

const SERVICE: &str = "org.nixos.nixcache.artifacts";

fn decode(encoded: &[u8]) -> Result<Key> {
    let bytes = Zeroizing::new(
        STANDARD
            .decode(encoded.trim_ascii())
            .map_err(ArtifactError::Encoding)?,
    );
    let mut key = Key::default();
    if bytes.len() != key.len() {
        return Err(ArtifactError::KeyLength);
    }
    key.copy_from_slice(&bytes);
    Ok(key)
}

pub(super) fn selected(ctx: &Inputs, backup: Option<&Path>, silent_only: bool) -> Result<Key> {
    match (&ctx.artifact_key, backup) {
        (ArtifactSource::File(file), None) => decode(&Zeroizing::new(fs::read(file)?)),
        (ArtifactSource::Stored, None) if silent_only => silent(),
        (ArtifactSource::Stored, None) => load(),
        (ArtifactSource::Unspecified, Some(path)) if !silent_only => local(Some(path)),
        _ => Err(ArtifactError::KeySource),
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
            return Err(ArtifactError::Dialog);
        }
        let mut value =
            String::from_utf8(output.stdout).map_err(ArtifactError::PasswordEncoding)?;
        if value.ends_with('\n') {
            value.pop();
        }
        if value.is_empty() {
            return Err(ArtifactError::EmptyPassword);
        }
        return Ok(SecretString::from(value));
    }
    let value = Zeroizing::new(prompt_password("请输入加密备份密码：")?);
    if value.is_empty() {
        return Err(ArtifactError::EmptyPassword);
    }
    if confirm && value != Zeroizing::new(prompt_password("请再次输入备份密码：")?) {
        return Err(ArtifactError::PasswordMismatch);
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
        .ok_or(ArtifactError::KeyPipe)?
        .write_all(encoded.as_bytes());
    let status = child.wait()?;
    result?;
    if !status.success() {
        return Err(ArtifactError::WriteKey);
    }
    Ok(())
}

trait KeyStore {
    async fn read(&self) -> Result<Option<Key>>;
    async fn insert_only(&self, key: &Key) -> Result<()>;
}

impl KeyStore for LockedVault {
    async fn read(&self) -> Result<Option<Key>> {
        self.lookup(SERVICE, KEY_NAME)
            .await
            .map_err(ArtifactError::Load)?
            .map(|raw| decode(&raw))
            .transpose()
    }

    async fn insert_only(&self, key: &Key) -> Result<()> {
        let encoded = Zeroizing::new(STANDARD.encode(key.as_ref()));
        self.insert(SERVICE, KEY_NAME, encoded.as_bytes()).await?;
        Ok(())
    }
}

/// 只有确认不存在才调用生成函数。导入相同的备份时保留本地条目的访问控制。
enum Install<'a> {
    Initialize(&'a Path),
    Import(Key),
}

async fn install(store: &impl KeyStore, operation: Install<'_>) -> Result<Key> {
    let initializing = matches!(operation, Install::Initialize(_));
    let existing = store.read().await?;
    let key = match (operation, existing) {
        (Install::Initialize(_), Some(_)) => return Err(ArtifactError::BackupExists),
        (Install::Initialize(backup), None) => make_backup(backup)?,
        (Install::Import(key), Some(current)) if current == key => return Ok(current),
        (Install::Import(_), Some(_)) => return Err(ArtifactError::VaultConflict),
        (Install::Import(key), None) => key,
    };
    let duplicate = match store.insert_only(&key).await {
        Ok(()) => false,
        Err(ArtifactError::Vault(CredentialError::Duplicate)) => true,
        Err(error) => return Err(error),
    };
    match store.read().await? {
        _ if initializing && duplicate => Err(ArtifactError::BackupExists),
        Some(current) if current == key => Ok(current),
        _ if duplicate => Err(ArtifactError::VaultConflict),
        _ => Err(ArtifactError::VaultMismatch),
    }
}

fn load() -> Result<Key> {
    let value = credentials::load(SERVICE, KEY_NAME).map_err(ArtifactError::Load)?;
    decode(&value)
}

pub(super) fn silent() -> Result<Key> {
    let value = credentials::load_silently(SERVICE, KEY_NAME).map_err(ArtifactError::SilentLoad)?;
    decode(&value)
}

fn publish(repo: &Repository, key: &Key, token: &str) -> Result<()> {
    let list = github(token)
        .args([
            "secret",
            "list",
            "--repo",
            repo.as_str(),
            "--json",
            "name",
            "--jq",
            ".[].name",
        ])
        .output()?;
    if !list.status.success() {
        return Err(ArtifactError::SecretList);
    }
    if String::from_utf8(list.stdout)?
        .lines()
        .any(|name| name == KEY_NAME)
    {
        return Err(ArtifactError::SecretExists);
    }
    let mut gh = github(token);
    gh.args(["secret", "set", KEY_NAME, "--repo", repo.as_str()]);
    pipe(gh, key)
}

fn from_backup(data: &[u8], password: SecretString) -> Result<Key> {
    let decoded =
        Zeroizing::new(decrypt(&Identity::new(password), data).map_err(ArtifactError::Backup)?);
    decode(&decoded)
}

fn make_backup(backup: &Path) -> Result<Key> {
    if backup.try_exists()? {
        return Err(ArtifactError::BackupExists);
    }
    let password = password(true)?;
    let key = Key::new(random()?);
    let encoded = Zeroizing::new(STANDARD.encode(key.as_ref()));
    let encrypted = encrypt(&Recipient::new(password.clone()), encoded.as_bytes())?;
    write_new(backup, &encrypted)?;
    if from_backup(&fs::read(backup)?, password)? != key {
        return Err(ArtifactError::BackupMismatch);
    }
    eprintln!("加密备份已回读验证。");
    Ok(key)
}

pub(super) async fn initialize(repo: &Repository, backup: &Path, token: &str) -> Result<()> {
    let store = LockedVault::acquire().await?;
    let key = install(&store, Install::Initialize(backup)).await?;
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

pub(super) async fn import(backup: &Path, publish_to: Option<(&Repository, &str)>) -> Result<()> {
    let key = local(Some(backup))?;
    let store = LockedVault::acquire().await?;
    let key = install(&store, Install::Import(key)).await?;
    if let Some((repo, token)) = publish_to {
        publish(repo, &key, token)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        io,
    };

    use super::*;

    struct Fake {
        reads: RefCell<VecDeque<Result<Option<Key>>>>,
        calls: RefCell<Vec<&'static str>>,
        duplicate: Cell<bool>,
    }
    impl Fake {
        fn new(reads: impl IntoIterator<Item = Result<Option<Key>>>) -> Self {
            Self {
                reads: RefCell::new(reads.into_iter().collect()),
                calls: RefCell::default(),
                duplicate: Cell::default(),
            }
        }
    }
    impl KeyStore for Fake {
        async fn read(&self) -> Result<Option<Key>> {
            self.calls.borrow_mut().push("read");
            self.reads.borrow_mut().pop_front().expect("意外的读取")
        }
        async fn insert_only(&self, _: &Key) -> Result<()> {
            self.calls.borrow_mut().push("insert");
            if self.duplicate.get() {
                return Err(CredentialError::Duplicate.into());
            }
            Ok(())
        }
    }
    fn fixture() -> Key {
        Key::new([11; 32])
    }

    #[tokio::test]
    async fn reading_errors_never_authorize_a_write() {
        for action in [
            Install::Initialize(Path::new("unused")),
            Install::Import(fixture()),
        ] {
            let store = Fake::new([Err(ArtifactError::Load(
                io::Error::from(io::ErrorKind::PermissionDenied).into(),
            ))]);
            assert!(matches!(
                install(&store, action).await,
                Err(ArtifactError::Load(_))
            ));
            assert_eq!(store.calls.into_inner(), ["read"]);
        }
        let invalid = decode(b"not a base64 key!").map(Some);
        let store = Fake::new([invalid]);
        assert!(matches!(
            install(&store, Install::Import(fixture())).await,
            Err(ArtifactError::Encoding(_))
        ));
        assert_eq!(store.calls.into_inner(), ["read"]);
    }

    #[tokio::test]
    async fn only_confirmed_absence_permits_creation() {
        let store = Fake::new([Ok(Some(fixture()))]);
        assert!(matches!(
            install(&store, Install::Initialize(Path::new("unused"))).await,
            Err(ArtifactError::BackupExists)
        ));
        assert_eq!(store.calls.into_inner(), ["read"]);
        for same in [true, false] {
            let store = Fake::new([Ok(Some(if same { fixture() } else { Key::new([8; 32]) }))]);
            let result = install(&store, Install::Import(fixture())).await;
            if same {
                assert!(result.is_ok());
            } else {
                assert!(matches!(result, Err(ArtifactError::VaultConflict)));
            }
            assert_eq!(store.calls.into_inner(), ["read"]);
        }
    }

    #[tokio::test]
    async fn creation_and_conflicts_require_rereading_the_same_identity() {
        for duplicate in [false, true] {
            for current in [Some(fixture()), Some(Key::new([9; 32])), None] {
                let same = current.as_ref() == Some(&fixture());
                let store = Fake::new([Ok(None), Ok(current)]);
                store.duplicate.set(duplicate);
                let result = install(&store, Install::Import(fixture())).await;
                assert_eq!(store.calls.into_inner(), ["read", "insert", "read"]);
                match (same, duplicate) {
                    (true, _) => assert!(result.is_ok()),
                    (false, true) => assert!(matches!(result, Err(ArtifactError::VaultConflict))),
                    (false, false) => assert!(matches!(result, Err(ArtifactError::VaultMismatch))),
                }
            }
        }
    }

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
