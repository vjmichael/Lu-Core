//! Project detection (Lu IDE phase 2, IDE-04 with the owner's answers of
//! 2026-11-30): what a folder is, how to prepare, build, test and run it,
//! and a short plain profile for the model.
//!
//! Detection reads marker files and project configuration only. It never
//! runs the project: tests are counted in the source (a lower bound, marked
//! as such), not collected by running them. Collect-only checks and
//! toolchain installs belong to the WSL2 sandbox (IDE-03), not built yet.
//!
//! Languages are data: each is a [`Recipe`] in [`RECIPES`]. Adding one means
//! adding an entry there, not new detection code.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};

// ---------------------------------------------------------------- recipes

/// A condition on a component's folder.
#[derive(Debug, Clone, Copy)]
pub enum Cond {
    /// A file (or folder) with this name exists; `*` matches any run of
    /// characters, e.g. `requirements*.txt`.
    Has(&'static str),
    /// That file contains this text.
    Contains(&'static str, &'static str),
    /// Always true (the fallback variant).
    Always,
}

/// Where a version pin is read.
#[derive(Debug, Clone, Copy)]
pub enum Pin {
    /// The file's first non-empty line.
    WholeFile(&'static str),
    /// `key = "value"` or `key: "value"` in the file.
    Key(&'static str, &'static str),
    /// `<tag>value</tag>` in the file.
    Tag(&'static str, &'static str),
    /// A line `prefix value` in the file (`.tool-versions`, `.sdkmanrc`).
    Line(&'static str, &'static str),
    /// A string at a JSON pointer in a JSON file (`/engines/node`).
    Json(&'static str, &'static str),
}

/// One way to work with a component (a build tool), chosen when all its
/// conditions hold. The first matching variant wins, unless the recipe
/// reports several matches as ambiguous.
#[derive(Debug, Clone, Copy)]
pub struct Variant {
    pub tool: &'static str,
    pub when: &'static [Cond],
    pub prepare: &'static str,
    pub build: &'static str,
    pub test: &'static str,
    pub run: &'static str,
    /// The program that must be installed for these commands.
    pub needs: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct Recipe {
    pub language: &'static str,
    /// Files that make a folder a project of this language.
    pub markers: &'static [&'static str],
    /// Source extensions: alone (no marker) they give a LOW component.
    pub sources: &'static [&'static str],
    pub pins: &'static [Pin],
    pub variants: &'static [Variant],
    /// More than one matching variant (CMake and Make side by side) is
    /// reported as ambiguous instead of taking the first.
    pub exclusive: bool,
    /// Text that marks one test in a source file, and which files count.
    pub test_marks: &'static [&'static str],
    pub test_files: &'static [&'static str],
    /// How build and test output looks (for the test pipeline, IDE-05).
    pub output: &'static str,
    /// Generated folders and files: never scanned, never checkpointed.
    pub ignore: &'static [&'static str],
    /// False: Lu recognizes the language but has no recipe for it yet.
    pub supported: bool,
}

const NONE: &str = "";

