//! The UI-words lint (design 7): prose a user can read must not contain the
//! internal vocabulary. Scans the non-test code of the team client files for
//! string literals and fails on a banned whole word.
//!
//! A literal is exempt with `// ui-words: ok <why>` on its own line or the line
//! above. Skipped: literals without a space (identifiers, keys, flags),
//! literals inside `json!(...)`, `{placeholder}` names inside format strings,
//! comments, and everything from the `#[cfg(test)]` gated `mod` on.

use std::path::{Path, PathBuf};

/// Same list as `BANNED` in `src/team/words.rs` (this test crate reaches only
/// std, so it carries a copy: change both together).
const BANNED: &[&str] = &[
    "domain",
    "epoch",
    "key_epoch",
    "rank",
    "cut",
    "void",
    "held",
    "basis",
    "relay",
    "overlay",
    "rotation",
    "binding",
    "beacon",
    "seen record",
    "share",
    "roster",
];

fn is_word_char(c: char) -> bool {
    // A hyphen joins command and flag words (`export-roster`, `--cut`): those
    // spellings are fixed by the command contract, so they are one word.
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// The first banned word in `text` as a whole word, ignoring case.
fn banned_word(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    for word in BANNED {
        let mut from = 0;
        while let Some(at) = lower[from..].find(word) {
            let start = from + at;
            let end = start + word.len();
            let before = lower[..start].chars().next_back();
            let after = lower[end..].chars().next();
            if !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
                return Some(*word);
            }
            from = start + lower[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    None
}

/// The code before the `#[cfg(test)]` gated `mod` tail of a file.
fn non_test_part(src: &str) -> &str {
    let mut offset = 0;
    let mut lines = src.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        if line.trim() == "#[cfg(test)]"
            && lines
                .peek()
                .is_some_and(|next| next.trim_start().starts_with("mod "))
        {
            return &src[..offset];
        }
        offset += line.len();
    }
    src
}

/// A string literal's text with escapes decoded (whitespace escapes become a
/// space, other escapes a `?`) and `{placeholder}` groups removed.
fn decode(raw: &str, is_raw: bool) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !is_raw => match chars.next() {
                Some('n' | 't' | 'r') => out.push(' '),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('\'') => out.push('\''),
                Some('\n') => {
                    while chars.peek().is_some_and(|c| c.is_whitespace()) {
                        chars.next();
                    }
                }
                Some('u') => {
                    for c in chars.by_ref() {
                        if c == '}' {
                            break;
                        }
                    }
                    out.push('?');
                }
                Some('x') => {
                    chars.next();
                    chars.next();
                    out.push('?');
                }
                _ => out.push('?'),
            },
            _ => out.push(c),
        }
    }
    let mut prose = String::new();
    let mut chars = out.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                prose.push('{');
            }
            '{' => {
                for c in chars.by_ref() {
                    if c == '}' {
                        break;
                    }
                }
            }
            _ => prose.push(c),
        }
    }
    prose
}

/// Every string literal of `src` as (1-based start line, decoded text).
fn literals(src: &str) -> Vec<(usize, String)> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1;
    let mut depth: i32 = 0;
    // Paren depth to return to when a `json!(` call ends; literals inside are keys and values.
    let mut json_until: Option<i32> = None;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\n' => {
                line += 1;
                i += 1;
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                let mut nest = 0;
                while i < chars.len() {
                    if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                        nest += 1;
                        i += 2;
                    } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                        nest -= 1;
                        i += 2;
                        if nest == 0 {
                            break;
                        }
                    } else {
                        if chars[i] == '\n' {
                            line += 1;
                        }
                        i += 1;
                    }
                }
            }
            '(' => {
                depth += 1;
                i += 1;
            }
            ')' => {
                depth -= 1;
                if json_until == Some(depth) {
                    json_until = None;
                }
                i += 1;
            }
            '\'' => {
                // A char literal ('"', '\n') must not open a string; a lifetime has no closing quote.
                if chars.get(i + 1) == Some(&'\\') {
                    i += 2;
                    while i < chars.len() && chars[i] != '\'' {
                        i += 1;
                    }
                    i += 1;
                } else if chars.get(i + 2) == Some(&'\'') {
                    i += 3;
                } else {
                    i += 1;
                }
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let ident: String = chars[start..i].iter().collect();
                // r"..", r#".."#, br"..": a raw string starts at its `r`.
                if (ident == "r" || ident == "br") && matches!(chars.get(i), Some('"' | '#')) {
                    let mut hashes = 0;
                    while chars.get(i) == Some(&'#') {
                        hashes += 1;
                        i += 1;
                    }
                    if chars.get(i) == Some(&'"') {
                        i += 1;
                        let start_line = line;
                        let begin = i;
                        loop {
                            if i >= chars.len() {
                                break;
                            }
                            if chars[i] == '"'
                                && (0..hashes).all(|k| chars.get(i + 1 + k) == Some(&'#'))
                            {
                                break;
                            }
                            if chars[i] == '\n' {
                                line += 1;
                            }
                            i += 1;
                        }
                        let raw: String = chars[begin..i.min(chars.len())].iter().collect();
                        i += 1 + hashes;
                        if json_until.is_none() {
                            out.push((start_line, decode(&raw, true)));
                        }
                    }
                } else if ident == "json"
                    && chars.get(i) == Some(&'!')
                    && chars.get(i + 1) == Some(&'(')
                {
                    json_until = Some(depth);
                }
            }
            '"' => {
                i += 1;
                let start_line = line;
                let begin = i;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' {
                        i += 1;
                    }
                    if chars.get(i) == Some(&'\n') {
                        line += 1;
                    }
                    i += 1;
                }
                let raw: String = chars[begin..i.min(chars.len())].iter().collect();
                i += 1;
                if json_until.is_none() {
                    out.push((start_line, decode(&raw, false)));
                }
            }
            _ => i += 1,
        }
    }
    out
}

