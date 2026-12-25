use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use tree_sitter::{Language, Node, Parser};
use walkdir::{DirEntry, WalkDir};

pub const GRAPH_VERSION: &str = "1.1";
pub const EXTRACTOR_VERSION: &str = "tree-sitter-1.1";

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".deepwiki",
    ".litho",
    ".worktrees",
    "graphify-out",
    ".code-review-graph",
    "dist",
    "build",
];

const SOURCE_EXTS: &[&str] = &["rs", "py", "ts", "tsx", "js", "jsx", "go"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct SymbolEntry {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: usize,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct RelationEdge {
    pub source_file: String,
    pub relation: String,
    pub target_file: String,
    pub raw_import: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub hash: String,
    pub language: String,
    pub lines: usize,
    pub imports: Vec<String>,
    pub symbols: Vec<SymbolEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeepWikiGraph {
    pub version: String,
    #[serde(default)]
    pub extractor_version: String,
    pub generated_at: String,
    pub total_files: usize,
    pub total_symbols: usize,
    #[serde(default)]
    pub total_edges: usize,
    pub files: BTreeMap<String, FileEntry>,
    #[serde(default)]
    pub edges: Vec<RelationEdge>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexStats {
    pub reused_files: usize,
    pub parsed_files: usize,
    pub cache_invalidated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSlice {
    pub target: String,
    pub target_file: Option<String>,
    pub target_symbols: Vec<SymbolEntry>,
    pub target_imports: Vec<String>,
    pub related_files: Vec<String>,
    pub related_tests: Vec<String>,
    pub markdown_slice: String,
    pub approx_tokens: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GraphCounts {
    pub files: usize,
    pub symbols: usize,
    pub edges: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolDiff {
    pub file: String,
    pub side: String,
    pub symbol: SymbolEntry,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EdgeDiff {
    pub side: String,
    pub edge: RelationEdge,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EquivalenceReport {
    pub equivalent: bool,
    pub version_left: String,
    pub version_right: String,
    pub extractor_left: String,
    pub extractor_right: String,
    pub counts_left: GraphCounts,
    pub counts_right: GraphCounts,
    pub dangling_edges_left: Vec<RelationEdge>,
    pub dangling_edges_right: Vec<RelationEdge>,
    pub file_diffs: Vec<FileDiff>,
    pub symbol_diffs: Vec<SymbolDiff>,
    pub edge_diffs: Vec<EdgeDiff>,
}

fn is_ignored_dir(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    entry
        .file_name()
        .to_str()
        .map(|s| IGNORED_DIRS.contains(&s))
        .unwrap_or(false)
}

fn detect_language(path: &Path) -> Option<(&'static str, Language)> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("rs") => Some(("rust", tree_sitter_rust::LANGUAGE.into())),
        Some("py") => Some(("python", tree_sitter_python::LANGUAGE.into())),
        Some("ts") => Some((
            "typescript",
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        )),
        Some("tsx") => Some(("typescript", tree_sitter_typescript::LANGUAGE_TSX.into())),
        Some("js") | Some("jsx") => Some(("javascript", tree_sitter_javascript::LANGUAGE.into())),
        Some("go") => Some(("go", tree_sitter_go::LANGUAGE.into())),
        _ => None,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn node_text<'a>(node: Node<'_>, source: &'a [u8]) -> &'a str {
    node.utf8_text(source).unwrap_or("").trim()
}

fn normalize_signature(raw: &str) -> String {
    let mut collapsed = String::new();
    let mut last_ws = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !last_ws && !collapsed.is_empty() {
                collapsed.push(' ');
                last_ws = true;
            }
        } else {
            collapsed.push(ch);
            last_ws = false;
        }
    }
    let trimmed = collapsed.trim();
    // Take header line up to first '{' when present for cleaner, stable signatures.
    let head = match trimmed.find('{') {
        Some(idx) if idx > 0 => trimmed[..idx].trim(),
        _ => trimmed,
    };
    head.chars().take(120).collect()
}

fn push_symbol(
    symbols: &mut Vec<SymbolEntry>,
    name: &str,
    kind: &str,
    rel_path: &str,
    line: usize,
    raw_sig: &str,
    scope: Option<&str>,
) {
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return;
    }
    symbols.push(SymbolEntry {
        name: clean_name.to_string(),
        kind: kind.to_string(),
        file: rel_path.to_string(),
        line,
        signature: normalize_signature(raw_sig),
        scope: scope
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
    });
}

fn flatten_rust_use_tree(node: Node<'_>, source: &[u8], prefix: &str, out: &mut BTreeSet<String>) {
    match node.kind() {
        "scoped_identifier" | "identifier" | "crate" | "super" | "self" => {
            let txt = node_text(node, source);
            let combined = join_rust_path(prefix, txt);
            if !combined.is_empty() {
                out.insert(combined);
            }
        }
        "use_as_clause" => {
            if let Some(path_node) = node.child_by_field_name("path") {
                flatten_rust_use_tree(path_node, source, prefix, out);
            }
        }
        "use_wildcard" => {
            let mut cursor = node.walk();
            let mut found_child = false;
            for child in node.named_children(&mut cursor) {
                found_child = true;
                flatten_rust_use_tree(child, source, prefix, out);
            }
            if !found_child && !prefix.is_empty() {
                out.insert(prefix.to_string());
            }
        }
        "scoped_use_list" => {
            let next_prefix = if let Some(path_node) = node.child_by_field_name("path") {
                join_rust_path(prefix, node_text(path_node, source))
            } else {
                prefix.to_string()
            };
            if let Some(list_node) = node.child_by_field_name("list") {
                flatten_rust_use_tree(list_node, source, &next_prefix, out);
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "self" {
                    if !prefix.is_empty() {
                        out.insert(prefix.to_string());
                    }
                } else {
                    flatten_rust_use_tree(child, source, prefix, out);
                }
            }
        }
        _ => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                flatten_rust_use_tree(child, source, prefix, out);
            }
        }
    }
}

fn join_rust_path(prefix: &str, seg: &str) -> String {
    let p = prefix.trim().trim_end_matches("::");
    let s = seg.trim().trim_start_matches("::");
    if p.is_empty() {
        s.to_string()
    } else if s.is_empty() {
        p.to_string()
    } else {
        format!("{p}::{s}")
    }
}

fn walk_rust(
    node: Node<'_>,
    source: &[u8],
    rel_path: &str,
    scope: Option<&str>,
    symbols: &mut Vec<SymbolEntry>,
    imports: &mut BTreeSet<String>,
) {
    match node.kind() {
        "impl_item" => {
            let impl_scope = node
                .child_by_field_name("type")
                .map(|n| normalize_signature(node_text(n, source)))
                .filter(|s| !s.is_empty());
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                walk_rust(
                    child,
                    source,
                    rel_path,
                    impl_scope.as_deref().or(scope),
                    symbols,
                    imports,
                );
            }
            return;
        }
        "function_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let kind = if scope.is_some() { "method" } else { "fn" };
                push_symbol(
                    symbols,
                    node_text(name_node, source),
                    kind,
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope,
                );
            }
        }
        "struct_item" | "enum_item" | "trait_item" | "type_item" => {
            let kind = match node.kind() {
                "struct_item" => "struct",
                "enum_item" => "enum",
                "trait_item" => "trait",
                _ => "type",
            };
            if let Some(name_node) = node.child_by_field_name("name") {
                push_symbol(
                    symbols,
                    node_text(name_node, source),
                    kind,
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope,
                );
            }
        }
        "mod_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let mod_name = node_text(name_node, source);
                push_symbol(
                    symbols,
                    mod_name,
                    "mod",
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope,
                );
                if node.child_by_field_name("body").is_none() {
                    imports.insert(format!("mod::{mod_name}"));
                }
            }
        }
        "use_declaration" => {
            if let Some(arg) = node.child_by_field_name("argument") {
                flatten_rust_use_tree(arg, source, "", imports);
            }
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_rust(child, source, rel_path, scope, symbols, imports);
    }
}

fn walk_python(
    node: Node<'_>,
    source: &[u8],
    rel_path: &str,
    scope: Option<&str>,
    symbols: &mut Vec<SymbolEntry>,
    imports: &mut BTreeSet<String>,
) {
    match node.kind() {
        "class_definition" => {
            let class_name = node
                .child_by_field_name("name")
                .map(|n| node_text(n, source).to_string());
            if let Some(ref cn) = class_name {
                push_symbol(
                    symbols,
                    cn,
                    "class",
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope,
                );
            }
            if let Some(body) = node.child_by_field_name("body") {
                let mut cursor = body.walk();
                for child in body.named_children(&mut cursor) {
                    walk_python(
                        child,
                        source,
                        rel_path,
                        class_name.as_deref().or(scope),
                        symbols,
                        imports,
                    );
                }
            }
            return;
        }
        "function_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let kind = if scope.is_some() { "method" } else { "fn" };
                push_symbol(
                    symbols,
                    node_text(name_node, source),
                    kind,
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope,
                );
            }
        }
        "import_statement" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                match child.kind() {
                    "dotted_name" => {
                        let txt = node_text(child, source);
                        if !txt.is_empty() {
                            imports.insert(txt.to_string());
                        }
                    }
                    "aliased_import" => {
                        if let Some(name) = child.child_by_field_name("name") {
                            let txt = node_text(name, source);
                            if !txt.is_empty() {
                                imports.insert(txt.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            return;
        }
        "import_from_statement" => {
            let module_name = node
                .child_by_field_name("module_name")
                .map(|n| node_text(n, source).to_string())
                .unwrap_or_default();
            if !module_name.is_empty() {
                if module_name.chars().all(|c| c == '.') {
                    // e.g. `from . import foo, bar` -> record `.foo`, `.bar`
                    let mut cursor = node.walk();
                    let mut emitted = false;
                    for child in node.children_by_field_name("name", &mut cursor) {
                        let raw = match child.kind() {
                            "aliased_import" => child
                                .child_by_field_name("name")
                                .map(|n| node_text(n, source))
                                .unwrap_or(""),
                            _ => node_text(child, source),
                        };
                        if !raw.is_empty() && raw != "*" {
                            imports.insert(format!("{module_name}{raw}"));
                            emitted = true;
                        }
                    }
                    if !emitted {
                        imports.insert(module_name);
                    }
                } else {
                    imports.insert(module_name);
                }
            }
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_python(child, source, rel_path, scope, symbols, imports);
    }
}

fn unquote_js_or_go(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim_matches('`')
        .to_string()
}

fn walk_js_ts(
    node: Node<'_>,
    source: &[u8],
    rel_path: &str,
    scope: Option<&str>,
    symbols: &mut Vec<SymbolEntry>,
    imports: &mut BTreeSet<String>,
) {
    match node.kind() {
        "class_declaration" => {
            let class_name = node
                .child_by_field_name("name")
                .map(|n| node_text(n, source).to_string());
            if let Some(ref cn) = class_name {
                push_symbol(
                    symbols,
                    cn,
                    "class",
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope,
                );
            }
            if let Some(body) = node.child_by_field_name("body") {
                let mut cursor = body.walk();
                for child in body.named_children(&mut cursor) {
                    walk_js_ts(
                        child,
                        source,
                        rel_path,
                        class_name.as_deref().or(scope),
                        symbols,
                        imports,
                    );
                }
            }
            return;
        }
        "function_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                push_symbol(
                    symbols,
                    node_text(name_node, source),
                    "fn",
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope,
                );
            }
        }
        "method_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                push_symbol(
                    symbols,
                    node_text(name_node, source),
                    "method",
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope,
                );
            }
        }
        "interface_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                push_symbol(
                    symbols,
                    node_text(name_node, source),
                    "interface",
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope,
                );
            }
        }
        "type_alias_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                push_symbol(
                    symbols,
                    node_text(name_node, source),
                    "type",
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope,
                );
            }
        }
        "import_statement" | "export_statement" => {
            if let Some(src_node) = node.child_by_field_name("source") {
                let imp = unquote_js_or_go(node_text(src_node, source));
                if !imp.is_empty() {
                    imports.insert(imp);
                }
            }
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_js_ts(child, source, rel_path, scope, symbols, imports);
    }
}

