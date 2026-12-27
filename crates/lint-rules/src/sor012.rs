//! SOR012 `negative-amount-unchecked`
//!
//! Detects public entrypoints in a `#[contractimpl]` block that accept a signed
//! integer `amount` parameter (`i128` or `i64`, named `amount` or ending in
//! `_amount`) and mutate storage or invoke token-like methods without any
//! visible sign check on that parameter.
//!
//! In Soroban's Stellar Asset Contract (SAC) and token standard, amounts are
//! signed `i128` values. Failing to reject negative amounts can let attackers
//! reverse transfer directions or bypass balance checks.
//!
//! # References
//!
//! - Docs: `docs/rules/SOR012.md`

use syn::visit::Visit;
use syn::{BinOp, Expr, ExprBinary, ExprCall, ExprMethodCall, FnArg, Pat, PatType, Type};

use lint_core::{util, CallGraph, Finding, Rule, RuleContext, Severity};

const DOCS_URL: &str = "https://github.com/Mossad-esc/soroban-lint/blob/main/docs/rules/SOR012.md";

const SIGNED_INT_TYPES: &[&str] = &["i128", "i64"];
const EFFECT_METHODS: &[&str] = &["transfer", "transfer_from", "mint", "burn", "burn_from"];

/// Implementation of the `negative-amount-unchecked` rule.
#[derive(Debug, Default)]
pub struct Sor012;

