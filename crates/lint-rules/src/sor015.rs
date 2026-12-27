//! SOR015 `untrusted-token-address`
//!
//! Detects public entrypoints that accept a `token` or `asset` `Address`
//! parameter (including `*_token` / `*_asset`) and pass it directly into a
//! token/SAC client constructor (`Client::new(&env, &token)` /
//! `TokenClient::new(&env, &token)`) without reading from storage or comparing
//! against a known/configured address.
//!
//! Accepting an arbitrary caller-supplied token contract allows attackers to
//! substitute a malicious fake token (returning spoofed balances/transfers)
//! when interacting with DeFi vaults, swaps, or bridges.
//!
//! # References
//!
//! - Docs: `docs/rules/SOR015.md`

use std::collections::HashSet;

use syn::visit::Visit;
use syn::{BinOp, Expr, ExprBinary, ExprCall, ExprMethodCall, FnArg, Pat, PatType, Type};

use lint_core::{util, Finding, Rule, RuleContext, Severity};

const DOCS_URL: &str = "https://github.com/Mossad-esc/soroban-lint/blob/main/docs/rules/SOR015.md";

/// Implementation of the `untrusted-token-address` rule.
#[derive(Debug, Default)]
pub struct Sor015;

impl Rule for Sor015 {
    fn id(&self) -> &'static str {
        "SOR015"
    }

    fn name(&self) -> &'static str {
        "untrusted-token-address"
    }

    fn default_severity(&self) -> Severity {
        Severity::Warning
    }

    fn check(&self, ctx: &RuleContext<'_>) -> Vec<Finding> {
        let severity = ctx.config().severity_or(self.default_severity());
        let mut findings = Vec::new();

        for impl_block in &ctx.model().impls {
            for ep in &impl_block.entrypoints {
                // Constructors establish the initial trusted token address;
                // there is no stored configuration yet to validate against.
                if ep.name == "__constructor" {
                    continue;
                }
                let token_params = token_address_params(ep.signature);
                if token_params.is_empty() {
                    continue;
                }

                let mut visitor = TokenVisitor {
                    token_params: &token_params,
                    passed_to_client: HashSet::new(),
                    validated_params: HashSet::new(),
                };
                visitor.visit_block(ep.block);

                for param in &visitor.passed_to_client {
                    if !visitor.validated_params.contains(param) {
                        let message = format!(
                            "entrypoint `{}` passes caller-supplied `{param}` to a token client without validating it against stored configuration",
                            ep.name
                        );
                        findings.push(
                            Finding::new(
                                "SOR015",
                                "untrusted-token-address",
                                severity,
                                message,
                                ctx.path(),
                                ep.line,
                                ep.column,
                            )
                            .with_help(format!(
                                "verify `{param}` matches a stored/allowlisted token or SAC address (e.g. `assert_eq!({param}, stored_token)` or check storage before constructing the client)"
                            ))
                            .with_docs_url(DOCS_URL),
                        );
                    }
                }
            }
        }

        findings
    }
}

fn token_address_params(sig: &syn::Signature) -> HashSet<String> {
    let mut params = HashSet::new();
    for arg in &sig.inputs {
        if let FnArg::Typed(PatType { pat, ty, .. }) = arg {
            if is_address_type(ty) {
                if let Pat::Ident(pat_ident) = pat.as_ref() {
                    let name = pat_ident.ident.to_string();
                    let lower = name.to_ascii_lowercase();
                    if lower == "token"
                        || lower.ends_with("_token")
                        || lower == "asset"
                        || lower.ends_with("_asset")
                    {
                        params.insert(name);
                    }
                }
            }
        }
    }
    params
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

struct TokenVisitor<'a> {
    token_params: &'a HashSet<String>,
    passed_to_client: HashSet<String>,
    validated_params: HashSet<String>,
}

