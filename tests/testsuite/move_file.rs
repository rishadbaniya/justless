//! `justless move`: path checks, import rewriting for each language, dry runs,
//! JSON, rollback and the index after a move.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

use crate::common::{BIN, git, has, lacks, text};

/// A workspace in a temporary directory, with its own home and agent state.
struct Repo {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Repo {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        let home = dir.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        let repo = Self {
            root: root.canonicalize().unwrap(),
            home,
            _dir: dir,
        };
        for (path, body) in files {
            repo.write(path, body);
        }
        repo
    }

    fn write(&self, path: &str, body: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
    }

    fn exists(&self, path: &str) -> bool {
        fs::symlink_metadata(self.root.join(path)).is_ok()
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Output {
        Command::new(BIN)
            .arg("--root")
            .arg(&self.root)
            .args(args)
            .current_dir(dir)
            .env("HOME", &self.home)
            .env("XDG_STATE_HOME", self.home.join("state"))
            .env("CLAUDE_CONFIG_DIR", self.home.join("claude"))
            .env("CODEX_HOME", self.home.join("codex"))
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(&self.root, args)
    }

    /// Runs `justless move ARGS`, which must succeed, and returns its stdout.
    #[track_caller]
    fn moved(&self, args: &[&str]) -> String {
        let output = self.run(&[&["move"], args].concat());
        assert!(
            output.status.success(),
            "move {args:?} failed:\n{}{}",
            text(&output.stdout),
            text(&output.stderr)
        );
        text(&output.stdout)
    }

    /// Runs `justless move ARGS`, which must fail, and returns its stderr.
    #[track_caller]
    fn refused(&self, args: &[&str]) -> String {
        let output = self.run(&[&["move"], args].concat());
        assert!(
            !output.status.success(),
            "move {args:?} should fail:\n{}",
            text(&output.stdout)
        );
        assert!(text(&output.stdout).is_empty(), "{}", text(&output.stdout));
        text(&output.stderr)
    }

    /// Every file and symlink under the root, outside `.justless` and `.git`,
    /// with its bytes or link target.
    fn snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        let mut found = BTreeMap::new();
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path
                    .strip_prefix(&self.root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                if name == ".justless" || name == ".git" {
                    continue;
                }
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.file_type().is_symlink() {
                    let target = fs::read_link(&path).unwrap();
                    found.insert(name, target.to_str().unwrap().as_bytes().to_vec());
                } else if meta.is_dir() {
                    found.insert(format!("{name}/"), Vec::new());
                    stack.push(path);
                } else {
                    found.insert(name, fs::read(&path).unwrap());
                }
            }
        }
        found
    }
}

fn json(stdout: &str) -> Value {
    serde_json::from_str(stdout).unwrap_or_else(|error| panic!("{error}: {stdout}"))
}

const TS_OLD: &str =
    "import { c } from './c';\nexport * from \"./dir\";\nexport const a = 1 + c;\n";

const TS_MAIN: &str = r#"import { a } from './old';
// import { a } from './old';
const s = './old';
const m = require("./old.ts");
const dyn = import(`./old.js`);
export { a as b } from './old.js';
type T = typeof import('./old');
/* require('./old') */
const note = `see ./old`;
"#;

fn typescript_repo() -> Repo {
    Repo::new(&[
        ("src/old.ts", TS_OLD),
        ("src/c.ts", "export const c = 2;\n"),
        ("src/dir/index.ts", "export const d = 3;\n"),
        ("src/main.ts", TS_MAIN),
        (
            "src/view.jsx",
            "import { a } from \"./old.js\";\nexport const v = <b>{a}</b>;\n",
        ),
        ("README.md", "See src/old.ts.\n"),
    ])
}