/// The languages Lu knows. Owner answers 2026-11-30: Python, Rust, C and
/// C++, Java, JavaScript and TypeScript in v1; Go and C# next.
pub const RECIPES: &[Recipe] = &[
    Recipe {
        language: "Python",
        markers: &["pyproject.toml", "requirements*.txt", "setup.py", "setup.cfg", "Pipfile", "poetry.lock", "uv.lock", "pytest.ini", "tox.ini", "conftest.py"],
        sources: &["py"],
        pins: &[Pin::WholeFile(".python-version"), Pin::Key("pyproject.toml", "requires-python"), Pin::Line(".tool-versions", "python")],
        variants: &[
            Variant { tool: "uv", when: &[Cond::Has("uv.lock")], prepare: "uv sync", build: NONE, test: "uv run pytest", run: NONE, needs: "uv" },
            Variant { tool: "Poetry", when: &[Cond::Has("poetry.lock")], prepare: "poetry install", build: NONE, test: "poetry run pytest", run: NONE, needs: "poetry" },
            Variant { tool: "Pipenv", when: &[Cond::Has("Pipfile")], prepare: "pipenv install --dev", build: NONE, test: "pipenv run pytest", run: NONE, needs: "pipenv" },
            Variant { tool: "uv with pyproject.toml", when: &[Cond::Has("pyproject.toml")], prepare: "uv venv && uv pip install -e .", build: NONE, test: "uv run pytest", run: NONE, needs: "uv" },
            Variant { tool: "uv with requirements files", when: &[Cond::Has("requirements*.txt")], prepare: "uv venv && uv pip install -r requirements.txt", build: NONE, test: "uv run pytest", run: NONE, needs: "uv" },
            Variant { tool: "Python", when: &[Cond::Always], prepare: "uv venv && uv pip install pytest", build: NONE, test: "uv run pytest", run: NONE, needs: "python" },
        ],
        exclusive: false,
        test_marks: &["def test_", "async def test_"],
        test_files: &["test_*.py", "*_test.py"],
        output: "pytest text and Python tracebacks",
        ignore: &[".venv", "venv", "__pycache__", "*.pyc", ".mypy_cache", ".pytest_cache", ".tox", "dist", "build", "*.egg-info"],
        supported: true,
    },
    Recipe {
        language: "Rust",
        markers: &["Cargo.toml"],
        sources: &["rs"],
        pins: &[Pin::Key("rust-toolchain.toml", "channel"), Pin::WholeFile("rust-toolchain"), Pin::Key("Cargo.toml", "rust-version")],
        variants: &[
            Variant { tool: "Cargo workspace", when: &[Cond::Contains("Cargo.toml", "[workspace]")], prepare: NONE, build: "cargo build --workspace", test: "cargo test --workspace", run: "cargo run", needs: "cargo" },
            Variant { tool: "Cargo", when: &[Cond::Always], prepare: NONE, build: "cargo build", test: "cargo test", run: "cargo run", needs: "cargo" },
        ],
        exclusive: false,
        test_marks: &["#[test]", "#[tokio::test]"],
        test_files: &["*.rs"],
        output: "cargo's JSON build messages for compile errors; test results as text",
        ignore: &["target"],
        supported: true,
    },
    Recipe {
        language: "C and C++",
        markers: &["CMakeLists.txt", "meson.build", "Makefile", "makefile", "configure", "configure.ac"],
        sources: &["c", "cc", "cpp", "cxx", "h", "hpp"],
        pins: &[],
        variants: &[
            Variant { tool: "CMake (preset)", when: &[Cond::Has("CMakeLists.txt"), Cond::Has("CMakePresets.json")], prepare: "cmake --preset default", build: "cmake --build --preset default", test: "ctest --preset default --output-on-failure", run: NONE, needs: "cmake" },
            Variant { tool: "CMake", when: &[Cond::Has("CMakeLists.txt")], prepare: "cmake -S . -B build -G Ninja", build: "cmake --build build", test: "ctest --test-dir build --output-on-failure", run: NONE, needs: "cmake" },
            Variant { tool: "Meson", when: &[Cond::Has("meson.build")], prepare: "meson setup build", build: "meson compile -C build", test: "meson test -C build", run: NONE, needs: "meson" },
            Variant { tool: "Make", when: &[Cond::Has("Makefile")], prepare: NONE, build: "make", test: "make test", run: NONE, needs: "make" },
            Variant { tool: "Make", when: &[Cond::Has("makefile")], prepare: NONE, build: "make", test: "make test", run: NONE, needs: "make" },
            Variant { tool: "Autotools", when: &[Cond::Has("configure*")], prepare: "./configure", build: "make", test: "make check", run: NONE, needs: "make" },
        ],
        exclusive: true,
        test_marks: &["TEST(", "TEST_F(", "TEST_CASE("],
        test_files: &["*.c", "*.cc", "*.cpp", "*.cxx"],
        output: "compiler diagnostics and ctest text",
        ignore: &["build", "out", "*.o", "*.obj", "*.so", "*.a", "*.lib", "*.dll", "*.exe"],
        supported: true,
    },
    Recipe {
        language: "Java",
        markers: &["pom.xml", "build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts"],
        sources: &["java"],
        pins: &[Pin::Tag("pom.xml", "maven.compiler.release"), Pin::Tag("pom.xml", "java.version"), Pin::Line(".sdkmanrc", "java="), Pin::Line(".tool-versions", "java")],
        variants: &[
            Variant { tool: "Gradle wrapper", when: &[Cond::Has("gradlew")], prepare: NONE, build: "./gradlew build -x test", test: "./gradlew test", run: "./gradlew run", needs: "java" },
            Variant { tool: "Maven wrapper", when: &[Cond::Has("mvnw")], prepare: NONE, build: "./mvnw compile", test: "./mvnw test", run: NONE, needs: "java" },
            Variant { tool: "Gradle", when: &[Cond::Has("build.gradle*")], prepare: NONE, build: "gradle build -x test", test: "gradle test", run: "gradle run", needs: "gradle" },
            Variant { tool: "Maven", when: &[Cond::Has("pom.xml")], prepare: NONE, build: "mvn compile", test: "mvn test", run: NONE, needs: "mvn" },
        ],
        exclusive: false,
        test_marks: &["@Test"],
        test_files: &["*.java"],
        output: "JUnit XML reports (target/surefire-reports, build/test-results); compiler errors as text",
        ignore: &["target", "build", ".gradle", "out", "*.class"],
        supported: true,
    },
    Recipe {
        language: "JavaScript and TypeScript",
        markers: &["package.json"],
        sources: &["js", "mjs", "cjs", "ts", "tsx", "jsx"],
        pins: &[Pin::WholeFile(".nvmrc"), Pin::WholeFile(".node-version"), Pin::Json("package.json", "/engines/node"), Pin::Line(".tool-versions", "nodejs")],
        variants: &[
            Variant { tool: "pnpm", when: &[Cond::Has("pnpm-lock.yaml")], prepare: "pnpm install", build: "pnpm run build", test: "pnpm test", run: "pnpm start", needs: "pnpm" },
            Variant { tool: "Yarn", when: &[Cond::Has("yarn.lock")], prepare: "yarn install", build: "yarn build", test: "yarn test", run: "yarn start", needs: "yarn" },
            Variant { tool: "Bun", when: &[Cond::Has("bun.lock*")], prepare: "bun install", build: "bun run build", test: "bun test", run: "bun start", needs: "bun" },
            Variant { tool: "npm", when: &[Cond::Always], prepare: "npm install", build: "npm run build", test: "npm test", run: "npm start", needs: "npm" },
        ],
        exclusive: false,
        test_marks: &["it(", "test("],
        test_files: &["*.test.*", "*.spec.*"],
        output: "the test runner's text (Jest, Vitest, Mocha or node:test)",
        ignore: &["node_modules", "dist", "build", "coverage", ".next", ".turbo"],
        supported: true,
    },
    // Next recipes (owner, 2026-11-30): recognized, not yet managed.
    Recipe { language: "Go", markers: &["go.mod"], sources: &["go"], pins: &[], variants: &[], exclusive: false, test_marks: &[], test_files: &[], output: NONE, ignore: &[], supported: false },
    Recipe { language: "C#", markers: &["*.csproj", "*.sln"], sources: &["cs"], pins: &[], variants: &[], exclusive: false, test_marks: &[], test_files: &[], output: NONE, ignore: &["bin", "obj"], supported: false },
];

