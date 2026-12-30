//! Clippy 省略常量、浮点及部分安全的运算。按 ADR 0042 同时检查未启用的 cfg 分支。
use std::{fs, path::Path};

use proc_macro2::{Group, Span, TokenStream, TokenTree};
use syn::{
    BinOp, Expr, ExprBinary, ExprCast, Macro, MetaList,
    parse::{ParseStream, Parser},
    visit::{self, Visit},
};

#[derive(Default)]
struct Operations(Vec<(usize, usize)>);

impl Operations {
    fn record(&mut self, span: Span) {
        let start = span.start();
        self.0.push((start.line, start.column));
    }

    // 宏参数是令牌流。按表达式解析，遇到分隔符或宏专用语法时继续检查后面的参数。
    fn arguments(&mut self, tokens: TokenStream) -> syn::Result<()> {
        let parse = |input: ParseStream<'_>| {
            while !input.is_empty() {
                if input.fork().parse::<Expr>().is_ok() {
                    self.visit_expr(&input.parse()?);
                } else if let TokenTree::Group(group) = input.parse()? {
                    self.arguments(group.stream())?;
                }
            }
            Ok(())
        };
        parse.parse2(tokens)
    }
}

impl<'ast> Visit<'ast> for Operations {
    fn visit_expr_cast(&mut self, expr: &'ast ExprCast) {
        self.record(expr.as_token.span);
        visit::visit_expr_cast(self, expr);
    }

    fn visit_expr_binary(&mut self, expr: &'ast ExprBinary) {
        match &expr.op {
            BinOp::Add(t) => self.record(t.spans[0]),
            BinOp::Sub(t) => self.record(t.spans[0]),
            BinOp::Mul(t) => self.record(t.spans[0]),
            BinOp::Div(t) => self.record(t.spans[0]),
            BinOp::AddAssign(t) => self.record(t.spans[0]),
            BinOp::SubAssign(t) => self.record(t.spans[0]),
            BinOp::MulAssign(t) => self.record(t.spans[0]),
            BinOp::DivAssign(t) => self.record(t.spans[0]),
            _ => {}
        }
        visit::visit_expr_binary(self, expr);
    }

    fn visit_meta_list(&mut self, list: &'ast MetaList) {
        self.arguments(list.tokens.clone()).expect("属性参数");
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        if mac.path.is_ident("macro_rules") {
            // 只检查展开模板，匹配模式本身可以匹配任意符号。
            let mut tokens = mac.tokens.clone().into_iter();
            while let Some(token) = tokens.next() {
                if matches!(token, TokenTree::Punct(ref p) if p.as_char() == '>')
                    && let Some(TokenTree::Group(template)) = tokens.next()
                {
                    self.arguments(normalize(template.stream()))
                        .expect("宏展开模板");
                }
            }
        } else {
            self.arguments(mac.tokens.clone()).expect("宏参数");
        }
    }
}

// 将宏变量当作标识符，保留限定路径的语法。重复片段展开一次，
// 让 0 $(+ $n)* 这类表达式中的运算符也有左右操作数。
fn normalize(tokens: TokenStream) -> TokenStream {
    let mut input = tokens.into_iter().peekable();
    let mut output = TokenStream::new();
    while let Some(token) = input.next() {
        match token {
            TokenTree::Punct(p) if p.as_char() == '$' => {
                if let Some(TokenTree::Group(group)) = input.peek() {
                    output.extend(normalize(group.stream()));
                    input.next();
                    // 可选的分隔符后跟 *、+ 或 ?。
                    if !matches!(input.peek(), Some(TokenTree::Punct(p)) if matches!(p.as_char(), '*' | '+' | '?'))
                    {
                        input.next();
                    }
                    input.next();
                }
            }
            TokenTree::Group(group) => {
                let mut nested = Group::new(group.delimiter(), normalize(group.stream()));
                nested.set_span(group.span());
                output.extend([TokenTree::Group(nested)]);
            }
            other => output.extend([other]),
        }
    }
    output
}

fn violations(source: &str) -> Vec<(usize, usize)> {
    let mut operations = Operations::default();
    operations.visit_file(&syn::parse_file(source).expect("Rust 源文件"));
    operations.0
}

fn check(dir: &Path, failures: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check(&path, failures);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = fs::read_to_string(&path).unwrap();
            for (line, column) in violations(&source) {
                failures.push(format!(
                    "{}:{line}:{column} {}",
                    path.display(),
                    source.lines().nth(line.saturating_sub(1)).unwrap().trim()
                ));
            }
        }
    }
}

#[test]
fn workspace_uses_explicit_numeric_operations() {
    // Cargo 和 nextest 在成员目录下运行测试。共用 target 时二进制可能来自
    // 另一份检出，不能把编译时的绝对路径当成当前要检查的工作区。
    let crates = Path::new("..");
    assert!(crates.join("nixcache-core/Cargo.toml").is_file());
    let mut failures = Vec::new();
    check(crates, &mut failures);
    failures.sort();
    assert!(
        failures.is_empty(),
        "禁止 as 转换及四则运算符（列从零开始）\n{}",
        failures.join("\n")
    );
}

#[test]
fn recognizes_expressions_even_inside_macros() {
    let source = r#"
        macro_rules! halve { ($x:expr) => { $x / 2 }; }
        const N: usize = 2 * 3;
        #[cfg(any())] fn example(x: u64) {
            assert_eq!(x / 2, x as u32);
            let values = vec![1 + x; N - 1];
            x += 1; x -= 1; x *= 1; x /= 1;
            println!("{}", 1.0 / 2.0);
        }
    "#;
    assert_eq!(violations(source).len(), 11);
    assert!(
        violations(
            r#"
        macro_rules! read { ($raw:ty) => { <$raw as Trait>::N }; }
        use a::B as C;
        fn f<T: Copy + Send>(p: *const T, n: &i32) {
            let v = *n;
            assert_eq!(<C as Trait>::N, -1);
            println!("a + b as u8");
        }
    "#
        )
        .is_empty()
    );
}

#[test]
fn checks_repetitions_and_attribute_arguments() {
    for source in [
        r#"macro_rules! add { ($($n:expr),*) => { 0 $(+ $n)* }; }"#,
        r#"struct Args { #[arg(default_value_t = 2 * 3)] n: usize }"#,
        r#"#[cfg_attr(test, first(limit = 1 as u8))] fn f() {}"#,
        r#"macro_rules! size { ($n:expr) => { const N: usize = $n + 1; }; }"#,
    ] {
        assert_eq!(violations(source).len(), 1, "{source}");
    }
}
