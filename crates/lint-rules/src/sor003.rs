//! SOR003 `missing-ttl-extension`
//!
//! Detects writes to `persistent()` or `instance()` storage in a public
//! entrypoint that have no matching `extend_ttl` call on the same storage tier
//! — either directly in the body **or** in a helper reachable via the call
//! graph.
//!
//! # What is checked
//!
//! | Write | Required extension |
//! |---|---|
//! | `env.storage().persistent().set(…)` | `env.storage().persistent().extend_ttl(…)` |
//! | `env.storage().instance().set(…)` | `env.storage().instance().extend_ttl(…)` |
//!
//! `temporary()` writes are not in scope.
//!
//! # Call graph integration
//!
//! TTL extensions performed in a private helper called by the entrypoint are
//! credited to the entrypoint.  The call-graph credit is only applied when the
//! entrypoint body contains **no** direct `extend_ttl` call of any tier.  If
//! the body already calls `extend_ttl` directly (even on the wrong tier), the
//! per-tier analysis of the body is used as-is, and the call-graph result is
//! ignored.  This prevents a direct `instance().extend_ttl(…)` from
//! incorrectly suppressing a missing `persistent().extend_ttl(…)` finding.
//!
//! When the body has no direct `extend_ttl` at all, the call graph is
//! consulted: if any reachable callee calls `extend_ttl` (regardless of tier)
//! both tiers are considered satisfied.  This is the accepted trade-off for
//! cross-tier helper patterns — a helper bumping only the persistent tier will
//! also suppress a potential instance-tier finding, but that avoids false
//! positives on the common "centralised TTL bump" pattern.
//!
//! # References
//!
//! - README: [SOR003 · missing-ttl-extension](../../../../../README.md#sor003--missing-ttl-extension)

use syn::visit::Visit;
use syn::{Block, Expr, ExprMethodCall};

use lint_core::{CallGraph, Entrypoint, Finding, Rule, RuleContext, Severity};

const DOCS_URL: &str = "https://github.com/Mossad-esc/soroban-lint/blob/main/docs/rules/SOR003.md";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    Persistent,
    Instance,
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Tier::Persistent => "persistent",
            Tier::Instance => "instance",
        }
    }
}

#[derive(Debug, Default)]
struct TtlInfo {
    persistent_write: bool,
    persistent_ttl: bool,
    instance_write: bool,
    instance_ttl: bool,
    /// `true` when the body contains *any* direct `extend_ttl` call,
    /// regardless of tier.  Used to decide whether the call-graph credit
    /// should be applied (it is only applied when this is `false`, i.e. the
    /// body has no direct `extend_ttl` at all and TTL must be in a helper).
    has_any_direct_ttl: bool,
}

fn scan_block(block: &Block) -> TtlInfo {
    let mut v = TtlVisitor::default();
    v.visit_block(block);
    v.info
}

#[derive(Default)]
struct TtlVisitor {
    info: TtlInfo,
}

impl<'ast> Visit<'ast> for TtlVisitor {
    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        let method = call.method.to_string();
        let tier = receiver_tier(call);
        if let Some(tier) = tier {
            match method.as_str() {
                "set" | "remove" => match tier {
                    Tier::Persistent => self.info.persistent_write = true,
                    Tier::Instance => self.info.instance_write = true,
                },
                "extend_ttl" => {
                    self.info.has_any_direct_ttl = true;
                    match tier {
                        Tier::Persistent => self.info.persistent_ttl = true,
                        Tier::Instance => self.info.instance_ttl = true,
                    }
                }
                _ => {}
            }
        }
        syn::visit::visit_expr_method_call(self, call);
    }
}

fn receiver_tier(call: &ExprMethodCall) -> Option<Tier> {
    let expr = Expr::MethodCall(call.clone());
    if chain_has_tier(&expr, "persistent") {
        Some(Tier::Persistent)
    } else if chain_has_tier(&expr, "instance") {
        Some(Tier::Instance)
    } else {
        None
    }
}

fn chain_has_tier(expr: &Expr, tier_name: &str) -> bool {
    let mut current = expr;
    loop {
        match current {
            Expr::MethodCall(mc) => {
                if mc.method == tier_name {
                    return true;
                }
                current = &mc.receiver;
            }
            Expr::Field(f) => current = &f.base,
            Expr::Try(t) => current = &t.expr,
            Expr::Paren(p) => current = &p.expr,
            Expr::Group(g) => current = &g.expr,
            Expr::Reference(r) => current = &r.expr,
            _ => return false,
        }
    }
}

/// Implementation of the `missing-ttl-extension` rule.
#[derive(Debug, Default)]
pub struct Sor003;