fn go_receiver_type(node: Node<'_>, source: &[u8]) -> Option<String> {
    let recv = node.child_by_field_name("receiver")?;
    let mut cursor = recv.walk();
    for child in recv.named_children(&mut cursor) {
        if child.kind() == "parameter_declaration"
            && let Some(ty) = child.child_by_field_name("type")
        {
            let cleaned = node_text(ty, source).trim_start_matches('*').trim();
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

fn walk_go(
    node: Node<'_>,
    source: &[u8],
    rel_path: &str,
    symbols: &mut Vec<SymbolEntry>,
    imports: &mut BTreeSet<String>,
) {
    match node.kind() {
        "function_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                push_symbol(
                    symbols,
                    node_text(name_node, source),
                    "fn",
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    None,
                );
            }
        }
        "method_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let scope = go_receiver_type(node, source);
                push_symbol(
                    symbols,
                    node_text(name_node, source),
                    "method",
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    scope.as_deref(),
                );
            }
        }
        "type_spec" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                push_symbol(
                    symbols,
                    node_text(name_node, source),
                    "type",
                    rel_path,
                    node.start_position().row + 1,
                    node_text(node, source),
                    None,
                );
            }
        }
        "import_spec" => {
            if let Some(path_node) = node.child_by_field_name("path") {
                let imp = unquote_js_or_go(node_text(path_node, source));
                if !imp.is_empty() {
                    imports.insert(imp);
                }
            }
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_go(child, source, rel_path, symbols, imports);
    }
}