#[test]
fn typescript_imports_follow_the_moved_file() {
    let repo = typescript_repo();
    let out = repo.moved(&["src/old.ts", "lib/sub/new.ts"]);
    has(&out, "[move] src/old.ts -> lib/sub/new.ts");
    has(&out, "creates lib/");
    has(&out, "creates lib/sub/");
    has(&out, "L1: ./old → ../lib/sub/new");
    has(&out, "L1: ./c → ../../src/c");
    assert!(!repo.exists("src/old.ts"));
    assert_eq!(
        repo.read("src/main.ts"),
        r#"import { a } from '../lib/sub/new';
// import { a } from './old';
const s = './old';
const m = require("../lib/sub/new.ts");
const dyn = import(`../lib/sub/new.js`);
export { a as b } from '../lib/sub/new.js';
type T = typeof import('../lib/sub/new');
/* require('./old') */
const note = `see ./old`;
"#
    );
    assert_eq!(
        repo.read("lib/sub/new.ts"),
        "import { c } from '../../src/c';\nexport * from \"../../src/dir\";\nexport const a = 1 + c;\n"
    );
    assert_eq!(
        repo.read("src/view.jsx"),
        "import { a } from \"../lib/sub/new.js\";\nexport const v = <b>{a}</b>;\n"
    );
    // Prose is not code: the README keeps its text.
    assert_eq!(repo.read("README.md"), "See src/old.ts.\n");
}

#[test]
fn index_shorthand_and_extension_styles_are_kept() {
    let repo = Repo::new(&[
        (
            "src/widgets/index.ts",
            "export const w = 1;\nexport default w;\n",
        ),
        (
            "src/app.ts",
            "import { w } from './widgets';\nimport * as all from './widgets/';\nimport x from './widgets/index';\nimport y from './widgets/index.js';\nimport z from \"./widgets/index.ts\";\n",
        ),
        (
            "src/widgets/button.ts",
            "import { w } from '.';\nexport const b = w;\n",
        ),
    ]);
    let out = repo.moved(&["src/widgets/index.ts", "src/parts/index.ts"]);
    has(&out, "src/app.ts");
    assert_eq!(
        repo.read("src/app.ts"),
        "import { w } from './parts';\nimport * as all from './parts/';\nimport x from './parts/index';\nimport y from './parts/index.js';\nimport z from \"./parts/index.ts\";\n"
    );
    assert_eq!(
        repo.read("src/widgets/button.ts"),
        "import { w } from '../parts';\nexport const b = w;\n"
    );
}

#[test]
fn aliases_and_mocks_are_listed_for_review() {
    let repo = Repo::new(&[
        (
            "tsconfig.json",
            r#"{"compilerOptions": {"baseUrl": ".", "paths": {"@/*": ["src/*"], "@main": ["src/old.ts"]}}}"#,
        ),
        ("src/old.ts", "export const a = 1;\n"),
        (
            "src/alias.ts",
            "import { a } from '@/old';\nexport const b = a;\n",
        ),
        ("src/exact.ts", "export { a } from '@main';\n"),
        (
            "src/old.test.ts",
            "jest.mock('./old');\nimport { a } from './old';\ntest('a', () => expect(a).toBe(1));\n",
        ),
    ]);
    let out = repo.moved(&["src/old.ts", "src/fresh.ts", "--json"]);
    let value = json(&out);
    let review = value["needs_manual_review"].as_array().unwrap();
    let flagged: Vec<String> = review
        .iter()
        .map(|item| {
            format!(
                "{}:{} {}",
                item["file"].as_str().unwrap(),
                item["line"],
                item["specifier"].as_str().unwrap()
            )
        })
        .collect();
    assert!(
        !flagged.contains(&"src/alias.ts:1 @/old".to_owned()),
        "{flagged:?}"
    );
    assert!(
        flagged.contains(&"src/exact.ts:1 @main".to_owned()),
        "{flagged:?}"
    );
    assert!(
        flagged.contains(&"src/old.test.ts:1 ./old".to_owned()),
        "{flagged:?}"
    );
    assert_eq!(repo.read("src/exact.ts"), "export { a } from '@main';\n");
    assert_eq!(
        repo.read("src/alias.ts"),
        "import { a } from '@/fresh';\nexport const b = a;\n"
    );
    assert_eq!(
        repo.read("src/old.test.ts"),
        "jest.mock('./old');\nimport { a } from './fresh';\ntest('a', () => expect(a).toBe(1));\n"
    );
}

