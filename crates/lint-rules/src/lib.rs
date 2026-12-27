//! Built-in lint rules for `soroban-lint`.
//!
//! Each rule lives in its own module (`sor001`, `sor002`, ...). The
//! [`builtin_registry`] function wires the catalog together with the exact
//! identifiers, names, default severities, and categories from the README.

pub mod sor001;
pub mod sor002;
pub mod sor003;
pub mod sor004;
pub mod sor005;
pub mod sor006;
pub mod sor007;
pub mod sor008;
pub mod sor009;
pub mod sor010;
pub mod sor011;
pub mod sor012;
pub mod sor013;
pub mod sor014;
pub mod sor015;

use lint_core::{RuleRegistry, RuleStatus};

/// Builds a registry containing every built-in rule.
#[must_use]
pub fn builtin_registry() -> RuleRegistry {
    let mut registry = RuleRegistry::new();

    registry.register(
        Box::new(sor001::Sor001),
        "Access control",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor002::Sor002),
        "Arithmetic",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor003::Sor003),
        "Storage / TTL",
        RuleStatus::Implemented,
    );
    registry.register(Box::new(sor004::Sor004), "Storage", RuleStatus::Implemented);
    registry.register(
        Box::new(sor005::Sor005),
        "Storage / DoS",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor006::Sor006),
        "Error handling",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor007::Sor007),
        "Access control",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor008::Sor008),
        "Compatibility",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor009::Sor009),
        "Access control",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor010::Sor010),
        "Access control",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor011::Sor011),
        "Arithmetic",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor012::Sor012),
        "Input validation",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor013::Sor013),
        "Storage",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor014::Sor014),
        "Access control",
        RuleStatus::Implemented,
    );
    registry.register(
        Box::new(sor015::Sor015),
        "Access control",
        RuleStatus::Implemented,
    );

    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use lint_core::Severity;

    // (id, name, default severity, category)
    const CATALOG: &[(&str, &str, Severity, &str)] = &[
        (
            "SOR001",
            "missing-require-auth",
            Severity::Error,
            "Access control",
        ),
        (
            "SOR002",
            "unchecked-arithmetic",
            Severity::Warning,
            "Arithmetic",
        ),
        (
            "SOR003",
            "missing-ttl-extension",
            Severity::Warning,
            "Storage / TTL",
        ),
        (
            "SOR004",
            "critical-data-in-temporary",
            Severity::Error,
            "Storage",
        ),
        (
            "SOR005",
            "unbounded-storage-growth",
            Severity::Warning,
            "Storage / DoS",
        ),
        (
            "SOR006",
            "panic-in-entrypoint",
            Severity::Warning,
            "Error handling",
        ),
        (
            "SOR007",
            "unprotected-initialize",
            Severity::Error,
            "Access control",
        ),
        (
            "SOR008",
            "std-or-float-usage",
            Severity::Error,
            "Compatibility",
        ),
        (
            "SOR009",
            "unprotected-wasm-upgrade",
            Severity::Error,
            "Access control",
        ),
        (
            "SOR010",
            "auth-after-state-write",
            Severity::Warning,
            "Access control",
        ),
        (
            "SOR011",
            "divide-before-multiply",
            Severity::Warning,
            "Arithmetic",
        ),
        (
            "SOR012",
            "negative-amount-unchecked",
            Severity::Warning,
            "Input validation",
        ),
        (
            "SOR013",
            "storage-key-collision",
            Severity::Warning,
            "Storage",
        ),
        (
            "SOR014",
            "auth-key-mismatch",
            Severity::Warning,
            "Access control",
        ),
        (
            "SOR015",
            "untrusted-token-address",
            Severity::Warning,
            "Access control",
        ),
    ];

    #[test]
    fn registers_every_catalog_rule() {
        let registry = builtin_registry();
        assert_eq!(registry.len(), CATALOG.len());

        for (id, name, severity, category) in CATALOG {
            let entry = registry.get(id).unwrap_or_else(|| panic!("missing {id}"));
            assert_eq!(entry.name(), *name, "name mismatch for {id}");
            assert_eq!(
                entry.default_severity(),
                *severity,
                "severity mismatch for {id}"
            );
            assert_eq!(entry.category(), *category, "category mismatch for {id}");
        }
    }

    #[test]
    fn registration_order_matches_catalog() {
        let registry = builtin_registry();
        let ids: Vec<&str> = registry.iter().map(|entry| entry.id()).collect();
        let expected: Vec<&str> = CATALOG.iter().map(|(id, ..)| *id).collect();
        assert_eq!(ids, expected);
    }
}