fn extract_symbols_and_imports_ast(
    rel_path: &str,
    lang_name: &str,
    language: Language,
    bytes: &[u8],
) -> Result<(Vec<SymbolEntry>, Vec<String>)> {
    let mut parser = Parser::new();
    parser
        .set_language(&language)
        .with_context(|| format!("failed setting tree-sitter language for {lang_name}"))?;
    let tree = parser
        .parse(bytes, None)
        .with_context(|| format!("tree-sitter parse returned None for {rel_path}"))?;

    let mut symbols = Vec::new();
    let mut imports = BTreeSet::new();
    let root = tree.root_node();

    match lang_name {
        "rust" => walk_rust(root, bytes, rel_path, None, &mut symbols, &mut imports),
        "python" => walk_python(root, bytes, rel_path, None, &mut symbols, &mut imports),
        "typescript" | "javascript" => {
            walk_js_ts(root, bytes, rel_path, None, &mut symbols, &mut imports)
        }
        "go" => walk_go(root, bytes, rel_path, &mut symbols, &mut imports),
        _ => {}
    }

    symbols.sort_by(|a, b| {
        (a.line, &a.name, &a.kind, &a.scope, &a.signature).cmp(&(
            b.line,
            &b.name,
            &b.kind,
            &b.scope,
            &b.signature,
        ))
    });
    symbols.dedup();

    Ok((symbols, imports.into_iter().collect()))
}