#[test]
fn python_imports_follow_the_moved_module() {
    let repo = Repo::new(&[
        ("pkg/__init__.py", ""),
        ("pkg/helper.py", "def h():\n    return 1\n"),
        ("pkg/sub/__init__.py", ""),
        (
            "pkg/old.py",
            "from .helper import h\nfrom . import helper\nVALUE = h()\n",
        ),
        (
            "app.py",
            r#"import pkg.old
import pkg.old as po
from pkg.old import VALUE
from pkg import old
from pkg import old as o2
# import pkg.old
print("pkg.old")
print(pkg.old.VALUE, po.VALUE, old.VALUE, o2.VALUE, VALUE)
"#,
        ),
    ]);
    let out = repo.moved(&["pkg/old.py", "pkg/sub/new.py"]);
    has(&out, "needs_manual_review");
    has(&out, "app.py:7 pkg.old");
    assert_eq!(
        repo.read("app.py"),
        r#"import pkg.sub.new
import pkg.sub.new as po
from pkg.sub.new import VALUE
from pkg.sub import new as old
from pkg.sub import new as o2
# import pkg.old
print("pkg.old")
print(pkg.sub.new.VALUE, po.VALUE, old.VALUE, o2.VALUE, VALUE)
"#
    );
    assert_eq!(
        repo.read("pkg/sub/new.py"),
        "from ..helper import h\nfrom .. import helper\nVALUE = h()\n"
    );
}

#[test]
fn python_sibling_rename_rewrites_plain_imports_and_their_uses() {
    let repo = Repo::new(&[
        ("scripts/util.py", "def go():\n    return 1\n"),
        (
            "scripts/run.py",
            "import util\nfrom util import go\n\nprint(util.go(), go())\n",
        ),
        (
            "scripts/other.py",
            "import util\n\ndef f(util=None):\n    return util\n",
        ),
    ]);
    let out = repo.moved(&["scripts/util.py", "scripts/tools.py"]);
    assert_eq!(
        repo.read("scripts/run.py"),
        "import tools\nfrom tools import go\n\nprint(tools.go(), go())\n"
    );
    // `util` is also a parameter there, so the import is listed, not changed.
    assert_eq!(
        repo.read("scripts/other.py"),
        "import util\n\ndef f(util=None):\n    return util\n"
    );
    has(&out, "scripts/other.py:1 util");
}

const CARGO: &str = "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

fn rust_repo() -> Repo {
    Repo::new(&[
        ("Cargo.toml", CARGO),
        (
            "src/lib.rs",
            "pub mod old;\nmod other;\nmod plain;\npub use crate::old::Thing;\n\npub fn top() -> u32 {\n    old::value() + self::old::value()\n}\n",
        ),
        (
            "src/old.rs",
            "pub struct Thing;\n\npub fn value() -> u32 {\n    crate::old::helper()\n}\n\nfn helper() -> u32 {\n    1\n}\n\n// crate::old::value\nconst NOTE: &str = \"crate::old::value\";\n",
        ),
        (
            "src/other.rs",
            "use super::old;\nuse crate::old as aliased;\n\nmacro_rules! call {\n    ($e:expr) => {\n        $e\n    };\n}\n\npub fn f() -> u32 {\n    old::value() + aliased::value() + crate::old::value() + super::old::value()\n}\n\npub fn p() {\n    println!(\"{}\", old::value());\n    call!(old::value());\n}\n",
        ),
        (
            "src/plain.rs",
            "pub fn g() -> u32 {\n    let old = 2;\n    crate::old::value() + old\n}\n",
        ),
        (
            "tests/it.rs",
            "use probe::old::Thing;\n\n#[test]\nfn works() {\n    let _ = Thing;\n    assert_eq!(probe::old::value(), ::probe::old::value());\n}\n",
        ),
    ])
}

