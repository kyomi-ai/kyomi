// SPDX-License-Identifier: AGPL-3.0-or-later

//! Every environment variable Kyomi reads is classified as a secret or as passed
//! through (KYO-1016, design `ACP_DESKTOP_AGENTS.md` §3.2).
//!
//! Local agents are started with the user's environment minus `env_vars::SECRET`, so
//! the list has to be complete. This test reads every Rust source file of the
//! workspace (build scripts, which run at compile time, and the files they `include!`
//! excepted) and fails on:
//!
//! - a `std::env::vars` / `vars_os` call outside `kyomi-core/src/env_vars.rs`;
//! - `EnvName::__new` outside `kyomi-core/src/env_vars.rs`;
//! - an `env_name!` whose argument is not a string literal;
//! - an `env_name!` literal that is not in exactly one of `SECRET` and `PASSED`.
//!
//! (`std::env::var` and `var_os` are banned by the workspace `clippy.toml`.)

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use kyomi_core::env_vars::{PASSED, SECRET};

const FUNNEL: &str = "crates/kyomi-core/src/env_vars.rs";
const THIS_FILE: &str = "crates/kyomi-core/tests/env_vars_classified.rs";
/// The one file allowed to take the whole environment (the desktop's launch snapshot).
const SNAPSHOT_USER: &str = "crates/kyomi-acp/src/env.rs";