fn normalize_rel_path(path: &Path) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(os) => parts.push(os.to_str()?),
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn parent_dir_str(rel_path: &str) -> String {
    match rel_path.rfind('/') {
        Some(idx) => rel_path[..idx].to_string(),
        None => String::new(),
    }
}

fn join_rel(dir: &str, child: &str) -> String {
    if dir.is_empty() {
        child.to_string()
    } else if child.is_empty() {
        dir.to_string()
    } else {
        format!("{dir}/{child}")
    }
}

fn is_test_path(rel_path: &str) -> bool {
    rel_path.starts_with("tests/")
        || rel_path.contains("/tests/")
        || rel_path.ends_with("_test.rs")
        || rel_path.ends_with("_tests.rs")
        || rel_path.ends_with("_test.py")
        || rel_path.contains("/test_")
        || rel_path.starts_with("test_")
        || rel_path.ends_with("_test.go")
        || rel_path.ends_with(".test.ts")
        || rel_path.ends_with(".spec.ts")
        || rel_path.ends_with(".test.js")
        || rel_path.ends_with(".spec.js")
}

fn relation_for_import(source_file: &str) -> &'static str {
    if is_test_path(source_file) {
        "tests_target"
    } else {
        "imports"
    }
}

fn rust_src_roots(source_file: &str, files: &BTreeMap<String, FileEntry>) -> Vec<String> {
    let mut roots = Vec::new();
    if let Some(pos) = source_file.find("/src/") {
        roots.push(source_file[..pos + 4].to_string());
    } else if source_file.starts_with("src/") {
        roots.push("src".to_string());
    } else if let Some(pos) = source_file.find("/tests/") {
        let candidate = format!("{}/src", &source_file[..pos]);
        if files
            .keys()
            .any(|k| k.starts_with(&format!("{candidate}/")))
        {
            roots.push(candidate);
        }
    } else if source_file.starts_with("tests/") && files.keys().any(|k| k.starts_with("src/")) {
        roots.push("src".to_string());
    }
    roots
}

fn rust_crate_src_root(crate_ident: &str, files: &BTreeMap<String, FileEntry>) -> Option<String> {
    let normalized = crate_ident.replace('_', "-");
    for key in files.keys() {
        if let Some(pos) = key.find("/src/") {
            let prefix = &key[..pos];
            let pkg_dir = prefix.rsplit('/').next().unwrap_or(prefix);
            if pkg_dir == crate_ident || pkg_dir == normalized {
                return Some(format!("{prefix}/src"));
            }
        }
    }
    None
}

fn resolve_rust_segments(
    base_dir: &str,
    segments: &[&str],
    files: &BTreeMap<String, FileEntry>,
) -> Option<String> {
    for len in (1..=segments.len()).rev() {
        let seg_path = segments[..len].join("/");
        let rs_candidate = join_rel(base_dir, &format!("{seg_path}.rs"));
        if files.contains_key(&rs_candidate) {
            return Some(rs_candidate);
        }
        let mod_candidate = join_rel(base_dir, &format!("{seg_path}/mod.rs"));
        if files.contains_key(&mod_candidate) {
            return Some(mod_candidate);
        }
    }
    None
}

