//! `map --cycles` and `map --html --changed` from the command line.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{BIN, git, has, lacks, starts, text};

fn justless(root: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(root)
        .env_remove("CLAUDE_PROJECT_DIR")
        .env_remove("JUSTLESS_DISABLE")
        .output()
        .unwrap()
}

/// Stdout and stderr of a run that must succeed.
fn ok(root: &Path, args: &[&str]) -> (String, String) {
    let output = justless(root, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        text(&output.stderr)
    );
    (text(&output.stdout), text(&output.stderr))
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

/// The graph data a `map --html` page embeds.
fn payload(page: &str) -> Value {
    let marker = r#"<script id="justless-graph" type="application/json">"#;
    let start = page.find(marker).expect("graph data") + marker.len();
    let end = page[start..].find("</script>").expect("end of graph data") + start;
    serde_json::from_str(&page[start..end]).unwrap()
}

/// Each node of a `--changed` page as `ROLE NAME`, sorted.
fn roles(page: &str) -> Vec<String> {
    let mut roles: Vec<String> = payload(page)["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| {
            format!(
                "{} {}",
                node["role"].as_str().unwrap(),
                node["name"].as_str().unwrap()
            )
        })
        .collect();
    roles.sort();
    roles
}

#[test]
fn map_cycles_lists_shortest_import_chains_in_text_and_json() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    write(
        root,
        &[
            (
                "app/a.py",
                "from app.b import fb\n\ndef fa():\n    return fb()\n",
            ),
            (
                "app/b.py",
                "from app.a import fa\n\ndef fb():\n    return 1\n",
            ),
            (
                "app/c.py",
                "from app.d import fd\n\ndef fc():\n    return fd()\n",
            ),
            (
                "app/d.py",
                "from app.e import fe\n\ndef fd():\n    return fe()\n",
            ),
            (
                "app/e.py",
                "from app.c import fc\n\ndef fe():\n    return 1\n",
            ),
            (
                "app/main.py",
                "from app.a import fa\n\ndef main():\n    return fa()\n",
            ),
        ],
    );
    let (cycles, _) = ok(root, &["map", "--cycles"]);
    assert_eq!(
        cycles,
        concat!(
            "Import cycles: 2 cycles across 2 SCCs (5 files)\n",
            "Cycles · shortest first\n",
            "  app/a.py:1 → app/b.py:1 → app/a.py\n",
            "  app/c.py:1 → app/d.py:1 → app/e.py:1 → app/c.py\n",
            "Next: justless expand FILE LN-N shows the import at FILE:N\n",
        )
    );

    let (json, _) = ok(root, &["map", "--cycles", "--json"]);
    let json: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["scc_count"], 2);
    assert_eq!(json["affected_files"], 5);
    assert_eq!(json["capped"], false);
    assert_eq!(json["cycles"][0]["length"], 2);
    assert_eq!(
        json["cycles"][1],
        json!({
            "length": 3,
            "files": ["app/c.py", "app/d.py", "app/e.py"],
            "edges": [
                {"from": "app/c.py", "to": "app/d.py", "line": 1},
                {"from": "app/d.py", "to": "app/e.py", "line": 1},
                {"from": "app/e.py", "to": "app/c.py", "line": 1},
            ],
        })
    );

    // A tight budget keeps the shortest chain and counts the rest.
    let (tight, _) = ok(root, &["map", "--cycles", "--budget", "220"]);
    assert!(tight.len() <= 220, "{tight}");
    has(
        &tight,
        "  app/a.py:1 → app/b.py:1 → app/a.py\n  … +1 more\n",
    );
    lacks(&tight, "app/c.py:1");
    let (tight, _) = ok(root, &["map", "--cycles", "--json", "--budget", "220"]);
    let tight: Value = serde_json::from_str(&tight).unwrap();
    assert_eq!(tight["cycles"].as_array().unwrap().len(), 1);
    assert_eq!(tight["omitted"], json!({"cycles": 1}));
    assert_eq!(tight["capped"], true);

    for args in [
        ["map", "--cycles", "--html"],
        ["map", "--cycles", "--explain=fa"],
    ] {
        let output = justless(root, &args);
        assert!(!output.status.success(), "{args:?}");
        has(&text(&output.stderr), "cannot be used with");
    }

    // Break both cycles: the graph is a DAG.
    write(
        root,
        &[
            ("app/b.py", "def fb():\n    return 1\n"),
            ("app/e.py", "def fe():\n    return 1\n"),
        ],
    );
    assert_eq!(ok(root, &["map", "--cycles"]).0, "Import cycles: none\n");
    let (json, _) = ok(root, &["map", "--cycles", "--json"]);
    assert_eq!(
        serde_json::from_str::<Value>(&json).unwrap(),
        json!({"scc_count": 0, "affected_files": 0, "cycles": [], "capped": false, "omitted": {}})
    );
}

