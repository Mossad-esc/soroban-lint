//! Implementations of the CLI subcommands.
//!
//! The `check` command implements the full pipeline described in the README's
//! "How It Works" section:
//!
//! ```text
//! Discovery -> Parse -> ContractModel -> Rule engine -> Filter -> Render
//! ```
//!
//! # Configuration precedence (highest → lowest)
//!
//! | Layer | Source |
//! |---|---|
//! | 1 | Inline suppression comments (`// soroban-lint: allow(…)`) |
//! | 2 | CLI flags (`--select`, `--ignore`, `--fail-on`, `--min-severity`, …) |
//! | 3 | `soroban-lint.toml` (loaded here) |
//! | 4 | Built-in defaults |

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::time::Instant;

use lint_core::{
    apply_baseline, apply_suppressions, baseline_from_findings, find_config, load_baseline,
    load_config, save_baseline, scan_suppressions, CallGraph, ConfigError, ContractModel,
    DiscoveryOptions, Finding, LintConfig, ResolvedRuleConfig, RuleConfig, RuleContext,
    RuleRegistry, RuleStatus, Severity,
};
use lint_report::{
    json::JsonReporter, pretty::PrettyReporter, sarif::SarifReporter, Report, Reporter,
};
use lint_rules::builtin_registry;

use crate::cli::{CheckArgs, ExplainArgs, Format};
use crate::exit::{self, ExitCode};