fn resolve_rust_import(
    source_file: &str,
    raw: &str,
    files: &BTreeMap<String, FileEntry>,
) -> Vec<(String, String)> {
    let dir = parent_dir_str(source_file);
    if let Some(mod_name) = raw.strip_prefix("mod::") {
        let mut candidates = vec![
            join_rel(&dir, &format!("{mod_name}.rs")),
            join_rel(&dir, &format!("{mod_name}/mod.rs")),
        ];
        if let Some(file_name) = source_file.rsplit('/').next()
            && file_name != "mod.rs"
            && file_name != "lib.rs"
            && file_name != "main.rs"
            && let Some(stem) = file_name.strip_suffix(".rs")
        {
            candidates.push(join_rel(&dir, &format!("{stem}/{mod_name}.rs")));
            candidates.push(join_rel(&dir, &format!("{stem}/{mod_name}/mod.rs")));
        }
        for c in candidates {
            if c != source_file && files.contains_key(&c) {
                return vec![("declares_module".to_string(), c)];
            }
        }
        return Vec::new();
    }

    let rel = relation_for_import(source_file).to_string();
    let parts: Vec<&str> = raw.split("::").filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Vec::new();
    }

    if parts[0] == "crate" {
        if parts.len() > 1 {
            for root in rust_src_roots(source_file, files) {
                if let Some(target) = resolve_rust_segments(&root, &parts[1..], files)
                    && target != source_file
                {
                    return vec![(rel, target)];
                }
            }
        }
        return Vec::new();
    }

    if parts[0] == "self" {
        if parts.len() > 1 {
            let mut bases = vec![dir.clone()];
            if let Some(file_name) = source_file.rsplit('/').next()
                && file_name != "mod.rs"
                && file_name != "lib.rs"
                && file_name != "main.rs"
                && let Some(stem) = file_name.strip_suffix(".rs")
            {
                bases.push(join_rel(&dir, stem));
            }
            for base in bases {
                if let Some(target) = resolve_rust_segments(&base, &parts[1..], files)
                    && target != source_file
                {
                    return vec![(rel, target)];
                }
            }
        }
        return Vec::new();
    }

    if parts[0] == "super" {
        let mut super_count = 0usize;
        while super_count < parts.len() && parts[super_count] == "super" {
            super_count += 1;
        }
        let file_name = source_file.rsplit('/').next().unwrap_or(source_file);
        let is_dir_root = matches!(file_name, "mod.rs" | "lib.rs" | "main.rs");
        let mut cur = dir;
        let climbs = if is_dir_root {
            super_count
        } else {
            super_count.saturating_sub(1)
        };
        for _ in 0..climbs {
            if cur.is_empty() {
                return Vec::new();
            }
            cur = parent_dir_str(&cur);
        }
        let rest = &parts[super_count..];
        if !rest.is_empty()
            && let Some(target) = resolve_rust_segments(&cur, rest, files)
            && target != source_file
        {
            return vec![(rel, target)];
        }
        if !cur.is_empty() {
            for fallback in [format!("{cur}/mod.rs"), format!("{cur}.rs")] {
                if fallback != source_file && files.contains_key(&fallback) {
                    return vec![(rel, fallback)];
                }
            }
        }
        return Vec::new();
    }

    // External-style crate reference (e.g. integration tests importing `factory_core::...`)
    if parts.len() > 1 {
        if let Some(root) = rust_crate_src_root(parts[0], files) {
            if let Some(target) = resolve_rust_segments(&root, &parts[1..], files)
                && target != source_file
            {
                return vec![(rel, target)];
            }
        } else {
            for root in rust_src_roots(source_file, files) {
                if let Some(target) = resolve_rust_segments(&root, &parts[1..], files)
                    && target != source_file
                {
                    return vec![(rel, target)];
                }
            }
        }
    }
    Vec::new()
}

fn resolve_python_import(
    source_file: &str,
    raw: &str,
    files: &BTreeMap<String, FileEntry>,
) -> Vec<(String, String)> {
    let rel = relation_for_import(source_file).to_string();
    let dots = raw.chars().take_while(|c| *c == '.').count();
    let remainder = &raw[dots..];
    let segments: Vec<&str> = remainder.split('.').filter(|s| !s.is_empty()).collect();

    if dots > 0 {
        let mut base = parent_dir_str(source_file);
        for _ in 0..(dots - 1) {
            if base.is_empty() {
                return Vec::new();
            }
            base = parent_dir_str(&base);
        }
        for len in (1..=segments.len()).rev() {
            let sub = segments[..len].join("/");
            for cand in [
                join_rel(&base, &format!("{sub}.py")),
                join_rel(&base, &format!("{sub}/__init__.py")),
            ] {
                if cand != source_file && files.contains_key(&cand) {
                    return vec![(rel, cand)];
                }
            }
        }
        return Vec::new();
    }

    if segments.is_empty() {
        return Vec::new();
    }
    for prefix in ["", "src"] {
        for len in (1..=segments.len()).rev() {
            let sub = segments[..len].join("/");
            for cand in [
                join_rel(prefix, &format!("{sub}.py")),
                join_rel(prefix, &format!("{sub}/__init__.py")),
            ] {
                if cand != source_file && files.contains_key(&cand) {
                    return vec![(rel, cand)];
                }
            }
        }
    }
    Vec::new()
}

fn resolve_js_ts_import(
    source_file: &str,
    raw: &str,
    files: &BTreeMap<String, FileEntry>,
) -> Vec<(String, String)> {
    if !raw.starts_with("./") && !raw.starts_with("../") {
        return Vec::new();
    }
    let dir = parent_dir_str(source_file);
    let joined = if dir.is_empty() {
        PathBuf::from(raw)
    } else {
        PathBuf::from(dir).join(raw)
    };
    let Some(base) = normalize_rel_path(&joined) else {
        return Vec::new();
    };
    let candidates = [
        base.clone(),
        format!("{base}.ts"),
        format!("{base}.tsx"),
        format!("{base}.js"),
        format!("{base}.jsx"),
        format!("{base}/index.ts"),
        format!("{base}/index.tsx"),
        format!("{base}/index.js"),
        format!("{base}/index.jsx"),
    ];
    let rel = relation_for_import(source_file).to_string();
    for cand in candidates {
        if cand != source_file && files.contains_key(&cand) {
            return vec![(rel, cand)];
        }
    }
    Vec::new()
}

