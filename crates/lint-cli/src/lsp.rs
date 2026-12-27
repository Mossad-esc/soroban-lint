//! Lightweight stdio Language Server Protocol (LSP) server for `soroban-lint`.
//!
//! Speaks JSON-RPC 2.0 framed with `Content-Length` headers over stdin/stdout
//! with zero async-runtime dependencies. Supports:
//!
//! - `initialize` / `initialized`
//! - `textDocument/didOpen`
//! - `textDocument/didChange` (full document sync)
//! - `textDocument/didSave`
//! - `textDocument/didClose`
//! - `shutdown` / `exit`
//!
//! On every open/change/save of a `.rs` document, runs all enabled built-in
//! rules (honouring `soroban-lint.toml` and inline suppression comments) and
//! emits `textDocument/publishDiagnostics`.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use lint_core::{
    apply_suppressions, find_config, load_config, scan_suppressions, ContractModel, Finding,
    LintConfig, RuleConfig, RuleContext, RuleRegistry, RuleStatus, Severity,
};
use lint_rules::builtin_registry;
use serde_json::{json, Value};

use crate::exit::ExitCode;

/// Runs the LSP server over standard input and output.
pub fn run_stdio() -> ExitCode {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();

    match serve(&mut reader, &mut writer) {
        Ok(()) => ExitCode::Clean,
        Err(err) => {
            eprintln!("error: LSP server failed: {err}");
            ExitCode::Error
        }
    }
}

/// Core event loop over arbitrary `BufRead` / `Write` streams (used by tests).
pub fn serve<R: BufRead, W: Write>(reader: &mut R, writer: &mut W) -> io::Result<()> {
    let registry = builtin_registry();
    let mut workspace_config = LintConfig::default();
    let mut shutdown_requested = false;

    while let Some(msg) = read_message(reader)? {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();
        let params = msg.get("params").unwrap_or(&Value::Null);

        match method {
            Some("initialize") => {
                if let Some(root) = extract_root_path(params) {
                    if let Some(cfg_path) = find_config(&root) {
                        if let Ok(cfg) = load_config(&cfg_path) {
                            workspace_config = cfg;
                        }
                    }
                }

                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": {
                        "capabilities": {
                            "textDocumentSync": {
                                "openClose": true,
                                "change": 1,
                                "save": { "includeText": true }
                            }
                        },
                        "serverInfo": {
                            "name": "soroban-lint",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                });
                write_message(writer, &response)?;
            }
            Some("initialized") => {}
            Some("textDocument/didOpen") => {
                if let (Some(uri), Some(text)) = (
                    params
                        .pointer("/textDocument/uri")
                        .and_then(Value::as_str),
                    params
                        .pointer("/textDocument/text")
                        .and_then(Value::as_str),
                ) {
                    publish_for_text(writer, uri, text, &registry, &workspace_config)?;
                }
            }
            Some("textDocument/didChange") => {
                let uri = params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str);
                let text = params
                    .get("contentChanges")
                    .and_then(Value::as_array)
                    .and_then(|changes| changes.last())
                    .and_then(|last| last.get("text"))
                    .and_then(Value::as_str);
                if let (Some(uri), Some(text)) = (uri, text) {
                    publish_for_text(writer, uri, text, &registry, &workspace_config)?;
                }
            }
            Some("textDocument/didSave") => {
                if let Some(uri) = params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                {
                    let text = params.get("text").and_then(Value::as_str).map(str::to_owned).or_else(
                        || uri_to_path(uri).and_then(|p| std::fs::read_to_string(p).ok()),
                    );
                    if let Some(text) = text {
                        publish_for_text(writer, uri, &text, &registry, &workspace_config)?;
                    }
                }
            }
            Some("textDocument/didClose") => {
                if let Some(uri) = params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                {
                    publish_diagnostics(writer, uri, Vec::new())?;
                }
            }
            Some("shutdown") => {
                shutdown_requested = true;
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": Value::Null
                });
                write_message(writer, &response)?;
            }
            Some("exit") => {
                break;
            }
            _ => {
                // Unknown request (has an `id`): respond with MethodNotFound.
                if let Some(req_id) = id {
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32601,
                            "message": format!(
                                "method not found: {}",
                                method.unwrap_or("<none>")
                            )
                        }
                    });
                    write_message(writer, &response)?;
                }
                if shutdown_requested {
                    break;
                }
            }
        }
    }

    Ok(())
}

fn publish_for_text<W: Write>(
    writer: &mut W,
    uri: &str,
    text: &str,
    registry: &RuleRegistry,
    config: &LintConfig,
) -> io::Result<()> {
    let Some(path) = uri_to_path(uri) else {
        return Ok(());
    };
    if path.extension().and_then(|e| e.to_str()) != Some("rs") {
        return publish_diagnostics(writer, uri, Vec::new());
    }

    let diagnostics = analyze_text(&path, text, registry, config);
    publish_diagnostics(writer, uri, diagnostics)
}

