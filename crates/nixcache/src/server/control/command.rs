//! Nix 的真实 store、受信任配置和预取闭包均在执行主命令前核实。
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, Permissions},
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::Path,
    process::{Command as Native, ExitStatus, Output, Stdio},
    str,
};

use error2::prelude::*;
use nixcache_core::{PublicKey, StorePath, diagnostic, json::from_slice};
use serde::Deserialize;
use tempfile::tempdir;
use tokio::process::Command;

use super::{Choice, ControlError, Endpoint, Exec, control_error};
use crate::{delegated::Supervisor, diagnostic::render};

pub(super) fn passthrough(native: &Path, args: Vec<OsString>) -> Result<(), ControlError> {
    if !native.is_absolute() {
        return control_error::Invalid2 {
            field: "原生 Nix 绝对路径",
        }
        .fail();
    }
    Err(Native::new(native).args(args).exec()).context(control_error::Io2 {
        action: "执行原生 Nix",
    })
}

pub(super) fn protected(args: &[OsString]) -> bool {
    // 只读 Nix 命令前缀，不能把 --store daemon 的值当成子命令，也不读取被运行程序的参数。
    let mut args = args.iter();
    let mut parent = None;
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else {
            continue;
        };
        match arg {
            "--help" | "-h" | "--version" => return false,
            "--option" | "--arg" | "--argstr" | "--override-input" => {
                args.nth(1);
                continue;
            }
            "--store"
            | "--eval-store"
            | "--log-format"
            | "--system"
            | "--extra-experimental-features"
            | "--experimental-features"
            | "-I" => {
                args.next();
                continue;
            }
            flag if flag.starts_with('-') => continue,
            _ => {}
        }
        match (parent, arg) {
            (Some("flake"), "check")
            | (Some("profile"), "install" | "add" | "upgrade")
            | (None, "build" | "develop" | "shell" | "run" | "print-dev-env") => {
                return !matches!(args.next().and_then(|v| v.to_str()), Some("--help" | "-h"));
            }
            (None, "flake" | "profile") => parent = Some(arg),
            (Some(_), _)
            | (
                None,
                "eval" | "config" | "hash" | "store" | "daemon" | "path-info" | "log" | "registry"
                | "search" | "repl" | "copy",
            ) => return false,
            _ => {}
        }
    }
    false
}

fn store(args: &[OsString]) -> Result<Option<&OsStr>, ControlError> {
    let mut args = args.iter();
    let mut selected = None;
    let invalid = || {
        control_error::Invalid2 {
            field: "Nix store 参数",
        }
        .build()
    };
    while let Some(arg) = args.next() {
        let value = match arg.to_str() {
            Some("--store") => args.next().map(OsString::as_os_str).ok_or_else(invalid)?,
            Some("--option") => {
                let name = args.next().ok_or_else(invalid)?;
                let value = args.next().ok_or_else(invalid)?;
                if name != "store" {
                    continue;
                }
                value.as_os_str()
            }
            Some("--" | "-c" | "--command") => break,
            Some(value) if value.starts_with("--store=") => OsStr::new(&value["--store=".len()..]),
            _ => continue,
        };
        if value.is_empty() || selected.replace(value).is_some() {
            return Err(invalid());
        }
    }
    Ok(selected)
}

#[derive(Deserialize)]
struct StoreInfo {
    trusted: Option<bool>,
}

async fn auxiliary(cmd: &mut Command, name: &'static str) -> Result<Output, ControlError> {
    let out = cmd
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context(control_error::Io2 { action: name })?;
    if !out.status.success() {
        return control_error::Auxiliary2 {
            name,
            status: out.status,
        }
        .fail();
    }
    Ok(out)
}

fn text_path(path: &Path) -> Result<&str, ControlError> {
    path.to_str()
        .filter(|s| path.is_absolute() && !s.contains(['#', '\n', '\r']))
        .context(control_error::Invalid2 {
            field: "Nix 配置中的绝对路径",
        })
}

fn quote(path: &Path) -> Result<String, ControlError> {
    Ok(format!(
        "'{}'",
        text_path(path).attach()?.replace('\'', "'\\''")
    ))
}

impl Exec {
    pub(super) async fn require_trust(&self) -> Result<(), ControlError> {
        let native = &self.profile.native_nix;
        let mut cmd = Command::new(native);
        cmd.args(["store", "info", "--json"]);
        let path = Path::new(&self.command[0]);
        if (path == native || path.file_name() == Some(OsStr::new("nix")))
            && let Some(store) = store(&self.command[1..]).attach()?
        {
            cmd.arg("--store").arg(store);
        }
        let output = auxiliary(&mut cmd, "nix store info").await.attach()?;
        let info: StoreInfo = from_slice(&output.stdout).context(control_error::StoreInfo2)?;
        if info.trusted != Some(true) {
            return control_error::Trust2.fail();
        }
        Ok(())
    }

