//! Project detection (IDE-04): the marker-logic acceptance tests that run
//! without the sandbox. Fixtures are written into a temporary folder.

use lu_core::project::{detect, glob, summary, Confidence, Overrides, Profile};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

fn base(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lu-project-{name}-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    fs::create_dir_all(&d).unwrap();
    d
}

fn files(root: &Path, list: &[(&str, &str)]) {
    for (p, t) in list {
        let f = root.join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, t).unwrap();
    }
}

fn found(_: &str) -> Option<bool> {
    Some(true)
}

fn one(p: &Profile) -> &lu_core::project::Component {
    assert_eq!(p.components.len(), 1, "{:#?}", p.components);
    &p.components[0]
}

#[test]
fn globs_match_like_file_patterns() {
    assert!(glob("requirements*.txt", "requirements-dev.txt"));
    assert!(glob("*.csproj", "App.csproj"));
    assert!(glob("test_*.py", "test_cart.py"));
    assert!(glob("*.test.*", "cart.test.ts"));
    assert!(!glob("test_*.py", "cart.py"));
    assert!(glob("Cargo.toml", "Cargo.toml") && !glob("Cargo.toml", "Cargo.lock"));
}

#[test]
fn rust_python_java_node_and_c_are_each_detected_with_their_commands() {
    let d = base("rust");
    files(&d, &[("Cargo.toml", "[package]\nname = \"shop\"\nrust-version = \"1.85\"\n"), ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.86.0\"\n"), ("src/lib.rs", "#[test]\nfn a() {}\n#[test]\nfn b() {}\n")]);
    let c = one(&detect(&d, &found)).clone();
    assert_eq!((c.language, c.tool.as_str(), c.build.as_str(), c.test.as_str()), ("Rust", "Cargo", "cargo build", "cargo test"));
    assert_eq!(c.pin.as_deref(), Some("1.86.0"), "rust-toolchain.toml wins");
    assert_eq!((c.tests_in_source, c.confidence), (Some(2), Confidence::High));

    let d = base("python");
    files(&d, &[("pyproject.toml", "[project]\nname = \"x\"\nrequires-python = \">=3.12\"\n[tool.pytest.ini_options]\n"), ("uv.lock", ""), ("tests/test_cart.py", "def test_one():\n    pass\ndef test_two():\n    pass\n"), ("main.py", "print(1)\n")]);
    let c = one(&detect(&d, &found)).clone();
    assert_eq!((c.tool.as_str(), c.prepare.as_str(), c.test.as_str(), c.run.as_str()), ("uv", "uv sync", "uv run pytest", "python main.py"));
    assert_eq!(c.pin.as_deref(), Some(">=3.12"));
    assert!(c.flags.contains(&"env not prepared".to_owned()));
    assert_eq!((c.tests_in_source, c.confidence), (Some(2), Confidence::High));

    // No pytest anywhere: unittest.
    let d = base("unittest");
    files(&d, &[("requirements.txt", "requests\n"), ("test_x.py", "import unittest\nclass T(unittest.TestCase):\n    def test_a(self): pass\n")]);
    let c = one(&detect(&d, &found)).clone();
    assert_eq!(c.test, "uv run python -m unittest discover");

    let d = base("gradle");
    files(&d, &[("build.gradle", ""), ("settings.gradle", ""), ("gradlew", ""), ("src/test/java/AppTest.java", "class AppTest { @Test void a() {} }")]);
    let c = one(&detect(&d, &found)).clone();
    assert_eq!((c.tool.as_str(), c.test.as_str()), ("Gradle wrapper", "./gradlew test"), "the wrapper is preferred");

    let d = base("maven");
    files(&d, &[("pom.xml", "<project><properties><maven.compiler.release>21</maven.compiler.release></properties></project>")]);
    let c = one(&detect(&d, &found)).clone();
    assert_eq!((c.tool.as_str(), c.pin.as_deref()), ("Maven", Some("21")));

    let d = base("node");
    files(&d, &[("package.json", r#"{"name":"x","engines":{"node":">=20"},"scripts":{"test":"vitest run"}}"#), ("pnpm-lock.yaml", ""), ("tsconfig.json", "{}"), ("src/cart.test.ts", "test('adds', () => {})\nit('sums', () => {})\n")]);
    let c = one(&detect(&d, &found)).clone();
    assert_eq!((c.language, c.tool.as_str(), c.test.as_str(), c.build.as_str()), ("JavaScript and TypeScript", "pnpm", "pnpm test", ""), "only scripts the project defines");
    assert_eq!(c.pin.as_deref(), Some(">=20"));
    assert_eq!(c.tests_in_source, Some(2));

    let d = base("cmake");
    files(&d, &[("CMakeLists.txt", "project(x)\n"), ("tests/t.cpp", "TEST(Cart, Adds) {}\n")]);
    let c = one(&detect(&d, &found)).clone();
    assert_eq!((c.tool.as_str(), c.test.as_str()), ("CMake", "ctest --test-dir build --output-on-failure"));
}

#[test]
fn cmake_and_make_together_are_ambiguous() {
    let d = base("ambiguous");
    files(&d, &[("CMakeLists.txt", ""), ("Makefile", "all:\n"), ("main.c", "int main(){}")]);
    let c = one(&detect(&d, &found)).clone();
    assert!(c.flags.contains(&"ambiguous".to_owned()));
    assert_eq!(c.tool, "CMake", "the preferred one first");
    assert_eq!(c.alternatives, ["Make"]);
    assert_eq!(c.confidence, Confidence::Low);
    assert!(summary(&detect(&d, &found)).contains("ambiguous; you decide"));
}

#[test]
fn a_marker_with_no_tests_is_medium() {
    let d = base("notests");
    files(&d, &[("Cargo.toml", "[package]\nname=\"x\"\n"), ("src/main.rs", "fn main() {}\n")]);
    let c = one(&detect(&d, &found)).clone();
    assert_eq!(c.confidence, Confidence::Medium);
    assert!(c.flags.contains(&"no tests found".to_owned()));
}

#[test]
fn a_python_and_rust_project_has_two_components_and_workspace_members_merge() {
    let d = base("mixed");
    files(&d, &[
        ("Cargo.toml", "[workspace]\nmembers = [\"core\"]\n"),
        ("core/Cargo.toml", "[package]\nname=\"core\"\n"),
        ("core/src/lib.rs", "#[test]\nfn t() {}\n"),
        ("scripts/requirements.txt", "pytest\n"),
        ("scripts/test_tool.py", "def test_a(): pass\n"),
    ]);
    let p = detect(&d, &found);
    assert_eq!(p.components.len(), 2, "{:#?}", p.components);
    let rust = p.components.iter().find(|c| c.language == "Rust").unwrap();
    assert_eq!((rust.folder.as_str(), rust.tool.as_str(), rust.test.as_str()), ("", "Cargo workspace", "cargo test --workspace"));
    let py = p.components.iter().find(|c| c.language == "Python").unwrap();
    assert_eq!(py.folder, "scripts");
    assert!(p.ignore.contains(&"target".to_owned()) && p.ignore.contains(&".venv".to_owned()));
}

#[test]
fn go_and_csharp_are_recognized_but_unsupported() {
    let d = base("go");
    files(&d, &[("go.mod", "module x\n"), ("main.go", "package main\n")]);
    let c = one(&detect(&d, &found)).clone();
    assert_eq!(c.language, "Go");
    assert!(c.flags.contains(&"unsupported language".to_owned()));
    assert!(summary(&detect(&d, &found)).contains("no recipe for it yet"));
    let d = base("cs");
    files(&d, &[("App.csproj", "<Project/>")]);
    assert_eq!(one(&detect(&d, &found)).language, "C#");
}

#[test]
fn empty_loose_and_unrecognized_folders_say_so() {
    let d = base("empty");
    let p = detect(&d, &found);
    assert!(p.components.is_empty() && p.notes[0].starts_with("empty project"));

    // Created later: the next detection sees it (Lu detects each turn).
    files(&d, &[("Cargo.toml", "[package]\nname=\"x\"\n")]);
    assert_eq!(one(&detect(&d, &found)).language, "Rust");

    let d = base("loose");
    files(&d, &[("sample_program.py", "print(1)\n"), ("notes.txt", "x")]);
    let c = one(&detect(&d, &found)).clone();
    assert_eq!((c.language, c.confidence), ("Python", Confidence::Low));

    let d = base("unknown");
    files(&d, &[("notes.txt", "x"), ("photo.png", "x")]);
    let p = detect(&d, &found);
    assert!(p.components.is_empty() && p.notes[0].starts_with("unrecognized project"));
}

#[test]
fn generated_folders_are_never_scanned() {
    let d = base("skip");
    files(&d, &[("Cargo.toml", "[package]\nname=\"x\"\n"), ("target/debug/build/x/Cargo.toml", ""), ("node_modules/y/package.json", "{}"), (".venv/lib/pyproject.toml", "")]);
    let p = detect(&d, &found);
    assert_eq!(p.components.len(), 1, "{:#?}", p.components);
}

#[test]
fn a_missing_toolchain_is_flagged() {
    let d = base("missing");
    files(&d, &[("Cargo.toml", "[package]\nname=\"x\"\n")]);
    let c = one(&detect(&d, &|_| Some(false))).clone();
    assert!(c.flags.contains(&"toolchain missing".to_owned()));
    assert!(summary(&detect(&d, &|_| Some(false))).contains("cargo is NOT installed"));
}

#[test]
fn the_users_command_wins_and_is_kept() {
    let d = base("override");
    files(&d, &[("Cargo.toml", "[package]\nname=\"x\"\n")]);
    let o = Overrides::open(&d.join("projects.sqlite")).unwrap();
    o.set(&d, "", "Rust", "test", Some("cargo nextest run")).unwrap();
    let o = Overrides::open(&d.join("projects.sqlite")).unwrap(); // reopened: stored
    let mut p = detect(&d, &found);
    o.apply(&mut p).unwrap();
    assert_eq!(p.components[0].test, "cargo nextest run");
    assert!(summary(&p).contains("`cargo nextest run` (set by the user)"));
    o.set(&d, "", "Rust", "test", None).unwrap();
    let mut p = detect(&d, &found);
    o.apply(&mut p).unwrap();
    assert_eq!(p.components[0].test, "cargo test");
    assert!(o.set(&d, "", "Rust", "delete_everything", Some("x")).is_err());
}

#[test]
fn the_model_gets_a_short_plain_profile() {
    let d = base("summary");
    files(&d, &[("Cargo.toml", "[package]\nname=\"x\"\n"), ("src/lib.rs", "#[test]\nfn a() {}\n")]);
    let s = summary(&detect(&d, &found));
    assert!(s.starts_with("[Lu project profile for"), "{s}");
    assert!(s.contains("- Rust at the project root, Cargo. Build with `cargo build`. Test with `cargo test`. Run with `cargo run`. About 1 test found in the source (not run). cargo is installed on this PC. Confidence HIGH."), "{s}");
    assert!(s.lines().count() <= 3);
}