impl Rule for Sor012 {
    fn id(&self) -> &'static str {
        "SOR012"
    }

    fn name(&self) -> &'static str {
        "negative-amount-unchecked"
    }

    fn default_severity(&self) -> Severity {
        Severity::Warning
    }

    fn check(&self, ctx: &RuleContext<'_>) -> Vec<Finding> {
        let severity = ctx.config().severity_or(self.default_severity());
        let local_cg;
        let cg = match ctx.call_graph() {
            Some(shared) => shared,
            None => {
                local_cg = CallGraph::build(ctx.ast());
                &local_cg
            }
        };
        let mut findings = Vec::new();

        for impl_block in &ctx.model().impls {
            for ep in &impl_block.entrypoints {
                let amount_params = signed_amount_params(ep.signature);
                if amount_params.is_empty() {
                    continue;
                }

                let info = scan_block(ep.block, &amount_params);
                let has_effect = info.writes_storage
                    || info.calls_token_effect
                    || lint_core::fn_writes_storage(&cg, &ep.name);
                if !has_effect {
                    continue;
                }

                // Credit helper functions that clearly validate non-negative amounts.
                let helper_checks_amount = cg.reaches(&ep.name, &|n| {
                    let lower = n.to_ascii_lowercase();
                    lower.contains("nonnegative")
                        || lower.contains("non_negative")
                        || lower.contains("positive")
                        || lower.contains("check_amount")
                        || lower.contains("validate_amount")
                });
                if helper_checks_amount {
                    continue;
                }

                for param in amount_params {
                    if !info.checked_params.contains(&param) {
                        let message = format!(
                            "entrypoint `{}` accepts signed `{param}` without checking that it is non-negative",
                            ep.name
                        );
                        findings.push(
                            Finding::new(
                                "SOR012",
                                "negative-amount-unchecked",
                                severity,
                                message,
                                ctx.path(),
                                ep.line,
                                ep.column,
                            )
                            .with_help(format!(
                                "reject negative values early, e.g. `if {param} <= 0 {{ panic!(\"amount must be positive\"); }}` or return a typed `#[contracterror]`"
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

fn signed_amount_params(sig: &syn::Signature) -> Vec<String> {
    let mut params = Vec::new();
    for arg in &sig.inputs {
        if let FnArg::Typed(PatType { pat, ty, .. }) = arg {
            if is_signed_int_type(ty) {
                if let Pat::Ident(pat_ident) = pat.as_ref() {
                    let name = pat_ident.ident.to_string();
                    let lower = name.to_ascii_lowercase();
                    if lower == "amount" || lower.ends_with("_amount") {
                        params.push(name);
                    }
                }
            }
        }
    }
    params
}

fn is_signed_int_type(ty: &Type) -> bool {
    if let Type::Path(tp) = ty {
        return tp
            .path
            .segments
            .last()
            .is_some_and(|s| SIGNED_INT_TYPES.contains(&s.ident.to_string().as_str()));
    }
    false
}

#[derive(Default)]
struct AmountInfo {
    writes_storage: bool,
    calls_token_effect: bool,
    checked_params: Vec<String>,
}

fn scan_block(block: &syn::Block, target_params: &[String]) -> AmountInfo {
    let mut visitor = AmountVisitor {
        target_params,
        info: AmountInfo::default(),
    };
    visitor.visit_block(block);
    visitor.info
}

struct AmountVisitor<'a> {
    target_params: &'a [String],
    info: AmountInfo,
}

impl AmountVisitor<'_> {
    fn mark_checked(&mut self, name: &str) {
        if self.target_params.iter().any(|p| p == name)
            && !self.info.checked_params.iter().any(|p| p == name)
        {
            self.info.checked_params.push(name.to_owned());
        }
    }
}

impl<'ast> Visit<'ast> for AmountVisitor<'_> {
    fn visit_expr_binary(&mut self, expr: &'ast ExprBinary) {
        if matches!(
            expr.op,
            BinOp::Lt(_) | BinOp::Le(_) | BinOp::Gt(_) | BinOp::Ge(_) | BinOp::Eq(_) | BinOp::Ne(_)
        ) {
            if let (Some(name), true) = (ident_name(&expr.left), is_zero_lit(&expr.right)) {
                self.mark_checked(&name);
            } else if let (true, Some(name)) = (is_zero_lit(&expr.left), ident_name(&expr.right)) {
                self.mark_checked(&name);
            }
        }
        syn::visit::visit_expr_binary(self, expr);
    }

    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if let Expr::Path(ep) = call.func.as_ref() {
            if let Some(last) = ep.path.segments.last() {
                let lower = last.ident.to_string().to_ascii_lowercase();
                if lower.contains("nonnegative")
                    || lower.contains("non_negative")
                    || lower.contains("positive")
                    || lower.contains("check_amount")
                    || lower.contains("validate_amount")
                {
                    for arg in &call.args {
                        if let Some(name) = ident_name(arg) {
                            self.mark_checked(&name);
                        }
                    }
                }
            }
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        let method = call.method.to_string();
        if matches!(method.as_str(), "is_negative" | "is_positive" | "signum") {
            if let Some(name) = ident_name(&call.receiver) {
                self.mark_checked(&name);
            }
        }
        if EFFECT_METHODS.contains(&method.as_str()) {
            self.info.calls_token_effect = true;
        }
        if matches!(method.as_str(), "set" | "remove") {
            let expr = Expr::MethodCall(call.clone());
            if util::chain_contains(&expr, "storage") {
                self.info.writes_storage = true;
            }
        }
        syn::visit::visit_expr_method_call(self, call);
    }
}

fn ident_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Path(ep) => ep.path.get_ident().map(ToString::to_string),
        Expr::Reference(r) => ident_name(&r.expr),
        Expr::Paren(p) => ident_name(&p.expr),
        _ => None,
    }
}

fn is_zero_lit(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(lit) => match &lit.lit {
            syn::Lit::Int(i) => i.base10_parse::<i128>().ok() == Some(0),
            _ => false,
        },
        Expr::Paren(p) => is_zero_lit(&p.expr),
        _ => false,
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
        Sor012.check(&ctx)
    }

    #[test]
    fn flags_unchecked_negative_amount() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn deposit(env: Env, from: Address, amount: i128) {
                    from.require_auth();
                    env.storage().persistent().set(&DataKey::Balance(from), &amount);
                }
            }
        };
        let findings = run(file);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_id, "SOR012");
        assert!(findings[0].message.contains("amount"));
    }

    #[test]
    fn allows_checked_positive_amount() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn deposit(env: Env, from: Address, amount: i128) {
                    from.require_auth();
                    if amount <= 0 {
                        panic!("amount must be positive");
                    }
                    env.storage().persistent().set(&DataKey::Balance(from), &amount);
                }
            }
        };
        assert!(run(file).is_empty());
    }

    #[test]
    fn allows_helper_nonnegative_check() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn deposit(env: Env, from: Address, amount: i128) {
                    from.require_auth();
                    Self::check_nonnegative_amount(amount);
                    env.storage().persistent().set(&DataKey::Balance(from), &amount);
                }
                fn check_nonnegative_amount(amount: i128) {
                    if amount < 0 {
                        panic!("negative amount");
                    }
                }
            }
        };
        assert!(run(file).is_empty());
    }
}