impl Rule for Sor003 {
    fn id(&self) -> &'static str {
        "SOR003"
    }

    fn name(&self) -> &'static str {
        "missing-ttl-extension"
    }

    fn default_severity(&self) -> Severity {
        Severity::Warning
    }

    fn check(&self, ctx: &RuleContext<'_>) -> Vec<Finding> {
        let severity = ctx.config().severity_or(self.default_severity());
        let cg = CallGraph::build(ctx.ast());
        let mut findings = Vec::new();

        for impl_block in &ctx.model().impls {
            for ep in &impl_block.entrypoints {
                let info = scan_block(ep.block);

                // The call-graph credit is only applied when the body has NO
                // direct `extend_ttl` call at all.  If the body already calls
                // `extend_ttl` directly (even on the wrong tier), we trust the
                // per-tier body analysis and do not consult the call graph.
                // This prevents `instance().extend_ttl(…)` from silencing a
                // missing `persistent().extend_ttl(…)` finding.
                let helper_has_ttl =
                    !info.has_any_direct_ttl && lint_core::fn_has_extend_ttl(&cg, &ep.name);

                // Persistent write without persistent extend_ttl (direct or helper).
                if info.persistent_write && !info.persistent_ttl && !helper_has_ttl {
                    findings.push(make_finding(ep, ctx, severity, Tier::Persistent));
                }

                // Instance write without instance extend_ttl (direct or helper).
                if info.instance_write && !info.instance_ttl && !helper_has_ttl {
                    findings.push(make_finding(ep, ctx, severity, Tier::Instance));
                }
            }
        }

        findings
    }
}

fn make_finding(
    ep: &Entrypoint<'_>,
    ctx: &RuleContext<'_>,
    severity: Severity,
    tier: Tier,
) -> Finding {
    let message = format!(
        "entrypoint `{}` writes to `{}()` storage but never calls `extend_ttl` on that tier",
        ep.name,
        tier.as_str(),
    );
    let help = format!(
        "add `env.storage().{}().extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO)` \
         after the write to keep the entry alive",
        tier.as_str(),
    );
    Finding::new(
        "SOR003",
        "missing-ttl-extension",
        severity,
        message,
        ctx.path(),
        ep.line,
        ep.column,
    )
    .with_help(help)
    .with_docs_url(DOCS_URL)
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
        Sor003.check(&ctx)
    }

    #[test]
    fn flags_persistent_write_without_extend_ttl() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Token {
                pub fn register(env: Env, user: Address) {
                    user.require_auth();
                    env.storage().persistent().set(&DataKey::User(user), &true);
                }
            }
        };
        let findings = run(file);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].message.contains("persistent"));
    }

    #[test]
    fn does_not_flag_with_direct_extend_ttl() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Token {
                pub fn register(env: Env, user: Address) {
                    user.require_auth();
                    let key = DataKey::User(user);
                    env.storage().persistent().set(&key, &true);
                    env.storage().persistent().extend_ttl(&key, 1000u32, 10000u32);
                }
            }
        };
        assert!(run(file).is_empty());
    }

    #[test]
    fn credits_extend_ttl_in_helper() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Token {
                pub fn register(env: Env, user: Address) {
                    user.require_auth();
                    env.storage().persistent().set(&DataKey::User(user), &true);
                    Self::bump_ttl(&env);
                }
                fn bump_ttl(env: &Env) {
                    env.storage().persistent().extend_ttl(&DataKey::User, 1000u32, 10000u32);
                }
            }
        };
        assert!(
            run(file).is_empty(),
            "extend_ttl in helper should be credited"
        );
    }

    #[test]
    fn does_not_flag_temporary_write() {
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Token {
                pub fn cache(env: Env, val: u32) {
                    env.storage().temporary().set(&DataKey::Cache, &val);
                }
            }
        };
        assert!(run(file).is_empty());
    }

    #[test]
    fn instance_extend_ttl_does_not_satisfy_persistent_write() {
        // A persistent write paired with only an instance extend_ttl in the
        // same body should fire a finding.  The instance extend_ttl is a
        // direct body call (has_any_direct_ttl = true), so the call-graph
        // credit path is not consulted, and the per-tier analysis correctly
        // sees persistent_ttl = false.
        let file: syn::File = parse_quote! {
            #[contractimpl]
            impl Token {
                pub fn mixed(env: Env, admin: Address) {
                    admin.require_auth();
                    env.storage().persistent().set(&DataKey::User(admin), &true);
                    env.storage().instance().extend_ttl(1000u32, 10000u32);
                }
            }
        };
        let findings = run(file);
        assert_eq!(
            findings.len(),
            1,
            "persistent write with only instance extend_ttl must be flagged"
        );
        assert!(
            findings[0].message.contains("persistent"),
            "finding should mention the persistent tier"
        );
    }
}