    async fn hook(&self, endpoint: &Endpoint) -> Result<String, ControlError> {
        // 钩子固化工具和认证文件路径，绝不把认证内容或用户命令写进 Nix store。
        let temp = tempdir().context(control_error::Io2 {
            action: "创建构建钩子目录",
        })?;
        let path = temp.path().join("nixcache-before-build");
        let exe = env::current_exe().context(control_error::Io2 {
            action: "定位个人代理程序",
        })?;
        let id = endpoint
            .base
            .rsplit('/')
            .next()
            .context(control_error::Invalid2 {
                field: "代理调用地址",
            })?;
        let program = format!(
            "#!/bin/sh\nexec {} before-build --netrc-file {} --port {} --invocation {id}\n",
            quote(&exe).attach()?,
            quote(&endpoint.netrc).attach()?,
            endpoint.port,
        );
        fs::write(&path, program)
            .and_then(|()| fs::set_permissions(&path, Permissions::from_mode(0o700)))
            .context(control_error::Io2 {
                action: "写入构建钩子",
            })?;
        let result = auxiliary(
            Command::new(&self.profile.native_nix)
                .args(["store", "add", "--mode", "nar"])
                .arg(path),
            "nix store add",
        )
        .await
        .attach()?;
        let name = str::from_utf8(&result.stdout).map_err(|_| {
            control_error::Invalid2 {
                field: "钩子路径编码",
            }
            .build()
        })?;
        Ok(text_path(Path::new(name.trim_end())).attach()?.to_owned())
    }

    fn child(&self, options: &str, program: &OsStr) -> Result<Command, ControlError> {
        let native_dir = self
            .profile
            .native_nix
            .parent()
            .context(control_error::Invalid2 {
                field: "原生 Nix 目录",
            })?;
        let mut path = native_dir.as_os_str().to_owned();
        path.push(":");
        path.push(env::var_os("PATH").unwrap_or_default());
        let mut cmd = if self.options.sudo {
            let mut elevated = Command::new("sudo");
            if self.options.non_interactive {
                elevated.arg("-n");
            }
            elevated
                .env_remove("NIX_CONFIG")
                .arg("env")
                .arg(format!("NIX_CONFIG={options}"))
                .arg(program);
            elevated
        } else {
            let mut config = env::var_os("NIX_CONFIG").unwrap_or_default();
            config.push("\n");
            config.push(options);
            let mut native = Command::new(program);
            native.env("NIX_CONFIG", config);
            native
        };
        cmd.env("PATH", path);
        Ok(cmd)
    }

    async fn closure(&self, options: &str, target: &str) -> Result<(), ControlError> {
        let nix = || {
            self.child(options, self.profile.native_nix.as_os_str())
                .attach()
        };
        let result = auxiliary(
            nix()?.args(["eval", "--raw", target, "--apply", "d: d.outPath"]),
            "nix eval",
        )
        .await
        .attach()?;
        // 输出是第三方原文，错误时不将其拼入诊断。
        let path = str::from_utf8(&result.stdout).map_err(|_| {
            control_error::Invalid2 {
                field: "预取输出路径编码",
            }
            .build()
        })?;
        let out = StorePath::parse(path.trim_end()).map_err(|_| {
            control_error::Invalid2 {
                field: "预取输出路径",
            }
            .build()
        })?;
        let verify = || {
            let mut cmd = nix()?;
            cmd.args(["path-info", "--offline", "--recursive"])
                .arg(&out);
            Ok::<_, ControlError>(cmd)
        };
        if let Err(error) = auxiliary(&mut verify()?, "nix path-info").await.attach() {
            diagnostic!("本机尚未核实输出闭包，尝试从上游复制。{}", render(&error));
            auxiliary(
                nix()?
                    .args(["copy", "--from", self.profile.upstream.as_str()])
                    .arg(&out),
                "nix copy",
            )
            .await
            .attach()?;
            auxiliary(&mut verify()?, "nix path-info").await.attach()?;
        }
        Ok(())
    }

    pub(super) async fn invoke(
        &self,
        key: &PublicKey,
        endpoint: Option<&Endpoint>,
        choice: Choice,
        status: &mut Option<ExitStatus>,
    ) -> Result<(), ControlError> {
        let mut options = format!(
            "extra-experimental-features = nix-command flakes\nrequire-sigs = true\nfallback = false\naccept-flake-config = false\nextra-trusted-public-keys = {key}"
        );
        if let Some(client) = endpoint {
            let suffix = if self.options.private_only {
                "/private"
            } else {
                ""
            };
            let hook = self.hook(client).await.attach()?;
            options.push_str(&format!(
                "\nsubstituters = {}{suffix}\nnetrc-file = {}\npre-build-hook = {hook}",
                client.base,
                text_path(&client.netrc).attach()?
            ));
        } else {
            options.push_str(&format!(
                "\nsubstituters = {}\nnetrc-file = /dev/null",
                self.profile.upstream
            ));
            if choice == Choice::Copy {
                // max-jobs 不能约束 preferLocalBuild，额外用必定失败的钩子阻止本地编译。
                options.push_str("\nmax-jobs = 0\nsandbox = true\nsandbox-fallback = false\nbuilders =\nallow-import-from-derivation = false\npre-build-hook = /usr/bin/false");
                for target in &self.options.require {
                    self.closure(&options, target)
                        .await
                        .context(control_error::Closure2)?;
                }
            }
        }
        let supervisor = Supervisor::new().context(control_error::Io2 {
            action: "安装受托命令信号处理",
        })?;
        let mut child = self
            .child(&options, &self.command[0])
            .attach()?
            .args(&self.command[1..])
            .kill_on_drop(true)
            .spawn()
            .context(control_error::Io2 {
                action: "启动受托命令",
            })?;
        let result = supervisor
            .wait(&mut child)
            .await
            .context(control_error::Io2 {
                action: "等待受托命令",
            })?;
        *status = Some(result);
        if result.success() {
            Ok(())
        } else {
            control_error::Command2 { status: result }.fail()
        }
    }
}
