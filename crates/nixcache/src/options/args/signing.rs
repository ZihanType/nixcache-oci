use std::path::PathBuf;

use clap::Args;

/// 签名密钥文件参数组
#[derive(Args, Debug, Clone, Default)]
pub struct SigningKeyArgs {
    #[arg(long, help = "Path to signing key file")]
    pub signing_key_file: Option<PathBuf>,
}

impl SigningKeyArgs {
    /// 解析签名密钥文件路径
    /// `None` 表示未指定签名密钥文件，读取操作不需要这个输入。
    pub fn resolve_signing_key_file(&self) -> Option<PathBuf> {
        self.signing_key_file.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::SigningKeyArgs;

    #[cfg(unix)]
    #[test]
    fn signing_paths_keep_non_utf8_bytes() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let path = PathBuf::from(OsString::from_vec(b"/tmp/key-\xff".to_vec()));
        let args = SigningKeyArgs {
            signing_key_file: Some(path.clone()),
        };
        assert_eq!(args.resolve_signing_key_file(), Some(path));
    }

    #[test]
    fn test_signing_key_resolution() {
        let empty = SigningKeyArgs::default();
        assert_eq!(empty.resolve_signing_key_file(), None);

        let explicit = SigningKeyArgs {
            signing_key_file: Some(PathBuf::from("/etc/nix/secret.key")),
        };
        assert_eq!(
            explicit.resolve_signing_key_file(),
            Some(PathBuf::from("/etc/nix/secret.key"))
        );
    }
}
