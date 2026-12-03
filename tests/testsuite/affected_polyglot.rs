//! `test --affected` for `dotnet test`, Maven, Gradle, PHPUnit, `mix test`
//! and `swift test`, driven by stub runners in temporary repositories. No
//! .NET, JDK, PHP, Elixir or Swift toolchain runs: every program a runner
//! could start is a stub first on a `PATH` that otherwise holds only the
//! system directories. The stubs are shell scripts, so these run on Unix.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

use crate::common::{BIN, executable, git, has, lacks, text};

/// Every program the six runners start, wrappers aside.
const TOOLS: &[&str] = &["dotnet", "mvn", "gradle", "phpunit", "php", "mix", "swift"];

/// A stub runner: logs its arguments to `$CALLS`, then prints the full
/// suite's output unless its arguments select tests, in which case
/// `$STUB_MODE` picks a passing run, one that matched nothing, or a failure.
const STUB: &str = r#"#!/bin/sh
echo "TOOL $*" >> "$CALLS"
case "$*" in
  SUBSET_PATTERN) ;;
  *) cat <<'EOF'
FULL_OUTPUT
EOF
     exit "${FULL_STATUS:-0}" ;;
esac
case "${STUB_MODE:-pass}" in
  zero) cat <<'EOF'
ZERO_OUTPUT
EOF
    exit ZERO_STATUS ;;
  fail) cat <<'EOF'
FAIL_OUTPUT
EOF
    exit FAIL_STATUS ;;
esac
SUBSET_EXTRA
cat <<'EOF'
SUBSET_OUTPUT
EOF
exit 0
"#;

/// A program the fixture's runner must never start.
const UNEXPECTED: &str =
    "#!/bin/sh\necho \"TOOL $*\" >> \"$CALLS\"\necho unexpected >&2\nexit 99\n";

struct Fixture {
    /// The runner's label in Justless's verdicts.
    label: &'static str,
    /// The stub that plays the runner.
    tool: &'static str,
    files: &'static [(&'static str, &'static str)],
    /// A shell `case` pattern for arguments that select tests.
    subset_pattern: &'static str,
    subset: &'static str,
    /// Shell run before a passing subset prints, such as writing a report.
    subset_extra: &'static str,
    zero: &'static str,
    zero_status: i32,
    fail: &'static str,
    fail_status: i32,
    full: &'static str,
    /// A change to code one test class or file reaches.
    code: (&'static str, &'static str),
    /// A change to build or runner configuration.
    config: (&'static str, &'static str),
    /// The step the code change runs, as the stub logs it.
    subset_call: &'static str,
    /// The base command, as the stub logs it.
    full_call: &'static str,
    /// The fallback code for the configuration change.
    config_code: &'static str,
}

const JAVA_TAX: &str = "package com.acme.billing;\n\npublic class Tax {\n    public int vat(int cents) {\n        return cents / 5;\n    }\n}\n";
const JAVA_TAX_CHANGED: &str = "package com.acme.billing;\n\npublic class Tax {\n    public int vat(int cents) {\n        return cents / 5 + 0;\n    }\n}\n";
const JAVA_FEE: &str = "package com.acme.billing;\n\npublic class Fee {\n    public int flat() {\n        return 1;\n    }\n}\n";

macro_rules! java_test {
    ($name:literal, $use:literal) => {
        concat!(
            "package com.acme.billing;\n\nimport org.junit.jupiter.api.Test;\n",
            "import static org.junit.jupiter.api.Assertions.assertEquals;\n\nclass ",
            $name,
            " {\n    @Test\n    void works() {\n        assertEquals(1, 1",
            $use,
            ");\n    }\n}\n"
        )
    };
}

macro_rules! kotlin_test {
    ($name:literal, $use:literal) => {
        concat!(
            "package com.acme.billing\n\nimport kotlin.test.Test\nimport kotlin.test.assertEquals\n\nclass ",
            $name,
            " {\n    @Test\n    fun works() {\n        assertEquals(1, 1",
            $use,
            ")\n    }\n}\n"
        )
    };
}

macro_rules! csharp_test {
    ($name:literal, $use:literal) => {
        concat!(
            "using Xunit;\nusing Acme.App;\n\nnamespace Acme.App.Tests;\n\npublic class ",
            $name,
            "\n{\n    [Fact]\n    public void Works()\n    {\n        Assert.Equal(1, 1",
            $use,
            ");\n    }\n}\n"
        )
    };
}

macro_rules! swift_test {
    ($name:literal, $use:literal) => {
        concat!(
            "import XCTest\n@testable import Calc\n\nfinal class ",
            $name,
            ": XCTestCase {\n    func testWorks() {\n        XCTAssertEqual(1, 1",
            $use,
            ")\n    }\n}\n"
        )
    };
}

macro_rules! php_test {
    ($name:literal, $use:literal, $body:literal) => {
        concat!(
            "<?php\nnamespace Acme\\Tests;\n\n",
            $use,
            "use PHPUnit\\Framework\\TestCase;\n\nfinal class ",
            $name,
            " extends TestCase\n{\n    public function testIt(): void\n    {\n        $this->assertTrue(",
            $body,
            ");\n    }\n}\n"
        )
    };
}

macro_rules! exunit_test {
    ($module:literal, $body:literal) => {
        concat!(
            "defmodule ",
            $module,
            " do\n  use ExUnit.Case\n\n  test \"works\" do\n    assert ",
            $body,
            "\n  end\nend\n"
        )
    };
}