/// Folders never scanned, whatever the language.
const ALWAYS_SKIP: &[&str] = &[".git", ".hg", ".svn", ".idea", ".vscode", ".lu", "vendor", "third_party"];
/// How deep detection looks below the project folder.
pub const SCAN_DEPTH: usize = 3;
/// Most entries one scan reads (a huge folder stops here and says so).
pub const SCAN_LIMIT: usize = 20_000;

// ---------------------------------------------------------------- the profile

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Confidence {
    Low,
    Medium,
    High,
}
impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "LOW",
            Self::Medium => "MEDIUM",
            Self::High => "HIGH",
        }
    }
}

/// One sub-project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub language: &'static str,
    /// Relative to the project folder, "/"-separated; "" is the folder itself.
    pub folder: String,
    pub tool: String,
    /// The marker files that decided it.
    pub markers: Vec<String>,
    pub pin: Option<String>,
    pub prepare: String,
    pub build: String,
    pub test: String,
    pub run: String,
    /// The program the commands need, and whether it is on this PC's PATH.
    pub needs: String,
    pub tool_found: Option<bool>,
    /// Tests found in the source (not run), when any were looked for.
    pub tests_in_source: Option<usize>,
    pub output: &'static str,
    pub confidence: Confidence,
    pub reasons: Vec<String>,
    /// ambiguous, no tests found, toolchain missing, env not prepared,
    /// unsupported language.
    pub flags: Vec<String>,
    /// Commands the user changed (field names).
    pub overridden: Vec<String>,
    /// Other build tools seen when the choice is ambiguous.
    pub alternatives: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Profile {
    pub root: PathBuf,
    pub components: Vec<Component>,
    /// "empty project", "unrecognized project", "scan stopped at N entries".
    pub notes: Vec<String>,
    /// Generated paths for checkpoints to leave out (IDE-06), from the
    /// recipes of the languages found.
    pub ignore: Vec<String>,
}

