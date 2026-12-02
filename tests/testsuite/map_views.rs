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