const MAVEN: Fixture = Fixture {
    label: "maven",
    tool: "mvn",
    files: &[
        (
            "pom.xml",
            "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>com.acme</groupId>\n  <artifactId>billing</artifactId>\n  <version>1</version>\n</project>\n",
        ),
        ("src/main/java/com/acme/billing/Tax.java", JAVA_TAX),
        ("src/main/java/com/acme/billing/Fee.java", JAVA_FEE),
        (
            "src/test/java/com/acme/billing/TaxTest.java",
            java_test!("TaxTest", " + new Tax().vat(0)"),
        ),
        (
            "src/test/java/com/acme/billing/FeeTest.java",
            java_test!("FeeTest", " + new Fee().flat() - 1"),
        ),
        (
            "src/test/java/com/acme/billing/ATest.java",
            java_test!("ATest", ""),
        ),
        (
            "src/test/java/com/acme/billing/BTest.java",
            java_test!("BTest", ""),
        ),
    ],
    subset_pattern: r#"*"-Dtest="*"#,
    subset: "[INFO] Running com.acme.billing.TaxTest\n[INFO] Tests run: 1, Failures: 0, Errors: 0, Skipped: 0, Time elapsed: 0.01 s -- in com.acme.billing.TaxTest\n[INFO] \n[INFO] Results:\n[INFO] \n[INFO] Tests run: 1, Failures: 0, Errors: 0, Skipped: 0\n[INFO] BUILD SUCCESS",
    subset_extra: ":",
    zero: "[ERROR] Failed to execute goal org.apache.maven.plugins:maven-surefire-plugin:3.2.5:test (default-test) on project billing: No tests matching pattern \"com.acme.billing.TaxTest\" were executed! (Set -Dsurefire.failIfNoSpecifiedTests=false to ignore this error.) -> [Help 1]",
    zero_status: 1,
    fail: "[INFO] Running com.acme.billing.TaxTest\n[ERROR] Tests run: 1, Failures: 1, Errors: 0, Skipped: 0, Time elapsed: 0.02 s <<< FAILURE! -- in com.acme.billing.TaxTest\n[ERROR] com.acme.billing.TaxTest.works -- Time elapsed: 0.01 s <<< FAILURE!\n[ERROR] Tests run: 1, Failures: 1, Errors: 0, Skipped: 0\n[INFO] BUILD FAILURE",
    fail_status: 1,
    full: "[INFO] Results:\n[INFO] Tests run: 4, Failures: 0, Errors: 0, Skipped: 0\n[INFO] BUILD SUCCESS",
    code: ("src/main/java/com/acme/billing/Tax.java", JAVA_TAX_CHANGED),
    config: (
        "pom.xml",
        "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>com.acme</groupId>\n  <artifactId>billing</artifactId>\n  <version>2</version>\n</project>\n",
    ),
    subset_call: "mvn test -Dtest=com.acme.billing.TaxTest",
    full_call: "mvn test",
    config_code: "workspace-config",
};

const GRADLE: Fixture = Fixture {
    label: "gradle",
    tool: "gradle",
    files: &[
        ("settings.gradle.kts", "rootProject.name = \"billing\"\n"),
        (
            "build.gradle.kts",
            "plugins { kotlin(\"jvm\") version \"2.0.0\" }\n",
        ),
        (
            "src/main/kotlin/com/acme/billing/Tax.kt",
            "package com.acme.billing\n\nclass Tax {\n    fun vat(cents: Int): Int = cents / 5\n}\n",
        ),
        (
            "src/main/kotlin/com/acme/billing/Fees.kt",
            "package com.acme.billing\n\nfun flatFee(): Int = 1\n",
        ),
        (
            "src/test/kotlin/com/acme/billing/TaxTest.kt",
            kotlin_test!("TaxTest", " + Tax().vat(0)"),
        ),
        (
            "src/test/kotlin/com/acme/billing/FeeTest.kt",
            kotlin_test!("FeeTest", " + flatFee() - 1"),
        ),
        (
            "src/test/kotlin/com/acme/billing/ATest.kt",
            kotlin_test!("ATest", ""),
        ),
        (
            "src/test/kotlin/com/acme/billing/BTest.kt",
            kotlin_test!("BTest", ""),
        ),
    ],
    subset_pattern: r#"*"--tests"*"#,
    // Gradle prints no count when every test passes; the JUnit XML report has it.
    subset: "> Task :test\n\nBUILD SUCCESSFUL in 1s",
    subset_extra: r#"mkdir -p build/test-results/test
printf '%s\n' '<?xml version="1.0" encoding="UTF-8"?>' '<testsuite name="com.acme.billing.TaxTest" tests="1" skipped="0" failures="0" errors="0">' '  <testcase name="works()" classname="com.acme.billing.TaxTest" time="0.01"/>' '</testsuite>' > build/test-results/test/TEST-com.acme.billing.TaxTest.xml"#,
    zero: "> Task :test FAILED\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':test'.\n> No tests found for given includes: [com.acme.billing.TaxTest](--tests filter)",
    zero_status: 1,
    fail: "> Task :test FAILED\n\ncom.acme.billing.TaxTest > works() FAILED\n    org.opentest4j.AssertionFailedError at TaxTest.kt:9\n\n1 test completed, 1 failed\n\nFAILURE: Build failed with an exception.",
    fail_status: 1,
    full: "> Task :test\n\n4 tests completed, 0 failed\n\nBUILD SUCCESSFUL in 2s",
    code: (
        "src/main/kotlin/com/acme/billing/Tax.kt",
        "package com.acme.billing\n\nclass Tax {\n    fun vat(cents: Int): Int = cents / 5 + 0\n}\n",
    ),
    config: (
        "build.gradle.kts",
        "plugins { kotlin(\"jvm\") version \"2.0.10\" }\n",
    ),
    subset_call: "gradle test --tests com.acme.billing.TaxTest",
    full_call: "gradle test",
    config_code: "workspace-config",
};