impl<'ast> Visit<'ast> for TokenVisitor<'_> {
    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if is_token_client_ctor(&call.func) {
            for arg in &call.args {
                if let Some(name) = ident_name(arg) {
                    if self.token_params.contains(&name) {
                        self.passed_to_client.insert(name);
                    }
                }
            }
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_binary(&mut self, expr: &'ast ExprBinary) {
        if matches!(expr.op, BinOp::Eq(_) | BinOp::Ne(_)) {
            if let Some(name) = ident_name(&expr.left) {
                if self.token_params.contains(&name) {
                    self.validated_params.insert(name);
                }
            }
            if let Some(name) = ident_name(&expr.right) {
                if self.token_params.contains(&name) {
                    self.validated_params.insert(name);
                }
            }
        }
        syn::visit::visit_expr_binary(self, expr);
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        let method = call.method.to_string();
        if matches!(method.as_str(), "has" | "get" | "contains_key" | "contains") {
            let expr = Expr::MethodCall(call.clone());
            if util::chain_contains(&expr, "storage") {
                for arg in &call.args {
                    let mut collector = ArgIdentCollector {
                        targets: self.token_params,
                        found: &mut self.validated_params,
                    };
                    collector.visit_expr(arg);
                }
            }
        }
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if let Some(last) = mac.path.segments.last() {
            let name = last.ident.to_string();
            if name == "assert_eq" || name == "assert_ne" {
                let tokens = mac.tokens.to_string();
                for param in self.token_params {
                    if tokens.contains(param.as_str()) {
                        self.validated_params.insert(param.clone());
                    }
                }
            }
        }
        syn::visit::visit_macro(self, mac);
    }
}

fn is_token_client_ctor(func: &Expr) -> bool {
    let Expr::Path(ep) = func else {
        return false;
    };
    let segs: Vec<String> = ep
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    if segs.last().map(String::as_str) != Some("new") {
        return false;
    }
    segs.iter().any(|s| {
        let lower = s.to_ascii_lowercase();
        lower == "token" || lower == "tokenclient" || lower == "sac"
    })
}

fn ident_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Path(ep) => ep.path.get_ident().map(ToString::to_string),
        Expr::Reference(r) => ident_name(&r.expr),
        Expr::Paren(p) => ident_name(&p.expr),
        _ => None,
    }
}

struct ArgIdentCollector<'a> {
    targets: &'a HashSet<String>,
    found: &'a mut HashSet<String>,
}

impl<'ast> Visit<'ast> for ArgIdentCollector<'_> {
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
        Sor015.check(&ctx)
    }

    #[test]
    fn flags_unvalidated_token_address() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn deposit(env: Env, from: Address, token: Address, amount: i128) {
                    from.require_auth();
                    let client = token::Client::new(&env, &token);
                    client.transfer(&from, &env.current_contract_address(), &amount);
                }
            }
        };
        let findings = run(file);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_id, "SOR015");
        assert!(findings[0].message.contains("token"));
    }

    #[test]
    fn allows_validated_token_address_eq() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn deposit(env: Env, from: Address, token: Address, amount: i128) {
                    from.require_auth();
                    let allowed: Address = env.storage().instance().get(&DataKey::Token).unwrap();
                    if token != allowed {
                        panic!("invalid token");
                    }
                    let client = token::Client::new(&env, &token);
                    client.transfer(&from, &env.current_contract_address(), &amount);
                }
            }
        };
        assert!(run(file).is_empty());
    }

    #[test]
    fn allows_allowlisted_token_storage_check() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn deposit(env: Env, from: Address, token: Address, amount: i128) {
                    from.require_auth();
                    if !env.storage().instance().has(&DataKey::AllowedToken(token.clone())) {
                        panic!("not allowed");
                    }
                    let client = token::Client::new(&env, &token);
                    client.transfer(&from, &env.current_contract_address(), &amount);
                }
            }
        };
        assert!(run(file).is_empty());
    }

    #[test]
    fn allows_constructor_initializing_token() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn __constructor(env: Env, token: Address, amount: i128) {
                    let client = token::Client::new(&env, &token);
                    client.transfer(&env.current_contract_address(), &env.current_contract_address(), &amount);
                }
            }
        };
        assert!(run(file).is_empty());
    }
}
