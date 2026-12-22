// SPDX-License-Identifier: AGPL-3.0-or-later

//! Every environment variable Kyomi reads is classified as a secret or as passed
//! through (KYO-1016, design `ACP_DESKTOP_AGENTS.md` §3.2).
//!
//! Local agents are started with the user's environment minus `env_vars::SECRET`, so
//! the list has to be complete. This test reads every Rust source file of the
//! workspace (build scripts, which run at compile time, the files they `include!`, and
//! separate nested workspaces excepted) and fails on:
//!
//! - a `std::env::var`, `var_os`, `vars` or `vars_os` read outside
//!   `kyomi-core/src/env_vars.rs`, including an import, alias or glob that hides it;
//! - `EnvName::__new` outside `kyomi-core/src/env_vars.rs`;
//! - aliasing the `env_name!` macro;
//! - `env_vars::vars_os` outside `crates/kyomi-acp/src/env.rs`;
//! - an `env_name!` whose argument is not a string literal;
//! - an `env_name!` literal that is not in exactly one of `SECRET` and `PASSED`.
//!
//! CI clippy excludes `apps/desktop` and the workspace `clippy.toml` ban is clippy's,
//! so the `var`/`var_os` rule here is what covers the desktop binary too.
//!
//! Macro expansions are not scanned: this is a source-text check, so a macro that
//! generates a reader call from arbitrary tokens is beyond it. Clippy's
//! `disallowed-methods` covers `std::env::var`/`var_os` in the workspace crates CI
//! lints, but it does not ban `vars`/`vars_os`.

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
            if !SKIPPED_DIRS.contains(&name.as_str()) && !is_nested_workspace(&path) {
                rust_files(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

/// A directory with its own `[workspace]` manifest (the MCP chart app, the tokio
/// starvation diagnostic) is not part of this workspace and is not scanned.
fn is_nested_workspace(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("Cargo.toml"))
        .is_ok_and(|manifest| manifest.lines().any(|line| line.trim() == "[workspace]"))
}

/// A file's code with comments removed, the byte ranges of its string literals in that
/// code (quotes included), and whether a string literal was left unterminated (which
/// would mean this scanner lost track of the source).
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
    while let Some(&(i, _)) = chars.peek() {
        let c = source[i..].chars().next().expect("char boundary");
        let previous_is_ident = code.chars().next_back().is_some_and(is_ident_char);
        if c == '/' && source[i..].starts_with("//") {
            // Skip to the end of the line, keeping the newline.
            while chars.peek().is_some_and(|&(_, next)| next != '\n') {
                chars.next();
            }
            // Comments are whitespace: never let the tokens on either side merge.
            code.push(' ');
        } else if c == '/' && source[i..].starts_with("/*") {
            let end = block_comment_end(source, i);
            while chars.peek().is_some_and(|&(at, _)| at < end) {
                chars.next();
            }
            code.push(' ');
        } else if let Some(literal) =
            ["'\"'", "'\\\"'"].into_iter().find(|literal| source[i..].starts_with(literal))
        {
            // A character literal holding a quote must not open a string.
            code.push_str(literal);
            let end = i + literal.len();
            while chars.peek().is_some_and(|&(at, _)| at < end) {
                chars.next();
            }
        } else if let Some((hashes, opener)) = raw_string_start(source, i, previous_is_ident) {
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
            code.push('"');
            chars.next();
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
            chars.next();
        }
    }
    Lexed { code, strings, unterminated }
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Where a `/* ... */` comment that starts at `start` ends, respecting nesting.
fn block_comment_end(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut depth = 1usize;
    let mut i = start + 2;
    while i + 1 < bytes.len() {
        if bytes[i] == b'/' && bytes[i + 1] == b'*' {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    source.len()
}

/// For a raw string that starts at byte `i` (`r"`, `r#"`, `br#"`, `cr#"`, ...): the
/// number of `#`s and the length of the opener. A raw string cannot follow an identifier.
fn raw_string_start(source: &str, i: usize, previous_is_ident: bool) -> Option<(usize, usize)> {
    if previous_is_ident {
        return None;
    }
    let text = &source[i..];
    let prefix_len = if text.starts_with("br") || text.starts_with("cr") {
        2
    } else if text.starts_with('r') {
        1
    } else {
        return None;
    };
    let rest = &text[prefix_len..];
    let hashes = rest.chars().take_while(|c| *c == '#').count();
    rest[hashes..].starts_with('"').then_some((hashes, prefix_len + hashes + 1))
}

/// The code with every string literal's bytes replaced by spaces (same byte length), so
/// text inside strings cannot match a path or an import pattern.
fn masked_code(lexed: &Lexed) -> String {
    let mut bytes = lexed.code.as_bytes().to_vec();
    for &(from, to) in &lexed.strings {
        let end = to.min(bytes.len());
        for byte in &mut bytes[from..end] {
            *byte = b' ';
        }
    }
    String::from_utf8(bytes).expect("replacing string bytes with spaces keeps UTF-8")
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

fn compact_whitespace(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// `r#var` names the same item as `var`, so compare the decoded form.
fn normalize_raw_identifiers(compact: &str) -> String {
    compact.replace("r#", "")
}

fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(is_ident_char) && !after.is_some_and(is_ident_char)
    })
}

/// A path (with no whitespace) as a whole token: `env::var` matches in
/// `std::env::var(…)` but not in `my_env::var` or `env::various`.
fn contains_path_token(compact: &str, token: &str) -> bool {
    compact.match_indices(token).any(|(at, _)| {
        let before = compact[..at].chars().next_back();
        let after = compact[at + token.len()..].chars().next();
        !before.is_some_and(is_ident_char) && !after.is_some_and(is_ident_char)
    })
}

/// Whether `word` is followed by the keyword `as` (an alias import).
fn aliases_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        if before.is_some_and(is_ident_char) || after.is_some_and(is_ident_char) {
            return false;
        }
        let rest = text[at + word.len()..].trim_start();
        rest.strip_prefix("as")
            .is_some_and(|after_as| !after_as.chars().next().is_some_and(is_ident_char))
    })
}

