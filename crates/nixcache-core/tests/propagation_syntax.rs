//! 仅检查可直接判定的表达式。跨模块、方法分派和泛型错误用运行时传播测试核对。
#[path = "propagation_syntax/optional.rs"]
mod optional;

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};
use syn::{
    Attribute, Expr, ExprMethodCall, ExprPath, ExprTry, File, GenericArgument, Item, ItemFn, Lit,
    Local, Macro, Meta, Pat, PathArguments, ReturnType, Stmt, Token, Type, parse_file,
    punctuated::Punctuated,
    visit::{self, Visit},
};

/// `None` 表示当前签名不属于能静态判断的同型错误传播，留给编译及运行测试。
fn result_error(function: &ItemFn) -> Option<String> {
    let ReturnType::Type(_, ty) = &function.sig.output else {
        return None;
    };
    let Type::Path(path) = &**ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != "Result" {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    if args.args.len() != 2 {
        return None;
    }
    let GenericArgument::Type(Type::Path(error)) = args.args.last()? else {
        return None;
    };
    Some(error.path.get_ident()?.to_string())
}

// 只有 Clippy 能识别方法的实际类型。此处仅核查有豁免的 let 语句，
// 连同宏参数一起计数，防止在 try_join! 中顺便吞掉其他错误。
#[derive(Default)]
struct ExemptCalls(usize);

impl<'ast> Visit<'ast> for ExemptCalls {
    fn visit_expr_method_call(&mut self, expr: &'ast ExprMethodCall) {
        if expr.method == "ok" {
            self.0 = self.0.saturating_add(1);
        }
        visit::visit_expr_method_call(self, expr);
    }

    fn visit_expr_path(&mut self, expr: &'ast ExprPath) {
        if expr.path.segments.last().is_some_and(|s| s.ident == "ok") {
            self.0 = self.0.saturating_add(1);
        }
        visit::visit_expr_path(self, expr);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        if mac
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "try_join")
        {
            self.0 = self.0.saturating_add(1);
        }
        if let Ok(args) = mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated) {
            for expr in args {
                self.visit_expr(&expr);
            }
        }
    }
}

fn valid_exemption(meta: &Meta, local: bool) -> bool {
    let Meta::List(list) = meta else { return true };
    let attr = &list.path;
    if !attr.is_ident("allow") && !attr.is_ident("expect") && !attr.is_ident("cfg_attr") {
        return true;
    }
    let Ok(args) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) else {
        return false;
    };
    if attr.is_ident("cfg_attr") {
        return args.iter().skip(1).all(|arg| valid_exemption(arg, false));
    }
    let mut restricted = false;
    let mut reason = false;
    for arg in &args {
        match arg {
            Meta::Path(path) if path.is_ident("warnings") => return false,
            Meta::Path(path) => {
                if let Some(name) = path.segments.last()
                    && path.segments.first().is_some_and(|s| s.ident == "clippy")
                {
                    if name.ident == "restriction"
                        || name.ident == "allow_attributes_without_reason"
                    {
                        return false;
                    }
                    restricted |= name.ident == "disallowed_methods";
                }
            }
            Meta::NameValue(pair) if pair.path.is_ident("reason") => {
                reason = matches!(&pair.value, Expr::Lit(lit) if matches!(&lit.lit, Lit::Str(s) if !s.value().trim().is_empty()));
            }
            _ => {}
        }
    }
    !restricted || (local && attr.is_ident("expect") && reason && args.len() == 2)
}

#[derive(Default)]
struct Calls {
    local_exemptions: HashSet<(usize, usize)>,
    functions: HashMap<String, String>,
    current: Option<String>,
    errors: Vec<usize>,
}

impl Calls {
    fn direct_call(&mut self, expr: &Expr) {
        let expr = match expr {
            Expr::Await(future) => &*future.base,
            other => other,
        };
        if let Expr::Call(call) = expr
            && let Expr::Path(path) = &*call.func
            && let Some(name) = path.path.get_ident()
            && let Some(error) = self.functions.get(&name.to_string())
            && self.current.as_ref() == Some(error)
        {
            self.errors.push(name.span().start().line);
        }
    }
}