fn resolve_go_import(
    source_file: &str,
    raw: &str,
    files: &BTreeMap<String, FileEntry>,
) -> Vec<(String, String)> {
    let source_dir = parent_dir_str(source_file);
    let rel = relation_for_import(source_file).to_string();
    let import_parts: Vec<&str> = raw.split('/').filter(|s| !s.is_empty()).collect();
    if import_parts.is_empty() {
        return Vec::new();
    }

    // Collect distinct directories containing non-test Go files.
    let mut dir_files: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (p, fe) in files {
        if fe.language == "go" && !p.ends_with("_test.go") {
            dir_files
                .entry(parent_dir_str(p))
                .or_default()
                .push(p.clone());
        }
    }

    let mut matched_dir: Option<String> = None;
    let mut best_depth = 0usize;
    for dir in dir_files.keys() {
        if dir.is_empty() || dir == &source_dir {
            continue;
        }
        let dir_parts: Vec<&str> = dir.split('/').collect();
        if dir_parts.len() <= import_parts.len()
            && import_parts[import_parts.len() - dir_parts.len()..] == dir_parts[..]
            && dir_parts.len() > best_depth
        {
            best_depth = dir_parts.len();
            matched_dir = Some(dir.clone());
        }
    }

    if let Some(dir) = matched_dir
        && let Some(targets) = dir_files.get(&dir)
    {
        return targets
            .iter()
            .filter(|t| t.as_str() != source_file)
            .map(|t| (rel.clone(), t.clone()))
            .collect();
    }
    Vec::new()
}

pub fn resolve_edges(files: &BTreeMap<String, FileEntry>) -> Vec<RelationEdge> {
    let mut edge_set = BTreeSet::new();
    for (source_file, entry) in files {
        for raw_import in &entry.imports {
            let resolved = match entry.language.as_str() {
                "rust" => resolve_rust_import(source_file, raw_import, files),
                "python" => resolve_python_import(source_file, raw_import, files),
                "typescript" | "javascript" => resolve_js_ts_import(source_file, raw_import, files),
                "go" => resolve_go_import(source_file, raw_import, files),
                _ => Vec::new(),
            };
            for (relation, target_file) in resolved {
                if target_file != *source_file && files.contains_key(&target_file) {
                    edge_set.insert(RelationEdge {
                        source_file: source_file.clone(),
                        relation,
                        target_file,
                        raw_import: raw_import.clone(),
                    });
                }
            }
        }
    }
    edge_set.into_iter().collect()
}

pub fn load_graph(path: &Path) -> Result<DeepWikiGraph> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed reading {}", path.display()))?;
    serde_json::from_str::<DeepWikiGraph>(&raw)
        .with_context(|| format!("failed parsing graph JSON {}", path.display()))
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        "{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("graph.json"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    let serialized = serde_json::to_string_pretty(value)?;
    fs::write(&tmp_path, serialized)
        .with_context(|| format!("failed writing temp graph {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed renaming temp graph to {}", path.display()))?;
    Ok(())
}

pub fn build_index(
    repo: &Path,
    output: Option<&Path>,
    incremental: bool,
) -> Result<(PathBuf, DeepWikiGraph)> {
    let (out_path, graph, _) = build_index_with_stats(repo, output, incremental)?;
    Ok((out_path, graph))
}

pub fn build_index_with_stats(
    repo: &Path,
    output: Option<&Path>,
    incremental: bool,
) -> Result<(PathBuf, DeepWikiGraph, IndexStats)> {
    let out_path = output
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.join(".deepwiki").join("graph.json"));

    let mut stats = IndexStats::default();
    let existing: BTreeMap<String, FileEntry> = if incremental && out_path.exists() {
        match fs::read_to_string(&out_path)
            .ok()
            .and_then(|s| serde_json::from_str::<DeepWikiGraph>(&s).ok())
        {
            Some(g) if g.version == GRAPH_VERSION && g.extractor_version == EXTRACTOR_VERSION => {
                g.files
            }
            _ => {
                stats.cache_invalidated = true;
                BTreeMap::new()
            }
        }
    } else {
        BTreeMap::new()
    };

    let mut files = BTreeMap::new();
    let mut total_symbols = 0usize;

    for entry in WalkDir::new(repo)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| !is_ignored_dir(e))
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !SOURCE_EXTS.contains(&ext) {
            continue;
        }
        let Some((lang_name, language)) = detect_language(path) else {
            continue;
        };
        let rel = path
            .strip_prefix(repo)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        let bytes = fs::read(path).with_context(|| format!("failed reading {}", path.display()))?;
        let hash = sha256_hex(&bytes);

        let file_entry = if let Some(prev) = existing.get(&rel)
            && prev.hash == hash
            && prev.path == rel
            && prev.language == lang_name
        {
            stats.reused_files += 1;
            prev.clone()
        } else {
            stats.parsed_files += 1;
            let content = String::from_utf8_lossy(&bytes);
            let lines = content.lines().count();
            let (symbols, imports) =
                extract_symbols_and_imports_ast(&rel, lang_name, language, &bytes)?;
            FileEntry {
                path: rel.clone(),
                hash,
                language: lang_name.to_string(),
                lines,
                imports,
                symbols,
            }
        };

        total_symbols += file_entry.symbols.len();
        files.insert(rel, file_entry);
    }

    // Always recompute cross-file edges over the complete post-walk file set so
    // renames, moves, and deletions never leave stale or dangling relationships.
    let edges = resolve_edges(&files);
    let total_edges = edges.len();

    let graph = DeepWikiGraph {
        version: GRAPH_VERSION.to_string(),
        extractor_version: EXTRACTOR_VERSION.to_string(),
        generated_at: Utc::now().to_rfc3339(),
        total_files: files.len(),
        total_symbols,
        total_edges,
        files,
        edges,
    };

    write_json_atomic(&out_path, &graph)?;
    Ok((out_path, graph, stats))
}

