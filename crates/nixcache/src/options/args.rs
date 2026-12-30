/// clap 只接触原始字段。更新参数也须先解析成功，再整体替换已有业务值。
macro_rules! parsed_args {
    ($target:ty, $raw:ty) => {
        impl clap::Args for $target {
            fn augment_args(cmd: clap::Command) -> clap::Command {
                <$raw as clap::Args>::augment_args(cmd)
            }
            fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
                Self::augment_args(cmd)
            }
        }
        impl clap::FromArgMatches for $target {
            fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
                <$raw as clap::FromArgMatches>::from_arg_matches(matches)?.try_into()
            }
            fn update_from_arg_matches(
                &mut self,
                matches: &clap::ArgMatches,
            ) -> Result<(), clap::Error> {
                *self = Self::from_arg_matches(matches)?;
                Ok(())
            }
        }
    };
}
pub(crate) use parsed_args;

pub mod auth;
pub mod cache;
pub mod list;
pub mod oci;
pub mod selector;
pub mod server;
pub mod signing;

pub use auth::{AuthTokenArgs, ReadTokenArgs};
pub use cache::{CachePolicyArgs, DEFAULT_BASELINE_TTL, DEFAULT_UPSTREAM_CACHE};
pub use list::{ListArgs, OutputFormat};
pub use oci::OciTargetArgs;
pub use selector::CacheSelectorArgs;
pub use server::{DEFAULT_SERVER_LISTEN, DEFAULT_SERVER_PORT, ServerBindArgs};
pub use signing::SigningKeyArgs;
