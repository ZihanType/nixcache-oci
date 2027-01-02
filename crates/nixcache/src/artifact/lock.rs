//! 预热锁文件用独立密钥和已认证输入标识，跨尝试还原不能换用当前尝试。
use std::{fs, path::Path};

use error2::prelude::*;
use nixcache_core::{InputId, RunAttempt};
use zeroize::Zeroizing;

use super::{Context, Key, Purpose, Result, Run, artifact_error, open_context, seal, write_new};

fn key(path: &Path) -> Result<Key> {
    let bytes = Zeroizing::new(fs::read(path).context(artifact_error::Io2)?);
    let raw = bytes.trim_ascii();
    // 调用方把独立的 32 字节密钥按小写十六进制保存。
    if raw.len() != 64
        || !raw
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        return artifact_error::InvalidKey2.fail();
    }
    let mut key = Key::default();
    for (byte, pair) in key.iter_mut().zip(raw.as_chunks::<2>().0) {
        let text = str::from_utf8(pair).map_err(|_| artifact_error::InvalidKey2.build())?;
        *byte = u8::from_str_radix(text, 16).map_err(|_| artifact_error::InvalidKey2.build())?;
    }
    Ok(key)
}
pub(crate) fn save(
    run: &Run<'_>,
    file: &Path,
    identity: &InputId,
    raw: &[u8],
    path: &Path,
) -> Result<()> {
    let mut context = Context::current(run, Purpose::Inputs).attach()?;
    context.input = Some(identity.to_owned());
    let data = seal(&key(file).attach()?, &context, raw).attach()?;
    write_new(path, &data).attach()
}
pub(crate) fn restore(
    run: &Run<'_>,
    file: &Path,
    identity: &InputId,
    attempt: RunAttempt,
    path: &Path,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut expected = Context::current(run, Purpose::Inputs).attach()?;
    if expected.attempt < attempt {
        return artifact_error::Origin2.fail();
    }
    expected.attempt = attempt;
    expected.input = Some(identity.to_owned());
    let mut data = Zeroizing::new(fs::read(path).context(artifact_error::Io2)?);
    let (origin, raw) = open_context(&key(file).attach()?, &mut data).attach()?;
    if expected != origin {
        return artifact_error::Origin2.fail();
    }
    Ok(Zeroizing::new(raw.to_vec()))
}