/// Runs `soroban-lint check`.
pub fn check(args: CheckArgs) -> ExitCode {
    let registry = builtin_registry();

    // ── Validate --select / --ignore IDs ─────────────────────────────────
    let select_ids = match parse_and_validate_ids(&args.select, "--select", &registry) {
        Ok(ids) => ids,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::Error;
        }
    };
    let ignore_ids = match parse_and_validate_ids(&args.ignore, "--ignore", &registry) {
        Ok(ids) => ids,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::Error;
        }
    };

    // (all three formats are now implemented; no format guard needed)

    // ── Load configuration (layer 3) ──────────────────────────────────────
    let lint_config = match load_lint_config(args.config.as_deref(), &args.path) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::Error;
        }
    };

    // ── Resolve effective settings: CLI overrides config ──────────────────
    // Layer 2 (CLI) beats layer 3 (config file).
    let min_severity: Severity = args.min_severity.into();
    // fail_on: CLI flag beats config.
    let fail_on: Severity = {
        let cli_default: Severity = args.fail_on.into();
        // If the user explicitly passed --fail-on the clap default is "error";
        // we use CLI always since we have no way to distinguish "explicitly set"
        // from "default" in clap without extra tracking.  The config value is
        // used as a fallback only when we detect the CLI default matches the
        // built-in default (error).
        if cli_default == Severity::Error {
            lint_config.general.fail_on
        } else {
            cli_default
        }
    };
    let include_tests = args.include_tests || lint_config.general.include_tests;
    let use_color = color_enabled(args.no_color);

    // ── Discovery ─────────────────────────────────────────────────────────
    let start = Instant::now();
    let mut options = DiscoveryOptions::with_include_tests(include_tests);
    options.exclude = lint_config.general.exclude.clone();

    let discovery = if let Some(ref git_ref) = args.changed_since {
        match changed_rust_files(git_ref, &args.path) {
            Ok(changed_paths) => {
                if changed_paths.is_empty() {
                    let report = Report {
                        findings: Vec::new(),
                        files_scanned: 0,
                        elapsed: start.elapsed(),
                        baselined_count: 0,
                    };
                    let rendered = match args.format {
                        Format::Pretty => PrettyReporter::new(use_color).render(&report),
                        Format::Json => JsonReporter::new().render(&report),
                        Format::Sarif => SarifReporter::new().render(&report),
                    };
                    if let Ok(text) = rendered {
                        if let Some(ref output_path) = args.output {
                            let _ = write_file(output_path, &text);
                        } else {
                            print!("{text}");
                            let _ = io::stdout().flush();
                        }
                    }
                    return ExitCode::Clean;
                }
                lint_core::discover(&changed_paths, &options)
            }
            Err(msg) => {
                eprintln!("error: {msg}");
                return ExitCode::Error;
            }
        }
    } else {
        lint_core::discover(&args.path, &options)
    };

    let had_parse_errors = discovery.has_errors();
    for error in &discovery.errors {
        eprintln!(
            "error: could not parse `{}`: {} ({}:{})",
            error.path.display(),
            error.message,
            error.line,
            error.column,
        );
    }

    // ── Analysis (parallel per-file, shared crate-wide call graphs) ───────
    // Group discovered files by crate (when known) and build one shared
    // CallGraph per crate so helpers defined in sibling modules (e.g.
    // src/auth.rs) are credited to entrypoints in src/lib.rs.
    let files_scanned = discovery.files.len() + discovery.errors.len();

    use rayon::prelude::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    let mut crate_graphs: HashMap<String, Arc<CallGraph>> = HashMap::new();
    {
        let mut by_crate: HashMap<String, Vec<&syn::File>> = HashMap::new();
        for sf in &discovery.files {
            if let Some(ref cname) = sf.crate_name {
                by_crate.entry(cname.clone()).or_default().push(&sf.ast);
            }
        }
        for (cname, asts) in by_crate {
            crate_graphs.insert(cname, Arc::new(CallGraph::build_multi(&asts)));
        }
    }

    // Collect (path, source, optional crate_name) tuples to avoid Send issues
    // with pre-parsed `syn::File` ASTs.
    let file_inputs: Vec<(PathBuf, String, Option<String>)> = discovery
        .files
        .into_iter()
        .map(|sf| (sf.path, sf.source, sf.crate_name))
        .collect();

    let per_file_results: Vec<Vec<Finding>> = file_inputs
        .par_iter()
        .map(|(path, source, crate_name)| {
            // Re-parse; this is cheap relative to rule execution.
            let ast = match syn::parse_file(source) {
                Ok(a) => a,
                Err(_) => return Vec::new(),
            };
            let model = ContractModel::build(&ast);
            let supp_map = scan_suppressions(source);
            let crate_cg = crate_name
                .as_deref()
                .and_then(|name| crate_graphs.get(name))
                .map(Arc::as_ref);

            let mut file_findings: Vec<Finding> = Vec::new();

            for diag in &supp_map.diagnostics {
                file_findings.push(Finding::new(
                    "suppression",
                    "unknown-suppression-id",
                    Severity::Warning,
                    &diag.message,
                    path,
                    diag.line,
                    1,
                ));
            }

            for entry in registry.iter() {
                if entry.status() == RuleStatus::Planned {
                    continue;
                }
                if !should_run_rule(entry.id(), &select_ids, &ignore_ids) {
                    continue;
                }
                let resolved = lint_config.rule(entry.id());
                if !resolved.enabled {
                    continue;
                }
                let rule_config = resolved_to_rule_config(&resolved);
                let mut ctx = RuleContext::new(&ast, path, source, &model, &rule_config);
                if let Some(cg) = crate_cg {
                    ctx = ctx.with_call_graph(cg);
                }
                file_findings.extend(entry.rule().check(&ctx));
            }

            let file_findings = apply_suppressions(file_findings, &supp_map);
            file_findings
                .into_iter()
                .filter(|f| f.severity >= min_severity)
                .collect()
        })
        .collect();

    let mut all_findings: Vec<Finding> = per_file_results.into_iter().flatten().collect();

    // Sort for deterministic output regardless of thread scheduling.
    all_findings.sort_by(|a, b| {
        (&a.file, a.line, a.column, &a.rule_id).cmp(&(&b.file, b.line, b.column, &b.rule_id))
    });

    // ── Baseline (--baseline / --update-baseline) ─────────────────────────
    let workspace_root = detect_workspace_root(&args.path);
    let baselined_count;

    if args.update_baseline {
        // Write current findings as the new baseline, then exit 0.
        let baseline_path = match &args.baseline {
            Some(p) => p.clone(),
            None => {
                eprintln!("error: --update-baseline requires --baseline <FILE>");
                return ExitCode::Error;
            }
        };
        let baseline = baseline_from_findings(&all_findings, &workspace_root);
        if let Err(e) = save_baseline(&baseline, &baseline_path) {
            eprintln!("error: {e}");
            return ExitCode::Error;
        }
        println!(
            "Baseline written to `{}` ({} findings)",
            baseline_path.display(),
            all_findings.len()
        );
        return ExitCode::Clean;
    }

    if let Some(ref baseline_path) = args.baseline {
        if !baseline_path.exists() {
            eprintln!(
                "error: baseline file `{}` not found; \
                 run with --update-baseline to create it",
                baseline_path.display()
            );
            return ExitCode::Error;
        }
        let baseline = match load_baseline(baseline_path) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::Error;
            }
        };
        let (kept, suppressed) = apply_baseline(all_findings, &baseline, &workspace_root);
        all_findings = kept;
        baselined_count = suppressed;
    } else {
        baselined_count = 0;
    }

    // ── Render ────────────────────────────────────────────────────────────
    let elapsed = start.elapsed();
    let report = Report {
        findings: all_findings,
        files_scanned,
        elapsed,
        baselined_count,
    };

    let rendered = match args.format {
        Format::Pretty => {
            let reporter = PrettyReporter::new(use_color);
            reporter.render(&report)
        }
        Format::Json => {
            let reporter = JsonReporter::new();
            reporter.render(&report)
        }
        Format::Sarif => {
            let reporter = SarifReporter::new();
            reporter.render(&report)
        }
    };

    let rendered = match rendered {
        Ok(text) => text,
        Err(err) => {
            eprintln!("error: failed to render report: {err}");
            return ExitCode::Error;
        }
    };

    if let Some(ref output_path) = args.output {
        if let Err(err) = write_file(output_path, &rendered) {
            eprintln!(
                "error: could not write output to `{}`: {err}",
                output_path.display()
            );
            return ExitCode::Error;
        }
    } else {
        print!("{rendered}");
        let _ = io::stdout().flush();
    }

    if had_parse_errors {
        return ExitCode::Error;
    }

    exit::code_for_findings(&report.findings, fail_on)
}