/// (1-based line, literal text) of every prose literal in the non-test part of
/// `src` that holds a banned whole word and carries no `// ui-words: ok` note.
fn offending(src: &str) -> Vec<(usize, String)> {
    let code = non_test_part(src);
    let lines: Vec<&str> = code.lines().collect();
    let exempt = |line: usize| {
        let note = |n: usize| {
            n >= 1
                && lines
                    .get(n - 1)
                    .is_some_and(|l| l.contains("// ui-words: ok"))
        };
        note(line) || note(line.saturating_sub(1))
    };
    literals(code)
        .into_iter()
        .filter(|(_, text)| text.contains(' '))
        // SQL text is not shown to a user.
        .filter(|(_, text)| {
            let t = text.trim_start();
            !(t.starts_with("SELECT ")
                || t.starts_with("INSERT ")
                || t.starts_with("UPDATE ")
                || t.starts_with("DELETE "))
        })
        .filter(|(_, text)| banned_word(text).is_some())
        .filter(|(line, _)| !exempt(*line))
        .collect()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn ui_words_lint_rejects_internal_words() {
    // Prose with a banned word is reported with its line.
    let bad = "fn f() {\n    eprintln!(\"the roster is behind\");\n}\n";
    assert_eq!(offending(bad), [(2, "the roster is behind".to_string())]);
    for sample in [
        r#"let a = "Your epoch changed";"#,
        r#"let a = "removed by a CUT op";"#,
        r##"let a = r#"a "quoted" beacon age"#;"##,
        r#"let a = "one line \
                    then the seen record";"#,
        r#"let a = "tail\nbinding mismatch";"#,
        "let a = \"Void ops count\";",
        "let a = \"a key_epoch moved\";",
    ] {
        assert_eq!(offending(sample).len(), 1, "{sample}");
    }
    // The line is where the literal starts.
    assert_eq!(
        offending("let a = 1;\nlet b = \"first\n  second held\";\n")[0].0,
        2
    );

    // Allowed: words that merely contain a banned one, "shared"/"sharing",
    // single-token literals, comments, json! bodies, char literals, lifetimes,
    // placeholders, and an annotated literal.
    for ok in [
        r#"let a = "shared servers and sharing a space";"#,
        r#"let a = "cutoff in the executive branch";"#,
        r#"let a = "roster";"#,
        "// the roster is internal\nlet a = 1;",
        "/// the epoch of a domain\nfn f() {}",
        "/* a nested /* epoch */ cut */ fn f() {}",
        r#"let a = json!({"note": "cut and epoch here", "x": [1, 2]}); let b = 1;"#,
        r#"let a = '"'; let b = "fine words";"#,
        "fn f<'a>(x: &'a str) -> &'a str { x }",
        r#"let a = format!("opened {roster} for {basis}");"#,
        r#"let a = format!("{{literal}} text {x}");"#,
        "let a = \"the roster\"; // ui-words: ok internal log line\n",
        "// ui-words: ok internal log line\nlet a = \"the roster\";\n",
        "let a = 1;\n#[cfg(test)]\nmod tests {\n    fn t() { let a = \"the roster\"; }\n}\n",
    ] {
        assert_eq!(offending(ok), Vec::<(usize, String)>::new(), "{ok}");
    }
    // A note two lines up does not exempt.
    assert_eq!(
        offending("// ui-words: ok x\n\nlet a = \"the roster\";\n").len(),
        1
    );
    // A json! call ends at its closing paren: the next literal is checked.
    assert_eq!(
        offending("let a = json!({\"k\": \"cut x\"});\nlet b = \"cut it\";\n").len(),
        1
    );
}

#[test]
fn ui_words_lint_scans_team_client_code() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src/cli/team_cmd"), &mut files);
    for name in ["view", "words", "connect", "status"] {
        files.push(root.join(format!("src/team/{name}.rs")));
    }
    let mut found = Vec::new();
    let mut scanned = 0;
    for file in files {
        // Files of lanes that have not landed yet do not exist.
        let Ok(src) = std::fs::read_to_string(&file) else {
            continue;
        };
        scanned += 1;
        for (line, text) in offending(&src) {
            let rel = file.strip_prefix(root).unwrap_or(&file);
            found.push(format!("{}:{line}: {text}", rel.display()));
        }
    }
    assert!(scanned > 0, "no team client file found to scan");
    assert!(
        found.is_empty(),
        "internal words in user-facing text (reword, or add `// ui-words: ok <why>`):\n{}",
        found.join("\n")
    );
}
