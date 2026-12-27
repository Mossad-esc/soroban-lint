//! SOR013 `storage-key-collision`
//!
//! Detects distinct `const` or `static` storage-key declarations in the same
//! file that resolve to the exact same `symbol_short!("...")` literal.
//!
//! In Soroban, storage keys share a flat namespace per storage tier
//! (`instance`, `persistent`, `temporary`). Two distinct key constants mapped
//! to the same short symbol silently overwrite each other's state.
//!
//! # References
//!
//! - Docs: `docs/rules/SOR013.md`

use std::collections::HashMap;

use syn::{Expr, Item, Lit};

use lint_core::{util, Finding, Rule, RuleContext, Severity};

const DOCS_URL: &str = "https://github.com/Mossad-esc/soroban-lint/blob/main/docs/rules/SOR013.md";

/// Implementation of the `storage-key-collision` rule.
#[derive(Debug, Default)]
pub struct Sor013;

impl Rule for Sor013 {
    fn id(&self) -> &'static str {
        "SOR013"
    }

    fn name(&self) -> &'static str {
        "storage-key-collision"
    }

    fn default_severity(&self) -> Severity {
        Severity::Warning
    }

    fn check(&self, ctx: &RuleContext<'_>) -> Vec<Finding> {
        let severity = ctx.config().severity_or(self.default_severity());
        let mut seen: HashMap<String, (String, usize)> = HashMap::new();
        let mut findings = Vec::new();

        for item in &ctx.ast().items {
            let (name, expr, line, col) = match item {
                Item::Const(c) => {
                    let (l, col) = util::span_location(c.ident.span());
                    (c.ident.to_string(), c.expr.as_ref(), l, col)
                }
                Item::Static(s) => {
                    let (l, col) = util::span_location(s.ident.span());
                    (s.ident.to_string(), s.expr.as_ref(), l, col)
                }
                _ => continue,
            };

            let Some(symbol_val) = extract_symbol_short(expr) else {
                continue;
            };

            if let Some((prev_name, prev_line)) = seen.get(&symbol_val) {
                if prev_name != &name {
                    let message = format!(
                        "constant `{name}` uses `symbol_short!(\"{symbol_val}\")`, which collides with `{prev_name}` (line {prev_line})"
                    );
                    findings.push(
                        Finding::new(
                            "SOR013",
                            "storage-key-collision",
                            severity,
                            message,
                            ctx.path(),
                            line,
                            col,
                        )
                        .with_help(
                            "give each storage key a distinct short symbol or use a `#[contracttype] enum DataKey` so the compiler guarantees unique discriminants",
                        )
                        .with_docs_url(DOCS_URL),
                    );
                }
            } else {
                seen.insert(symbol_val, (name, line));
            }
        }

        findings
    }
}

fn extract_symbol_short(expr: &Expr) -> Option<String> {
    let Expr::Macro(mac) = expr else {
        return None;
    };
    let last = mac.mac.path.segments.last()?;
    if last.ident != "symbol_short" {
        return None;
    }
    let lit: Lit = mac.mac.parse_body().ok()?;
    match lit {
        Lit::Str(s) => Some(s.value()),
        _ => None,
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
        Sor013.check(&ctx)
    }

    #[test]
    fn flags_duplicate_symbol_short_constants() {
        let file: syn::File = parse_quote! {
            const ADMIN: Symbol = symbol_short!("ADM");
            const OWNER: Symbol = symbol_short!("ADM");
        };
        let findings = run(file);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_id, "SOR013");
        assert!(findings[0].message.contains("OWNER"));
        assert!(findings[0].message.contains("ADMIN"));
    }

    #[test]
    fn allows_distinct_symbol_short_constants() {
        let file: syn::File = parse_quote! {
            const ADMIN: Symbol = symbol_short!("ADM");
            const OWNER: Symbol = symbol_short!("OWN");
        };
        assert!(run(file).is_empty());
    }
}