/// Runs `soroban-lint rules`.
///
/// Prints a table of all rules: ID, name, default severity, category, status.
/// When a `soroban-lint.toml` is present, shows the effective (possibly
/// overridden) severity and enabled state.
pub fn rules() -> ExitCode {
    let registry = builtin_registry();

    // Try to load config from the current directory so we can show effective
    // severity/enabled for each rule.
    let lint_config = find_config(std::path::Path::new("."))
        .and_then(|p| load_config(&p).ok())
        .unwrap_or_default();

    println!(
        "{:<8}{:<30}{:<12}{:<20}{:<12}STATUS",
        "ID", "NAME", "SEVERITY", "CATEGORY", "ENABLED"
    );
    println!("{}", "-".repeat(90));
    for entry in registry.iter() {
        let resolved = lint_config.rule(entry.id());
        let effective_severity = resolved
            .severity
            .unwrap_or_else(|| entry.default_severity());
        let enabled = if resolved.enabled { "yes" } else { "no" };
        println!(
            "{:<8}{:<30}{:<12}{:<20}{:<12}{}",
            entry.id(),
            entry.name(),
            effective_severity,
            entry.category(),
            enabled,
            entry.status().as_str(),
        );
    }
    ExitCode::Clean
}

/// Runs `soroban-lint explain <ID>`.
///
/// Prints the full Markdown documentation for the rule, embedded at compile
/// time from `docs/rules/<ID>.md`. Accepts lower-case IDs.
/// Exits with code 2 for unknown IDs.
pub fn explain(args: ExplainArgs) -> ExitCode {
    let registry = builtin_registry();
    let normalized = args.id.to_ascii_uppercase();
    if !registry.is_known_id(&normalized) {
        eprintln!(
            "error: unknown rule `{}`; run `soroban-lint rules` to list valid IDs",
            args.id
        );
        return ExitCode::Error;
    }
    match crate::docs::rule_doc(&normalized) {
        Some(text) => {
            print!("{text}");
            ExitCode::Clean
        }
        None => {
            // Known ID but no embedded doc yet (shouldn't happen after Commit 9).
            eprintln!("error: no documentation available for `{normalized}`");
            ExitCode::Error
        }
    }
}

