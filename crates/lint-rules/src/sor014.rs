//! SOR014 `auth-key-mismatch`
//!
//! Detects public entrypoints that take multiple `Address` parameters, call
//! `require_auth` / `require_auth_for_args` on a subset of them, and write to
//! storage keyed by an *unauthenticated* `Address` parameter while never using
//! the authenticated `Address` in any storage key in that function.
//!
//! This catches a common impersonation bug where a contract checks
//! `caller.require_auth()` (or `admin.require_auth()`) by mistake while
//! mutating another user's keyed state.
//!
//! # References
//!
//! - Docs: `docs/rules/SOR014.md`

use std::collections::HashSet;

use syn::visit::Visit;
use syn::{Expr, ExprMethodCall, FnArg, Pat, PatType, Type};

use lint_core::{util, Finding, Rule, RuleContext, Severity};

const DOCS_URL: &str = "https://github.com/Mossad-esc/soroban-lint/blob/main/docs/rules/SOR014.md";

const STORAGE_MUTATING_METHODS: &[&str] = &["set", "remove"];
const AUTH_METHODS: &[&str] = &["require_auth", "require_auth_for_args"];

/// Implementation of the `auth-key-mismatch` rule.
#[derive(Debug, Default)]
pub struct Sor014;

impl Rule for Sor014 {
    fn id(&self) -> &'static str {
        "SOR014"
    }

    fn name(&self) -> &'static str {
        "auth-key-mismatch"
    }

    fn default_severity(&self) -> Severity {
        Severity::Warning
    }

    fn check(&self, ctx: &RuleContext<'_>) -> Vec<Finding> {
        let severity = ctx.config().severity_or(self.default_severity());
        let mut findings = Vec::new();

        for impl_block in &ctx.model().impls {
            for ep in &impl_block.entrypoints {
                let addr_params = address_params(ep.signature);
                if addr_params.len() < 2 {
                    continue;
                }

                let mut visitor = MismatchVisitor {
                    addr_params: &addr_params,
                    authed_addrs: HashSet::new(),
                    keyed_addrs: HashSet::new(),
                    admin_like_auth: false,
                };
                visitor.visit_block(ep.block);

                // Skip admin-gated functions (e.g. `admin.require_auth()` updating `user`'s state).
                if visitor.admin_like_auth {
                    continue;
                }

                if visitor.authed_addrs.is_empty() || visitor.keyed_addrs.is_empty() {
                    continue;
                }

                // If any authenticated address is itself used as a storage key,
                // treat this as a legitimate transfer-style mutation.
                let authed_in_keys = visitor
                    .authed_addrs
                    .iter()
                    .any(|a| visitor.keyed_addrs.contains(a));
                if authed_in_keys {
                    continue;
                }

                let authed_list: Vec<&str> = visitor
                    .authed_addrs
                    .iter()
                    .map(String::as_str)
                    .collect();
                let mut unauthed_keyed: Vec<&str> = visitor
                    .keyed_addrs
                    .iter()
                    .filter(|k| !visitor.authed_addrs.contains(*k))
                    .map(String::as_str)
                    .collect();
                unauthed_keyed.sort_unstable();

                if let Some(target) = unauthed_keyed.first() {
                    let message = format!(
                        "entrypoint `{}` authenticates `{}` but only writes storage keyed by `{target}`",
                        ep.name,
                        authed_list.join("`, `")
                    );
                    findings.push(
                        Finding::new(
                            "SOR014",
                            "auth-key-mismatch",
                            severity,
                            message,
                            ctx.path(),
                            ep.line,
                            ep.column,
                        )
                        .with_help(format!(
                            "verify that `{target}.require_auth()` is called if `{target}` owns the mutated state, or suppress with a reason if delegated/admin auth is intentional"
                        ))
                        .with_docs_url(DOCS_URL),
                    );
                }
            }
        }

        findings
    }
}