const DOTNET: Fixture = Fixture {
    label: "dotnet test",
    tool: "dotnet",
    files: &[
        (
            "App.sln",
            "Microsoft Visual Studio Solution File, Format Version 12.00\nProject(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App\", \"src\\App\\App.csproj\", \"{11111111-1111-1111-1111-111111111111}\"\nEndProject\nProject(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App.Tests\", \"tests\\App.Tests\\App.Tests.csproj\", \"{22222222-2222-2222-2222-222222222222}\"\nEndProject\n",
        ),
        (
            "src/App/App.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>\n</Project>\n",
        ),
        (
            "src/App/Calculator.cs",
            "namespace Acme.App;\n\npublic class Calculator\n{\n    public int Add(int a, int b) => a + b;\n}\n",
        ),
        (
            "src/App/Fee.cs",
            "namespace Acme.App;\n\npublic class Fee\n{\n    public int Flat() => 1;\n}\n",
        ),
        (
            "tests/App.Tests/App.Tests.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <PackageReference Include=\"Microsoft.NET.Test.Sdk\" Version=\"17.8.0\" />\n    <PackageReference Include=\"xunit\" Version=\"2.6.0\" />\n  </ItemGroup>\n</Project>\n",
        ),
        (
            "tests/App.Tests/CalculatorTests.cs",
            csharp_test!("CalculatorTests", " + new Calculator().Add(0, 0)"),
        ),
        (
            "tests/App.Tests/FeeTests.cs",
            csharp_test!("FeeTests", " + new Fee().Flat() - 1"),
        ),
        ("tests/App.Tests/ATests.cs", csharp_test!("ATests", "")),
        ("tests/App.Tests/BTests.cs", csharp_test!("BTests", "")),
    ],
    subset_pattern: r#"*"--filter"*"#,
    subset: "Passed!  - Failed:     0, Passed:     1, Skipped:     0, Total:     1, Duration: 5 ms - App.Tests.dll (net8.0)",
    subset_extra: ":",
    zero: "No test matches the given testcase filter `FullyQualifiedName~Acme.App.Tests.CalculatorTests` in /repo/tests/App.Tests/bin/Debug/net8.0/App.Tests.dll",
    zero_status: 0,
    fail: "  Failed Acme.App.Tests.CalculatorTests.Works [3 ms]\n  Error Message:\n   Assert.Equal() Failure\nFailed!  - Failed:     1, Passed:     0, Skipped:     0, Total:     1, Duration: 5 ms - App.Tests.dll (net8.0)",
    fail_status: 1,
    full: "Passed!  - Failed:     0, Passed:     4, Skipped:     0, Total:     4, Duration: 9 ms - App.Tests.dll (net8.0)",
    code: (
        "src/App/Calculator.cs",
        "namespace Acme.App;\n\npublic class Calculator\n{\n    public int Add(int a, int b) => b + a;\n}\n",
    ),
    config: (
        "src/App/App.csproj",
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup><TargetFramework>net9.0</TargetFramework></PropertyGroup>\n</Project>\n",
    ),
    subset_call: "dotnet test --filter FullyQualifiedName~Acme.App.Tests.CalculatorTests",
    full_call: "dotnet test",
    config_code: "workspace-config",
};

const PHPUNIT: Fixture = Fixture {
    label: "phpunit",
    tool: "phpunit",
    files: &[
        (
            "composer.json",
            "{\"require-dev\": {\"phpunit/phpunit\": \"^10\"}}\n",
        ),
        (
            "phpunit.xml",
            "<?xml version=\"1.0\"?>\n<phpunit bootstrap=\"vendor/autoload.php\">\n  <testsuites>\n    <testsuite name=\"unit\">\n      <directory>tests</directory>\n    </testsuite>\n  </testsuites>\n</phpunit>\n",
        ),
        (
            "src/Money.php",
            "<?php\nnamespace Acme;\n\nclass Money\n{\n    public function add(int $a, int $b): int\n    {\n        return $a + $b;\n    }\n}\n",
        ),
        (
            "src/Fee.php",
            "<?php\nnamespace Acme;\n\nclass Fee\n{\n    public function flat(): int\n    {\n        return 1;\n    }\n}\n",
        ),
        (
            "tests/MoneyTest.php",
            php_test!(
                "MoneyTest",
                "use Acme\\Money;\n",
                "(new Money())->add(1, 2) === 3"
            ),
        ),
        (
            "tests/FeeTest.php",
            php_test!("FeeTest", "use Acme\\Fee;\n", "(new Fee())->flat() === 1"),
        ),
        ("tests/ATest.php", php_test!("ATest", "", "true")),
        ("tests/BTest.php", php_test!("BTest", "", "true")),
    ],
    subset_pattern: r#"*"Test.php"*"#,
    subset: "PHPUnit 10.5.0 by Sebastian Bergmann and contributors.\n\n.                                                                   1 / 1 (100%)\n\nTime: 00:00.010, Memory: 4.00 MB\n\nOK (1 test, 1 assertion)",
    subset_extra: ":",
    zero: "PHPUnit 10.5.0 by Sebastian Bergmann and contributors.\n\nNo tests executed!",
    zero_status: 0,
    fail: "PHPUnit 10.5.0 by Sebastian Bergmann and contributors.\n\nF\n\nThere was 1 failure:\n\n1) Acme\\Tests\\MoneyTest::testIt\nFailed asserting that false is true.\n\nFAILURES!\nTests: 1, Assertions: 1, Failures: 1.",
    fail_status: 1,
    full: "PHPUnit 10.5.0 by Sebastian Bergmann and contributors.\n\n....                                                                4 / 4 (100%)\n\nOK (4 tests, 4 assertions)",
    code: (
        "src/Money.php",
        "<?php\nnamespace Acme;\n\nclass Money\n{\n    public function add(int $a, int $b): int\n    {\n        return $b + $a;\n    }\n}\n",
    ),
    config: (
        "phpunit.xml",
        "<?xml version=\"1.0\"?>\n<phpunit bootstrap=\"vendor/autoload.php\" colors=\"true\">\n  <testsuites>\n    <testsuite name=\"unit\">\n      <directory>tests</directory>\n    </testsuite>\n  </testsuites>\n</phpunit>\n",
    ),
    subset_call: "phpunit tests/MoneyTest.php",
    full_call: "phpunit ",
    config_code: "test-config",
};