const CORE: &str =
    "def compute_total(x):\n    return helper(x) + 1\n\n\ndef helper(x):\n    return x\n";

#[test]
fn map_html_changed_draws_the_blast_radius_of_git_changes() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    write(
        root,
        &[
            ("src/core.py", CORE),
            (
                "src/api.py",
                "from src.core import compute_total\n\n\ndef handle_request():\n    return compute_total(41)\n",
            ),
            (
                "tests/test_api.py",
                "from src.api import handle_request\n\n\ndef test_handle_request():\n    assert handle_request() == 42\n",
            ),
            ("src/other.py", "def unrelated():\n    return 0\n"),
        ],
    );
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);

    // A clean tree: a valid, empty page that says why, and success.
    let (page, stderr) = ok(root, &["map", "--html", "--changed"]);
    has(&stderr, "justless: No changed files.");
    starts(&page, "<!DOCTYPE html>");
    let changes = &payload(&page)["summary"]["changes"];
    assert_eq!(changes["against"], "HEAD");
    assert_eq!(changes["files"], 0);
    has(changes["note"].as_str().unwrap(), "No changed files.");
    assert!(roles(&page).is_empty());

    // A working-tree change: the changed function, its caller and its test,
    // and what it uses for context.
    write(root, &[("src/core.py", &CORE.replace("+ 1", "+ 2"))]);
    let (status, _) = ok(
        root,
        &["map", "--html", "--changed", "--out", "changes.html"],
    );
    starts(&status, "Wrote changes.html · ");
    has(&status, " · 1 changed, 2 impacted, 1 context\n");
    let page = fs::read_to_string(root.join("changes.html")).unwrap();
    fs::remove_file(root.join("changes.html")).unwrap();
    assert_eq!(
        roles(&page),
        [
            "changed compute_total",
            "context helper",
            "impacted handle_request",
            "impacted test_handle_request",
        ]
    );
    assert_eq!(page.matches("</script>").count(), 2);
    lacks(&page, "http://");
    lacks(&page, "https://");
    has(&page, "<title>Justless Map · changes against HEAD · ");

    // Staged changes only, then the working tree again.
    git(root, &["add", "src/core.py"]);
    write(
        root,
        &[("src/other.py", "def unrelated():\n    return 1\n")],
    );
    let (page, _) = ok(root, &["map", "--html", "--changed", "--staged"]);
    assert_eq!(payload(&page)["summary"]["changes"]["against"], "staged");
    let changed: Vec<String> = roles(&page)
        .into_iter()
        .filter(|role| role.starts_with("changed "))
        .collect();
    assert_eq!(changed, ["changed compute_total"]);
    let (page, _) = ok(root, &["map", "--html", "--changed"]);
    assert!(roles(&page).contains(&"changed unrelated".to_owned()));

    // Against a base ref; refs that read as options are refused.
    git(root, &["commit", "-qm", "change"]);
    git(root, &["branch", "before", "HEAD~1"]);
    let (page, _) = ok(root, &["map", "--html", "--changed", "--base", "before"]);
    starts(
        payload(&page)["summary"]["changes"]["against"]
            .as_str()
            .unwrap(),
        "base before @ ",
    );
    assert!(roles(&page).contains(&"changed compute_total".to_owned()));
    for base in ["--base=-x", "--base=--output=pwned.txt"] {
        let output = justless(root, &["map", "--html", "--changed", base]);
        assert!(!output.status.success(), "{base}");
        has(&text(&output.stderr), "a Git ref cannot start with '-'");
        assert!(output.stdout.is_empty(), "{base}");
    }
    assert!(!root.join("pwned.txt").exists());

    if cfg!(unix) {
        // Markup in a ref name and a file path stays data.
        let hostile = "</script><img/src=x/onerror=alert(1)>";
        git(root, &["branch", hostile, "HEAD~1"]);
        let evil = "</script><img src=x onerror=alert(2)>.py";
        let injected = "from src.core import compute_total\n\n\ndef injected():\n    return compute_total(1)\n";
        write(root, &[(evil, injected)]);
        let (page, _) = ok(root, &["map", "--html", "--changed", "--base", hostile]);
        assert_eq!(page.matches("</script>").count(), 2);
        lacks(&page, "<img");
        has(
            &page,
            "<title>Justless Map · changes against base &lt;/script&gt;&lt;img/src=x/onerror=alert(1)&gt; @ ",
        );
        let data = payload(&page);
        starts(
            data["summary"]["changes"]["against"].as_str().unwrap(),
            &format!("base {hostile} @ "),
        );
        assert!(
            data["nodes"].as_array().unwrap().iter().any(|node| {
                node["file"] == evil && node["name"] == "injected" && node["role"] == "changed"
            }),
            "{data:#}"
        );
    }
}

