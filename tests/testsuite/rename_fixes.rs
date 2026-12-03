//! `rename` rewrites only what it can prove refers to the target, and refuses,
//! changing no file, where it cannot.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

use crate::common::{BIN, git, has, text};

/// A committed project holding `files`.
fn project(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    for (name, body) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-qm", "fixture"]);
    dir
}

fn rename(root: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(root)
        .args(["--root", root.to_str().unwrap(), "rename"])
        .args(args)
        .output()
        .unwrap()
}

/// Runs a rename that must succeed.
#[track_caller]
fn renamed(root: &Path, args: &[&str]) {
    let output = rename(root, args);
    assert!(output.status.success(), "{}", text(&output.stderr));
}

/// Runs a rename that must fail without changing any file, and returns its error.
#[track_caller]
fn refused(root: &Path, args: &[&str]) -> String {
    let output = rename(root, args);
    let err = text(&output.stderr);
    assert!(
        !output.status.success(),
        "rename {args:?} succeeded:\n{}{}",
        text(&output.stdout),
        git(root, &["diff"])
    );
    assert_eq!(git(root, &["status", "--porcelain"]), "", "{err}");
    err
}

fn read(root: &Path, name: &str) -> String {
    fs::read_to_string(root.join(name)).unwrap()
}

const CARGO: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

#[test]
fn rust_method_calls_on_receivers_of_unknown_type_are_not_renamed_on_a_guess() {
    // `s` in the closure has no written type, and `len` is a method of many
    // standard types, so the rename cannot tell which `len` the call means.
    let dir = project(&[
        ("Cargo.toml", CARGO),
        (
            "src/lib.rs",
            concat!(
                "pub struct S {\n",
                "    pub items: Vec<i32>,\n",
                "}\n",
                "impl S {\n",
                "    pub fn len(&self) -> usize {\n",
                "        self.items.len()\n",
                "    }\n",
                "}\n",
                "pub fn total(list: &[S]) -> usize {\n",
                "    list.len() + list.iter().map(|s| s.len()).sum::<usize>()\n",
                "}\n",
            ),
        ),
    ]);
    let err = refused(dir.path(), &["S::len", "size"]);
    has(&err, "ambiguous method call `.len()` in src/lib.rs:10");

    // Receivers whose type is written down are renamed or left alone.
    let dir = project(&[
        ("Cargo.toml", CARGO),
        (
            "src/lib.rs",
            concat!(
                "pub struct S {\n",
                "    pub items: Vec<i32>,\n",
                "    pub name: String,\n",
                "}\n",
                "impl S {\n",
                "    pub fn len(&self) -> usize {\n",
                "        self.items.len() + self.name.len()\n",
                "    }\n",
                "    pub fn twice(&self) -> usize {\n",
                "        self.len() * 2\n",
                "    }\n",
                "}\n",
                "pub fn total(s: &S, list: &[S], v: &Vec<i32>) -> usize {\n",
                "    s.len() + list.len() + v.len() + \"abc\".len() + [1, 2].len()\n",
                "}\n",
            ),
        ),
    ]);
    renamed(dir.path(), &["S::len", "size"]);
    assert_eq!(
        read(dir.path(), "src/lib.rs"),
        concat!(
            "pub struct S {\n",
            "    pub items: Vec<i32>,\n",
            "    pub name: String,\n",
            "}\n",
            "impl S {\n",
            "    pub fn size(&self) -> usize {\n",
            "        self.items.len() + self.name.len()\n",
            "    }\n",
            "    pub fn twice(&self) -> usize {\n",
            "        self.size() * 2\n",
            "    }\n",
            "}\n",
            "pub fn total(s: &S, list: &[S], v: &Vec<i32>) -> usize {\n",
            "    s.size() + list.len() + v.len() + \"abc\".len() + [1, 2].len()\n",
            "}\n",
        )
    );
}

