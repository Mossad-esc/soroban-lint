//! SOR010 `auth-after-state-write`
//!
//! Detects public entrypoints in a `#[contractimpl]` block where a storage
//! mutation (`env.storage()...set/remove`) appears in a statement before the
//! first `require_auth` or `require_auth_for_args` call.
//!
//! Authorization checks should always run before mutating contract state to
//! uphold checks-effects-interactions hygiene and prevent unnecessary state
//! reads/writes on unauthorized invocations.
//!
//! # References
//!
//! - Docs: `docs/rules/SOR010.md`

use syn::visit::Visit;
use syn::{Expr, ExprMethodCall, Stmt};

use lint_core::{util, Finding, Rule, RuleContext, Severity};

const DOCS_URL: &str = "https://github.com/Mossad-esc/soroban-lint/blob/main/docs/rules/SOR010.md";

const STORAGE_MUTATING_METHODS: &[&str] = &["set", "remove"];
const AUTH_METHODS: &[&str] = &["require_auth", "require_auth_for_args"];

/// Implementation of the `auth-after-state-write` rule.
#[derive(Debug, Default)]
pub struct Sor010;

impl Rule for Sor010 {
    fn id(&self) -> &'static str {
        "SOR010"
    }

    fn name(&self) -> &'static str {
        "auth-after-state-write"
    }

    fn default_severity(&self) -> Severity {
        Severity::Warning
    }

    fn check(&self, ctx: &RuleContext<'_>) -> Vec<Finding> {
        let severity = ctx.config().severity_or(self.default_severity());
        let mut findings = Vec::new();

        for impl_block in &ctx.model().impls {
            for ep in &impl_block.entrypoints {
                let mut first_write_line: Option<usize> = None;
                let mut auth_after_write_pos: Option<(usize, usize)> = None;
                let mut seen_auth = false;

                for stmt in &ep.block.stmts {
                    let info = scan_stmt(stmt);
                    if !seen_auth && info.has_auth {
                        if first_write_line.is_some() {
                            auth_after_write_pos = info.auth_pos;
                            break;
                        }
                        seen_auth = true;
                    }
                    if !seen_auth && info.writes_storage && first_write_line.is_none() {
                        first_write_line = info.write_line;
                    }
                }

                if let (Some(write_line), Some((auth_line, auth_col))) =
                    (first_write_line, auth_after_write_pos)
                {
                    let message = format!(
                        "entrypoint `{}` mutates storage (line {write_line}) before calling `require_auth`",
                        ep.name
                    );
                    findings.push(
                        Finding::new(
                            "SOR010",
                            "auth-after-state-write",
                            severity,
                            message,
                            ctx.path(),
                            auth_line,
                            auth_col,
                        )
                        .with_help(
                            "move `require_auth()` / `require_auth_for_args()` before the first storage write",
                        )
                        .with_docs_url(DOCS_URL),
                    );
                }
            }
        }

        findings
    }
}

#[derive(Default)]
struct StmtInfo {
    writes_storage: bool,
    write_line: Option<usize>,
    has_auth: bool,
    auth_pos: Option<(usize, usize)>,
}

fn scan_stmt(stmt: &Stmt) -> StmtInfo {
    let mut visitor = StmtVisitor::default();
    visitor.visit_stmt(stmt);
    visitor.info
}

#[derive(Default)]
struct StmtVisitor {
    info: StmtInfo,
}

impl<'ast> Visit<'ast> for StmtVisitor {
    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        let method = call.method.to_string();
        if AUTH_METHODS.contains(&method.as_str()) && !self.info.has_auth {
            self.info.has_auth = true;
            self.info.auth_pos = Some(util::span_location(call.method.span()));
        }
        if STORAGE_MUTATING_METHODS.contains(&method.as_str()) {
            let expr = Expr::MethodCall(call.clone());
            if util::chain_contains(&expr, "storage") && !self.info.writes_storage {
                self.info.writes_storage = true;
                self.info.write_line = Some(util::span_location(call.method.span()).0);
            }
        }
        syn::visit::visit_expr_method_call(self, call);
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
        Sor010.check(&ctx)
    }

    #[test]
    fn flags_write_before_auth() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Token {
                pub fn set_fee(env: Env, admin: Address, fee: i128) {
                    env.storage().instance().set(&DataKey::Fee, &fee);
                    admin.require_auth();
                }
            }
        };
        let findings = run(file);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_id, "SOR010");
        assert!(findings[0].message.contains("set_fee"));
    }

    #[test]
    fn allows_auth_before_write() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Token {
                pub fn set_fee(env: Env, admin: Address, fee: i128) {
                    admin.require_auth();
                    env.storage().instance().set(&DataKey::Fee, &fee);
                }
            }
        };
        assert!(run(file).is_empty());
    }

    #[test]
    fn ignores_non_storage_set_before_auth() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Token {
                pub fn update(env: Env, admin: Address, mut map: Map<u32, u32>) {
                    map.set(1u32, 2u32);
                    admin.require_auth();
                    env.storage().instance().set(&DataKey::Map, &map);
                }
            }
        };
        assert!(run(file).is_empty());
    }
}