const MIX: Fixture = Fixture {
    label: "mix test",
    tool: "mix",
    files: &[
        (
            "mix.exs",
            "defmodule Calc.MixProject do\n  use Mix.Project\n  def project, do: [app: :calc, version: \"0.1.0\"]\nend\n",
        ),
        (
            "lib/calc.ex",
            "defmodule Calc do\n  def add(a, b), do: a + b\nend\n",
        ),
        (
            "lib/calc/fmt.ex",
            "defmodule Calc.Fmt do\n  def show(x), do: to_string(x)\nend\n",
        ),
        ("test/test_helper.exs", "ExUnit.start()\n"),
        (
            "test/calc_test.exs",
            exunit_test!("CalcTest", "Calc.add(1, 2) == 3"),
        ),
        (
            "test/calc/fmt_test.exs",
            exunit_test!("Calc.FmtTest", "Calc.Fmt.show(1) == \"1\""),
        ),
        ("test/a_test.exs", exunit_test!("ATest", "true")),
        ("test/b_test.exs", exunit_test!("BTest", "true")),
    ],
    subset_pattern: r#"*"_test.exs"*"#,
    subset: "Finished in 0.02 seconds (0.00s async, 0.02s sync)\n1 test, 0 failures",
    subset_extra: ":",
    zero: "There are no tests to run",
    zero_status: 0,
    fail: "  1) test works (CalcTest)\n     test/calc_test.exs:4\n     Assertion with == failed\n\nFinished in 0.02 seconds (0.00s async, 0.02s sync)\n1 test, 1 failure",
    fail_status: 2,
    full: "Finished in 0.05 seconds (0.00s async, 0.05s sync)\n4 tests, 0 failures",
    code: (
        "lib/calc.ex",
        "defmodule Calc do\n  def add(a, b), do: b + a\nend\n",
    ),
    config: (
        "mix.exs",
        "defmodule Calc.MixProject do\n  use Mix.Project\n  def project, do: [app: :calc, version: \"0.2.0\"]\nend\n",
    ),
    subset_call: "mix test test/calc_test.exs",
    full_call: "mix test",
    config_code: "workspace-config",
};

