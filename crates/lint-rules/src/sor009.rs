//! SOR009 `unprotected-wasm-upgrade`
//!
//! Detects public entrypoints in a `#[contractimpl]` block that call
//! `update_current_contract_wasm` (directly or transitively via a helper in
//! the same file) without calling `require_auth` or `require_auth_for_args`.
//!
//! In Soroban, contract upgrades replace the executing Wasm bytecode. An
//! unauthenticated upgrade entrypoint allows any account to take permanent
//! control of the contract and drain all funds or state.
//!
//! # References
//!
//! - Docs: `docs/rules/SOR009.md`

use syn::visit::Visit;
use syn::{Block, ExprMethodCall};

use lint_core::{CallGraph, Entrypoint, Finding, Rule, RuleContext, Severity};

const DOCS_URL: &str = "https://github.com/Mossad-esc/soroban-lint/blob/main/docs/rules/SOR009.md";

const UPGRADE_METHOD: &str = "update_current_contract_wasm";
const AUTH_METHODS: &[&str] = &["require_auth", "require_auth_for_args"];

/// Implementation of the `unprotected-wasm-upgrade` rule.
#[derive(Debug, Default)]
pub struct Sor009;

impl Rule for Sor009 {
    fn id(&self) -> &'static str {
        "SOR009"
    }

    fn name(&self) -> &'static str {
        "unprotected-wasm-upgrade"
    }

    fn default_severity(&self) -> Severity {
        Severity::Error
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
                if ep.name == "__constructor" {
                    continue;
                }
                if let Some(finding) = check_entrypoint(ep, ctx.path(), severity, &cg) {
                    findings.push(finding);
                }
            }
        }

        findings
    }
}

fn check_entrypoint(
    ep: &Entrypoint<'_>,
    path: &std::path::Path,
    severity: Severity,
    cg: &CallGraph,
) -> Option<Finding> {
    let body = scan_block(ep.block);
    let upgrades_wasm = body.upgrades_wasm || cg.reaches(&ep.name, &|n| n == UPGRADE_METHOD);
    let has_auth = body.has_auth || lint_core::fn_has_auth(cg, &ep.name);

    if upgrades_wasm && !has_auth {
        let message = format!(
            "entrypoint `{}` upgrades contract Wasm via `{UPGRADE_METHOD}` without calling `require_auth`",
            ep.name
        );
        Some(
            Finding::new(
                "SOR009",
                "unprotected-wasm-upgrade",
                severity,
                message,
                path,
                ep.line,
                ep.column,
            )
            .with_help(
                "load the admin address from storage and call `admin.require_auth()` before upgrading the contract Wasm",
            )
            .with_docs_url(DOCS_URL),
        )
    } else {
        None
    }
}

#[derive(Default)]
struct BodyInfo {
    upgrades_wasm: bool,
    has_auth: bool,
}

fn scan_block(block: &Block) -> BodyInfo {
    let mut visitor = BodyVisitor::default();
    visitor.visit_block(block);
    BodyInfo {
        upgrades_wasm: visitor.upgrades_wasm,
        has_auth: visitor.has_auth,
    }
}

#[derive(Default)]
struct BodyVisitor {
    upgrades_wasm: bool,
    has_auth: bool,
}

impl<'ast> Visit<'ast> for BodyVisitor {
    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        let method = call.method.to_string();
        if method == UPGRADE_METHOD {
            self.upgrades_wasm = true;
        }
        if AUTH_METHODS.contains(&method.as_str()) {
            self.has_auth = true;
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
        Sor009.check(&ctx)
    }

    #[test]
    fn flags_unprotected_upgrade() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) {
                    env.deployer().update_current_contract_wasm(new_wasm_hash);
                }
            }
        };
        let findings = run(file);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_id, "SOR009");
        assert!(findings[0].message.contains("upgrade"));
    }

    #[test]
    fn flags_upgrade_in_helper_without_auth() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) {
                    Self::do_upgrade(&env, new_wasm_hash);
                }
                fn do_upgrade(env: &Env, hash: BytesN<32>) {
                    env.deployer().update_current_contract_wasm(hash);
                }
            }
        };
        assert_eq!(run(file).len(), 1);
    }

    #[test]
    fn allows_authenticated_upgrade() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) {
                    let admin: Address = env.storage().instance().get(&DataKey::Admin).unwrap();
                    admin.require_auth();
                    env.deployer().update_current_contract_wasm(new_wasm_hash);
                }
            }
        };
        assert!(run(file).is_empty());
    }

    #[test]
    fn allows_auth_in_helper() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Vault {
                pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) {
                    Self::require_admin(&env);
                    env.deployer().update_current_contract_wasm(new_wasm_hash);
                }
                fn require_admin(env: &Env) {
                    let admin: Address = env.storage().instance().get(&DataKey::Admin).unwrap();
                    admin.require_auth();
                }
            }
        };
        assert!(run(file).is_empty());
    }
}
