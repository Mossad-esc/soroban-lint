//! Per-crate call graph built from the parsed AST.
//!
//! Nodes represent functions defined in the file.  Edges represent calls
//! resolved within the same file.  Call-sites (including unresolved SDK
//! method calls) are stored on each node so that predicates like
//! "reaches require_auth" match even though `require_auth` is never declared
//! in the file being analysed.
//!
//! # Cycle safety
//!
//! The DFS uses a visited-set; recursion never loops.

use std::collections::{HashMap, HashSet};

use petgraph::graph::{DiGraph, NodeIndex};
use syn::visit::Visit;
use syn::{Block, Expr, ExprCall, ExprMethodCall, File, ImplItem, Item};

use crate::util::chain_contains;

// ─── Public types ─────────────────────────────────────────────────────────────

/// A directed call graph for one file.
pub struct CallGraph {
    graph: DiGraph<String, ()>,
    node_map: HashMap<String, NodeIndex>,
    /// All call-site names recorded for each node (resolved + unresolved).
    callsites: HashMap<NodeIndex, Vec<String>>,
    /// Nodes that directly invoke `env.storage()...set/remove/bump/extend_ttl`.
    storage_writes: HashSet<NodeIndex>,
    /// Nodes that directly invoke `env.storage().persistent().extend_ttl(...)`.
    persistent_ttl_extends: HashSet<NodeIndex>,
    /// Nodes that directly invoke `env.storage().instance().extend_ttl(...)`.
    instance_ttl_extends: HashSet<NodeIndex>,
}

impl CallGraph {
    /// Builds a call graph from a parsed file.
    #[must_use]
    pub fn build(file: &File) -> Self {
        Self::build_multi(&[file])
    }

    /// Builds a single crate-wide call graph spanning multiple parsed files.
    ///
    /// Nodes are collected across all files first so calls in one module
    /// (e.g. `src/lib.rs`) resolve to helper definitions in sibling modules
    /// (e.g. `src/auth.rs`).
    #[must_use]
    pub fn build_multi(files: &[&File]) -> Self {
        let mut cg = Self {
            graph: DiGraph::new(),
            node_map: HashMap::new(),
            callsites: HashMap::new(),
            storage_writes: HashSet::new(),
            persistent_ttl_extends: HashSet::new(),
            instance_ttl_extends: HashSet::new(),
        };
        for file in files {
            cg.collect_nodes(file);
        }
        for file in files {
            cg.collect_edges(file);
        }
        cg
    }

    /// Returns `true` when `start`, or any function it transitively calls,
    /// performs a direct storage write (`storage()...set/remove/bump/extend_ttl`).
    #[must_use]
    pub fn reaches_storage_write(&self, start: &str) -> bool {
        let Some(&start_idx) = self.node_map.get(start) else {
            return false;
        };
        let mut visited = HashSet::new();
        self.dfs_node_set(start_idx, &self.storage_writes, &mut visited)
    }

    /// Returns `true` when `start`, or any function it transitively calls,
    /// extends TTL on the `persistent` storage tier.
    #[must_use]
    pub fn reaches_persistent_extend_ttl(&self, start: &str) -> bool {
        let Some(&start_idx) = self.node_map.get(start) else {
            return false;
        };
        let mut visited = HashSet::new();
        self.dfs_node_set(start_idx, &self.persistent_ttl_extends, &mut visited)
    }

    /// Returns `true` when `start`, or any function it transitively calls,
    /// extends TTL on the `instance` storage tier.
    #[must_use]
    pub fn reaches_instance_extend_ttl(&self, start: &str) -> bool {
        let Some(&start_idx) = self.node_map.get(start) else {
            return false;
        };
        let mut visited = HashSet::new();
        self.dfs_node_set(start_idx, &self.instance_ttl_extends, &mut visited)
    }

    /// Returns `true` when `start`, or any function it transitively calls,
    /// has a call-site whose name satisfies `predicate`.
    ///
    /// This matches both intra-crate calls (expanded recursively) and
    /// external calls (SDK methods, etc.).
    #[must_use]
    pub fn reaches<F>(&self, start: &str, predicate: &F) -> bool
    where
        F: Fn(&str) -> bool,
    {
        let Some(&start_idx) = self.node_map.get(start) else {
            return false;
        };
        let mut visited = HashSet::new();
        self.dfs(start_idx, predicate, &mut visited)
    }

