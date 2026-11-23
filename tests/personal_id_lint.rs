//! Every non-test `host_key(` / `identity_key(` site in `src/` must carry a
//! `// personal-only: <why>` note on its own line or within the five lines
//! before it (rustfmt may split a call): those keyring entries belong to personal rows only (team-shared hosts never own
//! one). Excluded and stated: `tests/`, every `src/**/tests*` file or
//! directory, and the `#[cfg(test)] mod` tail of a file.

use std::path::Path;

fn is_site(line: &str, at: usize, name: &str) -> bool {
    let before = &line[..at];
    let prev = before.chars().next_back();
    !matches!(prev, Some(c) if c.is_alphanumeric() || c == '_' || c == '.')
        && !before.trim_end().ends_with("fn")
        && !line[at + name.len()..].starts_with(')')
}

/// 1-based line numbers of unannotated sites in the non-test part of `src`.
fn unannotated(src: &str) -> Vec<usize> {
    let lines: Vec<&str> = src.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim() == "#[cfg(test)]"
            && lines
                .get(i + 1)
                .is_some_and(|l| l.trim_start().starts_with("mod "))
        {
            break;
        }
        if line.trim_start().starts_with("//") {
            continue;
        }
        let hit = ["host_key(", "identity_key("].iter().any(|name| {
            line.match_indices(name)
                .any(|(at, _)| is_site(line, at, name))
        });
        let noted = line.contains("personal-only:")
            || lines[i.saturating_sub(5)..i]
                .iter()
                .any(|l| l.contains("personal-only:"));
        if hit && !noted {
            out.push(i + 1);
        }
    }
    out
}

fn walk(dir: &Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if !name.starts_with("tests") {
                walk(&path, found);
            }
        } else if name.ends_with(".rs") && !name.starts_with("tests") {
            for n in unannotated(&std::fs::read_to_string(&path).unwrap()) {
                found.push(format!("{}:{n}", path.display()));
            }
        }
    }
}

#[test]
fn annotation_lint_flags_unannotated_site() {
    let bad = "fn f() {\n    let k = host_key(id);\n}\n";
    assert_eq!(unannotated(bad), vec![2]);
    let bad2 = "let k = crate::credentials::identity_key(i);\n";
    assert_eq!(unannotated(bad2), vec![1]);
    let ok = "// personal-only: keyring entry of a personal row\nlet k = host_key(id);\n";
    assert!(unannotated(ok).is_empty());
    let same_line = "let k = host_key(id); // personal-only: row key\n";
    assert!(unannotated(same_line).is_empty());
    // not sites: definitions, methods, longer names, the test tail
    assert!(unannotated("pub fn host_key(id: PersonalHostId) -> String {\n").is_empty());
    assert!(unannotated("session.host_key().unwrap();\n").is_empty());
    assert!(unannotated("self.verify_host_key(a);\nreplicate_identity_key(x);\n").is_empty());
    assert!(unannotated("#[cfg(test)]\nmod tests {\n    let k = host_key(1);\n}\n").is_empty());
}

#[test]
fn every_non_test_keyring_site_is_annotated() {
    let mut found = Vec::new();
    walk(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut found,
    );
    assert!(
        found.is_empty(),
        "unannotated personal-id sites: {found:#?}"
    );
}