impl<'ast> Visit<'ast> for Calls {
    fn visit_item_fn(&mut self, function: &'ast ItemFn) {
        let previous = self.current.take();
        self.current = result_error(function);
        if let Some(Stmt::Expr(expr, None)) = function.block.stmts.last() {
            self.direct_call(expr);
        }
        visit::visit_item_fn(self, function);
        self.current = previous;
    }

    fn visit_expr_try(&mut self, expr: &'ast ExprTry) {
        self.direct_call(&expr.expr);
        visit::visit_expr_try(self, expr);
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        let pos = attr.pound_token.span.start();
        if !valid_exemption(
            &attr.meta,
            self.local_exemptions.contains(&(pos.line, pos.column)),
        ) {
            self.errors.push(pos.line);
        }
        visit::visit_attribute(self, attr);
    }

    fn visit_local(&mut self, local: &'ast Local) {
        for attr in local
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("expect"))
        {
            let mut calls = ExemptCalls::default();
            calls.visit_local(local);
            if calls.0 == 1 {
                let pos = attr.pound_token.span.start();
                self.local_exemptions.insert((pos.line, pos.column));
            }
        }
        if let Pat::Wild(_) = local.pat
            && let Some(init) = &local.init
            && let Expr::MethodCall(call) = &*init.expr
            && call.method == "attach"
        {
            self.errors.push(call.method.span().start().line);
        }
        visit::visit_local(self, local);
    }

    fn visit_expr_method_call(&mut self, expr: &'ast ExprMethodCall) {
        if let Expr::MethodCall(inner) = &*expr.receiver {
            let duplicate = expr.method == "attach"
                && matches!(
                    inner.method.to_string().as_str(),
                    "attach" | "context" | "with_context" | "build" | "fail"
                );
            let discarded = inner.method == "attach"
                && matches!(
                    expr.method.to_string().as_str(),
                    "ok" | "is_ok" | "is_err" | "unwrap_or" | "unwrap_or_default"
                );
            if duplicate || discarded {
                self.errors.push(expr.method.span().start().line);
            }
        }
        visit::visit_expr_method_call(self, expr);
    }
}

fn check(file: &File, types: &HashSet<String>) -> Vec<usize> {
    let mut calls = Calls::default();
    for item in &file.items {
        // 即使 From 记录了调用位置，也会允许跨类型的裸问号绕开显式上下文。
        if let Item::Impl(implementation) = item
            && let Some((_, path, _)) = &implementation.trait_
            && path
                .segments
                .last()
                .is_some_and(|part| part.ident == "From")
            && let Type::Path(target) = &*implementation.self_ty
            && let Some(name) = target.path.segments.last()
            && types.contains(&name.ident.to_string())
        {
            calls.errors.push(name.ident.span().start().line);
        }
        if let Item::Fn(f) = item
            && let Some(error) = result_error(f)
            && types.contains(&error)
        {
            calls.functions.insert(f.sig.ident.to_string(), error);
        }
    }
    calls.visit_file(file);
    calls.errors
}

fn collect(dir: &Path, files: &mut Vec<(PathBuf, File)>, types: &mut HashSet<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, files, types);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let file = parse_file(&fs::read_to_string(&path).unwrap()).unwrap();
            for item in &file.items {
                let (ident, attrs) = match item {
                    Item::Enum(item) => (&item.ident, &item.attrs),
                    Item::Struct(item) => (&item.ident, &item.attrs),
                    _ => continue,
                };
                if attrs.iter().any(|attr| attr.path().is_ident("error2")) {
                    types.insert(ident.to_string());
                }
            }
            files.push((path, file));
        }
    }
}