fn address_params(sig: &syn::Signature) -> HashSet<String> {
    let mut set = HashSet::new();
    for arg in &sig.inputs {
        if let FnArg::Typed(PatType { pat, ty, .. }) = arg {
            if is_address_type(ty) {
                if let Pat::Ident(pat_ident) = pat.as_ref() {
                    set.insert(pat_ident.ident.to_string());
                }
            }
        }
    }
    set
}

fn is_address_type(ty: &Type) -> bool {
    match ty {
        Type::Path(tp) => tp
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "Address"),
        Type::Reference(r) => is_address_type(&r.elem),
        _ => false,
    }
}

struct MismatchVisitor<'a> {
    addr_params: &'a HashSet<String>,
    authed_addrs: HashSet<String>,
    keyed_addrs: HashSet<String>,
    admin_like_auth: bool,
}

impl<'ast> Visit<'ast> for MismatchVisitor<'_> {
    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        let method = call.method.to_string();
        if AUTH_METHODS.contains(&method.as_str()) {
            if let Some(name) = receiver_ident(&call.receiver) {
                let lower = name.to_ascii_lowercase();
                if lower.contains("admin") || lower.contains("owner") || lower.contains("gov") {
                    self.admin_like_auth = true;
                }
                if self.addr_params.contains(&name) {
                    self.authed_addrs.insert(name);
                }
            }
        }
        if STORAGE_MUTATING_METHODS.contains(&method.as_str()) {
            let expr = Expr::MethodCall(call.clone());
            if util::chain_contains(&expr, "storage") {
                if let Some(key_arg) = call.args.first() {
                    let mut idents = IdentCollector {
                        targets: self.addr_params,
                        found: &mut self.keyed_addrs,
                    };
                    idents.visit_expr(key_arg);
                }
            }
        }
        syn::visit::visit_expr_method_call(self, call);
    }
}

fn receiver_ident(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Path(ep) => ep.path.get_ident().map(ToString::to_string),
        Expr::Reference(r) => receiver_ident(&r.expr),
        Expr::Paren(p) => receiver_ident(&p.expr),
        _ => None,
    }
}

struct IdentCollector<'a> {
    targets: &'a HashSet<String>,
    found: &'a mut HashSet<String>,
}

impl<'ast> Visit<'ast> for IdentCollector<'_> {
    fn visit_expr_path(&mut self, ep: &'ast syn::ExprPath) {
        if let Some(ident) = ep.path.get_ident() {
            let name = ident.to_string();
            if self.targets.contains(&name) {
                self.found.insert(name);
            }
        }
        syn::visit::visit_expr_path(self, ep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lint_core::{ContractModel, RuleConfig, RuleContext};
    use syn::parse_quote;

    fn run(file: syn::File) -> Vec<Finding> {
        let path = std::path::Path::new("test.rs");
        let model = ContractModel::build(&file);
        let config = RuleConfig::default();
        let ctx = RuleContext::new(&file, path, "", &model, &config);
        Sor014.check(&ctx)
    }

    #[test]
    fn flags_auth_on_wrong_address() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Profile {
                pub fn set_bio(env: Env, caller: Address, target: Address, bio: Symbol) {
                    caller.require_auth();
                    env.storage().persistent().set(&DataKey::Bio(target), &bio);
                }
            }
        };
        let findings = run(file);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_id, "SOR014");
        assert!(findings[0].message.contains("target"));
    }

    #[test]
    fn allows_transfer_where_from_is_keyed() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Token {
                pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
                    from.require_auth();
                    env.storage().persistent().set(&DataKey::Balance(from), &amount);
                    env.storage().persistent().set(&DataKey::Balance(to), &amount);
                }
            }
        };
        assert!(run(file).is_empty());
    }

    #[test]
    fn allows_admin_updating_user() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Token {
                pub fn freeze(env: Env, admin: Address, user: Address) {
                    admin.require_auth();
                    env.storage().persistent().set(&DataKey::Frozen(user), &true);
                }
            }
        };
        assert!(run(file).is_empty());
    }
}