#[test]
fn rust_sibling_rename_rewrites_module_paths() {
    let repo = rust_repo();
    let out = repo.moved(&["src/old.rs", "src/fresh.rs"]);
    has(&out, "[move] src/old.rs -> src/fresh.rs");
    has(&out, "needs_manual_review");
    has(&out, "src/other.rs:16 call!: macro tokens name `old::`");
    has(&out, "src/lib.rs:1 pub mod old");
    assert_eq!(
        repo.read("src/lib.rs"),
        "pub mod fresh;\nmod other;\nmod plain;\npub use crate::fresh::Thing;\n\npub fn top() -> u32 {\n    fresh::value() + self::fresh::value()\n}\n"
    );
    assert_eq!(
        repo.read("src/fresh.rs"),
        "pub struct Thing;\n\npub fn value() -> u32 {\n    crate::fresh::helper()\n}\n\nfn helper() -> u32 {\n    1\n}\n\n// crate::old::value\nconst NOTE: &str = \"crate::old::value\";\n"
    );
    assert_eq!(
        repo.read("src/other.rs"),
        "use super::fresh;\nuse crate::fresh as aliased;\n\nmacro_rules! call {\n    ($e:expr) => {\n        $e\n    };\n}\n\npub fn f() -> u32 {\n    fresh::value() + aliased::value() + crate::fresh::value() + super::fresh::value()\n}\n\npub fn p() {\n    println!(\"{}\", fresh::value());\n    call!(old::value());\n}\n"
    );
    assert_eq!(
        repo.read("src/plain.rs"),
        "pub fn g() -> u32 {\n    let old = 2;\n    crate::fresh::value() + old\n}\n"
    );
    assert_eq!(
        repo.read("tests/it.rs"),
        "use probe::fresh::Thing;\n\n#[test]\nfn works() {\n    let _ = Thing;\n    assert_eq!(probe::fresh::value(), ::probe::fresh::value());\n}\n"
    );
}

#[test]
fn rust_moves_that_change_the_module_tree_are_refused() {
    let repo = rust_repo();
    let before = repo.snapshot();
    let error = repo.refused(&["src/old.rs", "src/nested/old.rs"]);
    has(&error, "changes the module tree");
    let error = repo.refused(&["src/lib.rs", "src/root.rs"]);
    has(&error, "crate root");
    let error = repo.refused(&["src/old.rs", "src/std.rs"]);
    has(&error, "ambiguous");
    let error = repo.refused(&["src/old.rs", "src/Thing.rs", "--dry-run"]);
    has(&error, "already has an item named `Thing`");
    let error = repo.refused(&["src/old.rs", "src/fn.rs"]);
    has(&error, "not a usable Rust identifier");
    assert_eq!(repo.snapshot(), before);
}

#[test]
fn rust_path_attribute_follows_the_file() {
    let repo = Repo::new(&[
        ("Cargo.toml", CARGO),
        (
            "src/lib.rs",
            "#[path = \"impls/old_impl.rs\"]\nmod engine;\n\npub use engine::run;\n",
        ),
        ("src/impls/old_impl.rs", "pub fn run() {}\n"),
    ]);
    repo.moved(&["src/impls/old_impl.rs", "src/backends/engine.rs"]);
    assert_eq!(
        repo.read("src/lib.rs"),
        "#[path = \"backends/engine.rs\"]\nmod engine;\n\npub use engine::run;\n"
    );
    assert_eq!(repo.read("src/backends/engine.rs"), "pub fn run() {}\n");
}

const GO_MOD: &str = "module example.com/probe\n\ngo 1.21\n";

#[test]
fn go_imports_follow_a_package_to_its_new_directory() {
    let repo = Repo::new(&[
        ("go.mod", GO_MOD),
        (
            "util/strs.go",
            "package util\n\nfunc Upper(s string) string { return s }\n",
        ),
        (
            "main.go",
            "package main\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/probe/util\"\n)\n\n// \"example.com/probe/util\"\nfunc main() { fmt.Println(util.Upper(\"example.com/probe/util\")) }\n",
        ),
        (
            "cmd/tool/main.go",
            "package main\n\nimport u \"example.com/probe/util\"\n\nfunc main() { _ = u.Upper(\"y\") }\n",
        ),
    ]);
    let out = repo.moved(&["util/strs.go", "text/strs.go"]);
    has(&out, "kept `package util`");
    assert_eq!(
        repo.read("main.go"),
        "package main\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/probe/text\"\n)\n\n// \"example.com/probe/util\"\nfunc main() { fmt.Println(util.Upper(\"example.com/probe/util\")) }\n"
    );
    assert_eq!(
        repo.read("cmd/tool/main.go"),
        "package main\n\nimport u \"example.com/probe/text\"\n\nfunc main() { _ = u.Upper(\"y\") }\n"
    );
    assert_eq!(
        repo.read("text/strs.go"),
        "package util\n\nfunc Upper(s string) string { return s }\n"
    );

    // Within a directory, Go imports do not change.
    let out = repo.moved(&["text/strs.go", "text/strings.go", "--json"]);
    let value = json(&out);
    assert_eq!(value["total_edits"], 0);
    has(&value["notes"].to_string(), "same directory");
}