#[test]
fn workspace_records_each_call_once() {
    let mut files = Vec::new();
    let mut types = HashSet::new();
    collect(Path::new(".."), &mut files, &mut types);
    assert!(types.contains("CoreError"));
    for (path, file) in files {
        let undocumented = optional::violations(&file);
        assert!(
            undocumented.is_empty(),
            "{} 的 Option 返回值缺少说明或被别名隐藏，行号为 {undocumented:?}",
            path.display()
        );
        let errors = check(&file, &types);
        assert!(
            errors.is_empty(),
            "{} 有隐式错误转换或遗漏、重复、被丢弃的传播位置，行号为 {errors:?}",
            path.display()
        );
    }
}

fn violations(source: &str) -> Vec<usize> {
    check(
        &parse_file(source).unwrap(),
        &HashSet::from([String::from("ReadError")]),
    )
}

#[test]
fn errors_require_explicit_context_but_values_can_still_use_from() {
    let source = r#"
        impl From<io::Error> for ReadError {}
        impl std::convert::From<Other> for errors::ReadError {}
        impl From<ReadError> for Report {}
        impl TryFrom<Input> for Record {}
    "#;
    assert_eq!(violations(source), [2, 3]);
}

#[test]
fn checks_known_results_and_leaves_other_question_marks_alone() {
    let source = r#"
        fn read() -> Result<u8, ReadError> { Missing2.fail() }
        fn parent() -> Result<u8, ReadError> { read()?; read() }
        async fn fetch() -> Result<u8, ReadError> { read().attach() }
        async fn caller() -> Result<u8, ReadError> { fetch().await }
        fn duplicate() { read().attach().attach(); fs::read(path).context(Read2).attach(); }
        fn optional() -> Option<u8> { Some(input()?) }
        fn third_party() -> Result<(), io::Error> { file.sync_all()?; Ok(()) }
        fn integer() -> Result<u8, ParseIntError> { input.parse() }
        fn foreign() -> Result<u8, ParseIntError> { integer() }
        fn converted() -> Result<u8, AppError> { read().context(Input2) }
    "#;
    assert_eq!(violations(source), [3, 3, 5, 6, 6]);
}

#[test]
fn optional_probes_do_not_record_discarded_frames() {
    let source = r#"
        fn lookup() -> Result<u8, ReadError> { Missing2.fail() }
        fn optional() -> Option<u8> { lookup().ok() }
        fn discarded() -> Option<u8> { lookup().attach().ok() }
        fn redundant() -> bool { lookup().attach().is_err() }
        fn observed() { if let Err(error) = lookup().attach() { report(error); } }
        fn ignored() { let _ = lookup().attach(); }
    "#;
    assert_eq!(violations(source), [4, 5, 7]);
}

// Clippy 识别 Result 的真实方法。这里仅在有豁免的语句里检查范围和理由。
#[test]
fn discarded_error_needs_one_local_explanation() {
    for attr in [
        r#"#[allow(clippy::disallowed_methods, reason = "直接关闭")]"#,
        r#"#[expect(clippy::disallowed_methods)]"#,
        r#"#[expect(clippy::disallowed_methods, reason = "   ")]"#,
        r#"#[cfg_attr(test, allow(clippy::disallowed_methods, reason = "条件关闭"))]"#,
    ] {
        let source = format!("fn f() {{ {attr} let x = read().ok(); }}");
        assert_eq!(violations(&source), [1], "{source}");
    }
    let attr = r#"#[expect(clippy::disallowed_methods, reason = "原结果另行返回")]"#;
    for source in [
        format!("{attr} fn f() {{ read().ok(); }}"),
        format!("fn f() {{ {attr} let x = (read().ok(), Result::ok(write())); }}"),
        format!("fn f() {{ {attr} let x = try_join!(a(), async {{ read().ok() }}); }}"),
        format!("fn f() {{ {attr} let x = read().attach().ok(); }}"),
    ] {
        assert_eq!(violations(&source), [1], "{source}");
    }
    for expr in [
        "read().ok()",
        "iter.filter_map(Result::ok)",
        "tokio::try_join!(a(), b())?",
    ] {
        let source = format!("fn f() {{ {attr} let x = {expr}; }}");
        assert!(violations(&source).is_empty(), "{source}");
    }
}