#[test]
fn map_cycles_follow_a_package_init_to_the_submodules_it_imports() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    write(
        root,
        &[
            ("pkg/__init__.py", "from . import helper\n"),
            ("pkg/helper.py", "def util():\n    return 1\n"),
            (
                "tools/__init__.py",
                "from tools import cli\n\n\ndef top():\n    return cli.run()\n",
            ),
            ("tools/cli.py", "def run():\n    return 0\n"),
            // Submodules without a Python file in the index: a compiled or
            // generated module, and a folder without an `__init__.py`.
            ("ext/__init__.py", "from . import _native\n"),
            ("ns/__init__.py", "from . import plugins\n"),
            ("ns/plugins/base.py", "def run():\n    return 0\n"),
        ],
    );
    // A package that imports its own submodules imports their files, if any,
    // and never itself.
    assert_eq!(ok(root, &["map", "--cycles"]).0, "Import cycles: none\n");

    // A submodule that imports the package importing it closes a real cycle.
    write(
        root,
        &[
            ("app/__init__.py", "VERSION = 1\nfrom . import helper\n"),
            (
                "app/helper.py",
                "from app import VERSION\n\n\ndef version():\n    return VERSION\n",
            ),
        ],
    );
    assert_eq!(
        ok(root, &["map", "--cycles"]).0,
        concat!(
            "Import cycles: 1 cycle across 1 SCC (2 files)\n",
            "Cycles · shortest first\n",
            "  app/__init__.py:2 → app/helper.py:1 → app/__init__.py\n",
            "Next: justless expand FILE LN-N shows the import at FILE:N\n",
        )
    );
}