struct Import<'a> {
    body: &'a str,
    public: bool,
}

/// The item trees of every `use` declaration, with strings and comments already removed,
/// so `pub use`, attributed uses, block-local uses and the brace/no-space spellings are
/// all included.
fn import_bodies(masked: &str) -> Vec<Import<'_>> {
    let mut imports = Vec::new();
    let mut search = 0;
    while let Some(relative) = masked[search..].find("use") {
        let at = search + relative;
        let end = at + "use".len();
        let before = masked[..at].chars().next_back();
        let after = masked[end..].chars().next();
        let is_import = !is_raw_identifier(masked, at)
            && !before.is_some_and(is_ident_char)
            && after.is_some_and(|c| c.is_whitespace() || c == '{' || c == ':');
        if is_import && let Some(semi) = masked[end..].find(';') {
            let mut start = at;
            while let Some(c) = masked[..start].chars().next_back() {
                if matches!(c, ';' | '{' | '}') {
                    break;
                }
                start -= c.len_utf8();
            }
            let prefix = &masked[start..at];
            imports.push(Import {
                body: masked[end..end + semi].trim(),
                public: has_word(prefix, "pub"),
            });
            search = end + semi + 1;
        } else {
            search = end;
        }
    }
    imports
}

/// `r#word` is a raw identifier named `word`, not the keyword.
fn is_raw_identifier(masked: &str, at: usize) -> bool {
    at >= 2 && masked[..at].ends_with("r#")
}

/// The item of every `extern crate` declaration, e.g. `std as s`.
fn extern_crate_bodies(masked: &str) -> Vec<&str> {
    let mut bodies = Vec::new();
    let mut search = 0;
    while let Some(relative) = masked[search..].find("extern") {
        let at = search + relative;
        let end = at + "extern".len();
        let before = masked[..at].chars().next_back();
        let after = masked[end..].chars().next();
        let is_extern = !is_raw_identifier(masked, at)
            && !before.is_some_and(is_ident_char)
            && after.is_some_and(|c| c.is_whitespace());
        if is_extern {
            let rest = masked[end..].trim_start();
            if let Some(after_crate) = rest.strip_prefix("crate")
                && after_crate.chars().next().is_some_and(|c| c.is_whitespace() || c == ';')
                && let Some(semi) = after_crate.find(';')
            {
                bodies.push(after_crate[..semi].trim());
                search = end + (masked[end..].len() - rest.len()) + "crate".len() + semi + 1;
                continue;
            }
        }
        search = end;
    }
    bodies
}