    fn get_or_insert(&mut self, name: &str) -> NodeIndex {
        if let Some(&idx) = self.node_map.get(name) {
            return idx;
        }
        let idx = self.graph.add_node(name.to_owned());
        self.node_map.insert(name.to_owned(), idx);
        idx
    }

    fn collect_nodes(&mut self, file: &File) {
        for item in &file.items {
            match item {
                Item::Fn(f) => {
                    self.get_or_insert(&f.sig.ident.to_string());
                }
                Item::Impl(imp) => {
                    for impl_item in &imp.items {
                        if let ImplItem::Fn(m) = impl_item {
                            self.get_or_insert(&m.sig.ident.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_edges(&mut self, file: &File) {
        for item in &file.items {
            match item {
                Item::Fn(f) => {
                    let caller_name = f.sig.ident.to_string();
                    let caller_idx = self.get_or_insert(&caller_name);
                    let info = collect_block_info(&f.block);
                    if info.writes_storage {
                        self.storage_writes.insert(caller_idx);
                    }
                    if info.persistent_ttl {
                        self.persistent_ttl_extends.insert(caller_idx);
                    }
                    if info.instance_ttl {
                        self.instance_ttl_extends.insert(caller_idx);
                    }
                    self.callsites
                        .entry(caller_idx)
                        .or_default()
                        .extend(info.callees.iter().cloned());
                    for callee in &info.callees {
                        if self.node_map.contains_key(callee.as_str()) {
                            let callee_idx = self.get_or_insert(callee);
                            self.graph.add_edge(caller_idx, callee_idx, ());
                        }
                    }
                }
                Item::Impl(imp) => {
                    for impl_item in &imp.items {
                        if let ImplItem::Fn(m) = impl_item {
                            let caller_name = m.sig.ident.to_string();
                            let caller_idx = self.get_or_insert(&caller_name);
                            let info = collect_block_info(&m.block);
                            if info.writes_storage {
                                self.storage_writes.insert(caller_idx);
                            }
                            if info.persistent_ttl {
                                self.persistent_ttl_extends.insert(caller_idx);
                            }
                            if info.instance_ttl {
                                self.instance_ttl_extends.insert(caller_idx);
                            }
                            self.callsites
                                .entry(caller_idx)
                                .or_default()
                                .extend(info.callees.iter().cloned());
                            for callee in &info.callees {
                                if self.node_map.contains_key(callee.as_str()) {
                                    let callee_idx = self.get_or_insert(callee);
                                    self.graph.add_edge(caller_idx, callee_idx, ());
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn dfs<F>(&self, node: NodeIndex, predicate: &F, visited: &mut HashSet<NodeIndex>) -> bool
    where
        F: Fn(&str) -> bool,
    {
        if !visited.insert(node) {
            return false;
        }
        // Check own name.
        if predicate(self.graph[node].as_str()) {
            return true;
        }
        // Check all call-sites on this node (catches unresolved SDK calls).
        if let Some(sites) = self.callsites.get(&node) {
            for site in sites {
                if predicate(site.as_str()) {
                    return true;
                }
            }
        }
        // Recurse into resolved callees.
        for neighbor in self.graph.neighbors(node) {
            if self.dfs(neighbor, predicate, visited) {
                return true;
            }
        }
        false
    }
    fn dfs_node_set(
        &self,
        node: NodeIndex,
        targets: &HashSet<NodeIndex>,
        visited: &mut HashSet<NodeIndex>,
    ) -> bool {
        if !visited.insert(node) {
            return false;
        }
        if targets.contains(&node) {
            return true;
        }
        for neighbor in self.graph.neighbors(node) {
            if self.dfs_node_set(neighbor, targets, visited) {
                return true;
            }
        }
        false
    }
}

// ─── Call-site collector ──────────────────────────────────────────────────────

#[derive(Default)]
struct BlockCallInfo {
    callees: Vec<String>,
    writes_storage: bool,
    persistent_ttl: bool,
    instance_ttl: bool,
}

fn collect_block_info(block: &Block) -> BlockCallInfo {
    let mut v = CalleeVisitor::default();
    v.visit_block(block);
    v.info
}

#[derive(Default)]
struct CalleeVisitor {
    info: BlockCallInfo,
}

impl<'ast> Visit<'ast> for CalleeVisitor {
    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if let Expr::Path(ep) = call.func.as_ref() {
            if let Some(last) = ep.path.segments.last() {
                self.info.callees.push(last.ident.to_string());
            }
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        let method = call.method.to_string();
        self.info.callees.push(method.clone());

        if matches!(method.as_str(), "set" | "remove" | "bump" | "extend_ttl") {
            let expr = Expr::MethodCall(call.clone());
            if chain_contains(&expr, "storage") {
                if method == "extend_ttl" {
                    if chain_contains(&expr, "persistent") {
                        self.info.persistent_ttl = true;
                    } else if chain_contains(&expr, "instance") {
                        self.info.instance_ttl = true;
                    }
                }
                self.info.writes_storage = true;
            }
        }

        syn::visit::visit_expr_method_call(self, call);
    }
}

// ─── Rule helpers ─────────────────────────────────────────────────────────────

/// `true` when `fn_name` or any transitive callee invokes `require_auth` or
/// `require_auth_for_args`.
#[must_use]
pub fn fn_has_auth(cg: &CallGraph, fn_name: &str) -> bool {
    cg.reaches(fn_name, &|n| {
        n == "require_auth" || n == "require_auth_for_args"
    })
}

/// `true` when `fn_name` or any transitive callee invokes `extend_ttl`.
#[must_use]
pub fn fn_has_extend_ttl(cg: &CallGraph, fn_name: &str) -> bool {
    cg.reaches(fn_name, &|n| n == "extend_ttl")
}

/// `true` when `fn_name` or any transitive callee extends TTL on the
/// `persistent` storage tier.
#[must_use]
pub fn fn_has_persistent_extend_ttl(cg: &CallGraph, fn_name: &str) -> bool {
    cg.reaches_persistent_extend_ttl(fn_name)
}

/// `true` when `fn_name` or any transitive callee extends TTL on the
/// `instance` storage tier.
#[must_use]
pub fn fn_has_instance_extend_ttl(cg: &CallGraph, fn_name: &str) -> bool {
    cg.reaches_instance_extend_ttl(fn_name)
}

/// `true` when `fn_name` or any transitive callee writes to contract storage
/// (chain contains `storage()` and ends in `set`, `remove`, `bump`, or
/// `extend_ttl`).
///
/// Unlike naive method-name matching, plain `map.set(...)` calls do **not**
/// trigger this predicate.
#[must_use]
pub fn fn_writes_storage(cg: &CallGraph, fn_name: &str) -> bool {
    cg.reaches_storage_write(fn_name)
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    fn build(file: syn::File) -> CallGraph {
        CallGraph::build(&file)
    }

    #[test]
    fn direct_call_is_reachable() {
        let file: syn::File = parse_quote! {
            fn caller() { callee(); }
            fn callee() {}
        };
        let cg = build(file);
        assert!(cg.reaches("caller", &|n| n == "callee"));
        assert!(!cg.reaches("callee", &|n| n == "caller"));
    }

    #[test]
    fn transitive_call_is_reachable() {
        let file: syn::File = parse_quote! {
            fn a() { b(); }
            fn b() { c(); }
            fn c() {}
        };
        let cg = build(file);
        assert!(cg.reaches("a", &|n| n == "c"));
        assert!(!cg.reaches("c", &|n| n == "a"));
    }

    #[test]
    fn method_call_is_reachable() {
        let file: syn::File = parse_quote! {
            impl Token {
                pub fn transfer(&self) { self.check_auth(); }
                fn check_auth(&self) {}
            }
        };
        let cg = build(file);
        assert!(cg.reaches("transfer", &|n| n == "check_auth"));
    }

    #[test]
    fn cycle_does_not_loop_forever() {
        let file: syn::File = parse_quote! {
            fn a() { b(); }
            fn b() { a(); }
        };
        let cg = build(file);
        assert!(!cg.reaches("a", &|_| false));
    }

    #[test]
    fn self_recursion_is_safe() {
        let file: syn::File = parse_quote! {
            fn fib(n: u64) -> u64 { fib(n - 1u64) }
        };
        let cg = build(file);
        assert!(!cg.reaches("fib", &|_| false));
    }

    #[test]
    fn auth_in_helper_credited_to_entrypoint() {
        let file: syn::File = parse_quote! {
            impl Token {
                pub fn transfer(env: Env, from: Address) {
                    Self::do_auth(&from);
                    env.storage().persistent().set(&DataKey::X, &1u32);
                }
                fn do_auth(who: &Address) { who.require_auth(); }
            }
        };
        let cg = build(file);
        assert!(
            fn_has_auth(&cg, "transfer"),
            "auth in helper must be credited"
        );
    }

    #[test]
    fn shared_helper_credits_both_callers() {
        let file: syn::File = parse_quote! {
            impl Token {
                pub fn mint(env: Env) {
                    Self::assert_admin(&env);
                    env.storage().persistent().set(&DataKey::X, &1u32);
                }
                pub fn burn(env: Env) {
                    Self::assert_admin(&env);
                    env.storage().persistent().remove(&DataKey::X);
                }
                fn assert_admin(env: &Env) { env.require_auth(); }
            }
        };
        let cg = build(file);
        assert!(fn_has_auth(&cg, "mint"));
        assert!(fn_has_auth(&cg, "burn"));
    }

    #[test]
    fn ttl_extend_in_helper_detected() {
        let file: syn::File = parse_quote! {
            impl Token {
                pub fn register(env: Env) {
                    env.storage().persistent().set(&DataKey::X, &1u32);
                    Self::bump_ttl(&env);
                }
                fn bump_ttl(env: &Env) {
                    env.storage().persistent().extend_ttl(&DataKey::X, 100u32, 1000u32);
                }
            }
        };
        let cg = build(file);
        assert!(fn_has_extend_ttl(&cg, "register"));
    }

    #[test]
    fn storage_write_in_helper_detected() {
        let file: syn::File = parse_quote! {
            impl Token {
                pub fn entry(env: Env) { Self::write_data(&env); }
                fn write_data(env: &Env) {
                    env.storage().persistent().set(&DataKey::X, &1u32);
                }
            }
        };
        let cg = build(file);
        assert!(fn_writes_storage(&cg, "entry"));
    }

    #[test]
    fn map_set_in_helper_is_not_storage_write() {
        let file: syn::File = parse_quote! {
            impl Token {
                pub fn entry(mut m: Map<u32, u32>) { Self::update_map(&mut m); }
                fn update_map(m: &mut Map<u32, u32>) {
                    m.set(1u32, 2u32);
                }
            }
        };
        let cg = build(file);
        assert!(
            !fn_writes_storage(&cg, "entry"),
            "plain map.set must not be misclassified as a storage write"
        );
    }

    #[test]
    fn build_multi_resolves_helpers_across_files() {
        let lib_rs: syn::File = parse_quote! {
            impl Token {
                pub fn transfer(env: Env, from: Address) {
                    auth::require_signer(&from);
                    env.storage().persistent().set(&DataKey::X, &1u32);
                }
            }
        };
        let auth_rs: syn::File = parse_quote! {
            fn require_signer(who: &Address) {
                who.require_auth();
            }
        };
        let cg = CallGraph::build_multi(&[&lib_rs, &auth_rs]);
        assert!(
            fn_has_auth(&cg, "transfer"),
            "cross-file helper auth must be credited"
        );
    }

    #[test]
    fn per_tier_ttl_tracking_distinguishes_tiers() {
        let file: syn::File = parse_quote! {
            impl Token {
                pub fn entry(env: Env) { Self::bump_instance(&env); }
                fn bump_instance(env: &Env) {
                    env.storage().instance().extend_ttl(100u32, 1000u32);
                }
            }
        };
        let cg = build(file);
        assert!(fn_has_instance_extend_ttl(&cg, "entry"));
        assert!(!fn_has_persistent_extend_ttl(&cg, "entry"));
    }

    #[test]
    fn unresolved_call_does_not_panic() {
        let file: syn::File = parse_quote! {
            impl Token {
                pub fn f(env: Env) {
                    env.storage().persistent().set(&DataKey::X, &1u32);
                }
            }
        };
        let cg = build(file);
        assert!(!cg.reaches("f", &|n| n == "nonexistent"));
    }
}
