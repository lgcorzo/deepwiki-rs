use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_deepwiki-rs")
}

struct TempRepo(PathBuf);

impl TempRepo {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("deepwiki-eq-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        let repo = Self(path);
        repo.git(&["init", "-q"]);
        repo.git(&["config", "user.email", "test@example.com"]);
        repo.git(&["config", "user.name", "AST Test"]);
        repo
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, rel: &str, content: &str) {
        let full = self.0.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(&self.0)
            .args(args)
            .output()
            .expect("git command failed to spawn");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit(&self, msg: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", msg]);
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_index(repo: &Path, output: &Path, incremental: bool) -> Value {
    let mut cmd = Command::new(bin());
    cmd.args(["index", "--repo"])
        .arg(repo)
        .args(["--output"])
        .arg(output);
    if incremental {
        cmd.arg("--incremental");
    }
    let out = cmd.output().expect("deepwiki-rs index failed to spawn");
    assert!(
        out.status.success(),
        "index failed (incremental={incremental}): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("invalid index stdout JSON")
}

fn run_diff(left: &Path, right: &Path) -> Value {
    let out = Command::new(bin())
        .args(["diff", "--left"])
        .arg(left)
        .args(["--right"])
        .arg(right)
        .args(["--json"])
        .output()
        .expect("deepwiki-rs diff failed to spawn");
    let report: Value = serde_json::from_slice(&out.stdout).expect("invalid diff JSON");
    assert!(
        out.status.success(),
        "diff exited non-zero: {}",
        serde_json::to_string_pretty(&report).unwrap()
    );
    assert_eq!(report["equivalent"], true);
    assert_eq!(report["dangling_edges_left"].as_array().unwrap().len(), 0);
    assert_eq!(report["dangling_edges_right"].as_array().unwrap().len(), 0);
    report
}

fn run_context(repo: &Path, target: &str, max_chars: usize) -> Value {
    let out = Command::new(bin())
        .args([
            "context",
            "--repo",
            &repo.to_string_lossy(),
            "--target",
            target,
            "--max-chars",
            &max_chars.to_string(),
        ])
        .output()
        .expect("deepwiki-rs context failed to spawn");
    assert!(
        out.status.success(),
        "context failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("invalid context JSON")
}

fn assert_context_parity(repo: &Path, inc_graph: &Path, full_graph: &Path, targets: &[&str]) {
    let graph_dest = repo.join(".deepwiki/graph.json");
    fs::create_dir_all(graph_dest.parent().unwrap()).unwrap();
    for target in targets {
        fs::copy(inc_graph, &graph_dest).unwrap();
        let inc_ctx = run_context(repo, target, 6000);
        fs::copy(full_graph, &graph_dest).unwrap();
        let full_ctx = run_context(repo, target, 6000);
        assert_eq!(
            inc_ctx["markdown_slice"], full_ctx["markdown_slice"],
            "context markdown slice mismatch for {target}"
        );
        assert_eq!(inc_ctx["related_files"], full_ctx["related_files"]);
        assert_eq!(inc_ctx["related_tests"], full_ctx["related_tests"]);
    }
}

#[test]
fn m1_cold_full_vs_warm_incremental_noop() {
    let repo = TempRepo::new("m1");
    repo.write(
        "src/lib.rs",
        "pub mod alpha;\npub fn root() -> usize { 1 }\n",
    );
    repo.write(
        "src/alpha.rs",
        "pub struct Alpha;\nimpl Alpha {\n    pub fn run(&self) -> bool { true }\n}\n",
    );
    repo.commit("init");

    let inc = repo.path().join(".deepwiki/inc.json");
    let full = repo.path().join(".deepwiki/full.json");
    run_index(repo.path(), &inc, false);
    let warm = run_index(repo.path(), &inc, true);
    assert_eq!(warm["reused_files"].as_u64().unwrap(), 2);
    assert_eq!(warm["parsed_files"].as_u64().unwrap(), 0);
    assert_eq!(warm["version"], "1.1");

    run_index(repo.path(), &full, false);
    run_diff(&inc, &full);
    assert_context_parity(repo.path(), &inc, &full, &["src/lib.rs", "src/alpha.rs"]);
}

#[test]
fn m2_add_edit_and_multiline_imports_across_languages() {
    let repo = TempRepo::new("m2");
    repo.write("src/lib.rs", "pub mod a;\n");
    repo.write("src/a.rs", "pub fn alpha() -> i32 { 1 }\n");
    repo.write("py/pkg/__init__.py", "");
    repo.write(
        "py/pkg/core.py",
        "class Core:\n    def ping(self):\n        return 1\n",
    );
    repo.write(
        "web/util.ts",
        "export function add(a: number, b: number) { return a + b; }\n",
    );
    repo.write(
        "svc/util/util.go",
        "package util\ntype Helper struct{}\nfunc (h *Helper) Run() {}\n",
    );
    repo.commit("c0");

    let inc = repo.path().join(".deepwiki/inc.json");
    let full = repo.path().join(".deepwiki/full.json");
    run_index(repo.path(), &inc, false);

    // Mutate: add files and multi-line imports
    repo.write(
        "src/lib.rs",
        "pub mod a;\npub mod b;\nuse crate::{\n    a::alpha,\n    b::beta,\n};\npub fn sum() -> i32 { alpha() + beta() }\n",
    );
    repo.write(
        "src/b.rs",
        "use crate::a::alpha;\npub fn beta() -> i32 { alpha() + 1 }\n",
    );
    repo.write(
        "py/pkg/api.py",
        "from .core import Core\ndef serve():\n    return Core().ping()\n",
    );
    repo.write(
        "web/app.ts",
        "import { add } from './util';\nexport class App { run() { return add(1, 2); } }\n",
    );
    repo.write("svc/cmd/main.go", "package main\nimport (\n    \"fmt\"\n    \"example.com/repo/svc/util\"\n)\nfunc main() { fmt.Println(util.Helper{}) }\n");
    repo.commit("c1");

    let stats = run_index(repo.path(), &inc, true);
    assert!(stats["reused_files"].as_u64().unwrap() >= 4);
    assert!(stats["total_edges"].as_u64().unwrap() >= 6);

    run_index(repo.path(), &full, false);
    run_diff(&inc, &full);
}

#[test]
fn m3_file_deletion_leaves_zero_dangling_edges() {
    let repo = TempRepo::new("m3");
    repo.write("src/lib.rs", "pub mod dead;\npub mod live;\n");
    repo.write("src/dead.rs", "pub fn doomed() {}\n");
    repo.write(
        "src/live.rs",
        "use crate::dead::doomed;\npub fn call() { doomed(); }\n",
    );
    repo.write(
        "tests/live_test.rs",
        "use crate::live::call;\n#[test]\nfn ok() { call(); }\n",
    );
    repo.commit("c0");

    let inc = repo.path().join(".deepwiki/inc.json");
    let full = repo.path().join(".deepwiki/full.json");
    run_index(repo.path(), &inc, false);

    // Delete imported module; even if caller still contains stale import text,
    // graph must contain zero dangling edges and match clean rebuild identically.
    repo.git(&["rm", "-q", "src/dead.rs"]);
    repo.commit("c1 delete dead.rs");

    run_index(repo.path(), &inc, true);
    run_index(repo.path(), &full, false);
    let report = run_diff(&inc, &full);
    assert_eq!(report["counts_left"]["files"].as_u64().unwrap(), 3);

    let graph: Value = serde_json::from_str(&fs::read_to_string(&inc).unwrap()).unwrap();
    assert!(graph["files"].get("src/dead.rs").is_none());
    for edge in graph["edges"].as_array().unwrap() {
        assert_ne!(edge["target_file"], "src/dead.rs");
        assert_ne!(edge["source_file"], "src/dead.rs");
    }
    assert_context_parity(
        repo.path(),
        &inc,
        &full,
        &["src/lib.rs", "src/live.rs", "tests/live_test.rs"],
    );
}

#[test]
fn m4_in_place_rename_repoints_edges() {
    let repo = TempRepo::new("m4");
    repo.write("src/lib.rs", "pub mod alpha;\n");
    repo.write("src/alpha.rs", "pub fn compute() -> usize { 42 }\n");
    repo.write(
        "src/caller.rs",
        "use crate::alpha::compute;\npub fn run() -> usize { compute() }\n",
    );
    repo.commit("c0");

    let inc = repo.path().join(".deepwiki/inc.json");
    let full = repo.path().join(".deepwiki/full.json");
    run_index(repo.path(), &inc, false);

    repo.git(&["mv", "src/alpha.rs", "src/alpha_v2.rs"]);
    repo.write("src/lib.rs", "pub mod alpha_v2;\n");
    repo.write(
        "src/caller.rs",
        "use crate::alpha_v2::compute;\npub fn run() -> usize { compute() }\n",
    );
    repo.commit("c1 rename");

    run_index(repo.path(), &inc, true);
    run_index(repo.path(), &full, false);
    run_diff(&inc, &full);

    let graph: Value = serde_json::from_str(&fs::read_to_string(&inc).unwrap()).unwrap();
    assert!(graph["files"].get("src/alpha.rs").is_none());
    assert!(graph["files"].get("src/alpha_v2.rs").is_some());
    assert_context_parity(
        repo.path(),
        &inc,
        &full,
        &["src/alpha_v2.rs", "src/caller.rs"],
    );
}

#[test]
fn m5_cross_directory_move_multilang() {
    let repo = TempRepo::new("m5");
    repo.write("src/lib.rs", "pub mod handlers;\n");
    repo.write("src/handlers.rs", "pub fn handle() -> bool { true }\n");
    repo.write("py/utils.py", "def helper():\n    return 1\n");
    repo.write("py/main.py", "from utils import helper\n");
    repo.write(
        "web/math.ts",
        "export function sq(x: number) { return x * x; }\n",
    );
    repo.write(
        "web/index.ts",
        "import { sq } from './math';\nexport const v = sq(2);\n",
    );
    repo.write(
        "go/helper/h.go",
        "package helper\nfunc Ok() bool { return true }\n",
    );
    repo.write(
        "go/app/main.go",
        "package main\nimport \"example.com/demo/go/helper\"\nfunc main() { helper.Ok() }\n",
    );
    repo.commit("c0");

    let inc = repo.path().join(".deepwiki/inc.json");
    let full = repo.path().join(".deepwiki/full.json");
    run_index(repo.path(), &inc, false);

    fs::create_dir_all(repo.path().join("src/interface/http")).unwrap();
    fs::create_dir_all(repo.path().join("py/core")).unwrap();
    fs::create_dir_all(repo.path().join("web/lib")).unwrap();
    fs::create_dir_all(repo.path().join("go/pkg/helper")).unwrap();
    repo.git(&["mv", "src/handlers.rs", "src/interface/http/handlers.rs"]);
    repo.write("src/lib.rs", "pub mod interface;\n");
    repo.write("src/interface/mod.rs", "pub mod http;\n");
    repo.write("src/interface/http/mod.rs", "pub mod handlers;\n");
    repo.git(&["mv", "py/utils.py", "py/core/utils.py"]);
    repo.write("py/core/__init__.py", "");
    repo.write("py/main.py", "from core.utils import helper\n");
    repo.git(&["mv", "web/math.ts", "web/lib/math.ts"]);
    repo.write(
        "web/index.ts",
        "import { sq } from './lib/math';\nexport const v = sq(2);\n",
    );
    repo.git(&["mv", "go/helper/h.go", "go/pkg/helper/h.go"]);
    repo.write(
        "go/app/main.go",
        "package main\nimport \"example.com/demo/go/pkg/helper\"\nfunc main() { helper.Ok() }\n",
    );
    repo.commit("c1 cross-dir move");

    run_index(repo.path(), &inc, true);
    run_index(repo.path(), &full, false);
    run_diff(&inc, &full);
    assert_context_parity(
        repo.path(),
        &inc,
        &full,
        &[
            "src/interface/http/handlers.rs",
            "py/main.py",
            "web/index.ts",
            "go/app/main.go",
        ],
    );
}

#[test]
fn m6_five_commit_chain_with_delete_and_recreate() {
    let repo = TempRepo::new("m6");
    repo.write("src/lib.rs", "pub mod service;\n");
    repo.write("src/service.rs", "pub fn v1() -> i32 { 1 }\n");
    repo.commit("c0");

    let inc = repo.path().join(".deepwiki/inc.json");
    let full = repo.path().join(".deepwiki/full.json");
    run_index(repo.path(), &inc, false);

    // c1 add/edit
    repo.write("src/model.rs", "pub struct Item { pub id: u64 }\n");
    repo.write("src/lib.rs", "pub mod model;\npub mod service;\n");
    repo.commit("c1");
    run_index(repo.path(), &inc, true);

    // c2 rename
    repo.git(&["mv", "src/service.rs", "src/svc.rs"]);
    repo.write("src/lib.rs", "pub mod model;\npub mod svc;\n");
    repo.commit("c2");
    run_index(repo.path(), &inc, true);

    // c3 move
    fs::create_dir_all(repo.path().join("src/domain")).unwrap();
    repo.git(&["mv", "src/model.rs", "src/domain/model.rs"]);
    repo.write("src/domain/mod.rs", "pub mod model;\n");
    repo.write("src/lib.rs", "pub mod domain;\npub mod svc;\n");
    repo.write(
        "src/svc.rs",
        "use crate::domain::model::Item;\npub fn make() -> Item { Item { id: 1 } }\n",
    );
    repo.commit("c3");
    run_index(repo.path(), &inc, true);

    // c4 delete and recreate same path with completely different symbols
    repo.git(&["rm", "-q", "src/svc.rs"]);
    repo.commit("c4a delete svc");
    run_index(repo.path(), &inc, true);

    repo.write("src/svc.rs", "use crate::domain::model::Item;\npub struct ServiceV2;\nimpl ServiceV2 { pub fn build(&self) -> Item { Item { id: 2 } } }\n");
    repo.commit("c4b recreate svc");
    run_index(repo.path(), &inc, true);

    run_index(repo.path(), &full, false);
    run_diff(&inc, &full);
    assert_context_parity(
        repo.path(),
        &inc,
        &full,
        &["src/lib.rs", "src/svc.rs", "src/domain/model.rs"],
    );
}

#[test]
fn m7_legacy_v1_0_cache_is_invalidated_cleanly() {
    let repo = TempRepo::new("m7");
    repo.write("src/lib.rs", "pub fn hello() -> usize { 7 }\n");
    repo.commit("c0");

    let inc = repo.path().join(".deepwiki/inc.json");
    let full = repo.path().join(".deepwiki/full.json");
    fs::create_dir_all(inc.parent().unwrap()).unwrap();
    let legacy = serde_json::json!({
        "version": "1.0",
        "generated_at": "2026-12-23T00:00:00Z",
        "total_files": 1,
        "total_symbols": 999,
        "files": {
            "src/lib.rs": {
                "path": "src/lib.rs",
                "hash": "stale-md5",
                "language": "rust",
                "lines": 1,
                "imports": [],
                "symbols": []
            }
        }
    });
    fs::write(&inc, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();

    let stats = run_index(repo.path(), &inc, true);
    assert_eq!(stats["cache_invalidated"], true);
    assert_eq!(stats["version"], "1.1");
    assert_eq!(stats["reused_files"], 0);
    assert_eq!(stats["parsed_files"], 1);

    run_index(repo.path(), &full, false);
    run_diff(&inc, &full);
}

#[test]
fn m8_utf8_multibyte_context_truncation_does_not_panic() {
    let repo = TempRepo::new("m8");
    repo.write(
        "src/i18n.rs",
        "/// 日本語コメント 🚀 ñáéíóú — multi-byte UTF-8 boundary test\npub fn saludo_internacional_café() -> &'static str { \"¡Hola 世界!\" }\n",
    );
    repo.commit("c0");

    let inc = repo.path().join(".deepwiki/inc.json");
    run_index(repo.path(), &inc, false);
    fs::copy(&inc, repo.path().join(".deepwiki/graph.json")).unwrap();
    for limit in [10usize, 50, 75, 100, 140] {
        let ctx = run_context(repo.path(), "src/i18n.rs", limit);
        assert!(ctx["markdown_slice"].as_str().unwrap().chars().count() <= limit);
    }
}