#[test]
fn map_cycles_follow_a_module_in_a_package_to_the_sibling_submodules_it_imports() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    write(
        root,
        &[
            // `from . import models` imports `shop/models.py`, not the package
            // that is importing `views`.
            ("shop/__init__.py", "from . import views\n"),
            (
                "shop/views.py",
                "from . import models\n\n\ndef index():\n    return models.X\n",
            ),
            ("shop/models.py", "X = 1\n"),
            // Siblings that import each other by their package's name or `.`.
            ("ring/__init__.py", "\"\"\"A ring.\"\"\"\n"),
            (
                "ring/a.py",
                "from . import b\n\n\ndef fa():\n    return b.fb()\n",
            ),
            (
                "ring/b.py",
                "from . import a\n\n\ndef fb():\n    return a.fa()\n",
            ),
            ("loop/__init__.py", "\"\"\"A loop.\"\"\"\n"),
            (
                "loop/a.py",
                "from loop import b\n\n\ndef fa():\n    return b.fb()\n",
            ),
            (
                "loop/b.py",
                "from loop import a\n\n\ndef fb():\n    return a.fa()\n",
            ),
            // Python takes the `helper` that `lib/__init__.py` defines before the
            // submodule `lib/helper.py`, so `lib/user.py` imports the package.
            (
                "lib/__init__.py",
                "def helper():\n    return 1\n\n\nfrom . import user\n",
            ),
            ("lib/helper.py", "from .user import ping\n"),
            (
                "lib/user.py",
                "from . import helper\n\n\ndef ping():\n    return helper()\n",
            ),
        ],
    );
    assert_eq!(
        ok(root, &["map", "--cycles"]).0,
        concat!(
            "Import cycles: 3 cycles across 3 SCCs (6 files)\n",
            "Cycles · shortest first\n",
            "  lib/__init__.py:5 → lib/user.py:1 → lib/__init__.py\n",
            "  loop/a.py:1 → loop/b.py:1 → loop/a.py\n",
            "  ring/a.py:1 → ring/b.py:1 → ring/a.py\n",
            "Next: justless expand FILE LN-N shows the import at FILE:N\n",
        )
    );
}

#[test]
fn map_cycles_link_a_use_of_a_module_without_items_to_its_own_file() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    write(
        root,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"cyc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "pub mod a;\npub mod b;\npub mod net;\npub mod prelude;\npub use a::A;\n",
            ),
            (
                "src/a.rs",
                "use crate::net::wire;\nuse crate::prelude;\n\npub struct A;\n\npub fn make() -> prelude::B {\n    wire::B\n}\n",
            ),
            ("src/b.rs", "pub struct B;\n"),
            ("src/net.rs", "pub mod wire;\n"),
            ("src/net/wire.rs", "pub use crate::b::B;\n"),
            ("src/prelude.rs", "pub use crate::b::B;\n"),
        ],
    );
    // `prelude` and `net::wire` only re-export, from their own files: using them
    // imports those files, not `lib.rs` or `net.rs`, so `pub use a::A` closes nothing.
    assert_eq!(ok(root, &["map", "--cycles"]).0, "Import cycles: none\n");

    // Re-exporting `A` from such a module does close a cycle.
    write(
        root,
        &[(
            "src/net/wire.rs",
            "pub use crate::a::A;\npub use crate::b::B;\n",
        )],
    );
    assert_eq!(
        ok(root, &["map", "--cycles"]).0,
        concat!(
            "Import cycles: 1 cycle across 1 SCC (2 files)\n",
            "Cycles · shortest first\n",
            "  src/a.rs:1 → src/net/wire.rs:1 → src/a.rs\n",
            "Next: justless expand FILE LN-N shows the import at FILE:N\n",
        )
    );
}

/// The stderr of a `map --html --out OUT` run that must be refused before it
/// writes anything.
fn refused(root: &Path, out: &str) -> String {
    let output = justless(root, &["map", "--html", "--out", out]);
    assert!(
        !output.status.success(),
        "--out {out} was written: {}",
        text(&output.stdout)
    );
    assert!(output.stdout.is_empty(), "--out {out}");
    text(&output.stderr)
}

/// Temporary files left in `dir`.
fn leftovers(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".tmp"))
        .collect()
}

