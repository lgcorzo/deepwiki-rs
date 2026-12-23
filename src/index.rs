use anyhow::{Context, Result};
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::{DirEntry, WalkDir};

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".deepwiki",
    ".litho",
    "dist",
    "build",
];

const SOURCE_EXTS: &[&str] = &["rs", "py", "ts", "tsx", "js", "jsx", "go"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolEntry {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: usize,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub hash: String,
    pub language: String,
    pub lines: usize,
    pub imports: Vec<String>,
    pub symbols: Vec<SymbolEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeepWikiGraph {
    pub version: String,
    pub generated_at: String,
    pub total_files: usize,
    pub total_symbols: usize,
    pub files: BTreeMap<String, FileEntry>,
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

fn detect_language(path: &Path) -> Option<&'static str> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("rs") => Some("rust"),
        Some("py") => Some("python"),
        Some("ts") | Some("tsx") => Some("typescript"),
        Some("js") | Some("jsx") => Some("javascript"),
        Some("go") => Some("go"),
        _ => None,
    }
}

fn md5_hex(bytes: &[u8]) -> String {
    use md5::Digest;
    format!("{:x}", md5::Md5::digest(bytes))
}

fn extract_symbols_and_imports(
    rel_path: &str,
    lang: &str,
    content: &str,
) -> (Vec<SymbolEntry>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = BTreeSet::new();

    let (sym_patterns, imp_re): (Vec<(&str, Regex)>, Regex) = match lang {
        "rust" => (
            vec![
                (
                    "fn",
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                ),
                (
                    "struct",
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?struct\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                ),
                (
                    "enum",
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?enum\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                ),
                (
                    "trait",
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?trait\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                ),
                (
                    "mod",
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                ),
            ],
            Regex::new(r"^\s*use\s+([^;]+);").unwrap(),
        ),
        "python" => (
            vec![
                ("fn", Regex::new(r"^\s*(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap()),
                ("class", Regex::new(r"^\s*class\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap()),
            ],
            Regex::new(r"^\s*(?:from\s+([A-Za-z0-9_.]+)\s+import|import\s+([A-Za-z0-9_.,\s]+))").unwrap(),
        ),
        "go" => (
            vec![
                (
                    "fn",
                    Regex::new(r"^\s*func\s+(?:\([^)]*\)\s+)?([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                ),
                (
                    "type",
                    Regex::new(r"^\s*type\s+([A-Za-z_][A-Za-z0-9_]*)\s+(?:struct|interface)").unwrap(),
                ),
            ],
            Regex::new(r#"^\s*"([^"]+)""#).unwrap(),
        ),
        _ => (
            vec![
                (
                    "fn",
                    Regex::new(r"^\s*(?:export\s+)?(?:async\s+)?function\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                ),
                (
                    "class",
                    Regex::new(r"^\s*(?:export\s+)?class\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                ),
                (
                    "interface",
                    Regex::new(r"^\s*(?:export\s+)?interface\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                ),
            ],
            Regex::new(r#"from\s+['"]([^'"]+)['"]"#).unwrap(),
        ),
    };

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        if let Some(cap) = imp_re.captures(line) {
            let m = cap
                .get(1)
                .or_else(|| cap.get(2))
                .map(|m| m.as_str().trim().to_string());
            if let Some(imp) = m
                && !imp.is_empty()
            {
                imports.insert(imp);
            }
        }
        for (kind, re) in &sym_patterns {
            if let Some(cap) = re.captures(line)
                && let Some(name) = cap.get(1)
            {
                symbols.push(SymbolEntry {
                    name: name.as_str().to_string(),
                    kind: (*kind).to_string(),
                    file: rel_path.to_string(),
                    line: idx + 1,
                    signature: trimmed.chars().take(120).collect(),
                });
                break;
            }
        }
    }

    (symbols, imports.into_iter().collect())
}

pub fn build_index(repo: &Path, output: Option<&Path>, incremental: bool) -> Result<(PathBuf, DeepWikiGraph)> {
    let out_path = output
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.join(".deepwiki").join("graph.json"));

    let existing: BTreeMap<String, FileEntry> = if incremental && out_path.exists() {
        fs::read_to_string(&out_path)
            .ok()
            .and_then(|s| serde_json::from_str::<DeepWikiGraph>(&s).ok())
            .map(|g| g.files)
            .unwrap_or_default()
    } else {
        BTreeMap::new()
    };

    let mut files = BTreeMap::new();
    let mut total_symbols = 0usize;

    for entry in WalkDir::new(repo)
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
        let Some(lang) = detect_language(path) else {
            continue;
        };
        let rel = path
            .strip_prefix(repo)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        let bytes = fs::read(path).with_context(|| format!("failed reading {}", path.display()))?;
        let hash = md5_hex(&bytes);

        let file_entry = if let Some(prev) = existing.get(&rel)
            && prev.hash == hash
        {
            prev.clone()
        } else {
            let content = String::from_utf8_lossy(&bytes);
            let lines = content.lines().count();
            let (symbols, imports) = extract_symbols_and_imports(&rel, lang, &content);
            FileEntry {
                path: rel.clone(),
                hash,
                language: lang.to_string(),
                lines,
                imports,
                symbols,
            }
        };

        total_symbols += file_entry.symbols.len();
        files.insert(rel, file_entry);
    }

    let graph = DeepWikiGraph {
        version: "1.0".to_string(),
        generated_at: Utc::now().to_rfc3339(),
        total_files: files.len(),
        total_symbols,
        files,
    };

    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&out_path, serde_json::to_string_pretty(&graph)?)?;
    Ok((out_path, graph))
}

pub fn build_context(repo: &Path, target: &str, max_chars: usize) -> Result<ContextSlice> {
    let graph_path = repo.join(".deepwiki").join("graph.json");
    let graph = if graph_path.exists() {
        let s = fs::read_to_string(&graph_path)?;
        serde_json::from_str::<DeepWikiGraph>(&s)?
    } else {
        build_index(repo, Some(&graph_path), true)?.1
    };

    let (target_file_raw, target_sym_opt) = match target.split_once(':') {
        Some((f, s)) => (f.trim_start_matches("./"), Some(s.trim())),
        None => (target.trim_start_matches("./"), None),
    };

    let target_entry = graph
        .files
        .get(target_file_raw)
        .or_else(|| {
            graph
                .files
                .values()
                .find(|fe| fe.path.ends_with(target_file_raw))
        });

    let stem = Path::new(target_file_raw)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(target_file_raw);

    let mut related_files = Vec::new();
    let mut related_tests = Vec::new();
    for (p, fe) in &graph.files {
        if target_entry.map(|te| te.path.as_str()) == Some(p.as_str()) {
            continue;
        }
        let references_stem = fe.imports.iter().any(|i| i.contains(stem))
            || fe.path.contains(stem);
        if references_stem {
            if p.contains("test") || p.starts_with("tests/") {
                related_tests.push(p.clone());
            } else {
                related_files.push(p.clone());
            }
        }
    }
    related_files.truncate(10);
    related_tests.truncate(10);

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
            md.push_str(&format!("- L{} `{}` ({}): `{}`\n", s.line, s.name, s.kind, s.signature));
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
    if md.len() > max_chars {
        md.truncate(max_chars);
    }
    let approx_tokens = md.len() / 4;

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