fn analyze_text(
    path: &Path,
    source: &str,
    registry: &RuleRegistry,
    config: &LintConfig,
) -> Vec<Value> {
    let ast = match syn::parse_file(source) {
        Ok(a) => a,
        Err(err) => {
            let start = err.span().start();
            let line = start.line.saturating_sub(1) as u64;
            let col = start.column as u64;
            return vec![json!({
                "range": {
                    "start": { "line": line, "character": col },
                    "end": { "line": line, "character": col + 1 }
                },
                "severity": 1,
                "source": "soroban-lint",
                "code": "parse-error",
                "message": err.to_string()
            })];
        }
    };

    let model = ContractModel::build(&ast);
    let supp_map = scan_suppressions(source);
    let mut findings: Vec<Finding> = Vec::new();

    for diag in &supp_map.diagnostics {
        findings.push(Finding::new(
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
        let resolved = config.rule(entry.id());
        if !resolved.enabled {
            continue;
        }
        let rule_config = RuleConfig {
            enabled: resolved.enabled,
            severity: resolved.severity,
            allow_function_names: resolved.allow_function_names.clone(),
            check_cargo_profile: resolved.check_cargo_profile,
            critical_keys: resolved.critical_keys.clone(),
            init_names: resolved.init_names.clone(),
        };
        let ctx = RuleContext::new(&ast, path, source, &model, &rule_config);
        findings.extend(entry.rule().check(&ctx));
    }

    apply_suppressions(findings, &supp_map)
        .into_iter()
        .map(finding_to_diagnostic)
        .collect()
}

fn finding_to_diagnostic(finding: Finding) -> Value {
    let line = finding.line.saturating_sub(1) as u64;
    let character = finding.column.saturating_sub(1) as u64;
    let lsp_severity = match finding.severity {
        Severity::Error => 1,
        Severity::Warning => 2,
        Severity::Note => 3,
    };

    let message = match finding.help {
        Some(ref help) => format!("{}\nhelp: {help}", finding.message),
        None => finding.message,
    };

    let mut diag = json!({
        "range": {
            "start": { "line": line, "character": character },
            "end": { "line": line, "character": character + 1 }
        },
        "severity": lsp_severity,
        "code": finding.rule_id,
        "source": "soroban-lint",
        "message": message
    });

    if let Some(ref url) = finding.docs_url {
        diag["codeDescription"] = json!({ "href": url });
    }

    diag
}

fn publish_diagnostics<W: Write>(
    writer: &mut W,
    uri: &str,
    diagnostics: Vec<Value>,
) -> io::Result<()> {
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {
            "uri": uri,
            "diagnostics": diagnostics
        }
    });
    write_message(writer, &notification)
}

fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();

    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("Content-Length:") {
            content_length = value.trim().parse::<usize>().ok();
        }
    }

    let Some(len) = content_length else {
        return Ok(None);
    };

    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let msg: Value = serde_json::from_slice(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(msg))
}

fn write_message<W: Write>(writer: &mut W, msg: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

fn extract_root_path(params: &Value) -> Option<PathBuf> {
    if let Some(uri) = params.get("rootUri").and_then(Value::as_str) {
        if let Some(path) = uri_to_path(uri) {
            return Some(path);
        }
    }
    params
        .get("rootPath")
        .and_then(Value::as_str)
        .map(PathBuf::from)
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let stripped = uri.strip_prefix("file://")?;
    let decoded = percent_decode(stripped);
    Some(PathBuf::from(decoded))
}

fn percent_decode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4 | lo) as char);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame(msg: &Value) -> Vec<u8> {
        let mut buf = Vec::new();
        write_message(&mut buf, msg).unwrap();
        buf
    }

    fn read_all(bytes: &[u8]) -> Vec<Value> {
        let mut cursor = Cursor::new(bytes);
        let mut out = Vec::new();
        while let Some(msg) = read_message(&mut cursor).unwrap() {
            out.push(msg);
        }
        out
    }

    #[test]
    fn uri_to_path_decodes_spaces() {
        let p = uri_to_path("file:///home/user/my%20contract/src/lib.rs").unwrap();
        assert_eq!(p, PathBuf::from("/home/user/my contract/src/lib.rs"));
    }

    #[test]
    fn lsp_round_trip_publishes_and_clears_diagnostics() {
        let vuln_src = r#"#![no_std]
#[contract]
pub struct Vault;
#[contractimpl]
impl Vault {
    pub fn upgrade(env: Env, new_hash: BytesN<32>) {
        env.deployer().update_current_contract_wasm(new_hash);
    }
}
"#;

        let mut input = Vec::new();
        input.extend(frame(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": "file:///tmp/vault/src/lib.rs",
                    "languageId": "rust",
                    "version": 1,
                    "text": vuln_src
                }
            }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": {
                "textDocument": { "uri": "file:///tmp/vault/src/lib.rs" }
            }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "shutdown"
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0",
            "method": "exit"
        })));

        let mut reader = Cursor::new(input);
        let mut output = Vec::new();
        serve(&mut reader, &mut output).unwrap();

        let msgs = read_all(&output);
        assert_eq!(msgs.len(), 4);

        // 1. initialize response
        assert_eq!(msgs[0]["id"], 1);
        assert_eq!(
            msgs[0]["result"]["serverInfo"]["name"],
            "soroban-lint"
        );

        // 2. publishDiagnostics includes SOR009
        assert_eq!(msgs[1]["method"], "textDocument/publishDiagnostics");
        let diags = msgs[1]["params"]["diagnostics"].as_array().unwrap();
        assert!(
            diags.iter().any(|d| d["code"] == "SOR009"),
            "expected SOR009 diagnostic, got: {diags:?}"
        );

        // 3. didClose clears diagnostics
        assert_eq!(msgs[2]["method"], "textDocument/publishDiagnostics");
        assert_eq!(
            msgs[2]["params"]["diagnostics"].as_array().unwrap().len(),
            0
        );

        // 4. shutdown response
        assert_eq!(msgs[3]["id"], 2);
        assert!(msgs[3]["result"].is_null());
    }
}