/// Directories that hold no workspace source.
const SKIPPED_DIRS: &[&str] = &["target", ".git", "node_modules", "dist", ".claude", "graphify-out"];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if !SKIPPED_DIRS.contains(&name.as_str()) {
                rust_files(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

/// A file's code with `//` comments and `/* */` blocks removed, the byte ranges of its
/// string literals in that code (quotes included), and whether a string literal was left
/// unterminated (which would mean this scanner lost track of the source).
struct Lexed {
    code: String,
    strings: Vec<(usize, usize)>,
    unterminated: bool,
}

fn lex(source: &str) -> Lexed {
    let mut code = String::with_capacity(source.len());
    let mut strings = Vec::new();
    let mut unterminated = false;
    let mut chars = source.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let previous_is_ident =
            code.chars().next_back().is_some_and(|p| p.is_alphanumeric() || p == '_');
        if c == '/' && source[i..].starts_with("//") {
            // Skip to the end of the line, keeping the newline.
            while chars.peek().is_some_and(|&(_, next)| next != '\n') {
                chars.next();
            }
        } else if c == '/' && source[i..].starts_with("/*") {
            let end = source[i + 2..].find("*/").map_or(source.len(), |e| i + 2 + e + 2);
            while chars.peek().is_some_and(|&(at, _)| at < end) {
                chars.next();
            }
        } else if c == '\'' && source[i..].starts_with("'\"'") {
            // The character literal '"' must not open a string.
            code.push_str("'\"'");
            chars.next();
            chars.next();
        } else if let Some((hashes, opener)) =
            raw_string_prefix(&source[i..]).filter(|_| c == 'r' && !previous_is_ident)
        {
            let body_start = i + opener;
            let closer = format!("\"{}", "#".repeat(hashes));
            let (end, open) = source[body_start..]
                .find(&closer)
                .map_or((source.len(), true), |e| (body_start + e + closer.len(), false));
            unterminated |= open;
            let start_in_code = code.len();
            code.push_str(&source[i..end]);
            strings.push((start_in_code, code.len()));
            while chars.peek().is_some_and(|&(at, _)| at < end) {
                chars.next();
            }
        } else if c == '"' {
            let start_in_code = code.len();
            code.push(c);
            let mut closed = false;
            while let Some((_, d)) = chars.next() {
                code.push(d);
                if d == '\\' {
                    if let Some((_, escaped)) = chars.next() {
                        code.push(escaped);
                    }
                } else if d == '"' {
                    closed = true;
                    break;
                }
            }
            unterminated |= !closed;
            strings.push((start_in_code, code.len()));
        } else {
            code.push(c);
        }
    }
    Lexed { code, strings, unterminated }
}

/// For text starting at an `r`: the number of `#`s and the length of the opener when it
/// starts a raw string (`r"`, `r#"`, `r##"`, ...).
fn raw_string_prefix(text: &str) -> Option<(usize, usize)> {
    let rest = text.strip_prefix('r')?;
    let hashes = rest.chars().take_while(|c| *c == '#').count();
    rest[hashes..].starts_with('"').then_some((hashes, 1 + hashes + 1))
}

/// The files a build script `include!`s, relative to it.
fn included_by_build_scripts(files: &[(String, String)]) -> BTreeSet<String> {
    let mut included = BTreeSet::new();
    for (path, source) in files {
        if !(path == "build.rs" || path.ends_with("/build.rs")) {
            continue;
        }
        let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
        let mut rest = lex(source).code;
        while let Some(at) = rest.find("include!(") {
            rest = rest[at + "include!(".len()..].to_string();
            if let Some(literal) = rest.trim_start().strip_prefix('"')
                && let Some(end) = literal.find('"')
            {
                let file = &literal[..end];
                included.insert(if dir.is_empty() { file.to_string() } else { format!("{dir}/{file}") });
            }
        }
    }
    included
}

/// `a :: b` and `a::\n b` as `a::b`, so that a path written with spaces is still found.
fn remove_whitespace_around_paths(code: &str) -> String {
    let mut out = code.to_string();
    while out.contains(" ::") || out.contains(":: ") || out.contains("\n::") || out.contains("::\n") {
        out = out.replace(" ::", "::").replace(":: ", "::").replace("\n::", "::").replace("::\n", "::");
    }
    out
}

fn is_build_script(path: &str) -> bool {
    path == "build.rs" || path.ends_with("/build.rs")
}

/// Every violation in `files` (workspace-relative path, source), one line each.
fn violations(files: &[(String, String)]) -> Vec<String> {
    let skipped = included_by_build_scripts(files);
    let classified_secret: BTreeSet<&str> = SECRET.iter().copied().collect();
    let classified_passed: BTreeSet<&str> = PASSED.iter().copied().collect();
    let mut found = Vec::new();
    for (path, source) in files {
        if path == THIS_FILE || is_build_script(path) || skipped.contains(path) {
            continue;
        }
        let lexed = lex(source);
        if lexed.unterminated {
            found.push(format!("{path}: the scanner lost track of this file's string literals"));
        }
        let code = lexed.code;
        let in_funnel = path == FUNNEL;
        if !in_funnel {
            let compact = remove_whitespace_around_paths(&code);
            for pattern in ["env::vars_os", "env::vars("] {
                if compact.contains(pattern) {
                    found.push(format!("{path}: calls std::{pattern}…; read through kyomi_core::env_vars"));
                }
            }
            // Imports and aliases that would hide the call from the patterns above.
            for statement in compact.split(';').filter(|st| st.trim_start().starts_with("use ")) {
                let imports_std_env = statement.contains("std::env")
                    || statement.contains("core::env::")
                    || statement.contains("core::env as ");
                let imports_env_vars = statement.contains("env_vars");
                let names_vars = statement
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|word| word == "vars" || word == "vars_os");
                if imports_std_env && (names_vars || statement.contains("env as ")) {
                    found.push(format!(
                        "{path}: imports std::env::vars/vars_os or aliases std::env: {}",
                        statement.trim()
                    ));
                }
                if path != SNAPSHOT_USER
                    && imports_env_vars
                    && (names_vars || statement.contains("env_vars as "))
                {
                    found.push(format!(
                        "{path}: imports env_vars::vars_os or aliases env_vars; only {SNAPSHOT_USER} may: {}",
                        statement.trim()
                    ));
                }
                if statement.contains("EnvName as ") {
                    found.push(format!("{path}: aliases EnvName: {}", statement.trim()));
                }
            }
            if compact.contains("__new") {
                found.push(format!("{path}: uses EnvName::__new; write env_name!(\"NAME\")"));
            }
            if path != SNAPSHOT_USER && compact.contains("env_vars::vars_os") {
                found.push(format!(
                    "{path}: calls env_vars::vars_os, which hands over the whole environment; only {SNAPSHOT_USER} may"
                ));
            }
        }
        let strings = lexed.strings;
        let mut offset = 0;
        while let Some(at) = code[offset..].find("env_name!") {
            let start = offset + at;
            offset = start + "env_name!".len();
            // Text inside a string literal (a source-grepping test, a message) is not
            // a use of the macro.
            if strings.iter().any(|&(from, to)| from <= start && start < to) {
                continue;
            }
            let after = &code[offset..];
            // The macro's own definition in the funnel is `macro_rules! env_name {`,
            // which has no `!` after the name, so every match here is a use.
            let literal = after
                .trim_start()
                .strip_prefix('(')
                .map(str::trim_start)
                .and_then(|a| a.strip_prefix('"'))
                .and_then(|a| a.split_once('"'))
                .filter(|(_, tail)| tail.trim_start().starts_with(')'));
            match literal {
                None => found.push(format!(
                    "{path}: env_name! without a plain string literal argument: {}",
                    after.lines().next().unwrap_or("").trim()
                )),
                Some((name, _)) => {
                    let secret = classified_secret.contains(name);
                    let passed = classified_passed.contains(name);
                    match (secret, passed) {
                        (true, false) | (false, true) => {}
                        (false, false) => found.push(format!(
                            "{path}: env_name!(\"{name}\") is in neither SECRET nor PASSED \
                             (kyomi-core/src/env_vars.rs); classify it"
                        )),
                        (true, true) => found.push(format!(
                            "{path}: env_name!(\"{name}\") is in both SECRET and PASSED"
                        )),
                    }
                }
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

fn workspace_sources() -> Vec<(String, String)> {
    let root = workspace_root();
    let mut paths = Vec::new();
    rust_files(&root, &mut paths);
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let relative = path.strip_prefix(&root).expect("under root").to_string_lossy().replace('\\', "/");
            let source = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{relative}: {e}"));
            (relative, source)
        })
        .collect()
}

#[test]
fn every_environment_read_in_the_workspace_is_classified() {
    let files = workspace_sources();
    assert!(
        files.iter().any(|(p, _)| p == FUNNEL) && files.len() > 100,
        "the scan did not find the workspace sources ({} files)",
        files.len()
    );
    let found = violations(&files);
    assert!(found.is_empty(), "unclassified or unfunnelled environment reads:\n{}", found.join("\n"));
}

#[test]
fn the_lists_are_well_formed() {
    for (name, list) in [("SECRET", SECRET), ("PASSED", PASSED)] {
        let mut sorted = list.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted, list, "{name} must be sorted and free of duplicates");
        for entry in list {
            assert!(
                !entry.is_empty()
                    && entry.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && !entry.starts_with(|c: char| c.is_ascii_digit()),
                "{name}: {entry:?} is not a valid variable name"
            );
        }
    }
    let both: Vec<_> = SECRET.iter().filter(|n| PASSED.contains(n)).collect();
    assert!(both.is_empty(), "in both SECRET and PASSED: {both:?}");
    // The names the ticket requires, and the one that must stay readable by agents.
    for required in [
        "DATABASE_URL", "REDIS_URL", "JWT_SECRET_KEY", "ENCRYPTION_KEY", "WORKSPACE_SECRETS_KEY",
        "CONNECT_JWT_PRIVATE_KEY", "VAPID_PRIVATE_KEY", "SLACK_FEEDBACK_WEBHOOK_URL",
        "SMTP_PASSWORD", "SAMPLE_CLICKHOUSE_PASSWORD", "PERSONAL_MCP_OAUTH_CLIENTS_JSON",
        "LLM_API_KEY", "LLM_WATCH_API_KEY", "WEB_SEARCH_API_KEY", "WEB_FETCH_API_KEY",
        "STRIPE_SECRET_KEY", "STRIPE_WEBHOOK_SECRET", "SLACK_CLIENT_SECRET", "SLACK_BOT_TOKEN",
        "SLACK_SIGNING_SECRET", "TRAKKT_API_TOKEN", "GOOGLE_OAUTH_CLIENT_SECRET",
        "MICROSOFT_OAUTH_CLIENT_SECRET", "ANALYTICS_SIGNING_SECRET", "ANALYTICS_CLICKHOUSE_PASSWORD",
    ] {
        assert!(SECRET.contains(&required), "{required} must be classified as a secret");
    }
    assert!(PASSED.contains(&"ANTHROPIC_API_KEY"), "the user's own provider key is passed through");
}

// The scanner itself, on in-memory sources: each rule fires, and the allowed forms do not.

fn one(path: &str, source: &str) -> Vec<String> {
    violations(&[(path.to_string(), source.to_string())])
}

#[test]
fn an_unclassified_name_is_reported() {
    let found = one("crates/x/src/lib.rs", r#"fn f() { let _ = kyomi_core::env_name!("BRAND_NEW_VAR"); }"#);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("BRAND_NEW_VAR") && found[0].contains("neither SECRET nor PASSED"));
}

#[test]
fn a_classified_name_passes() {
    assert!(one("crates/x/src/lib.rs", r#"let a = env_name!("DATABASE_URL"); let b = env_name!( "PATH" );"#).is_empty());
}

#[test]
fn vars_outside_the_funnel_are_reported() {
    for call in ["std::env::vars()", "std::env::vars_os()", "env::vars_os()"] {
        let found = one("crates/x/src/lib.rs", &format!("fn f() {{ let _ = {call}; }}"));
        assert!(!found.is_empty(), "{call} must be reported");
    }
    assert!(one(FUNNEL, "fn f() { let _ = std::env::vars_os(); }").is_empty());
}

#[test]
fn imports_and_aliases_of_the_unfunnelled_readers_are_reported() {
    for source in [
        "use std::env::vars; fn f() { let _ = vars(); }",
        "use std::env::{self, vars_os};",
        "use std::env as e; fn f() { let _ = e::vars(); }",
        "fn f() { let _ = std :: env :: vars(); }",
        "use kyomi_core::env_vars::EnvName as N; fn f() { N::__new(\"X\"); }",
    ] {
        assert!(!one("crates/x/src/lib.rs", source).is_empty(), "{source} must be reported");
    }
    // `vars` as an ordinary word is fine.
    assert!(one("crates/x/src/lib.rs", "fn f(vars: &[u8]) -> usize { vars.len() }").is_empty());
}

#[test]
fn taking_the_whole_environment_is_only_for_the_snapshot() {
    for source in [
        "fn f() { let _ = kyomi_core::env_vars::vars_os(); }",
        "use kyomi_core::env_vars::{self, vars_os};",
        "use crate::env_vars::vars_os;",
        "use crate::env_vars as e; fn f() { let _ = e::vars_os(); }",
    ] {
        assert!(!one("crates/x/src/lib.rs", source).is_empty(), "{source} must be reported");
    }
    assert!(one(SNAPSHOT_USER, "fn f() { let _ = kyomi_core::env_vars::vars_os(); }").is_empty());
    // Importing the module for `EnvName` or `var` is fine.
    assert!(one("crates/x/src/lib.rs", "use kyomi_core::env_vars::{self, EnvName};").is_empty());
    assert!(one("crates/x/src/lib.rs", "use kyomi_core::env_vars::var;").is_empty());
}

#[test]
fn name_construction_outside_the_funnel_is_reported() {
    let found = one("crates/x/src/lib.rs", r#"let n = kyomi_core::env_vars::EnvName::__new("X");"#);
    assert!(found.iter().any(|f| f.contains("EnvName::__new")), "{found:?}");
    assert!(one(FUNNEL, "pub const fn f() { EnvName::__new(\"PATH\"); }").is_empty());
}

#[test]
fn a_non_literal_argument_is_reported() {
    for call in ["env_name!(name)", "env_name!(concat!(\"A\", \"B\"))", "env_name!(\"A\", \"B\")", "env_name!()"] {
        let found = one("crates/x/src/lib.rs", &format!("let n = {call};"));
        assert!(!found.is_empty(), "{call} must be reported");
    }
}

#[test]
fn raw_strings_do_not_confuse_the_scanner() {
    // A raw string with an odd number of quotes, then a real use that must be seen.
    let source = "const A: &str = r#\"say \" hi\"#;\nfn f() { let _ = env_name!(\"BRAND_NEW_VAR\"); }\n";
    let found = one("crates/x/src/lib.rs", source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("BRAND_NEW_VAR"));
    // The macro inside a raw string is text, not a use.
    assert!(one("crates/x/src/lib.rs", "const A: &str = r#\"env_name!(x)\"#;").is_empty());
}

#[test]
fn comments_are_not_code() {
    let source = "// std::env::vars() and env_name!(\"NOT_A_REAL_NAME\")\n/* env_name!(x) */\nfn f() {}\n";
    assert!(one("crates/x/src/lib.rs", source).is_empty());
}

#[test]
fn build_scripts_and_the_files_they_include_are_not_scanned() {
    let files = vec![
        ("crates/x/build.rs".to_string(), "include!(\"support.rs\");\nfn main() { std::env::vars_os(); }".to_string()),
        ("crates/x/support.rs".to_string(), "fn s() { std::env::vars_os(); }".to_string()),
        ("crates/x/src/lib.rs".to_string(), "fn l() {}".to_string()),
    ];
    assert!(violations(&files).is_empty());
    // A file the build script does not include is scanned.
    let mut more = files.clone();
    more.push(("crates/x/other.rs".to_string(), "fn s() { std::env::vars_os(); }".to_string()));
    assert_eq!(violations(&more).len(), 1);
}