const SWIFT: Fixture = Fixture {
    label: "swift test",
    tool: "swift",
    files: &[
        (
            "Package.swift",
            "// swift-tools-version:5.9\nimport PackageDescription\n\nlet package = Package(\n    name: \"Calc\",\n    targets: [\n        .target(name: \"Calc\"),\n        .testTarget(name: \"CalcTests\", dependencies: [\"Calc\"]),\n    ]\n)\n",
        ),
        (
            "Sources/Calc/Calc.swift",
            "public struct Calc {\n    public init() {}\n    public func add(_ a: Int, _ b: Int) -> Int { a + b }\n}\n",
        ),
        (
            "Sources/Calc/Fee.swift",
            "public struct Fee {\n    public init() {}\n    public func flat() -> Int { 1 }\n}\n",
        ),
        (
            "Tests/CalcTests/CalcTests.swift",
            swift_test!("CalcTests", " + Calc().add(0, 0)"),
        ),
        (
            "Tests/CalcTests/FeeTests.swift",
            swift_test!("FeeTests", " + Fee().flat() - 1"),
        ),
        ("Tests/CalcTests/ATests.swift", swift_test!("ATests", "")),
        ("Tests/CalcTests/BTests.swift", swift_test!("BTests", "")),
    ],
    subset_pattern: r#"*"--filter"*"#,
    subset: "Test Suite 'Selected tests' started at 2026-01-01 10:00:00.000\nTest Suite 'CalcTests' started at 2026-01-01 10:00:00.000\nTest Case 'CalcTests.testWorks' started at 2026-01-01 10:00:00.000\nTest Case 'CalcTests.testWorks' passed (0.001 seconds)\nTest Suite 'CalcTests' passed at 2026-01-01 10:00:00.001\n\t Executed 1 test, with 0 failures (0 unexpected) in 0.001 (0.001) seconds\nTest Suite 'Selected tests' passed at 2026-01-01 10:00:00.001\n\t Executed 1 test, with 0 failures (0 unexpected) in 0.001 (0.001) seconds",
    subset_extra: ":",
    zero: "Test Suite 'Selected tests' started at 2026-01-01 10:00:00.000\nTest Suite 'Selected tests' passed at 2026-01-01 10:00:00.000\n\t Executed 0 tests, with 0 failures (0 unexpected) in 0.000 (0.000) seconds\nwarning: No matching test cases were run",
    zero_status: 0,
    fail: "Test Case 'CalcTests.testWorks' started at 2026-01-01 10:00:00.000\n/repo/Tests/CalcTests/CalcTests.swift:6: error: CalcTests.testWorks : XCTAssertEqual failed: (\"1\") is not equal to (\"2\")\nTest Case 'CalcTests.testWorks' failed (0.002 seconds)\n\t Executed 1 test, with 1 failure (0 unexpected) in 0.002 (0.002) seconds",
    fail_status: 1,
    full: "Test Suite 'All tests' started at 2026-01-01 10:00:00.000\n\t Executed 4 tests, with 0 failures (0 unexpected) in 0.004 (0.004) seconds",
    code: (
        "Sources/Calc/Calc.swift",
        "public struct Calc {\n    public init() {}\n    public func add(_ a: Int, _ b: Int) -> Int { b + a }\n}\n",
    ),
    config: (
        "Package.swift",
        "// swift-tools-version:5.10\nimport PackageDescription\n\nlet package = Package(\n    name: \"Calc\",\n    targets: [\n        .target(name: \"Calc\"),\n        .testTarget(name: \"CalcTests\", dependencies: [\"Calc\"]),\n    ]\n)\n",
    ),
    subset_call: r"swift test --filter CalcTests\.CalcTests/",
    full_call: "swift test",
    config_code: "workspace-config",
};

const FIXTURES: &[&Fixture] = &[&DOTNET, &MAVEN, &GRADLE, &PHPUNIT, &MIX, &SWIFT];

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn stub(fixture: &Fixture, tool: &str) -> String {
    if tool != fixture.tool && !(fixture.tool == "phpunit" && tool == "php") {
        return UNEXPECTED.replace("TOOL", tool);
    }
    STUB.replace("TOOL", tool)
        .replace("SUBSET_PATTERN", fixture.subset_pattern)
        .replace("SUBSET_EXTRA", fixture.subset_extra)
        .replace("SUBSET_OUTPUT", fixture.subset)
        .replace("ZERO_OUTPUT", fixture.zero)
        .replace("ZERO_STATUS", &fixture.zero_status.to_string())
        .replace("FAIL_OUTPUT", fixture.fail)
        .replace("FAIL_STATUS", &fixture.fail_status.to_string())
        .replace("FULL_OUTPUT", fixture.full)
}

/// A committed repository holding the fixture, with its stubs in `tools/`.
fn repo(fixture: &Fixture) -> TempDir {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    write(root, ".gitignore", "tools/\ncalls.log\nbuild/\n");
    for (rel, body) in fixture.files {
        write(root, rel, body);
    }
    fs::create_dir_all(root.join("tools")).unwrap();
    for tool in TOOLS {
        executable(&root.join("tools").join(tool), &stub(fixture, tool));
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "fixture"]);
    repo
}

/// `justless test --affected`, with `-- command` when one is given, on a
/// `PATH` of the stubs and the system directories only.
fn affected(root: &Path, mode: &str, full_status: i32, command: &[&str]) -> Output {
    let mut run = Command::new(BIN);
    run.args(["test", "--affected"]);
    if !command.is_empty() {
        run.arg("--").args(command);
    }
    run.current_dir(root)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.join("tools").display()),
        )
        .env("CALLS", root.join("calls.log"))
        .env("STUB_MODE", mode)
        .env("FULL_STATUS", full_status.to_string())
        .output()
        .unwrap()
}

fn calls(root: &Path) -> String {
    fs::read_to_string(root.join("calls.log")).unwrap_or_default()
}

#[test]
fn a_code_change_runs_the_reached_tests_as_a_labeled_subset() {
    for fixture in FIXTURES {
        let repo = repo(fixture);
        let root = repo.path();
        write(root, fixture.code.0, fixture.code.1);
        let output = affected(root, "pass", 0, &[]);
        let out = text(&output.stdout);
        let err = text(&output.stderr);
        assert!(output.status.success(), "{}: {out}\n{err}", fixture.label);
        assert_eq!(
            calls(root),
            format!("{}\n", fixture.subset_call),
            "{}: {out}\n{err}",
            fixture.label
        );
        has(
            &out,
            &format!("{} · subset · 1 of 4 indexed", fixture.label),
        );
        has(
            &err,
            &format!("Subset passed ({}): ran 1 test reachable", fixture.label),
        );
        has(&err, "the full suite was not run");
        lacks(&err, "runner-mismatch");
    }
}