fn import_line(import: &str) -> String {
    import.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The plain-string argument of an `env_name!` invocation (any macro delimiter,
/// ordinary or raw string literal), if it is exactly one string literal.
fn env_name_macro_arg(after: &str) -> Option<&str> {
    let s = after.trim_start();
    let close = match s.chars().next()? {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        _ => return None,
    };
    let inner = s[1..].trim_start();
    if let Some(rest) = inner.strip_prefix('"') {
        let (name, tail) = rest.split_once('"')?;
        return tail.trim_start().starts_with(close).then_some(name);
    }
    let rest = inner.strip_prefix('r')?;
    let hashes = rest.chars().take_while(|c| *c == '#').count();
    let body = rest[hashes..].strip_prefix('"')?;
    let closer = format!("\"{}", "#".repeat(hashes));
    let end = body.find(&closer)?;
    let tail = &body[end + closer.len()..];
    tail.trim_start().starts_with(close).then_some(&body[..end])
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
        let masked = masked_code(&lexed);
        let code = lexed.code;
        let in_funnel = path == FUNNEL;
        let compact = normalize_raw_identifiers(&compact_whitespace(&masked));
        if !in_funnel {
            for (token, label) in [
                ("env::vars_os", "vars_os"),
                ("env::vars", "vars"),
                ("env::var_os", "var_os"),
                ("env::var", "var"),
            ] {
                if contains_path_token(&compact, token) {
                    found.push(format!(
                        "{path}: calls std::env::{label}…; read through kyomi_core::env_vars"
                    ));
                }
            }
            for import in import_bodies(&masked) {
                let body = import.body;
                let decoded = body.replace("r#", "");
                let compact_import = compact_whitespace(&decoded);
                let imports_reader = ["var", "var_os", "vars", "vars_os"]
                    .iter()
                    .any(|word| has_word(&decoded, word));
                let mentions_env = has_word(&decoded, "env");
                let aliases_env = aliases_word(&decoded, "env");
                let aliases_self = aliases_word(&decoded, "self");
                let aliases_std_module = aliases_word(&decoded, "std")
                    || aliases_word(&decoded, "core")
                    || compact_import.contains("std::{selfas")
                    || compact_import.contains("std::selfas")
                    || compact_import.contains("core::{selfas")
                    || compact_import.contains("core::selfas");
                let glob = decoded.contains('*');
                if imports_reader {
                    found.push(format!(
                        "{path}: imports an environment reader name (keep reads qualified \
                         through kyomi_core::env_vars): {}",
                        import_line(body)
                    ));
                }
                if aliases_env || aliases_std_module || (mentions_env && (aliases_self || glob)) {
                    found.push(format!(
                        "{path}: aliases or globs an env/std module: {}",
                        import_line(body)
                    ));
                }
                if import.public
                    && (mentions_env
                        || has_word(&decoded, "env_vars")
                        || has_word(&decoded, "env_name")
                        || imports_reader)
                {
                    found.push(format!(
                        "{path}: publicly re-exports env access: {}",
                        import_line(body)
                    ));
                }
                if path != SNAPSHOT_USER
                    && has_word(&decoded, "env_vars")
                    && (has_word(&decoded, "vars_os")
                        || aliases_word(&decoded, "env_vars")
                        || aliases_word(&decoded, "self")
                        || glob)
                {
                    found.push(format!(
                        "{path}: imports env_vars::vars_os or aliases/globs env_vars; \
                         only {SNAPSHOT_USER} may: {}",
                        import_line(body)
                    ));
                }
                if aliases_word(&decoded, "EnvName") {
                    found.push(format!("{path}: aliases EnvName: {}", import_line(body)));
                }
                if aliases_word(&decoded, "env_name") {
                    found.push(format!(
                        "{path}: aliases the env_name! macro: {}",
                        import_line(body)
                    ));
                }
            }
            for body in extern_crate_bodies(&masked) {
                let decoded = body.replace("r#", "");
                if aliases_word(&decoded, "std")
                    || aliases_word(&decoded, "core")
                    || aliases_word(&decoded, "env")
                {
                    found.push(format!(
                        "{path}: aliases std/core/env through extern crate: {}",
                        import_line(body)
                    ));
                }
            }
            if has_word(&compact, "__new") {
                found.push(format!("{path}: uses EnvName::__new; write env_name!(\"NAME\")"));
            }
            if path != SNAPSHOT_USER && contains_path_token(&compact, "env_vars::vars_os") {
                found.push(format!(
                    "{path}: calls env_vars::vars_os, which hands over the whole environment; \
                     only {SNAPSHOT_USER} may"
                ));
            }
        }
        for (at, _) in masked.match_indices("env_name") {
            let before = masked[..at].chars().next_back();
            let after_name = &masked[at + "env_name".len()..];
            let after_name_char = after_name.chars().next();
            if before.is_some_and(is_ident_char) || after_name_char.is_some_and(is_ident_char) {
                continue;
            }
            let trimmed = after_name.trim_start();
            if !trimmed.starts_with('!') {
                continue;
            }
            let bang_end = at + "env_name".len() + (after_name.len() - trimmed.len()) + 1;
            let after = &code[bang_end..];
            // The macro's own definition in the funnel is `macro_rules! env_name {`,
            // which has no `!` after the name, so every match here is a use.
            match env_name_macro_arg(after) {
                None => found.push(format!(
                    "{path}: env_name! without a plain string literal argument: {}",
                    after.lines().next().unwrap_or("").trim()
                )),
                Some(name) => {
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
        "SMTP_PASSWORD", "SAMPLE_CLICKHOUSE_PASSWORD", "MCP_CONNECTION_OAUTH_CLIENTS_JSON",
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
    assert!(
        one(
            "crates/x/src/lib.rs",
            r##"let a = env_name!("DATABASE_URL"); let b = env_name!( "PATH" );
let c = env_name!["PATH"]; let d = env_name!{"PATH"};
let e = env_name!(r"PATH"); let f = env_name!(r#"DATABASE_URL"#);"##
        )
        .is_empty()
    );
}

#[test]
fn env_reads_outside_the_funnel_are_reported() {
    for call in [
        "std::env::vars()",
        "std::env::vars_os()",
        "env::vars_os()",
        "std::env::var(\"X\")",
        "std::env::var_os(\"X\")",
        "std::env::vars ()",
        "std :: env :: var (\"X\")",
    ] {
        let found = one("crates/x/src/lib.rs", &format!("fn f() {{ let _ = {call}; }}"));
        assert!(!found.is_empty(), "{call} must be reported");
    }
    // CI clippy excludes kyomi-desktop, so the scan must cover apps/desktop itself.
    let desktop = one("apps/desktop/src/main.rs", "fn f() { let _ = std::env::var(\"NEW_VAR\"); }");
    assert!(!desktop.is_empty(), "apps/desktop/src/main.rs must be reported");
    for call in ["std::env::vars()", "std::env::vars_os()", "std::env::var(\"X\")", "std::env::var_os(\"X\")"] {
        assert!(one(FUNNEL, &format!("fn f() {{ let _ = {call}; }}")).is_empty(), "{call} in the funnel");
    }
    // Paths in strings and comments are not reads.
    for source in [
        "const A: &str = \"std::env::vars()\";",
        "const A: &str = \"std::env::var(\\\"X\\\")\";",
        "// std::env::vars() std::env::var(\"X\")",
        "/* std::env::var_os(\"X\") */",
    ] {
        assert!(one("crates/x/src/lib.rs", source).is_empty(), "{source}");
    }
}

#[test]
fn imports_and_aliases_of_the_unfunnelled_readers_are_reported() {
    for source in [
        "use std::env::vars; fn f() { let _ = vars(); }",
        "use std::env::{self, vars_os};",
        "use std::env as e; fn f() { let _ = e::vars(); }",
        "fn f() { let _ = std :: env :: vars (); }",
        "use std::env::{self as e}; fn f() { let _ = e::vars_os(); }",
        "use std::env::*; fn f() { let _ = vars_os(); }",
        "#[cfg(unix)] use std::env::{self, vars_os};",
        "pub use std::env::{self, vars_os};",
        "use std::{env as e}; fn f() { let _ = e::var(\"X\"); }",
        "use std::env::var;",
        "use std::env::var_os as read;",
        "use kyomi_core::env_vars::EnvName as N; fn f() { N::__new(\"X\"); }",
        "use kyomi_core::env_vars::var;",
        "use kyomi_core::env_vars::{var as read};",
        // No whitespace after `use`, and std/core alias chains.
        "use{std::env::vars}; fn f() { let _ = vars(); }",
        "use{std::env::{self as e}}; fn f() { let _ = e::vars_os(); }",
        "pub use{std::env::vars};",
        "use::std::env::vars; fn f() { let _ = vars(); }",
        "use std as s; use s::env as e; fn f() { let _ = e::vars_os(); }",
        "use std as s; use s::env::vars_os; fn f() { let _ = vars_os(); }",
        "pub use std::env; use crate::other::env as e; fn f() { let _ = e::vars_os(); }",
        "use std::*; fn f() { let _ = env::vars(); }",
        "pub use kyomi_core::env_name;",
        // Readers reached through crate/super/self or braced paths.
        "use std::env; mod m { use crate::env::{vars_os}; fn dump(){ let _ = vars_os(); } }",
        "use std::env; mod m { use crate::env::vars; fn dump(){ let _ = vars(); } }",
        "use std::env; mod m { use super::env::{var}; fn dump(){ let _ = var(\"X\"); } }",
        "use std::env; mod m { use self::env::vars_os; fn dump(){ let _ = vars_os(); } }",
        "use std::env; mod m { use crate::env::*; }",
        "use crate::env::{vars_os as v};",
        // Env module aliases/globs reached without std in the same import.
        "use std::env; mod m { use crate::env::{self as e}; fn dump(){ let _ = e::vars_os(); } }",
        "mod m { use crate::r#env::{self as e}; fn dump(){ let _ = e::vars_os(); } }",
        "use crate::env as e; fn f() { let _ = e::vars_os(); }",
        "use crate::env::*; fn f() { let _ = vars_os(); }",
        // extern crate alias chains.
        "extern crate std as s; use crate::s::env::{vars_os}; fn dump(){ let _ = vars_os(); }",
        "extern crate std as s; use crate::s::env::{self as e}; fn dump(){ let _ = e::vars_os(); }",
        "extern crate core as c;",
        // Raw identifiers name the same items.
        "fn f() { let _ = std::env::r#var(\"X\"); }",
        "fn f() { let _ = std::env::r#vars_os(); }",
        "fn f() { let _ = kyomi_core::env_vars::r#vars_os(); }",
        "use std::env::r#var;",
    ] {
        assert!(!one("crates/x/src/lib.rs", source).is_empty(), "{source} must be reported");
    }
    // `vars` as an ordinary word, raw identifiers named `use`, normal std imports and
    // importing std::env for set_var are fine.
    for source in [
        "fn f(vars: &[u8]) -> usize { vars.len() }",
        "fn f() { let r#use = 1; let _ = r#use; }",
        "use std::collections::*;",
        "use std::collections::{self as collections};",
        "pub use std::collections::HashMap;",
        "use kyomi_acp::env::{AgentBaseEnv, UserEnv};",
        "use std::env; fn f() { std::env::set_var(\"A\", \"B\"); }",
    ] {
        assert!(one("crates/x/src/lib.rs", source).is_empty(), "{source} must be allowed");
    }
}

#[test]
fn comments_are_token_separators_not_glue() {
    for source in [
        "use kyomi_core::env_name/*c*/as n; fn f() { let _ = kyomi_core::env_vars::var(n!(\"NEW_VAR\")); }",
        "use std::env::{self/*c*/as e}; fn f() { let _ = e::vars_os(); }",
        "use kyomi_core::env_vars/*c*/as e; fn f() { let _ = e::vars_os(); }",
        "pub/*c*/use std::env::vars; fn f() { let _ = vars(); }",
        "fn f() { let _ = std::env/*c*/::vars_os(); }",
        "fn f() { let _ = env_name/*c*/!(name); }",
    ] {
        assert!(!one("crates/x/src/lib.rs", source).is_empty(), "{source} must be reported");
    }
    assert!(one("crates/x/src/lib.rs", "/* note */ let a = 1; // tail\nlet b = 2;").is_empty());
}

#[test]
fn aliasing_the_env_name_macro_is_reported() {
    for source in [
        "use kyomi_core::env_name as n; fn f() { let _ = kyomi_core::env_vars::var(n!(\"NEW_ASSET_VAR\")); }",
        "pub use kyomi_core::{env_name as n};",
        "use kyomi_core::env_name as _;",
    ] {
        assert!(!one("crates/x/src/lib.rs", source).is_empty(), "{source} must be reported");
    }
    // Importing it by name is fine; every use is still scanned.
    assert!(
        one(
            "crates/x/src/lib.rs",
            "use kyomi_core::env_name; fn f() { let _ = env_name!(\"DATABASE_URL\"); }"
        )
        .is_empty()
    );
}

#[test]
fn taking_the_whole_environment_is_only_for_the_snapshot() {
    for source in [
        "fn f() { let _ = kyomi_core::env_vars::vars_os(); }",
        "use kyomi_core::env_vars::{self, vars_os};",
        "use crate::env_vars::vars_os;",
        "use crate::env_vars as e; fn f() { let _ = e::vars_os(); }",
        "use kyomi_core::env_vars::{self as e}; fn f() { let _ = e::vars_os(); }",
        "use kyomi_core::env_vars::*; fn f() { let _ = vars_os(); }",
    ] {
        assert!(!one("crates/x/src/lib.rs", source).is_empty(), "{source} must be reported");
    }
    assert!(one(SNAPSHOT_USER, "fn f() { let _ = kyomi_core::env_vars::vars_os(); }").is_empty());
    assert!(one(SNAPSHOT_USER, "fn f() { let _ = kyomi_core::env_vars::r#vars_os(); }").is_empty());
    // Importing the module for `EnvName` is fine; reader imports are rejected above
    // (reads stay qualified: kyomi_core::env_vars::var(kyomi_core::env_name!(...))).
    assert!(one("crates/x/src/lib.rs", "use kyomi_core::env_vars::{self, EnvName};").is_empty());
}

#[test]
fn name_construction_outside_the_funnel_is_reported() {
    let found = one("crates/x/src/lib.rs", r#"let n = kyomi_core::env_vars::EnvName::__new("X");"#);
    assert!(found.iter().any(|f| f.contains("EnvName::__new")), "{found:?}");
    assert!(one(FUNNEL, "pub const fn f() { EnvName::__new(\"PATH\"); }").is_empty());
    assert!(one("crates/x/src/lib.rs", "const A: &str = \"EnvName::__new\";").is_empty());
}

#[test]
fn a_non_literal_argument_is_reported() {
    for call in [
        "env_name!(name)",
        "env_name!(concat!(\"A\", \"B\"))",
        "env_name!(\"A\", \"B\")",
        "env_name!()",
        "env_name !(name)",
        "env_name![name]",
        "env_name!{name}",
    ] {
        let found = one("crates/x/src/lib.rs", &format!("let n = {call};"));
        assert!(!found.is_empty(), "{call} must be reported");
    }
}

#[test]
fn raw_strings_do_not_confuse_the_scanner() {
    // Raw, byte-raw and C-raw strings with an odd number of quotes, then a real use
    // that must still be seen.
    for source in [
        "const A: &str = r#\"say \" hi\"#;\nfn f() { let _ = env_name!(\"BRAND_NEW_VAR\"); }\n",
        "const A: &[u8] = br#\"say \" hi\"#;\nfn f() { let _ = env_name!(\"BRAND_NEW_VAR\"); }\n",
        "const A: &CStr = cr#\"say \" hi\"#;\nfn f() { let _ = env_name!(\"BRAND_NEW_VAR\"); }\n",
    ] {
        let found = one("crates/x/src/lib.rs", source);
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert!(found[0].contains("BRAND_NEW_VAR"));
    }
    // Macros, paths and names inside raw strings are text, not code.
    for source in [
        "const A: &str = r#\"env_name!(x)\"#;",
        "const A: &[u8] = br#\"env_name!(x) say \" hi\"#;",
        "const A: &CStr = cr#\"std::env::vars() say \" hi\"#;",
    ] {
        assert!(one("crates/x/src/lib.rs", source).is_empty(), "{source}");
    }
}

#[test]
fn comments_are_not_code() {
    let source = "// std::env::vars() and env_name!(\"NOT_A_REAL_NAME\")\n/* env_name!(x) */\n/* outer /* inner std::env::var(\"X\") env_name!(x) */ still */\nfn f() {}\n";
    assert!(one("crates/x/src/lib.rs", source).is_empty());
}

#[test]
fn separate_nested_workspaces_are_not_scanned() {
    let files = workspace_sources();
    assert!(
        files.iter().any(|(path, _)| path == "apps/desktop/src/main.rs"),
        "apps/desktop must be in the scanned workspace"
    );
    assert!(
        !files.iter().any(|(path, _)| path.starts_with("scripts/tokio-starvation/")),
        "the separate tokio-starvation workspace is not scanned"
    );
    assert!(
        !files.iter().any(|(path, _)| path.starts_with("apps/mcp-chart-app-wasm/")),
        "the separate MCP chart app workspace is not scanned"
    );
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
