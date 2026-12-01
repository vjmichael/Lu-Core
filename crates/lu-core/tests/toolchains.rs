//! The compiler registry: detection, checked edits, and the model's
//! register_compiler (marked as the model's).

use lu_core::toolchains::{resolve, summary, Source, ToolchainStore};
use std::time::{SystemTime, UNIX_EPOCH};

fn store(name: &str) -> ToolchainStore {
    let d = std::env::temp_dir().join(format!("lu-tc-{name}-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&d).unwrap();
    ToolchainStore::open(&d.join("toolchains.sqlite")).unwrap()
}

#[test]
fn installed_tools_are_found_with_their_versions() {
    let s = store("detect");
    let n = s.detect().unwrap();
    let rows = s.list().unwrap();
    assert_eq!(n, rows.len());
    // Git is not in the language list, but cargo runs these tests.
    let cargo = rows.iter().find(|t| t.name == "cargo").expect("cargo is installed where the tests run");
    assert_eq!((cargo.language.as_str(), cargo.source), ("Rust", Source::Detected));
    assert!(cargo.version.starts_with("cargo "), "{}", cargo.version);
    assert!(s.has("cargo"));
}

#[test]
fn edits_are_checked_and_kept_over_detection() {
    let s = store("edit");
    // A program that does not exist is refused.
    assert!(s.save(None, "Zig", "zig", r"C:\nowhere\zig.exe", Source::User).unwrap_err().contains("no program"));
    assert!(s.save(None, "", "x", "git", Source::User).is_err(), "a language needs a name");
    // A name on PATH resolves to its full path, with its version.
    let t = s.save(None, "Version control", "git", "git", Source::User).unwrap();
    assert!(resolve("git").is_some());
    assert!(t.path.to_lowercase().contains("git"), "{}", t.path);
    assert!(t.version.to_lowercase().starts_with("git version"), "{}", t.version);
    // The language field is free text and can be renamed.
    let t = s.save(Some(t.id), "Git tools", "git", &t.path, Source::User).unwrap();
    assert_eq!(s.list().unwrap().iter().find(|x| x.id == t.id).unwrap().language, "Git tools");
    // Detecting again does not touch the user's rows.
    s.detect().unwrap();
    let mine = s.list().unwrap().into_iter().find(|x| x.id == t.id).unwrap();
    assert_eq!((mine.language.as_str(), mine.source), ("Git tools", Source::User));
    s.remove(t.id).unwrap();
    assert!(!s.list().unwrap().iter().any(|x| x.id == t.id));
}

#[test]
fn the_model_gets_a_short_note() {
    let s = store("summary");
    s.save(None, "Version control", "git", "git", Source::Model).unwrap();
    let note = summary(&s.list().unwrap());
    assert!(note.starts_with("[Lu compiler registry"), "{note}");
    assert!(note.contains("- Version control: git "), "{note}");
    assert_eq!(s.list().unwrap()[0].source, Source::Model);
}