#[test]
fn a_subset_that_ran_no_test_widens_to_the_full_suite_and_keeps_its_status() {
    for fixture in FIXTURES {
        let repo = repo(fixture);
        let root = repo.path();
        write(root, fixture.code.0, fixture.code.1);
        // The full suite fails with 3: that status, not the subset's, is the result.
        let output = affected(root, "zero", 3, &[]);
        let err = text(&output.stderr);
        assert_eq!(output.status.code(), Some(3), "{}: {err}", fixture.label);
        assert_eq!(
            calls(root),
            format!("{}\n{}\n", fixture.subset_call, fixture.full_call),
            "{}: {err}",
            fixture.label
        );
        has(
            &err,
            &format!(
                "runner-mismatch: {} reported that no test matched the selection; running the full suite",
                fixture.label
            ),
        );
        has(
            &err,
            &format!(
                "Full suite (fallback from --affected: runner-mismatch) ({}): exit 3",
                fixture.label
            ),
        );
        lacks(&err, "Subset passed");
    }
}

#[test]
fn a_failing_subset_keeps_the_runner_exit_status_and_its_label() {
    for fixture in FIXTURES {
        let repo = repo(fixture);
        let root = repo.path();
        write(root, fixture.code.0, fixture.code.1);
        let output = affected(root, "fail", 0, &[]);
        let err = text(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(fixture.fail_status),
            "{}: {err}",
            fixture.label
        );
        assert_eq!(
            calls(root),
            format!("{}\n", fixture.subset_call),
            "{}: {err}",
            fixture.label
        );
        has(
            &err,
            &format!(
                "Subset failed ({}): 1 of 1 test that ran failed, exit {}",
                fixture.label, fixture.fail_status
            ),
        );
        has(&err, "the full suite was not run");
    }
}

#[test]
fn a_build_or_runner_configuration_change_runs_the_full_suite_with_its_reason() {
    for fixture in FIXTURES {
        let repo = repo(fixture);
        let root = repo.path();
        write(root, fixture.config.0, fixture.config.1);
        let output = affected(root, "pass", 0, &[]);
        let out = text(&output.stdout);
        let err = text(&output.stderr);
        assert!(output.status.success(), "{}: {out}\n{err}", fixture.label);
        assert_eq!(
            calls(root),
            format!("{}\n", fixture.full_call),
            "{}: {out}\n{err}",
            fixture.label
        );
        has(
            &out,
            &format!(
                "{} · full suite · {} changed",
                fixture.label, fixture.config.0
            ),
        );
        has(
            &err,
            &format!(
                "Full suite (fallback from --affected: {}) ({})",
                fixture.config_code, fixture.label
            ),
        );
    }
}