/// Runs `soroban-lint init`.
///
/// Writes the default `soroban-lint.toml` to the current directory.
/// Refuses to overwrite an existing file (exit code 2).
pub fn init() -> ExitCode {
    let path = PathBuf::from("soroban-lint.toml");
    if path.exists() {
        eprintln!(
            "error: `{}` already exists; remove it first or edit it directly",
            path.display()
        );
        return ExitCode::Error;
    }
    match std::fs::write(&path, lint_core::DEFAULT_CONFIG_CONTENT) {
        Ok(()) => {
            println!("Created `{}`", path.display());
            ExitCode::Clean
        }
        Err(err) => {
            eprintln!("error: could not write `{}`: {err}", path.display());
            ExitCode::Error
        }
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Loads the effective `LintConfig` for a run.
///
/// Priority: `--config` flag > auto-discovered `soroban-lint.toml` > defaults.
fn load_lint_config(
    config_arg: Option<&std::path::Path>,
    paths: &[PathBuf],
) -> Result<LintConfig, ConfigError> {
    if let Some(explicit) = config_arg {
        return load_config(explicit);
    }
    // Search upward from the first analysis path.
    let start = paths.first().and_then(|p| {
        if p.is_dir() {
            Some(p.as_path())
        } else {
            p.parent()
        }
    });
    if let Some(dir) = start {
        if let Some(found) = find_config(dir) {
            return load_config(&found);
        }
    }
    Ok(LintConfig::default())
}

/// Converts a `ResolvedRuleConfig` into the `RuleConfig` consumed by rules.
fn resolved_to_rule_config(resolved: &ResolvedRuleConfig) -> RuleConfig {
    RuleConfig {
        enabled: resolved.enabled,
        severity: resolved.severity,
        allow_function_names: resolved.allow_function_names.clone(),
        check_cargo_profile: resolved.check_cargo_profile,
        critical_keys: resolved.critical_keys.clone(),
        init_names: resolved.init_names.clone(),
    }
}

/// Parses and validates a comma-separated list of rule IDs.
fn parse_and_validate_ids(
    raw: &Option<String>,
    flag: &str,
    registry: &RuleRegistry,
) -> Result<Vec<String>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    for id in split_ids(raw) {
        let upper = id.to_ascii_uppercase();
        if !registry.is_known_id(&upper) {
            return Err(format!("unknown rule id `{id}` passed to {flag}"));
        }
        ids.push(upper);
    }
    Ok(ids)
}

fn should_run_rule(id: &str, select: &[String], ignore: &[String]) -> bool {
    if !select.is_empty() && !select.iter().any(|s| s == id) {
        return false;
    }
    if ignore.iter().any(|s| s == id) {
        return false;
    }
    true
}

fn split_ids(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',').map(str::trim).filter(|id| !id.is_empty())
}

fn color_enabled(no_color_flag: bool) -> bool {
    if no_color_flag || std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    std::io::stdout().is_terminal()
}

fn write_file(path: &PathBuf, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(path, content)
}

/// Detects the workspace root for fingerprinting.
///
/// Walks up from the first analysis path looking for a `Cargo.toml` or
/// `.git` directory. Falls back to the current directory.
fn detect_workspace_root(paths: &[PathBuf]) -> PathBuf {
    let start = paths
        .first()
        .and_then(|p| {
            if p.is_dir() {
                Some(p.as_path())
            } else {
                p.parent()
            }
        })
        .unwrap_or_else(|| std::path::Path::new("."));

    let mut current = start;
    loop {
        if current.join(".git").is_dir() || current.join("Cargo.toml").is_file() {
            return current.to_path_buf();
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => break,
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Returns existing `.rs` files changed relative to `git_ref` (restricted to
/// `paths` when non-empty).
fn changed_rust_files(git_ref: &str, paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let output = std::process::Command::new("git")
        .args(["diff", "--name-only", "--diff-filter=ACMR", git_ref, "--"])
        .args(paths)
        .output()
        .map_err(|e| format!("failed to run `git diff`: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`git diff {git_ref}` failed: {}",
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut files = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.ends_with(".rs") {
            continue;
        }
        let path = PathBuf::from(trimmed);
        if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}