#[test]
fn go_files_leaving_a_package_are_listed_for_review() {
    let repo = Repo::new(&[
        ("go.mod", GO_MOD),
        (
            "util/a.go",
            "package util\n\nfunc Upper(s string) string { return lower(s) }\n",
        ),
        (
            "util/b.go",
            "package util\n\nfunc lower(s string) string { return s }\n",
        ),
        (
            "main.go",
            "package main\n\nimport \"example.com/probe/util\"\n\nfunc main() { _ = util.Upper(\"x\") }\n",
        ),
    ]);
    let before = repo.snapshot();
    let out = repo.moved(&["util/a.go", "text/a.go", "--dry-run"]);
    has(&out, "[move dry-run] util/a.go -> text/a.go");
    has(&out, "main.go:3 example.com/probe/util: uses Upper");
    has(&out, "text/a.go:3 lower");
    assert_eq!(repo.snapshot(), before);
}

#[test]
fn other_languages_move_without_rewriting() {
    let repo = Repo::new(&[
        ("docs/guide.md", "# Guide\n"),
        ("README.md", "Read [the guide](docs/guide.md).\n"),
        ("src/data.json", "{\"a\": 1}\n"),
        (
            "src/load.ts",
            "import data from './data.json';\nexport default data;\n",
        ),
    ]);
    let out = repo.moved(&["docs/guide.md", "docs/manual/guide.md", "--json"]);
    let value = json(&out);
    assert_eq!(value["import_rewriting"], false);
    assert_eq!(value["total_edits"], 0);
    has(
        &value["notes"].to_string(),
        "no import rewriting was attempted",
    );
    assert_eq!(repo.read("docs/manual/guide.md"), "# Guide\n");
    assert_eq!(repo.read("README.md"), "Read [the guide](docs/guide.md).\n");

    let out = repo.moved(&["src/data.json", "src/fixtures/data.json"]);
    has(&out, "src/load.ts:1 ./data.json");
    assert_eq!(
        repo.read("src/load.ts"),
        "import data from './data.json';\nexport default data;\n"
    );
}

#[test]
fn paths_resolved_from_the_moved_file_at_run_time_are_listed() {
    let repo = Repo::new(&[
        (
            "src/old.ts",
            "const logo = new URL('./logo.png', import.meta.url);\njest.mock('./c');\nexport const a = logo;\n",
        ),
        ("src/logo.png", "png"),
        ("src/c.ts", "export const c = 1;\n"),
        ("go.mod", GO_MOD),
        (
            "web/assets.go",
            "package web\n\nimport \"embed\"\n\n//go:embed static\nvar Static embed.FS\n",
        ),
        ("web/static/index.html", "<p>hi</p>\n"),
    ]);
    let out = repo.moved(&["src/old.ts", "lib/old.ts"]);
    has(&out, "lib/old.ts:1 ./logo.png");
    has(&out, "lib/old.ts:2 ./c");
    assert_eq!(
        repo.read("lib/old.ts"),
        "const logo = new URL('./logo.png', import.meta.url);\njest.mock('./c');\nexport const a = logo;\n"
    );
    // Nothing imports the package, so its name follows its new directory.
    let out = repo.moved(&["web/assets.go", "server/assets.go"]);
    has(&out, "server/assets.go:5 static: go:embed");
    assert_eq!(
        repo.read("server/assets.go"),
        "package server\n\nimport \"embed\"\n\n//go:embed static\nvar Static embed.FS\n"
    );
}

