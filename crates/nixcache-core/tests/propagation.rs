use std::{
    error::Error,
    fmt,
    future::Future,
    num::ParseIntError,
    pin::pin,
    sync::Barrier,
    task::{Context, Poll, Waker},
    thread,
};

use error2::{Location, prelude::*};
use nixcache_core::{EmptyPattern, Pattern};

#[derive(Debug)]
struct External(ParseIntError);

impl fmt::Display for External {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("外部读取失败")
    }
}

impl Error for External {
    /// `None` 表示按标准 Error 接口没有下层来源，此测试包装始终提供模拟来源。
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

#[derive(Debug, Error2)]
enum Failure {
    #[error2(display("读取输入失败"))]
    Read {
        source: External,
        backtrace: Backtrace,
    },
    #[error2(display("解析模式失败"))]
    Pattern { source: EmptyPattern },
    #[error2(display("缺少输入"))]
    Missing { backtrace: Backtrace },
}

// 宏展开处同时给出预期的文件、行和列。每个调用点只执行一次操作。
macro_rules! site {
    ($sites:expr, $value:expr, $method:ident($($arg:expr),*)) => {{
        $sites.push(Location::new(file!(), line!(), column!()));
        $value.$method($($arg),*)
    }};
}

fn locations(error: &Failure) -> Vec<String> {
    error
        .backtrace()
        .error_message()
        .lines()
        .filter_map(|line| line.strip_prefix("    at ").map(String::from))
        .collect()
}

fn require(input: Option<u8>, sites: &mut Vec<Location>) -> Result<u8, Failure> {
    site!(sites, input, context(Missing2))
}

fn forward(sites: &mut Vec<Location>) -> Result<u8, Failure> {
    site!(sites, require(None, sites), attach())
}

async fn run(sites: &mut Vec<Location>) -> Result<(), Failure> {
    let fetch = async |sites: &mut Vec<Location>| {
        let value = site!(sites, forward(sites), attach())?;
        Ok::<_, Failure>(value)
    };
    site!(sites, fetch(sites).await, attach())?;
    Ok(())
}

#[test]
fn root_tail_closure_and_await_have_one_frame_each() {
    let mut sites = Vec::new();
    let Poll::Ready(Err(error)) =
        pin!(run(&mut sites)).poll(&mut Context::from_waker(Waker::noop()))
    else {
        panic!("应立即返回缺省值错误")
    };
    let expected = sites
        .iter()
        .rev()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert_eq!(locations(&error), expected);
    assert_eq!(expected.len(), 4);
    assert_ne!(locations(&error.attach()), expected);
    let mut omitted = Vec::new();
    assert_ne!(locations(&forward(&mut omitted).unwrap_err()), expected);
    assert_eq!(require(Some(7), &mut sites).unwrap(), 7);
    assert_eq!(None::<u8>.map(u16::from), None);
}

#[test]
fn preserves_external_source_and_caller() {
    let mut sites = Vec::new();
    let inner = "invalid".parse::<u64>().unwrap_err();
    let result: Result<(), _> = Err(External(inner));
    let error = site!(sites, result, context(Read2)).unwrap_err();
    assert_eq!(locations(&error), [sites[0].to_string()]);
    let external = error.source().unwrap().downcast_ref::<External>().unwrap();
    assert!(external.source().unwrap().is::<ParseIntError>());
}

#[test]
fn crosses_crate_boundary() {
    let mut sites = Vec::new();
    let error = site!(sites, "".parse::<Pattern>(), context(Pattern2)).unwrap_err();
    let trace = locations(&error);
    assert_eq!(trace.len(), 2);
    assert_eq!(trace[0], sites[0].to_string());
    assert!(
        trace[1].contains("nixcache-core/src/filter.rs:"),
        "{trace:?}"
    );
    assert!(error.source().unwrap().is::<EmptyPattern>());
}

#[test]
fn concurrent_locations_retain_their_source_file() {
    // 首次记录不同文件时并发分配编号。先让所有线程结束，再检查文件名以免断言阻塞屏障。
    const WORKERS: usize = 16;
    let start = Barrier::new(WORKERS);
    thread::scope(|scope| {
        let workers = (0..WORKERS)
            .map(|worker| {
                let gate = &start;
                scope.spawn(move || {
                    let names = (0..128)
                        .map(|line| {
                            let file: &'static str = format!("parallel/{worker}/{line}.rs").leak();
                            file
                        })
                        .collect::<Vec<_>>();
                    gate.wait();
                    names
                        .into_iter()
                        .map(|name| (name, Location::new(name, 1, 1)))
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        for worker in workers {
            for (name, location) in worker.join().unwrap() {
                assert_eq!(location.file(), name);
            }
        }
    });
}

#[test]
fn explicit_conversion_records_the_caller() {
    use nixcache_core::{CoreError, StoreHash, error::core_error};
    fn parse(input: &str) -> Result<StoreHash, CoreError> {
        let hash = StoreHash::parse(input).context(core_error::Type2)?;
        Ok(hash)
    }
    let error = parse("short").unwrap_err();
    let trace = error.backtrace().error_message();
    assert_eq!(trace.matches(file!()).count(), 1, "{trace}");
}