pub fn canonicalize_graph(graph: &DeepWikiGraph) -> DeepWikiGraph {
    let mut files = BTreeMap::new();
    let mut total_symbols = 0usize;
    for (k, v) in &graph.files {
        let mut symbols = v.symbols.clone();
        symbols.sort_by(|a, b| {
            (a.line, &a.name, &a.kind, &a.scope, &a.signature).cmp(&(
                b.line,
                &b.name,
                &b.kind,
                &b.scope,
                &b.signature,
            ))
        });
        symbols.dedup();
        let imports: BTreeSet<String> = v.imports.iter().cloned().collect();
        total_symbols += symbols.len();
        files.insert(
            k.clone(),
            FileEntry {
                path: v.path.clone(),
                hash: v.hash.clone(),
                language: v.language.clone(),
                lines: v.lines,
                imports: imports.into_iter().collect(),
                symbols,
            },
        );
    }
    let edges: BTreeSet<RelationEdge> = graph.edges.iter().cloned().collect();
    let edges_vec: Vec<RelationEdge> = edges.into_iter().collect();

    DeepWikiGraph {
        version: graph.version.clone(),
        extractor_version: graph.extractor_version.clone(),
        generated_at: String::new(),
        total_files: files.len(),
        total_symbols,
        total_edges: edges_vec.len(),
        files,
        edges: edges_vec,
    }
}

fn find_dangling_edges(graph: &DeepWikiGraph) -> Vec<RelationEdge> {
    graph
        .edges
        .iter()
        .filter(|e| {
            !graph.files.contains_key(&e.source_file) || !graph.files.contains_key(&e.target_file)
        })
        .cloned()
        .collect()
}

pub fn compare_graphs(left_raw: &DeepWikiGraph, right_raw: &DeepWikiGraph) -> EquivalenceReport {
    let left = canonicalize_graph(left_raw);
    let right = canonicalize_graph(right_raw);

    let dangling_edges_left = find_dangling_edges(&left);
    let dangling_edges_right = find_dangling_edges(&right);

    let mut file_diffs = Vec::new();
    let mut symbol_diffs = Vec::new();

    let all_keys: BTreeSet<&String> = left.files.keys().chain(right.files.keys()).collect();
    for key in all_keys {
        match (left.files.get(key), right.files.get(key)) {
            (Some(_), None) => file_diffs.push(FileDiff {
                path: key.clone(),
                reason: "only_in_left".to_string(),
            }),
            (None, Some(_)) => file_diffs.push(FileDiff {
                path: key.clone(),
                reason: "only_in_right".to_string(),
            }),
            (Some(lf), Some(rf)) => {
                if lf.hash != rf.hash
                    || lf.language != rf.language
                    || lf.lines != rf.lines
                    || lf.imports != rf.imports
                {
                    file_diffs.push(FileDiff {
                        path: key.clone(),
                        reason: "metadata_or_imports_mismatch".to_string(),
                    });
                }
                let ls: BTreeSet<&SymbolEntry> = lf.symbols.iter().collect();
                let rs: BTreeSet<&SymbolEntry> = rf.symbols.iter().collect();
                for s in ls.difference(&rs) {
                    symbol_diffs.push(SymbolDiff {
                        file: key.clone(),
                        side: "left".to_string(),
                        symbol: (*s).clone(),
                    });
                }
                for s in rs.difference(&ls) {
                    symbol_diffs.push(SymbolDiff {
                        file: key.clone(),
                        side: "right".to_string(),
                        symbol: (*s).clone(),
                    });
                }
            }
            (None, None) => {}
        }
    }

    let le: BTreeSet<&RelationEdge> = left.edges.iter().collect();
    let re: BTreeSet<&RelationEdge> = right.edges.iter().collect();
    let mut edge_diffs = Vec::new();
    for e in le.difference(&re) {
        edge_diffs.push(EdgeDiff {
            side: "left".to_string(),
            edge: (*e).clone(),
        });
    }
    for e in re.difference(&le) {
        edge_diffs.push(EdgeDiff {
            side: "right".to_string(),
            edge: (*e).clone(),
        });
    }

    let counts_left = GraphCounts {
        files: left.total_files,
        symbols: left.total_symbols,
        edges: left.total_edges,
    };
    let counts_right = GraphCounts {
        files: right.total_files,
        symbols: right.total_symbols,
        edges: right.total_edges,
    };

    let equivalent = left.version == right.version
        && left.extractor_version == right.extractor_version
        && counts_left == counts_right
        && dangling_edges_left.is_empty()
        && dangling_edges_right.is_empty()
        && file_diffs.is_empty()
        && symbol_diffs.is_empty()
        && edge_diffs.is_empty();

    EquivalenceReport {
        equivalent,
        version_left: left.version,
        version_right: right.version,
        extractor_left: left.extractor_version,
        extractor_right: right.extractor_version,
        counts_left,
        counts_right,
        dangling_edges_left,
        dangling_edges_right,
        file_diffs,
        symbol_diffs,
        edge_diffs,
    }
}

