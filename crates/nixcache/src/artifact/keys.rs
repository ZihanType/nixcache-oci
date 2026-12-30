//! 只有 age 密文进入私有配置仓库。备份口令始终由用户在本机输入。
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    str::from_utf8,
};

use age::{
    decrypt, encrypt,
    scrypt::{Identity, Recipient},
    secrecy::SecretString,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use error2::prelude::*;
use nixcache_core::{Repository, public_notice};
use zeroize::Zeroizing;

use super::{
    ArtifactError, KEY_NAME, Key, KeyOptions, Result,
    interaction::{Access, PasswordInput},
    random, write_new,
};

#[cfg(feature = "test-ghcr")]
use crate::fixtures;

use crate::{
    artifact::artifact_error,
    credentials::{self, CredentialError, attachment::LockedVault},
    inputs::{ArtifactSource, Inputs},
    options::args::auth::github,
    terminal::read_secret,
};

const SERVICE: &str = "org.nixos.nixcache.artifacts";

fn decode(encoded: &[u8]) -> Result<Key> {
    let bytes = Zeroizing::new(
        STANDARD
            .decode(encoded.trim_ascii())
            .context(artifact_error::Encoding2)?,
    );
    let mut key = Key::default();
    if bytes.len() != key.len() {
        return artifact_error::KeyLength2.fail();
    }
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn file(path: &Path) -> Result<Key> {
    decode(&Zeroizing::new(
        fs::read(path).context(artifact_error::Io2)?,
    ))
    .attach()
}

fn stored(access: &Access) -> Result<Key> {
    let value = match access {
        Access::Default => {
            credentials::load_default(SERVICE, KEY_NAME).context(artifact_error::Load2)?
        }
        Access::Silent => {
            credentials::load_silently(SERVICE, KEY_NAME).context(artifact_error::SilentLoad2)?
        }
        Access::Authorize => credentials::load(SERVICE, KEY_NAME).context(artifact_error::Load2)?,
    };
    decode(&value).attach()
}

pub(super) fn selected(ctx: &Inputs) -> Result<Key> {
    match &ctx.artifact_key {
        ArtifactSource::File(path) => file(path).attach(),
        ArtifactSource::Stored => stored(&Access::Default).attach(),
        ArtifactSource::Unspecified => artifact_error::KeySource2.fail(),
    }
}

pub(super) fn local(options: &KeyOptions) -> Result<Key> {
    match options {
        KeyOptions::File(path) => file(path).attach(),
        KeyOptions::Stored(access) => stored(access).attach(),
        KeyOptions::Backup(path, input) => read_backup(path, *input).attach(),
        KeyOptions::Unspecified => artifact_error::KeySource2.fail(),
    }
}

enum PasswordPrompt {
    Enter,
    Confirm,
}

impl PasswordPrompt {
    fn text(&self) -> &'static str {
        match self {
            Self::Enter => "请输入加密备份密码：",
            Self::Confirm => "请再次输入备份密码：",
        }
    }

    fn dialog(&self) -> Result<Zeroizing<String>> {
        #[cfg(feature = "test-ghcr")]
        let mut command = Command::new(
            fixtures::get()
                .test_dialog
                .as_ref()
                .filter(|path| path.is_absolute())
                .context(artifact_error::Dialog2)?,
        );

        #[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
        let mut command = Command::new("/usr/bin/osascript");

        #[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
        let mut command = Command::new("zenity");

        #[cfg(target_os = "macos")]
        {
            let script = r#"on run argv
            set answer to text returned of (display dialog (item 1 of argv) default answer "" with hidden answer with title "NixCache 加密备份" buttons {"取消", "继续"} default button "继续" cancel button "取消")
            return answer
        end run"#;
            command.args(["-e", script, self.text()]);
        }
        #[cfg(not(target_os = "macos"))]
        command.args(["--password", "--title=NixCache 加密备份"]);
        let output = command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context(artifact_error::Io2)?;
        let raw = Zeroizing::new(output.stdout);
        if !output.status.success() {
            return artifact_error::Dialog2.fail();
        }
        let value = from_utf8(&raw).context(artifact_error::PasswordEncoding2)?;
        Ok(Zeroizing::new(value.to_owned()))
    }

    fn password(&self, input: PasswordInput) -> Result<Zeroizing<String>> {
        let raw = match input {
            PasswordInput::Terminal => read_secret(self.text()).context(artifact_error::Prompt2)?,
            PasswordInput::Dialog => self.dialog().attach()?,
        };
        let value = raw.trim();
        if value.is_empty() {
            return artifact_error::EmptyPassword2.fail();
        }
        Ok(Zeroizing::new(value.to_owned()))
    }
}

fn password(input: PasswordInput, confirm: bool) -> Result<SecretString> {
    let value = PasswordPrompt::Enter.password(input).attach()?;
    if confirm && value != PasswordPrompt::Confirm.password(input).attach()? {
        return artifact_error::PasswordMismatch2.fail();
    }
    Ok(SecretString::from(value.as_str()))
}

fn pipe(mut command: Command, key: &Key) -> Result<()> {
    let encoded = Zeroizing::new(STANDARD.encode(key.as_ref()));
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .context(artifact_error::Io2)?;
    let result = child
        .stdin
        .take()
        .context(artifact_error::KeyPipe2)?
        .write_all(encoded.as_bytes());
    let status = child.wait().context(artifact_error::Io2)?;
    result.context(artifact_error::Io2)?;
    if !status.success() {
        return artifact_error::WriteKey2.fail();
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
            .context(artifact_error::Load2)?
            .map(|raw| decode(&raw).attach())
            .transpose()
    }

    async fn insert_only(&self, key: &Key) -> Result<()> {
        let encoded = Zeroizing::new(STANDARD.encode(key.as_ref()));
        self.insert(SERVICE, KEY_NAME, encoded.as_bytes())
            .await
            .context(artifact_error::Vault2)?;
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
    let existing = store.read().await.attach()?;
    let key = match (operation, existing) {
        (Install::Initialize(_), Some(_)) => return artifact_error::BackupExists2.fail(),
        (Install::Initialize(backup), None) => make_backup(backup).attach()?,
        (Install::Import(key), Some(current)) if current == key => return Ok(current),
        (Install::Import(_), Some(_)) => return artifact_error::VaultConflict2.fail(),
        (Install::Import(key), None) => key,
    };
    let duplicate = match store.insert_only(&key).await.attach() {
        Ok(()) => false,
        Err(ArtifactError::Vault {
            source: CredentialError::Duplicate { .. },
            ..
        }) => true,
        Err(error) => return Err(error),
    };
    let current = if duplicate {
        store.read().await.attach()?
    } else {
        store.read().await.context(artifact_error::VerifySaved2)?
    };
    match current {
        _ if initializing && duplicate => artifact_error::BackupExists2.fail(),
        Some(current) if current == key => Ok(current),
        _ if duplicate => artifact_error::VaultConflict2.fail(),
        _ => artifact_error::VaultMismatch2.fail(),
    }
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
        .output()
        .context(artifact_error::Io2)?;
    if !list.status.success() {
        return artifact_error::SecretList2.fail();
    }
    if String::from_utf8(list.stdout)
        .context(artifact_error::Utf82)?
        .lines()
        .any(|name| name == KEY_NAME)
    {
        return artifact_error::SecretExists2.fail();
    }
    let mut gh = github(token);
    gh.args(["secret", "set", KEY_NAME, "--repo", repo.as_str()]);
    pipe(gh, key).attach()
}

fn from_backup(data: &[u8], password: SecretString) -> Result<Key> {
    let decoded =
        Zeroizing::new(decrypt(&Identity::new(password), data).context(artifact_error::Backup2)?);
    decode(&decoded).attach()
}

fn make_backup(backup: &Path) -> Result<Key> {
    if backup.try_exists().context(artifact_error::Io2)? {
        return artifact_error::BackupExists2.fail();
    }
    let password = password(PasswordInput::Terminal, true).attach()?;
    let key = Key::new(random().attach()?);
    let encoded = Zeroizing::new(STANDARD.encode(key.as_ref()));
    let encrypted = encrypt(&Recipient::new(password.clone()), encoded.as_bytes())
        .context(artifact_error::Encrypt2)?;
    write_new(backup, &encrypted).attach()?;
    if from_backup(&fs::read(backup).context(artifact_error::Io2)?, password).attach()? != key {
        return artifact_error::BackupMismatch2.fail();
    }
    public_notice!("加密备份已回读验证。");
    Ok(key)
}

pub(super) async fn initialize(repo: &Repository, backup: &Path, token: &str) -> Result<()> {
    let store = LockedVault::acquire()
        .await
        .context(artifact_error::Vault2)?;
    let key = install(&store, Install::Initialize(backup))
        .await
        .attach()?;
    public_notice!("本机凭据已回读验证。");
    publish(repo, &key, token).attach()?;
    public_notice!("已写入目标仓库的附件 Secret。");
    Ok(())
}

fn read_backup(path: &Path, input: PasswordInput) -> Result<Key> {
    let data = fs::read(path).context(artifact_error::Io2)?;
    from_backup(&data, password(input, false).attach()?).attach()
}

pub(super) async fn import(backup: &Path, publish_to: Option<(&Repository, &str)>) -> Result<()> {
    let key = read_backup(backup, PasswordInput::Terminal).attach()?;
    let store = LockedVault::acquire()
        .await
        .context(artifact_error::Vault2)?;
    let key = install(&store, Install::Import(key)).await.attach()?;
    if let Some((repo, token)) = publish_to {
        publish(repo, &key, token).attach()?;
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
    use crate::credentials::credential_error;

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
                return Err(credential_error::Duplicate2
                    .build()
                    .context(artifact_error::Vault2));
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
            let store = Fake::new([Err(io::Error::from(io::ErrorKind::PermissionDenied)
                .context(credential_error::Io2)
                .context(artifact_error::Load2))]);
            assert!(matches!(
                install(&store, action).await,
                Err(ArtifactError::Load { .. })
            ));
            assert_eq!(store.calls.into_inner(), ["read"]);
        }
        let invalid = decode(b"not a base64 key!").map(Some);
        let store = Fake::new([invalid]);
        assert!(matches!(
            install(&store, Install::Import(fixture())).await,
            Err(ArtifactError::Encoding { .. })
        ));
        assert_eq!(store.calls.into_inner(), ["read"]);
    }

    #[tokio::test]
    async fn only_confirmed_absence_permits_creation() {
        let store = Fake::new([Ok(Some(fixture()))]);
        assert!(matches!(
            install(&store, Install::Initialize(Path::new("unused"))).await,
            Err(ArtifactError::BackupExists { .. })
        ));
        assert_eq!(store.calls.into_inner(), ["read"]);
        for same in [true, false] {
            let store = Fake::new([Ok(Some(if same { fixture() } else { Key::new([8; 32]) }))]);
            let result = install(&store, Install::Import(fixture())).await;
            if same {
                assert!(result.is_ok());
            } else {
                assert!(matches!(result, Err(ArtifactError::VaultConflict { .. })));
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
                    (false, true) => {
                        assert!(matches!(result, Err(ArtifactError::VaultConflict { .. })))
                    }
                    (false, false) => {
                        assert!(matches!(result, Err(ArtifactError::VaultMismatch { .. })))
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn failure_after_insert_reports_the_write() {
        let store = Fake::new([Ok(None), Err(artifact_error::KeyLength2.build())]);
        let result = install(&store, Install::Import(fixture())).await;
        assert!(matches!(result, Err(ArtifactError::VerifySaved { .. })));
        assert_eq!(store.calls.into_inner(), ["read", "insert", "read"]);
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