#[test]
fn rust_format_captures_are_renamed_and_opaque_macro_bodies_refuse() {
    let dir = project(&[
        ("Cargo.toml", CARGO),
        (
            "src/lib.rs",
            concat!(
                "pub const LIMIT: usize = 10;\n",
                "pub fn label() -> String {\n",
                "    format!(\"{{LIMIT}} {LIMIT} items\")\n",
                "}\n",
                "pub fn padded(width: usize) -> String {\n",
                "    format!(\"{:>width$}|{LIMIT:>5}|{0:LIMIT$}|{n}\", 1, n = LIMIT)\n",
                "}\n",
                "pub fn checked(total: usize) {\n",
                "    assert!(total < LIMIT, \"{total} is over {LIMIT}\");\n",
                "    assert_eq!(total, 0, r#\"\"{LIMIT:?}\"\"#);\n",
                "}\n",
                "#[allow(non_snake_case)]\n",
                "pub fn shadowed() -> String {\n",
                "    let LIMIT = 3;\n",
                "    format!(\"{LIMIT}\")\n",
                "}\n",
                "pub fn named() -> String {\n",
                "    format!(\"{LIMIT}\", LIMIT = 4)\n",
                "}\n",
            ),
        ),
    ]);
    renamed(dir.path(), &["LIMIT", "MAX"]);
    assert_eq!(
        read(dir.path(), "src/lib.rs"),
        concat!(
            "pub const MAX: usize = 10;\n",
            "pub fn label() -> String {\n",
            "    format!(\"{{LIMIT}} {MAX} items\")\n",
            "}\n",
            "pub fn padded(width: usize) -> String {\n",
            "    format!(\"{:>width$}|{MAX:>5}|{0:MAX$}|{n}\", 1, n = MAX)\n",
            "}\n",
            "pub fn checked(total: usize) {\n",
            "    assert!(total < MAX, \"{total} is over {MAX}\");\n",
            "    assert_eq!(total, 0, r#\"\"{MAX:?}\"\"#);\n",
            "}\n",
            "#[allow(non_snake_case)]\n",
            "pub fn shadowed() -> String {\n",
            "    let LIMIT = 3;\n",
            "    format!(\"{LIMIT}\")\n",
            "}\n",
            "pub fn named() -> String {\n",
            "    format!(\"{LIMIT}\", LIMIT = 4)\n",
            "}\n",
        )
    );

    // A `macro_rules!` body is tokens rename cannot resolve.
    let dir = project(&[
        ("Cargo.toml", CARGO),
        (
            "src/lib.rs",
            concat!(
                "pub fn load() -> i32 {\n",
                "    1\n",
                "}\n",
                "macro_rules! call_load {\n",
                "    () => {\n",
                "        load()\n",
                "    };\n",
                "}\n",
                "pub fn via_macro() -> i32 {\n",
                "    call_load!()\n",
                "}\n",
            ),
        ),
    ]);
    let err = refused(dir.path(), &["load", "fetch"]);
    has(&err, "src/lib.rs:6");
    has(&err, "macro");

    // So is the body of a macro rename does not know.
    let dir = project(&[
        ("Cargo.toml", CARGO),
        (
            "src/lib.rs",
            concat!(
                "pub fn load() -> i32 {\n",
                "    1\n",
                "}\n",
                "pub fn traced() -> i32 {\n",
                "    some_crate::trace_call!(load)\n",
                "}\n",
            ),
        ),
    ]);
    let err = refused(dir.path(), &["load", "fetch"]);
    has(&err, "src/lib.rs:5");
}

#[test]
fn ts_class_member_names_do_not_hide_module_bindings() {
    let dir = project(&[
        (
            "src/a.ts",
            "export function load(): number {\n  return 1;\n}\n",
        ),
        (
            "src/b.ts",
            concat!(
                "import { load } from \"./a.ts\";\n",
                "export class Store {\n",
                "  load(): number {\n",
                "    return load() + 10;\n",
                "  }\n",
                "}\n",
                "console.log(new Store().load());\n",
            ),
        ),
    ]);
    renamed(dir.path(), &["src/a.ts::load", "fetch"]);
    assert_eq!(
        read(dir.path(), "src/b.ts"),
        concat!(
            "import { fetch } from \"./a.ts\";\n",
            "export class Store {\n",
            "  load(): number {\n",
            "    return fetch() + 10;\n",
            "  }\n",
            "}\n",
            "console.log(new Store().load());\n",
        )
    );
}