#[test]
fn lock_settings_and_shared_test_code_changes_run_the_full_suite_with_their_reason() {
    let cs_helper = "namespace Acme.App.Tests;\n\npublic static class TestData\n{\n    public static int One => 1;\n}\n";
    let java_helper = "package com.acme.billing;\n\npublic final class TestSupport {\n    static int one() {\n        return 1;\n    }\n}\n";
    let java_base = "package com.acme.billing;\n\nimport org.junit.jupiter.api.Test;\n\npublic abstract class AbstractBillingTest {\n    @Test\n    void base() {\n    }\n}\n";
    let php_helper = "<?php\nnamespace Acme\\Tests\\Support;\n\nfinal class Factory\n{\n    public static function one(): int\n    {\n        return 1;\n    }\n}\n";
    let ex_helper = "defmodule Calc.Fixtures do\n  def one, do: 1\nend\n";
    let swift_helper = "@testable import Calc\n\nfunc makeCalc() -> Calc {\n    Calc()\n}\n";
    let swift_loose = "import Testing\n@testable import Calc\n\n@Test func adds() {\n    #expect(Calc().add(1, 2) == 3)\n}\n";
    let changed = |text: &str, from: &str, to: &str| {
        assert!(text.contains(from), "{from}");
        text.replacen(from, to, 1)
    };
    let solution = DOTNET
        .files
        .iter()
        .find(|(rel, _)| *rel == "App.sln")
        .unwrap()
        .1;
    /// The fixture, a file committed first, the change, and the reason it gives.
    type Case<'a> = (
        &'a Fixture,
        Option<(&'a str, &'a str)>,
        (&'a str, String),
        &'a str,
    );
    let cases: Vec<Case> = vec![
        (
            &DOTNET,
            None,
            ("Directory.Build.props", "<Project />\n".into()),
            "workspace-config: Directory.Build.props changed",
        ),
        (
            &DOTNET,
            None,
            ("Directory.Packages.props", "<Project />\n".into()),
            "workspace-config: Directory.Packages.props changed",
        ),
        (
            &DOTNET,
            None,
            ("App.sln", format!("{solution}Global\nEndGlobal\n")),
            "workspace-config: App.sln changed",
        ),
        (
            &DOTNET,
            None,
            ("tests/App.Tests/xunit.runner.json", "{}\n".into()),
            "test-config: tests/App.Tests/xunit.runner.json changed",
        ),
        (
            &DOTNET,
            Some(("tests/App.Tests/TestData.cs", cs_helper)),
            (
                "tests/App.Tests/TestData.cs",
                changed(cs_helper, "=> 1", "=> 2 - 1"),
            ),
            "test-config: tests/App.Tests/TestData.cs changed: shared test code",
        ),
        (
            &MAVEN,
            None,
            (".mvn/maven.config", "-B\n".into()),
            "workspace-config: .mvn/maven.config changed",
        ),
        (
            &MAVEN,
            Some((
                "src/test/java/com/acme/billing/TestSupport.java",
                java_helper,
            )),
            (
                "src/test/java/com/acme/billing/TestSupport.java",
                changed(java_helper, "return 1", "return 2 - 1"),
            ),
            "test-config: src/test/java/com/acme/billing/TestSupport.java changed: test code named like a test class that holds no test",
        ),
        (
            &MAVEN,
            Some((
                "src/test/java/com/acme/billing/AbstractBillingTest.java",
                java_base,
            )),
            (
                "src/test/java/com/acme/billing/AbstractBillingTest.java",
                changed(
                    java_base,
                    "void base() {\n",
                    "void base() {\n        int seed = 1;\n",
                ),
            ),
            "test-config: src/test/java/com/acme/billing/AbstractBillingTest.java changed: base test class AbstractBillingTest",
        ),
        (
            &GRADLE,
            None,
            (
                "settings.gradle.kts",
                "rootProject.name = \"ledger\"\n".into(),
            ),
            "workspace-config: settings.gradle.kts changed",
        ),
        (
            &GRADLE,
            None,
            ("gradle/libs.versions.toml", "[versions]\n".into()),
            "workspace-config: gradle/libs.versions.toml changed",
        ),
        (
            &PHPUNIT,
            None,
            (
                "composer.json",
                "{\"require-dev\": {\"phpunit/phpunit\": \"^11\"}}\n".into(),
            ),
            "workspace-config: composer.json changed",
        ),
        (
            &PHPUNIT,
            None,
            ("composer.lock", "{}\n".into()),
            "lockfile: composer.lock changed",
        ),
        (
            &PHPUNIT,
            None,
            ("phpunit.xml.dist", "<phpunit />\n".into()),
            "test-config: phpunit.xml.dist changed",
        ),
        (
            &PHPUNIT,
            Some(("tests/Support/Factory.php", php_helper)),
            (
                "tests/Support/Factory.php",
                changed(php_helper, "return 1", "return 2 - 1"),
            ),
            "test-config: tests/Support/Factory.php changed: shared test code",
        ),
        (
            &MIX,
            None,
            ("mix.lock", "%{}\n".into()),
            "lockfile: mix.lock changed",
        ),
        (
            &MIX,
            None,
            ("config/test.exs", "import Config\n".into()),
            "workspace-config: config/test.exs changed",
        ),
        (
            &MIX,
            None,
            (
                "test/test_helper.exs",
                "ExUnit.start(capture_log: true)\n".into(),
            ),
            "test-config: test/test_helper.exs changed",
        ),
        (
            &MIX,
            Some(("test/support/fixtures.ex", ex_helper)),
            (
                "test/support/fixtures.ex",
                changed(ex_helper, "do: 1", "do: 2 - 1"),
            ),
            "test-config: test/support/fixtures.ex changed: shared test code",
        ),
        (
            &SWIFT,
            None,
            ("Package.resolved", "{}\n".into()),
            "lockfile: Package.resolved changed",
        ),
        (
            &SWIFT,
            Some(("Tests/CalcTests/Helpers.swift", swift_helper)),
            (
                "Tests/CalcTests/Helpers.swift",
                changed(swift_helper, "Calc()", "Calc.init()"),
            ),
            "test-config: Tests/CalcTests/Helpers.swift changed: shared test code",
        ),
        // A Swift `@Test` function outside any type, changed or reached, is
        // one a filter by class would leave out.
        (
            &SWIFT,
            Some(("Tests/CalcTests/LooseTests.swift", swift_loose)),
            (
                "Tests/CalcTests/LooseTests.swift",
                changed(swift_loose, "1, 2) == 3", "2, 1) == 3"),
            ),
            "ambiguous-filter: Tests/CalcTests/LooseTests.swift has the test adds outside any type",
        ),
        (
            &SWIFT,
            Some(("Tests/CalcTests/LooseTests.swift", swift_loose)),
            (SWIFT.code.0, SWIFT.code.1.to_owned()),
            "ambiguous-filter: Tests/CalcTests/LooseTests.swift has the test adds outside any type",
        ),
    ];
    for (fixture, committed, (file, body), reason) in cases {
        let repo = repo(fixture);
        let root = repo.path();
        if let Some((rel, source)) = committed {
            write(root, rel, source);
            git(root, &["add", "-A"]);
            git(root, &["commit", "-qm", "support"]);
        }
        write(root, file, &body);
        let output = affected(root, "pass", 0, &[]);
        let out = text(&output.stdout);
        let err = text(&output.stderr);
        assert!(output.status.success(), "{file}: {out}\n{err}");
        assert_eq!(
            calls(root),
            format!("{}\n", fixture.full_call),
            "{file}: {out}\n{err}"
        );
        let (code, message) = reason.split_once(": ").unwrap();
        has(&out, &format!("{} · full suite · {message}", fixture.label));
        has(
            &err,
            &format!(
                "Full suite (fallback from --affected: {code}) ({})",
                fixture.label
            ),
        );
    }
}

