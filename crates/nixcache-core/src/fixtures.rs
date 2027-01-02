//! 合法样本也通过生产构造入口。反例只修改待校验的输入。
use crate::{
    IndexEntryFields, NarDigest, NarInfoFields, NarInfoMeta, OriginMetadata, RunAttempt, RunId,
    StoreHash, SystemArch,
};

pub(crate) fn origin(run: u64, job: &str) -> OriginMetadata {
    OriginMetadata {
        run_id: RunId::try_from(run).unwrap(),
        run_attempt: RunAttempt::try_from(1).unwrap(),
        runner_id: "runner-a".parse().unwrap(),
        job_id: job.parse().unwrap(),
    }
}

pub(crate) fn fields(hash: &StoreHash, name: &str) -> IndexEntryFields {
    let digest =
        NarDigest::parse("sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0")
            .unwrap();
    IndexEntryFields {
        manifest: None,
        name: name.into(),
        system: Some(SystemArch::X86_64Linux),
        narinfo_meta: NarInfoMeta::try_from(NarInfoFields::new(
            format!("/nix/store/{hash}-{name}").parse().unwrap(),
            format!("{name}.nar.xz").parse().unwrap(),
            digest.as_str().parse().unwrap(),
        ))
        .unwrap(),
        nar_digest: digest,
        nar_size: 100.try_into().unwrap(),
        added: "2026-08-29T00:00:00Z".parse().unwrap(),
        origin: None,
    }
}