#[test]
fn unsafe_paths_are_refused_and_nothing_changes() {
    let repo = typescript_repo();
    repo.write(".git/config", "[core]\n");
    repo.write(".justless/notes.txt", "state\n");
    repo.write("src/nested/.git/HEAD", "ref\n");
    let outside = repo.home.join("outside.ts");
    fs::write(&outside, "export const o = 1;\n").unwrap();
    let outside = outside.to_str().unwrap().to_owned();
    let inside_absolute = repo.root.join("src/old.ts");
    let inside_absolute = inside_absolute.to_str().unwrap().to_owned();
    let before = repo.snapshot();
    let cases: &[(&[&str], &str)] = &[
        (
            &["../outside.ts", "src/outside.ts"],
            "outside the workspace",
        ),
        (&[&outside, "src/outside.ts"], "outside the workspace"),
        (&["src/old.ts", "../escaped.ts"], "outside the workspace"),
        (
            &["src/old.ts", &format!("{}/x.ts", repo.home.display())],
            "outside the workspace",
        ),
        (&[".git/config", "config"], ".git"),
        (&["src/old.ts", ".git/hooks/new.ts"], ".git"),
        (&["src/nested/.git/HEAD", "src/HEAD"], ".git"),
        (&["src/old.ts", ".justless/new.ts"], ".justless"),
        (&[".justless/notes.txt", "notes.txt"], ".justless"),
        (&["src/dir", "src/dir2"], "is a directory"),
        (&["src/missing.ts", "src/new.ts"], "does not exist"),
        (&["src/old.ts", "src/c.ts"], "already exists"),
        (&["src/old.ts", "src/dir"], "existing directory"),
        (&["src/old.ts", "src/x/../old.ts"], "name the same file"),
        (&[&inside_absolute, "./src/old.ts"], "name the same file"),
        (&["src/old.ts", "src/old.py"], "keeps a file's language"),
        (&["src/old.ts", "src/c.ts/new.ts"], "not a directory"),
        (&["src/old.ts", ""], "expected the destination path"),
    ];
    for (args, message) in cases {
        let error = repo.refused(args);
        has(&error, message);
        assert_eq!(repo.snapshot(), before, "{args:?} changed the workspace");
    }
}

#[cfg(unix)]
#[test]
fn symlinks_are_refused_and_nothing_changes() {
    use std::os::unix::fs::symlink;
    let repo = typescript_repo();
    symlink(repo.root.join("src/c.ts"), repo.root.join("src/link.ts")).unwrap();
    symlink(repo.root.join("src"), repo.root.join("srclink")).unwrap();
    symlink(repo.root.join("src/dir"), repo.root.join("lib")).unwrap();
    symlink(
        repo.root.join("src/nowhere.ts"),
        repo.root.join("src/dangling.ts"),
    )
    .unwrap();
    let before = repo.snapshot();
    let cases: &[(&[&str], &str)] = &[
        (&["src/link.ts", "src/moved.ts"], "symlink"),
        (&["srclink/old.ts", "src/moved.ts"], "symlink"),
        (&["src/old.ts", "lib/moved.ts"], "symlink"),
        (&["src/old.ts", "./lib/moved.ts"], "lib/moved.ts"),
        (&["src/old.ts", "src/dangling.ts"], "already exists"),
    ];
    for (args, message) in cases {
        let error = repo.refused(args);
        has(&error, message);
        assert_eq!(repo.snapshot(), before, "{args:?} changed the workspace");
    }
}

#[test]
fn dry_run_prints_the_plan_and_writes_nothing() {
    let repo = typescript_repo();
    let before = repo.snapshot();
    let out = repo.moved(&["src/old.ts", "lib/sub/new.ts", "--dry-run"]);
    has(&out, "[move dry-run] src/old.ts -> lib/sub/new.ts");
    has(&out, "edits planned");
    has(&out, "L1: ./old → ../lib/sub/new");
    assert_eq!(repo.snapshot(), before);
    assert!(!repo.exists("lib"));

    let value = json(&repo.moved(&["src/old.ts", "lib/sub/new.ts", "--dry-run", "--json"]));
    assert_eq!(value["dry_run"], true);
    assert_eq!(repo.snapshot(), before);
}

#[test]
fn json_reports_files_edits_and_review() {
    let repo = typescript_repo();
    let value = json(&repo.moved(&["src/old.ts", "lib/sub/new.ts", "--json"]));
    assert_eq!(value["dry_run"], false);
    assert_eq!(value["old"], "src/old.ts");
    assert_eq!(value["new"], "lib/sub/new.ts");
    assert_eq!(value["language"], "TypeScript");
    assert_eq!(value["import_rewriting"], true);
    assert_eq!(value["created_dirs"], serde_json::json!(["lib", "lib/sub"]));
    let files = value["files"].as_array().unwrap();
    let paths: Vec<&str> = files
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["lib/sub/new.ts", "src/main.ts", "src/view.jsx"]);
    let moved = &files[0];
    assert_eq!(moved["moved_from"], "src/old.ts");
    assert_eq!(moved["revision"].as_str().unwrap().len(), 24);
    let edit = &files[1]["edits"][0];
    assert_eq!(edit["line"], 1);
    assert_eq!(edit["old"], "./old");
    assert_eq!(edit["new"], "../lib/sub/new");
    assert!(edit["start"].as_u64().unwrap() < edit["end"].as_u64().unwrap());
    let total: usize = files
        .iter()
        .map(|file| file["edits"].as_array().unwrap().len())
        .sum();
    assert_eq!(value["total_edits"], total);
    assert!(value["needs_manual_review"].is_array());
    assert!(value["notes"].is_array());
}