#[test]
fn explicit_commands_keep_their_options_and_commands_that_select_run_as_written() {
    // (fixture, command with options that select nothing, the subset step it
    // runs, a command that already selects tests)
    let cases: [(&Fixture, &[&str], &str, &[&str]); 6] = [
        (
            &DOTNET,
            &["dotnet", "test", "--no-build", "-c", "Release"],
            "dotnet test --no-build -c Release --filter FullyQualifiedName~Acme.App.Tests.CalculatorTests",
            &["dotnet", "test", "--filter", "Category=Unit"],
        ),
        (
            &MAVEN,
            &["mvn", "-B", "-q", "clean", "test"],
            "mvn -B -q clean test -Dtest=com.acme.billing.TaxTest",
            &["mvn", "-Dtest=FeeTest", "test"],
        ),
        (
            &GRADLE,
            &["gradle", "test", "--info", "--offline"],
            "gradle test --tests com.acme.billing.TaxTest --info --offline",
            &["gradle", "test", "--tests", "com.acme.billing.FeeTest"],
        ),
        (
            &PHPUNIT,
            &["phpunit", "--colors=always", "--no-coverage"],
            "phpunit --colors=always --no-coverage tests/MoneyTest.php",
            &["phpunit", "tests/FeeTest.php"],
        ),
        (
            &MIX,
            &["mix", "test", "--trace", "--seed", "0"],
            "mix test --trace --seed 0 test/calc_test.exs",
            &["mix", "test", "test/a_test.exs"],
        ),
        (
            &SWIFT,
            &["swift", "test", "-c", "release", "--parallel"],
            r"swift test -c release --parallel --filter CalcTests\.CalcTests/",
            &["swift", "test", "--filter", "FeeTests"],
        ),
    ];
    for (fixture, plain, subset_call, selecting) in cases {
        let repo = repo(fixture);
        let root = repo.path();
        write(root, fixture.code.0, fixture.code.1);
        let output = affected(root, "pass", 0, plain);
        let out = text(&output.stdout);
        let err = text(&output.stderr);
        assert!(output.status.success(), "{}: {out}\n{err}", fixture.label);
        assert_eq!(calls(root), format!("{subset_call}\n"), "{out}\n{err}");
        has(&err, &format!("Subset passed ({})", fixture.label));

        fs::remove_file(root.join("calls.log")).unwrap();
        let output = affected(root, "pass", 0, selecting);
        let out = text(&output.stdout);
        let err = text(&output.stderr);
        assert!(output.status.success(), "{}: {out}\n{err}", fixture.label);
        assert_eq!(
            calls(root),
            format!("{}\n", selecting.join(" ")),
            "{out}\n{err}"
        );
        has(
            &out,
            &format!(
                "{} · command as given · the command already selects tests",
                fixture.label
            ),
        );
        has(&err, &format!("Command as given ({})", fixture.label));
        lacks(&err, "Subset");
    }
}

#[test]
fn commands_that_run_no_tests_or_other_goals_are_not_narrowed() {
    let cases: [(&Fixture, &[&str]); 5] = [
        (&MAVEN, &["mvn", "verify"]),
        (&GRADLE, &["gradle", "build"]),
        (&DOTNET, &["dotnet", "test", "--list-tests"]),
        (&MIX, &["mix", "test", "--listen-on-stdin"]),
        (&SWIFT, &["swift", "test", "--list-tests"]),
    ];
    for (fixture, command) in cases {
        let repo = repo(fixture);
        let root = repo.path();
        write(root, fixture.code.0, fixture.code.1);
        let output = affected(root, "pass", 0, command);
        let out = text(&output.stdout);
        let err = text(&output.stderr);
        assert_eq!(
            calls(root),
            format!("{}\n", command.join(" ")),
            "{out}\n{err}"
        );
        has(&out, "cannot be narrowed");
        has(
            &err,
            "Full suite (fallback from --affected: unknown-runner)",
        );
    }
}

#[test]
fn repository_wrappers_run_the_suite_when_they_are_executable() {
    // (fixture, wrapper, the subset step it runs, the wrapper as a command)
    let cases: [(&Fixture, &str, &str, &[&str]); 3] = [
        (
            &MAVEN,
            "mvnw",
            "./mvnw test -Dtest=com.acme.billing.TaxTest",
            &["./mvnw", "test"],
        ),
        (
            &GRADLE,
            "gradlew",
            "./gradlew test --tests com.acme.billing.TaxTest",
            &["./gradlew", "test"],
        ),
        (
            &PHPUNIT,
            "vendor/bin/phpunit",
            "./vendor/bin/phpunit tests/MoneyTest.php",
            &["./vendor/bin/phpunit"],
        ),
    ];
    for (fixture, wrapper, subset_call, command) in cases {
        let tool = fixture.tool;
        let body = stub(fixture, tool).replace(
            &format!("echo \"{tool} $*\""),
            &format!("echo \"./{wrapper} $*\""),
        );
        // A wrapper that is not executable is not the runner.
        for (mode, expected) in [(0o755, subset_call), (0o644, fixture.subset_call)] {
            let repo = repo(fixture);
            let root = repo.path();
            write(root, wrapper, &body);
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.join(wrapper), fs::Permissions::from_mode(mode)).unwrap();
            git(root, &["add", "-A"]);
            git(root, &["commit", "-qm", "wrapper"]);
            write(root, fixture.code.0, fixture.code.1);
            let output = affected(root, "pass", 0, &[]);
            let err = text(&output.stderr);
            assert!(output.status.success(), "{}: {err}", fixture.label);
            assert_eq!(calls(root), format!("{expected}\n"), "{mode:o}: {err}");
            if mode == 0o755 {
                // The wrapper given as the command narrows the same way.
                fs::remove_file(root.join("calls.log")).unwrap();
                let output = affected(root, "pass", 0, command);
                let err = text(&output.stderr);
                assert!(output.status.success(), "{}: {err}", command.join(" "));
                assert_eq!(calls(root), format!("{expected}\n"), "{err}");
                has(&err, &format!("Subset passed ({})", fixture.label));
            }
        }
    }
}