fn truncate_utf8_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars).collect()
    }
}

pub fn build_context(repo: &Path, target: &str, max_chars: usize) -> Result<ContextSlice> {
    let graph_path = repo.join(".deepwiki").join("graph.json");
    let graph = if graph_path.exists() {
        load_graph(&graph_path)?
    } else {
        build_index(repo, Some(&graph_path), true)?.1
    };

    let (target_file_raw, target_sym_opt) = match target.split_once(':') {
        Some((f, s)) => (f.trim_start_matches("./"), Some(s.trim())),
        None => (target.trim_start_matches("./"), None),
    };

    let target_entry = graph.files.get(target_file_raw).or_else(|| {
        graph
            .files
            .values()
            .find(|fe| fe.path.ends_with(target_file_raw))
    });

    let mut related_files_set = BTreeSet::new();
    let mut related_tests_set = BTreeSet::new();

    if let Some(te) = target_entry {
        for edge in &graph.edges {
            let neighbor = if edge.source_file == te.path {
                Some(&edge.target_file)
            } else if edge.target_file == te.path {
                Some(&edge.source_file)
            } else {
                None
            };
            if let Some(n) = neighbor {
                if is_test_path(n) {
                    related_tests_set.insert(n.clone());
                } else {
                    related_files_set.insert(n.clone());
                }
            }
        }
    }

    // Augment deterministically with stem matching when edge graph is sparse.
    let stem = Path::new(target_file_raw)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(target_file_raw);
    for (p, fe) in &graph.files {
        if target_entry.map(|te| te.path.as_str()) == Some(p.as_str()) {
            continue;
        }
        let references_stem =
            fe.imports.iter().any(|i| i.contains(stem)) || (stem.len() >= 4 && p.contains(stem));
        if references_stem {
            if is_test_path(p) {
                related_tests_set.insert(p.clone());
            } else {
                related_files_set.insert(p.clone());
            }
        }
    }

    let related_files: Vec<String> = related_files_set.into_iter().take(10).collect();
    let related_tests: Vec<String> = related_tests_set.into_iter().take(10).collect();

    let (target_file, target_symbols, target_imports) = match target_entry {
        Some(fe) => {
            let syms = if let Some(sym) = target_sym_opt {
                fe.symbols
                    .iter()
                    .filter(|s| s.name.contains(sym))
                    .cloned()
                    .collect()
            } else {
                fe.symbols.clone()
            };
            (Some(fe.path.clone()), syms, fe.imports.clone())
        }
        None => (None, Vec::new(), Vec::new()),
    };

    let mut md = String::new();
    md.push_str(&format!("## AST Context: `{}`\n", target));
    if let Some(ref tf) = target_file {
        md.push_str(&format!("- **File**: `{}`\n", tf));
    }
    if !target_imports.is_empty() {
        md.push_str("### Imports\n");
        for imp in target_imports.iter().take(20) {
            md.push_str(&format!("- `{}`\n", imp));
        }
    }
    if !target_symbols.is_empty() {
        md.push_str("### Symbols\n");
        for s in target_symbols.iter().take(40) {
            match &s.scope {
                Some(sc) => md.push_str(&format!(
                    "- L{} `{}::{}` ({}): `{}`\n",
                    s.line, sc, s.name, s.kind, s.signature
                )),
                None => md.push_str(&format!(
                    "- L{} `{}` ({}): `{}`\n",
                    s.line, s.name, s.kind, s.signature
                )),
            }
        }
    }
    if !related_files.is_empty() {
        md.push_str("### Related Files\n");
        for rf in &related_files {
            md.push_str(&format!("- `{}`\n", rf));
        }
    }
    if !related_tests.is_empty() {
        md.push_str("### Related Tests\n");
        for rt in &related_tests {
            md.push_str(&format!("- `{}`\n", rt));
        }
    }
    let md = truncate_utf8_chars(&md, max_chars);
    let approx_tokens = md.chars().count() / 4;

    Ok(ContextSlice {
        target: target.to_string(),
        target_file,
        target_symbols,
        target_imports,
        related_files,
        related_tests,
        markdown_slice: md,
        approx_tokens,
    })
}