// ---------------------------------------------------------------- matching

/// `*` matches any run of characters; case-sensitive on names.
pub fn glob(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let mut rest = name;
    for (i, p) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(p) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(p);
        } else {
            match rest.find(p) {
                Some(at) => rest = &rest[at + p.len()..],
                None => return false,
            }
        }
    }
    true
}

fn has(names: &[String], pattern: &str) -> Option<String> {
    names.iter().find(|n| glob(pattern, n)).cloned()
}

fn read_small(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 1024 * 1024 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn holds(dir: &Path, names: &[String], c: &Cond) -> bool {
    match *c {
        Cond::Always => true,
        Cond::Has(p) => has(names, p).is_some(),
        Cond::Contains(f, needle) => read_small(&dir.join(f)).is_some_and(|t| t.contains(needle)),
    }
}

fn read_pin(dir: &Path, pin: &Pin) -> Option<String> {
    let clean = |s: &str| s.trim().trim_matches(['"', '\'', ',']).trim().to_owned();
    let found = match *pin {
        Pin::WholeFile(f) => read_small(&dir.join(f))?.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).map(clean),
        Pin::Key(f, key) => read_small(&dir.join(f))?.lines().find_map(|l| {
            let l = l.trim();
            let rest = l.strip_prefix(key).or_else(|| l.strip_prefix(&format!("\"{key}\"")))?;
            let rest = rest.trim_start();
            let v = rest.strip_prefix('=').or_else(|| rest.strip_prefix(':'))?;
            Some(clean(v))
        }),
        Pin::Tag(f, tag) => {
            let t = read_small(&dir.join(f))?;
            let open = format!("<{tag}>");
            let a = t.find(&open)? + open.len();
            let b = t[a..].find('<')? + a;
            Some(clean(&t[a..b]))
        }
        Pin::Line(f, prefix) => read_small(&dir.join(f))?.lines().find_map(|l| l.trim().strip_prefix(prefix).map(clean)),
        Pin::Json(f, pointer) => serde_json::from_str::<serde_json::Value>(&read_small(&dir.join(f))?).ok()?.pointer(pointer)?.as_str().map(clean),
    };
    found.filter(|v| !v.is_empty() && v.len() <= 60)
}

fn skip_dir(name: &str, ignore: &[&str]) -> bool {
    ALWAYS_SKIP.contains(&name) || name.starts_with('.') && name != "." || ignore.iter().any(|p| glob(p, name))
}

