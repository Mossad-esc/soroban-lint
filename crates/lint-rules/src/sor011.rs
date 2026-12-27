//! SOR011 `divide-before-multiply`
//!
//! Detects arithmetic expressions that divide before multiplying, such as
//! `(a / b) * c` or `a.checked_div(b).unwrap().checked_mul(c)`.
//!
//! Integer division truncates toward zero. Performing division before
//! multiplication in Soroban DeFi, fee, share, or AMM formulas amplifies
//! rounding errors and can cause silent precision loss or zero-output swaps.
//!
//! # References
//!
//! - Docs: `docs/rules/SOR011.md`

use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{BinOp, Expr, ExprBinary, ExprMethodCall};

use lint_core::{util, Finding, Rule, RuleContext, Severity};

const DOCS_URL: &str = "https://github.com/Mossad-esc/soroban-lint/blob/main/docs/rules/SOR011.md";

const DIV_METHODS: &[&str] = &["checked_div", "wrapping_div", "saturating_div"];
const MUL_METHODS: &[&str] = &["checked_mul", "wrapping_mul", "saturating_mul"];

/// Implementation of the `divide-before-multiply` rule.
#[derive(Debug, Default)]
pub struct Sor011;

impl Rule for Sor011 {
    fn id(&self) -> &'static str {
        "SOR011"
    }

    fn name(&self) -> &'static str {
        "divide-before-multiply"
    }

    fn default_severity(&self) -> Severity {
        Severity::Warning
    }

    fn check(&self, ctx: &RuleContext<'_>) -> Vec<Finding> {
        let severity = ctx.config().severity_or(self.default_severity());
        let mut findings = Vec::new();

        for impl_block in &ctx.model().impls {
            for ep in &impl_block.entrypoints {
                scan_function(&ep.name, ep.block, ctx.path(), severity, &mut findings);
            }
            for helper in &impl_block.helpers {
                scan_function(
                    &helper.name,
                    helper.block,
                    ctx.path(),
                    severity,
                    &mut findings,
                );
            }
        }
        for helper in &ctx.model().helpers {
            scan_function(
                &helper.name,
                helper.block,
                ctx.path(),
                severity,
                &mut findings,
            );
        }

        findings
    }
}

fn scan_function(
    fn_name: &str,
    block: &syn::Block,
    path: &std::path::Path,
    severity: Severity,
    findings: &mut Vec<Finding>,
) {
    let mut visitor = DivMulVisitor {
        fn_name,
        path,
        severity,
        findings,
    };
    visitor.visit_block(block);
}

struct DivMulVisitor<'a> {
    fn_name: &'a str,
    path: &'a std::path::Path,
    severity: Severity,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for DivMulVisitor<'_> {
    fn visit_expr_binary(&mut self, expr: &'ast ExprBinary) {
        if matches!(expr.op, BinOp::Mul(_)) && is_div_expr(&expr.left) {
            let (line, col) = util::span_location(expr.op.span());
            self.findings.push(
                Finding::new(
                    "SOR011",
                    "divide-before-multiply",
                    self.severity,
                    format!(
                        "function `{}` performs division before multiplication; integer truncation may lose precision",
                        self.fn_name
                    ),
                    self.path,
                    line,
                    col,
                )
                .with_help(
                    "reorder to multiply before dividing: `(a * c) / b` (using checked math or a wider type to avoid overflow)",
                )
                .with_docs_url(DOCS_URL),
            );
        }
        syn::visit::visit_expr_binary(self, expr);
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        let method = call.method.to_string();
        if MUL_METHODS.contains(&method.as_str()) && receiver_has_div_method(&call.receiver) {
            let (line, col) = util::span_location(call.method.span());
            self.findings.push(
                Finding::new(
                    "SOR011",
                    "divide-before-multiply",
                    self.severity,
                    format!(
                        "function `{}` calls `{method}` on the result of a division; integer truncation may lose precision",
                        self.fn_name
                    ),
                    self.path,
                    line,
                    col,
                )
                .with_help(
                    "reorder to multiply before dividing (using checked math or a wider type to avoid overflow)",
                )
                .with_docs_url(DOCS_URL),
            );
        }
        syn::visit::visit_expr_method_call(self, call);
    }
}

fn is_div_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Binary(bin) => matches!(bin.op, BinOp::Div(_)),
        Expr::Paren(p) => is_div_expr(&p.expr),
        Expr::Group(g) => is_div_expr(&g.expr),
        Expr::Try(t) => is_div_expr(&t.expr),
        Expr::MethodCall(_) => receiver_has_div_method(expr),
        _ => false,
    }
}

fn receiver_has_div_method(expr: &Expr) -> bool {
    let mut current = expr;
    loop {
        match current {
            Expr::MethodCall(mc) => {
                let name = mc.method.to_string();
                if DIV_METHODS.contains(&name.as_str()) {
                    return true;
                }
                if matches!(
                    name.as_str(),
                    "unwrap" | "expect" | "unwrap_or" | "unwrap_or_default"
                ) {
                    current = &mc.receiver;
                } else {
                    return false;
                }
            }
            Expr::Paren(p) => current = &p.expr,
            Expr::Group(g) => current = &g.expr,
            Expr::Try(t) => current = &t.expr,
            _ => return false,
        }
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
        Sor011.check(&ctx)
    }

    #[test]
    fn flags_paren_div_then_mul() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Pool {
                pub fn quote(amount: i128, fee_bps: i128) -> i128 {
                    (amount / 10_000) * fee_bps
                }
            }
        };
        let findings = run(file);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_id, "SOR011");
    }

    #[test]
    fn flags_checked_div_then_checked_mul() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Pool {
                pub fn quote(amount: i128, fee_bps: i128) -> i128 {
                    amount.checked_div(10_000).unwrap().checked_mul(fee_bps).unwrap()
                }
            }
        };
        let findings = run(file);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_id, "SOR011");
    }

    #[test]
    fn allows_mul_before_div() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Pool {
                pub fn quote(amount: i128, fee_bps: i128) -> i128 {
                    (amount * fee_bps) / 10_000
                }
            }
        };
        assert!(run(file).is_empty());
    }
}