#[test]
fn map_html_out_replaces_a_file_and_refuses_symlinks_and_tool_folders() {
    let scratch = TempDir::new().unwrap();
    let root = &scratch.path().join("repo");
    let outside = &scratch.path().join("outside");
    fs::create_dir_all(outside).unwrap();
    write(root, &[("a.py", "def f():\n    return 1\n")]);
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    let config = fs::read_to_string(root.join(".git/config")).unwrap();

    // A new page, then a page over an existing file, which keeps its permissions.
    let (status, _) = ok(root, &["map", "--html", "--out", "graph.html"]);
    starts(&status, "Wrote graph.html · ");
    starts(
        &fs::read_to_string(root.join("graph.html")).unwrap(),
        "<!DOCTYPE html>",
    );
    fs::write(root.join("graph.html"), "old\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let readable = fs::Permissions::from_mode(0o640);
        fs::set_permissions(root.join("graph.html"), readable).unwrap();
    }
    ok(root, &["map", "--html", "--out", "graph.html"]);
    starts(
        &fs::read_to_string(root.join("graph.html")).unwrap(),
        "<!DOCTYPE html>",
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(root.join("graph.html"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o640);
    }

    // A path outside the workspace, as typed.
    let elsewhere = outside.join("elsewhere.html");
    let elsewhere_arg = elsewhere.to_str().unwrap();
    let (status, _) = ok(root, &["map", "--html", "--out", elsewhere_arg]);
    starts(&status, &format!("Wrote {elsewhere_arg} · "));
    starts(&fs::read_to_string(&elsewhere).unwrap(), "<!DOCTYPE html>");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // A symlink at the path is never written through, whether its target
        // exists or not, and outside the workspace too.
        fs::write(outside.join("victim.txt"), "precious\n").unwrap();
        symlink(outside.join("victim.txt"), root.join("linked.html")).unwrap();
        has(
            &refused(root, "linked.html"),
            "justless: refusing to write linked.html: it is a symlink\n",
        );
        symlink(outside.join("created.html"), root.join("dangling.html")).unwrap();
        has(&refused(root, "dangling.html"), "it is a symlink");
        assert!(!outside.join("created.html").exists());
        symlink(outside.join("victim.txt"), outside.join("link.html")).unwrap();
        has(
            &refused(root, outside.join("link.html").to_str().unwrap()),
            "it is a symlink",
        );
        assert_eq!(
            fs::read_to_string(outside.join("victim.txt")).unwrap(),
            "precious\n"
        );
        assert!(
            fs::symlink_metadata(root.join("linked.html"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // A folder in the workspace that resolves outside it, or into `.git/`.
        symlink(outside, root.join("site")).unwrap();
        has(
            &refused(root, "site/graph.html"),
            "justless: refusing to write site/graph.html: its folder is outside the workspace\n",
        );
        assert!(!outside.join("graph.html").exists());
        symlink(root.join(".git"), root.join("meta")).unwrap();
        has(&refused(root, "meta/config"), "it is inside .git/");
    }

    // Git's and Justless's own folders.
    has(
        &refused(root, ".git/config"),
        "justless: refusing to write .git/config: it is inside .git/\n",
    );
    has(
        &refused(root, "sub/../.git/description"),
        "it is inside .git/",
    );
    fs::create_dir_all(root.join(".justless")).unwrap();
    has(
        &refused(root, ".justless/graph.html"),
        "it is inside .justless/",
    );
    assert_eq!(
        fs::read_to_string(root.join(".git/config")).unwrap(),
        config
    );
    git(root, &["status", "--short"]);

    // Only a regular file is replaced: renaming over a folder or a device
    // would not write into it.
    fs::create_dir(root.join("folder.html")).unwrap();
    has(
        &refused(root, "folder.html"),
        "justless: refusing to write folder.html: it is not a regular file\n",
    );
    assert!(root.join("folder.html").is_dir());
    #[cfg(unix)]
    has(&refused(root, "/dev/null"), "it is not a regular file");
    assert!(leftovers(root).is_empty(), "{:?}", leftovers(root));
    assert!(leftovers(outside).is_empty(), "{:?}", leftovers(outside));
}