fn all_ignores() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = RECIPES.iter().flat_map(|r| r.ignore.iter().copied()).filter(|p| !p.contains('.')).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The folders under `root` (to [`SCAN_DEPTH`]) with their file names.
fn scan(root: &Path, notes: &mut Vec<String>) -> Vec<(String, Vec<String>)> {
    let skips = all_ignores();
    let mut out = Vec::new();
    let mut seen = 0usize;
    let mut stack = vec![(root.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, rel, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut names = Vec::new();
        let mut subdirs = Vec::new();
        for e in rd.flatten() {
            seen += 1;
            if seen > SCAN_LIMIT {
                notes.push(format!("the scan stopped after {SCAN_LIMIT} entries; deeper folders were not looked at"));
                out.push((rel, names));
                return out;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                if depth < SCAN_DEPTH && !skip_dir(&name, &skips) {
                    subdirs.push((e.path(), if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") }));
                }
                // Folder names count too (`tests/`), marked with a slash.
                names.push(format!("{name}/"));
            } else {
                names.push(name);
            }
        }
        names.sort();
        out.push((rel, names));
        for (p, r) in subdirs.into_iter().rev() {
            stack.push((p, r, depth + 1));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Tests found in the source under `dir` (not run): a lower bound.
fn count_tests(dir: &Path, recipe: &Recipe) -> usize {
    if recipe.test_marks.is_empty() {
        return 0;
    }
    let skips = all_ignores();
    let mut n = 0;
    let mut files = 0;
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if depth < SCAN_DEPTH + 2 && !skip_dir(&name, &skips) {
                    stack.push((e.path(), depth + 1));
                }
            } else if recipe.test_files.iter().any(|p| glob(p, &name)) {
                files += 1;
                if files > 5000 {
                    return n;
                }
                if let Some(t) = read_small(&e.path()) {
                    n += recipe.test_marks.iter().map(|m| t.matches(m).count()).sum::<usize>();
                }
            }
        }
    }
    n
}

/// A Python folder counts as tested when it has test files or a tests
/// folder; loose `.py` files alone are LOW.
fn python_tests_signal(names: &[String]) -> bool {
    names.iter().any(|n| n == "tests/" || n == "test/" || glob("test_*.py", n) || n == "conftest.py")
}

// ---------------------------------------------------------------- detection

/// Detect the project in `root`. `tool_on_path` says whether a program is
/// installed (pass `|_| None` to skip the check). Nothing is run.
pub fn detect(root: &Path, tool_on_path: &dyn Fn(&str) -> Option<bool>) -> Profile {
    let mut profile = Profile { root: root.to_path_buf(), ..Default::default() };
    let folders = scan(root, &mut profile.notes);
    let total_files: usize = folders.iter().map(|(_, n)| n.iter().filter(|x| !x.ends_with('/')).count()).sum();
    if total_files == 0 {
        profile.notes.push("empty project: nothing to detect yet; Lu looks again after files are made".into());
        return profile;
    }
    let mut taken: Vec<(&'static str, String)> = Vec::new(); // (language, folder) components
    for (rel, names) in &folders {
        let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
        for recipe in RECIPES {
            let markers: Vec<String> = recipe.markers.iter().filter_map(|m| has(names, m)).collect();
            if markers.is_empty() {
                continue;
            }
            // A nested project of the same language belongs to the outer one
            // (a Cargo workspace member, a Maven module).
            if taken.iter().any(|(l, f)| *l == recipe.language && (f.is_empty() || rel.starts_with(&format!("{f}/")))) {
                continue;
            }
            taken.push((recipe.language, rel.clone()));
            profile.components.push(component(recipe, &dir, rel, names, markers, true, tool_on_path));
        }
    }
    // Source files with no marker anywhere: one LOW component per language,
    // at the shallowest folder holding them.
    for recipe in RECIPES.iter().filter(|r| r.supported) {
        if taken.iter().any(|(l, _)| *l == recipe.language) {
            continue;
        }
        let hit = folders.iter().find(|(_, names)| names.iter().any(|n| recipe.sources.iter().any(|ext| n.rsplit_once('.').is_some_and(|(_, e)| e == *ext))));
        if let Some((rel, names)) = hit {
            let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
            taken.push((recipe.language, rel.clone()));
            profile.components.push(component(recipe, &dir, rel, names, Vec::new(), false, tool_on_path));
        }
    }
    if profile.components.is_empty() {
        profile.notes.push("unrecognized project: no marker files or source files Lu has a recipe for".into());
    }
    let mut ignore: Vec<String> = Vec::new();
    for c in &profile.components {
        if let Some(r) = RECIPES.iter().find(|r| r.language == c.language) {
            for i in r.ignore {
                if !ignore.iter().any(|x| x == i) {
                    ignore.push((*i).to_owned());
                }
            }
        }
    }
    profile.ignore = ignore;
    profile
}

fn component(recipe: &Recipe, dir: &Path, rel: &str, names: &[String], markers: Vec<String>, marked: bool, tool_on_path: &dyn Fn(&str) -> Option<bool>) -> Component {
    let mut c = Component {
        language: recipe.language,
        folder: rel.to_owned(),
        tool: String::new(),
        markers: markers.clone(),
        pin: recipe.pins.iter().find_map(|p| read_pin(dir, p)),
        prepare: String::new(),
        build: String::new(),
        test: String::new(),
        run: String::new(),
        needs: String::new(),
        tool_found: None,
        tests_in_source: None,
        output: recipe.output,
        confidence: Confidence::Low,
        reasons: Vec::new(),
        flags: Vec::new(),
        overridden: Vec::new(),
        alternatives: Vec::new(),
    };
    if !recipe.supported {
        c.flags.push("unsupported language".into());
        c.reasons.push(format!("{} seen; Lu has no {} recipe yet, so commands are up to the model", markers.join(", "), recipe.language));
        return c;
    }
    let matching: Vec<&Variant> = recipe.variants.iter().filter(|v| v.when.iter().all(|w| holds(dir, names, w))).collect();
    let Some(v) = matching.first() else { return c };
    // Several build systems side by side (CMake and Make): say so, keep the
    // preferred one first, and let the model decide.
    let distinct: Vec<&str> = {
        let mut d: Vec<&str> = matching.iter().map(|m| m.tool.trim_end_matches(" (preset)")).collect();
        d.dedup();
        d
    };
    if recipe.exclusive && distinct.len() > 1 {
        c.flags.push("ambiguous".into());
        c.alternatives = distinct[1..].iter().map(|s| (*s).to_owned()).collect();
    }
    c.tool = v.tool.to_owned();
    c.prepare = v.prepare.to_owned();
    c.build = v.build.to_owned();
    c.test = v.test.to_owned();
    c.run = v.run.to_owned();
    c.needs = v.needs.to_owned();
    c.tool_found = tool_on_path(v.needs);
    if c.tool_found == Some(false) {
        c.flags.push("toolchain missing".into());
    }
    // Node: only the scripts the project defines.
    if recipe.language == "JavaScript and TypeScript" {
        let scripts = read_small(&dir.join("package.json")).and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).and_then(|v| v.get("scripts").cloned());
        let defined = |k: &str| scripts.as_ref().and_then(|s| s.get(k)).is_some();
        if !defined("build") {
            c.build.clear();
        }
        if !defined("test") {
            c.test.clear();
        }
        if !defined("start") {
            c.run.clear();
        }
        if names.iter().any(|n| n == "tsconfig.json") {
            c.reasons.push("tsconfig.json: TypeScript".into());
        }
    }
    // Python: pytest only when the project uses it, else unittest.
    if recipe.language == "Python" {
        let uses_pytest = names.iter().any(|n| n == "pytest.ini" || n == "conftest.py")
            || ["pyproject.toml", "setup.cfg", "tox.ini"].iter().any(|f| read_small(&dir.join(f)).is_some_and(|t| t.contains("pytest")))
            || names.iter().filter(|n| glob("requirements*.txt", n)).any(|f| read_small(&dir.join(f)).is_some_and(|t| t.contains("pytest")));
        if !uses_pytest {
            c.test = c.test.replace("pytest", "python -m unittest discover");
        }
        for run in ["__main__.py", "main.py", "app.py"] {
            if names.iter().any(|n| n == run) {
                c.run = format!("python {run}");
                break;
            }
        }
        if !names.iter().any(|n| n == ".venv/" || n == "venv/") && !c.prepare.is_empty() {
            c.flags.push("env not prepared".into());
        }
    }
    let tests = count_tests(dir, recipe);
    c.tests_in_source = Some(tests);
    if tests == 0 {
        c.flags.push("no tests found".into());
    }
    let python_loose = recipe.language == "Python" && markers.is_empty() && !python_tests_signal(names);
    // Conflicting markers count as LOW, like loose files (IDE-04 section 7).
    c.confidence = if !marked || python_loose || c.flags.iter().any(|f| f == "ambiguous") {
        Confidence::Low
    } else if tests > 0 {
        Confidence::High
    } else {
        Confidence::Medium
    };
    c.reasons.insert(
        0,
        if marked { format!("{} by {}", v.tool, markers.join(", ")) } else { format!("{} source files with no project file", recipe.language) },
    );
    c
}

// ---------------------------------------------------------------- overrides

/// Commands the user set for a component, which win over detection.
pub struct Overrides {
    conn: std::sync::Mutex<Connection>,
}

/// Fields the user may set.
pub const FIELDS: [&str; 4] = ["prepare", "build", "test", "run"];

impl Overrides {
    pub fn open(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS project_overrides(
               root TEXT NOT NULL,
               folder TEXT NOT NULL,
               language TEXT NOT NULL,
               field TEXT NOT NULL CHECK(field IN ('prepare','build','test','run')),
               value TEXT NOT NULL,
               updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
               PRIMARY KEY(root,folder,language,field)
             );",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self { conn: std::sync::Mutex::new(conn) })
    }

    /// Set (or, with `None`, clear) one command.
    pub fn set(&self, root: &Path, folder: &str, language: &str, field: &str, value: Option<&str>) -> Result<(), String> {
        if !FIELDS.contains(&field) {
            return Err("unknown field".into());
        }
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        let root = root.to_string_lossy();
        match value {
            Some(v) => conn.execute(
                "INSERT INTO project_overrides(root,folder,language,field,value) VALUES(?1,?2,?3,?4,?5)
                 ON CONFLICT(root,folder,language,field) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                params![root, folder, language, field, v.trim()],
            ),
            None => conn.execute("DELETE FROM project_overrides WHERE root=?1 AND folder=?2 AND language=?3 AND field=?4", params![root, folder, language, field]),
        }
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Apply the stored commands to a profile.
    pub fn apply(&self, profile: &mut Profile) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|_| "locked".to_string())?;
        let mut stmt = conn.prepare("SELECT folder,language,field,value FROM project_overrides WHERE root=?1").map_err(|e| e.to_string())?;
        let rows: Vec<(String, String, String, String)> = stmt
            .query_map(params![profile.root.to_string_lossy()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        let mut by: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
        for (folder, language, field, value) in rows {
            by.entry((folder, language)).or_default().push((field, value));
        }
        for c in &mut profile.components {
            if let Some(set) = by.get(&(c.folder.clone(), c.language.to_owned())) {
                for (field, value) in set {
                    match field.as_str() {
                        "prepare" => c.prepare = value.clone(),
                        "build" => c.build = value.clone(),
                        "test" => c.test = value.clone(),
                        "run" => c.run = value.clone(),
                        _ => continue,
                    }
                    c.overridden.push(field.clone());
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- for the model

/// The short plain profile the model gets with its environment facts.
pub fn summary(profile: &Profile) -> String {
    let mut lines = Vec::new();
    for c in &profile.components {
        let at = if c.folder.is_empty() { "at the project root".to_owned() } else { format!("in `{}`", c.folder) };
        let mut s = format!("- {} {at}", c.language);
        if c.flags.iter().any(|f| f == "unsupported language") {
            s.push_str(&format!(" ({}). Lu has no recipe for it yet: choose the commands yourself.", c.markers.join(", ")));
            lines.push(s);
            continue;
        }
        if !c.tool.is_empty() {
            s.push_str(&format!(", {}", c.tool));
        }
        if let Some(p) = &c.pin {
            s.push_str(&format!(", version pinned to {p}"));
        }
        s.push('.');
        let cmd = |label: &str, field: &str, v: &str| -> Option<String> {
            (!v.is_empty()).then(|| format!(" {label} `{v}`{}.", if c.overridden.iter().any(|f| f == field) { " (set by the user)" } else { "" }))
        };
        for (label, field, v) in [("Prepare with", "prepare", &c.prepare), ("Build with", "build", &c.build), ("Test with", "test", &c.test), ("Run with", "run", &c.run)] {
            if let Some(t) = cmd(label, field, v) {
                s.push_str(&t);
            }
        }
        match c.tests_in_source {
            Some(0) => s.push_str(" No tests found."),
            Some(n) => s.push_str(&format!(" About {n} test{} found in the source (not run).", if n == 1 { "" } else { "s" })),
            None => {}
        }
        match c.tool_found {
            Some(true) => s.push_str(&format!(" {} is installed on this PC.", c.needs)),
            Some(false) => s.push_str(&format!(" {} is NOT installed on this PC.", c.needs)),
            None => {}
        }
        if !c.alternatives.is_empty() {
            s.push_str(&format!(" Also found: {} (ambiguous; you decide).", c.alternatives.join(", ")));
        }
        if c.flags.iter().any(|f| f == "env not prepared") {
            s.push_str(" Environment not prepared yet.");
        }
        s.push_str(&format!(" Confidence {}.", c.confidence.as_str()));
        lines.push(s);
    }
    for n in &profile.notes {
        lines.push(format!("- Note: {n}."));
    }
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "[Lu project profile for {} (advice from the project's own files; the user's instructions win)]\n{}",
        profile.root.display(),
        lines.join("\n")
    )
}