#[test]
fn moving_back_restores_every_byte() {
    let repo = typescript_repo();
    repo.write(
        "src/view.jsx",
        "import { a } from \"./old.js\";\nexport const v = a;\n",
    );
    let before = repo.snapshot();
    repo.moved(&["src/old.ts", "lib/sub/new.ts"]);
    assert_ne!(repo.snapshot(), before);
    // The same move again finds nothing to move and changes nothing.
    let after = repo.snapshot();
    let error = repo.refused(&["src/old.ts", "lib/sub/new.ts"]);
    has(&error, "does not exist");
    assert_eq!(repo.snapshot(), after);
    repo.moved(&["lib/sub/new.ts", "src/old.ts"]);
    let mut restored = repo.snapshot();
    // The directories the first move created stay; nothing else differs.
    restored.remove("lib/");
    restored.remove("lib/sub/");
    assert_eq!(restored, before);
}

#[test]
fn bare_paths_resolve_from_the_current_directory() {
    let repo = typescript_repo();
    let output = repo.command(&repo.root.join("src"), &["move", "old.ts", "renamed.ts"]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(repo.exists("src/renamed.ts"));
    has(&repo.read("src/main.ts"), "from './renamed';");
}

#[cfg(unix)]
#[test]
fn a_failed_write_rolls_back_the_whole_move() {
    use std::os::unix::fs::PermissionsExt;
    let repo = Repo::new(&[
        (
            "src/old.ts",
            "import { c } from './c';\nexport const a = c;\n",
        ),
        ("src/c.ts", "export const c = 1;\n"),
        (
            "src/a_caller.ts",
            "import { a } from './old';\nexport const x = a;\n",
        ),
        (
            "src/z_caller.ts",
            "import { a } from './old';\nexport const z = a;\n",
        ),
    ]);
    let locked = repo.root.join("src/z_caller.ts");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();
    if fs::OpenOptions::new().write(true).open(&locked).is_ok() {
        // Running as root: permissions do not stop the write.
        return;
    }
    let before = repo.snapshot();
    let error = repo.refused(&["src/old.ts", "lib/deep/new.ts"]);
    has(&error, "rolled back");
    has(&error, "z_caller.ts");
    assert_eq!(repo.snapshot(), before);
    assert!(repo.exists("src/old.ts"));
    assert!(!repo.exists("lib"));
    let mode = fs::metadata(&locked).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o444);
}

#[test]
fn query_finds_the_moved_symbol_at_its_new_path() {
    let repo = Repo::new(&[
        (
            "src/billing/old.ts",
            "export function orderTotalCents(items: number[]): number {\n  return items.reduce((a, b) => a + b, 0);\n}\n",
        ),
        (
            "src/app.ts",
            "import { orderTotalCents } from './billing/old';\nexport const total = orderTotalCents([1, 2]);\n",
        ),
    ]);
    git(&repo.root, &["init", "-q"]);
    git(&repo.root, &["add", "-A"]);
    git(&repo.root, &["commit", "-q", "-m", "fixture"]);
    let warm = repo.run(&["query", "orderTotalCents"]);
    assert!(warm.status.success(), "{}", text(&warm.stderr));
    has(&text(&warm.stdout), "src/billing/old.ts");

    repo.moved(&["src/billing/old.ts", "src/ledger/total.ts"]);
    let after = repo.run(&["query", "orderTotalCents"]);
    assert!(after.status.success(), "{}", text(&after.stderr));
    let stdout = text(&after.stdout);
    has(&stdout, "src/ledger/total.ts");
    lacks(&stdout, "src/billing/old.ts");
    has(&repo.read("src/app.ts"), "from './ledger/total';");
}