#[test]
fn js_namespace_destructuring_keeps_its_local_name() {
    let dir = project(&[
        ("src/a.js", "export function load() {\n  return 1;\n}\n"),
        (
            "src/d.js",
            concat!(
                "import * as A from \"./a.js\";\n",
                "const { load } = A;\n",
                "console.log(load() + A.load());\n",
            ),
        ),
    ]);
    renamed(dir.path(), &["src/a.js::load", "fetch"]);
    assert_eq!(
        read(dir.path(), "src/d.js"),
        concat!(
            "import * as A from \"./a.js\";\n",
            "const { fetch: load } = A;\n",
            "console.log(load() + A.fetch());\n",
        )
    );
}

#[test]
fn python_class_members_neither_take_nor_hide_module_names() {
    let dir = project(&[
        ("alpha.py", "def load():\n    return 1\n"),
        (
            "app.py",
            concat!(
                "from alpha import load\n",
                "\n",
                "\n",
                "class Box:\n",
                "    load = 3\n",
                "\n",
                "    def get(self):\n",
                "        return self.load\n",
                "\n",
                "\n",
                "class Crate:\n",
                "    def load(self):\n",
                "        return 5\n",
                "\n",
                "    def use(self):\n",
                "        return self.load() + load()\n",
                "\n",
                "\n",
                "print(load(), Box().get(), Crate().use())\n",
            ),
        ),
    ]);
    renamed(dir.path(), &["alpha.py::load", "fetch"]);
    assert_eq!(
        read(dir.path(), "app.py"),
        concat!(
            "from alpha import fetch\n",
            "\n",
            "\n",
            "class Box:\n",
            "    load = 3\n",
            "\n",
            "    def get(self):\n",
            "        return self.load\n",
            "\n",
            "\n",
            "class Crate:\n",
            "    def load(self):\n",
            "        return 5\n",
            "\n",
            "    def use(self):\n",
            "        return self.load() + fetch()\n",
            "\n",
            "\n",
            "print(fetch(), Box().get(), Crate().use())\n",
        )
    );
}

#[test]
fn python_all_lists_follow_a_renamed_definition() {
    let dir = project(&[
        (
            "alpha.py",
            "__all__ = [\"load\", \"other\"]\n__all__ += ['load']\n\n\ndef load():\n    return 1\n\n\ndef other():\n    return 2\n",
        ),
        ("app.py", "from alpha import *\n\nprint(load())\n"),
    ]);
    renamed(dir.path(), &["alpha.py::load", "fetch"]);
    assert_eq!(
        read(dir.path(), "alpha.py"),
        "__all__ = [\"fetch\", \"other\"]\n__all__ += ['fetch']\n\n\ndef fetch():\n    return 1\n\n\ndef other():\n    return 2\n"
    );
}

#[test]
fn go_method_renames_touch_only_their_receiver_type() {
    let main = concat!(
        "package main\n",
        "\n",
        "import (\n",
        "\t\"encoding/json\"\n",
        "\t\"fmt\"\n",
        ")\n",
        "\n",
        "type A struct{}\n",
        "\n",
        "func (A) Load() int { return 1 }\n",
        "\n",
        "type B struct{}\n",
        "\n",
        "func (B) Load() int { return 2 }\n",
        "\n",
        "type Holder struct{ Load int }\n",
        "\n",
        "func main() {\n",
        "\tout, _ := json.Marshal(Holder{Load: 3})\n",
        "\tvar a A\n",
        "\tfmt.Println(A{}.Load(), a.Load(), B{}.Load(), string(out))\n",
        "}\n",
    );
    let dir = project(&[
        ("go.mod", "module example.com/demo\n\ngo 1.22\n"),
        ("main.go", main),
    ]);
    renamed(dir.path(), &["main.go::Load@main.go:10", "Fetch"]);
    assert_eq!(
        read(dir.path(), "main.go"),
        main.replace("func (A) Load()", "func (A) Fetch()")
            .replace("A{}.Load(), a.Load()", "A{}.Fetch(), a.Fetch()")
    );

    // A call on a receiver whose type rename cannot tell is refused.
    let dir = project(&[
        ("go.mod", "module example.com/demo\n\ngo 1.22\n"),
        (
            "main.go",
            &format!("{main}\nfunc pick(items []A) int {{\n\treturn items[0].Load()\n}}\n"),
        ),
    ]);
    let err = refused(dir.path(), &["main.go::Load@main.go:10", "Fetch"]);
    has(&err, "main.go:25");
}
