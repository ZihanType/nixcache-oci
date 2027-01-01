//! 只检查源码中直接声明的返回类型。字段、参数和 Result<Option<T>, E> 不受限制。
use syn::{
    Attribute, Expr, ForeignItemFn, ImplItemFn, ItemFn, ItemType, Lit, Meta, ReturnType, Signature,
    TraitItemFn, Type, UseRename,
    visit::{self, Visit},
};

#[derive(Default)]
struct Returns(Vec<usize>);

fn optional(ty: &Type) -> bool {
    match ty {
        Type::Paren(p) => optional(&p.elem),
        Type::Group(g) => optional(&g.elem),
        Type::Path(p) => p
            .path
            .segments
            .last()
            .is_some_and(|part| part.ident == "Option"),
        _ => false,
    }
}

fn explains_none(attr: &Attribute) -> bool {
    let Meta::NameValue(pair) = &attr.meta else {
        return false;
    };
    if pair.path.is_ident("doc")
        && let Expr::Lit(value) = &pair.value
        && let Lit::Str(text) = &value.lit
        && let Some(reason) = text.value().trim().strip_prefix("`None` 表示")
    {
        return reason.chars().any(char::is_alphanumeric);
    }
    false
}

impl Returns {
    fn check(&mut self, sig: &Signature, attrs: &[Attribute]) {
        if let ReturnType::Type(_, ty) = &sig.output
            && optional(ty)
            && !attrs.iter().any(explains_none)
        {
            self.0.push(sig.ident.span().start().line);
        }
    }
}

impl<'ast> Visit<'ast> for Returns {
    fn visit_item_fn(&mut self, f: &'ast ItemFn) {
        self.check(&f.sig, &f.attrs);
        visit::visit_item_fn(self, f);
    }

    fn visit_impl_item_fn(&mut self, f: &'ast ImplItemFn) {
        self.check(&f.sig, &f.attrs);
        visit::visit_impl_item_fn(self, f);
    }

    fn visit_trait_item_fn(&mut self, f: &'ast TraitItemFn) {
        self.check(&f.sig, &f.attrs);
        visit::visit_trait_item_fn(self, f);
    }

    fn visit_foreign_item_fn(&mut self, f: &'ast ForeignItemFn) {
        self.check(&f.sig, &f.attrs);
        visit::visit_foreign_item_fn(self, f);
    }

    // 不允许用本地别名藏起返回类型。
    fn visit_item_type(&mut self, alias: &'ast ItemType) {
        if optional(&alias.ty) {
            self.0.push(alias.ident.span().start().line);
        }
        visit::visit_item_type(self, alias);
    }

    fn visit_use_rename(&mut self, alias: &'ast UseRename) {
        if alias.ident == "Option" && alias.rename != "Option" {
            self.0.push(alias.ident.span().start().line);
        }
    }
}

pub(super) fn violations(file: &syn::File) -> Vec<usize> {
    let mut check = Returns::default();
    check.visit_file(file);
    check.0
}

#[test]
fn requires_a_local_reason_on_each_signature() {
    let file = syn::parse_file(
        r#"
        fn read() -> Option<u8> { None }
        trait Reader { fn get(&self) -> std::option::Option<u8>; }
        impl Reader for R { fn get(&self) -> Option<u8> { None } }
        /// `None` 表示   。
        async fn empty() -> (Option<u8>) { None }
        type Hidden<T> = Option<T>;
        use std::option::Option as Maybe;
        /// `None` 表示没有设置覆盖值，调用者仍可使用默认值。
        fn fallback() -> Option<u8> { None }
        fn query(key: Option<u8>) -> Result<Option<u8>, Error> { Ok(key) }
        struct Input { count: Option<u8> }
        fn outer() { fn nested() -> Option<u8> { None } }
    "#,
    )
    .unwrap();
    assert_eq!(violations(&file), [2, 3, 4, 6, 7, 8, 13]);
}
