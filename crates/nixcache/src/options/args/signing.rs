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
    pub fn resolve_signing_key_file(&self) -> Option<PathBuf> {
        self.signing_key_file
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
    }

    /// 解析为字符串形式（用于向下游传递）
    pub fn resolve_signing_key_str(&self) -> Option<String> {
        self.resolve_signing_key_file()
            .map(|p| p.to_string_lossy().to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::SigningKeyArgs;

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
