// 仅供生命周期测试回拨合成数据，不给正式工具添加绕过时间检查的选项。
use std::{
    env,
    error::Error,
    io::{self, Read, Write},
};

use nixcache_core::UploadLedger;
use nixcache_ghcr::codec::{decode_metadata, encode_metadata};
use serde_json::{from_slice, to_writer};

fn main() -> Result<(), Box<dyn Error>> {
    let mut buf = Vec::new();
    io::stdin().read_to_end(&mut buf)?;
    match env::args().nth(1).as_deref() {
        Some("decode") => to_writer(io::stdout(), &decode_metadata::<UploadLedger>(&buf)?)?,
        Some("encode") => {
            let ledger: UploadLedger = from_slice(&buf)?;
            io::stdout().write_all(&encode_metadata(&ledger)?)?;
        }
        _ => return Err("expected encode or decode".into()),
    }
    Ok(())
}
