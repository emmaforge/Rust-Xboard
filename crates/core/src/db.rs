use std::time::Duration;

use sqlx::Connection as _;
use sqlx::postgres::{PgPool, PgPoolOptions};
use tracing::{info, warn};

use crate::config::EnvConfig;
use crate::error::AppResult;

/// Initializes the shared PostgreSQL connection pool with production timeouts,
/// connection health verification (`test_before_acquire`), and statement/idle-in-tx guards.
pub async fn create_pg_pool(config: &EnvConfig) -> AppResult<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(config.database_max_connections)
        .min_connections(config.database_min_connections)
        .acquire_timeout(Duration::from_secs(10))
        .idle_timeout(Duration::from_secs(600))
        .max_lifetime(Duration::from_secs(1800))
        .test_before_acquire(true)
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::raw_sql(
                    "SET application_name = 'xboard-rust'; \
                     SET statement_timeout = '25s'; \
                     SET idle_in_transaction_session_timeout = '30s';",
                )
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .connect(&config.database_url)
        .await?;

    info!(
        max_connections = config.database_max_connections,
        min_connections = config.database_min_connections,
        "PostgreSQL connection pool initialized"
    );

    Ok(pool)
}

/// M20: migration statement timeout, seconds. Default 600 (was a
/// hard-coded 120, which a large-table index/validate migration can
/// legitimately exceed -- and a timed-out migration at startup means
/// the service refuses to start). Override with
/// `MIGRATION_STATEMENT_TIMEOUT_SECS` (30..=86400; `0` disables the
/// timeout entirely, for a supervised one-off run only). An
/// unparsable value is a startup error, never a silent default (M54).
pub fn migration_statement_timeout_secs() -> AppResult<u64> {
    match std::env::var("MIGRATION_STATEMENT_TIMEOUT_SECS") {
        Ok(v) if !v.trim().is_empty() => {
            let n: u64 = v.trim().parse().map_err(|_| {
                anyhow::anyhow!(
                    "environment variable MIGRATION_STATEMENT_TIMEOUT_SECS={v:?} is not a valid number"
                )
            })?;
            if n != 0 && !(30..=86_400).contains(&n) {
                return Err(anyhow::anyhow!(
                    "MIGRATION_STATEMENT_TIMEOUT_SECS must be 0 (disabled) or 30..=86400, got {n}"
                )
                .into());
            }
            Ok(n)
        }
        _ => Ok(600),
    }
}

/// M20: how long a migration statement may queue for a table lock
/// before failing fast instead of piling up behind live traffic.
/// `MIGRATION_LOCK_TIMEOUT_SECS`, default 30, 0 disables.
pub fn migration_lock_timeout_secs() -> AppResult<u64> {
    match std::env::var("MIGRATION_LOCK_TIMEOUT_SECS") {
        Ok(v) if !v.trim().is_empty() => {
            let n: u64 = v.trim().parse().map_err(|_| {
                anyhow::anyhow!(
                    "environment variable MIGRATION_LOCK_TIMEOUT_SECS={v:?} is not a valid number"
                )
            })?;
            if n > 3600 {
                return Err(anyhow::anyhow!(
                    "MIGRATION_LOCK_TIMEOUT_SECS must be 0..=3600, got {n}"
                )
                .into());
            }
            Ok(n)
        }
        _ => Ok(30),
    }
}

/// Initializes a short-lived minimal PostgreSQL connection pool dedicated to startup migrations.
pub async fn create_migration_pg_pool(migration_url: &str) -> AppResult<PgPool> {
    let statement_timeout = migration_statement_timeout_secs()?;
    let lock_timeout = migration_lock_timeout_secs()?;
    if statement_timeout == 0 {
        warn!("migration statement_timeout DISABLED via MIGRATION_STATEMENT_TIMEOUT_SECS=0");
    }
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(10))
        .test_before_acquire(true)
        .after_connect(move |conn, _meta| {
            Box::pin(async move {
                // Values are validated u64s above, never raw env text.
                let sql = format!(
                    "SET application_name = 'xboard-rust-migrator'; \
                     SET statement_timeout = '{statement_timeout}s'; \
                     SET lock_timeout = '{lock_timeout}s'; \
                     SET idle_in_transaction_session_timeout = '0';"
                );
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str()))
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect(migration_url)
        .await?;
    Ok(pool)
}

/// The migration version that never shipped in this fork's history
/// (M21): `20261201000006` is absent from `migrations/` (00005 is
/// followed by 00007). No environment is known to have applied it,
/// but a database that somehow did would previously refuse to start
/// with sqlx `VersionMissing`. `run_migrations` now sets
/// `ignore_missing` and warns loudly about any applied-but-unknown
/// version instead of bricking the panel; see
/// docs/migration-operations.md for the verification query.
pub const KNOWN_MISSING_MIGRATION_VERSION: i64 = 20261201000006;

/// R3 D3-L8: strict env-flag parsing. The old
/// `matches!(v, "1" | "true" | "yes")` silently read `TRUE`,
/// `on`, or a typo as false — for MIGRATION_REQUIRE_BACKUP_CONFIRM
/// that is fail-OPEN (the backup gate the operator thought they
/// enabled was off). Recognised spellings parse case-insensitively;
/// anything else is `None` (garbage) and each caller picks its
/// fail-closed side, with a warning naming the variable.
pub fn parse_env_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" | "" => Some(false),
        _ => None,
    }
}

/// Round-7 F7-P0-1: the rollback acceptance marker file, read
/// DIRECTLY by `run_migrations` -- not only via the migrate unit's
/// EnvironmentFile. A pure self-update chain never reinstalls
/// /etc units, so an old unit without the EnvironmentFile line
/// would never load the marker and rollback would brick the panel;
/// direct reads also cover `__run-migrations` run by hand and the
/// updater's forward migration step. Path derivation mirrors
/// UpdateCliConfig/install.sh: `$XBOARD_INSTALL_ROOT/data/
/// migrate-allow-unknown.env`, else `<exe>/../../data/...`, else
/// `./data/...` (manual run from the install root).
/// `MIGRATION_ALLOW_UNKNOWN_FILE` overrides the path explicitly.
/// Only a regular non-symlink file counts, last assignment wins
/// (systemd EnvironmentFile semantics), garbage = fail-closed.
pub fn migrate_allow_unknown_marker_path() -> std::path::PathBuf {
    if let Ok(v) = std::env::var("MIGRATION_ALLOW_UNKNOWN_FILE")
        && !v.trim().is_empty()
    {
        return std::path::PathBuf::from(v.trim());
    }
    if let Ok(v) = std::env::var("XBOARD_INSTALL_ROOT")
        && !v.trim().is_empty()
    {
        return std::path::PathBuf::from(v.trim())
            .join("data")
            .join("migrate-allow-unknown.env");
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin_dir) = exe.parent()
        && bin_dir.file_name().is_some_and(|n| n == "bin")
        && let Some(root) = bin_dir.parent()
    {
        // Round-8 F8-P2-2: an installed binary lives in <root>/bin/,
        // so the marker path is deterministic whether or not the
        // file exists yet. The old exists()-gated derivation fell
        // through to ./data/ (cwd-relative), where a stray marker
        // from another install/test tree could be honoured.
        return root.join("data").join("migrate-allow-unknown.env");
    }
    std::path::PathBuf::from("data").join("migrate-allow-unknown.env")
}

pub fn parse_migrate_allow_unknown_marker(text: &str) -> bool {
    // Round-8 F8-P2-2: trailing " # comment" tolerated in
    // parse_env_file_flag; garbage fails closed.
    parse_env_file_flag(text) == Some(true)
}

/// Round-8 F8-P2-1/P2-2: parsed acceptance state for status
/// surfaces -- reports whether unknown-applied is ACTUALLY accepted
/// (env flag or a parseable marker), not mere file existence, and
/// whether the legacy systemd drop-in (a second acceptance source
/// only root/install.sh can remove) is still in place.
pub fn migrate_allow_unknown_accepted() -> bool {
    env_flag("MIGRATION_ALLOW_UNKNOWN_APPLIED") == Some(true)
        || migrate_allow_unknown_marker_allows()
        || legacy_migrate_dropin_present()
}

/// Round-9 F9-P1-2 + round-10 F10-P1-2 + round-11 F11-P1-2:
/// parse unit x verb grants from polkit rule text.
///
/// SELECTION (round 11, recorded per audit): whitelist
/// fail-closed, NOT asking polkit itself and NOT another round
/// of per-shape patches. Four rounds of text parsing chasing JS
/// semantics (substring -> pairing -> three-piece -> semantic
/// layer: negation, dead code, return order, OR cross-product,
/// swapped lookup bindings all false-greened) proved the
/// approach. Asking polkit (pkcheck/CheckAuthorization) was
/// rejected: it needs an external binary/D-Bus from the API and
/// updater processes, can block on an auth agent, and answers
/// for the calling subject rather than modelling the xboard
/// identity + unit/verb details this check needs. So: only the
/// shipped canonical shape is recognized -- one
/// `polkit.addRule(function(action, subject) {...})`, an outer
/// if requiring exactly the manage-units action + xboard user,
/// `var unit/verb = action.lookup(...)` bindings, inner ifs of
/// exactly `unit == U && (verb == a || ...)` whose body is
/// exactly `return polkit.Result.YES;` (optional
/// `polkit.log("...");` statements tolerated). ANY unmodelled
/// construct (negation, false/true, else, other identifiers,
/// other returns, reassignment, operators beyond ==/&&/||)
/// makes the whole file unverified: grants nothing, the stale
/// warning fires. False warning over false assurance, always.
/// Never panics on arbitrary input (non-ASCII included).
pub fn polkit_grants(text: &str) -> Vec<(String, Vec<String>)> {
    let code = strip_js_comments(text);
    if !polkit_whitelist_ok(&code) {
        return Vec::new();
    }
    let blocks = js_if_blocks(&code);
    // Classify every if; any unmodelled condition unverifies all.
    let mut outer: Option<&JsIfBlock> = None;
    let mut inners: Vec<(&JsIfBlock, String, Vec<String>)> = Vec::new();
    for block in &blocks {
        match polkit_parse_cond(&block.cond) {
            PolkitCond::Outer => {
                if outer.is_some() {
                    return Vec::new();
                }
                outer = Some(block);
            }
            PolkitCond::Inner(unit, verbs) => inners.push((block, unit, verbs)),
            PolkitCond::Invalid => return Vec::new(),
        }
    }
    let Some(outer) = outer else {
        return Vec::new();
    };
    if inners.is_empty() {
        return Vec::new();
    }
    // Inner ifs must live inside the outer body; their bodies
    // must be exactly [log;]* return YES;.
    let mut grants: Vec<(String, Vec<String>)> = Vec::new();
    for (block, unit, verbs) in &inners {
        if !(outer.body_start <= block.start && block.start < outer.body_end) {
            return Vec::new();
        }
        let body = &code[block.body_start..block.body_end];
        if !polkit_body_is_return_yes(body) {
            return Vec::new();
        }
        match grants.iter_mut().find(|(u, _)| u == unit) {
            Some((_, vs)) => {
                for v in verbs {
                    if !vs.contains(v) {
                        vs.push(v.clone());
                    }
                }
            }
            None => grants.push((unit.clone(), verbs.clone())),
        }
    }
    // Outer body residual: lookup decls + inner ifs + logs only.
    // Round-12 F12-P1-1: both lookup declarations must appear
    // BEFORE the first inner if -- `var` hoists the name but the
    // value is undefined at the inner test, so a declaration
    // moved after the inners makes polkit deny while the old
    // residual count still verified the file.
    let mut spans: Vec<(usize, usize)> = inners
        .iter()
        .map(|(b, _, _)| (b.start, (b.body_end + 1).min(code.len())))
        .collect();
    spans.sort();
    let first_inner = spans[0].0;
    if !polkit_residual_ok(&code[outer.body_start..first_inner], true) {
        return Vec::new();
    }
    let mut residual = String::new();
    let mut cursor = first_inner;
    for (a, b) in spans {
        if a < cursor {
            return Vec::new();
        }
        residual.push_str(&code[cursor..a]);
        cursor = b;
    }
    residual.push_str(&code[cursor..outer.body_end]);
    if !polkit_residual_ok(&residual, false) {
        return Vec::new();
    }
    // Function-body residual outside the outer if: logs only.
    let Some(fn_open) = code.find('{') else {
        return Vec::new();
    };
    let Some(fn_close) = js_matching(&code, fn_open, b'{', b'}') else {
        return Vec::new();
    };
    if !(fn_open < outer.start && outer.body_end < fn_close) {
        return Vec::new();
    }
    let mut residual = String::new();
    residual.push_str(&code[fn_open + 1..outer.start]);
    residual.push_str(&code[(outer.body_end + 1).min(fn_close)..fn_close]);
    if !polkit_residual_ok(&residual, false) {
        return Vec::new();
    }
    grants
}

enum PolkitCond {
    Outer,
    Inner(String, Vec<String>),
    Invalid,
}

/// Split on a top-level (paren depth 0, outside strings) operator.
fn polkit_split_top<'a>(text: &'a str, op: &str) -> Vec<&'a str> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {
                    if depth == 0 && text[i..].starts_with(op) {
                        parts.push(&text[start..i]);
                        i += op.len();
                        start = i;
                        continue;
                    }
                }
            },
        }
        i += 1;
    }
    parts.push(&text[start..]);
    parts
}

/// Parse `ident == "value"` / `"value" == ident` as a whole term.
fn polkit_parse_comparison(term: &str) -> Option<(String, String)> {
    let term = term.trim();
    // Strip one pair of wrapping parens if balanced around all.
    let term = if term.starts_with('(') && term.ends_with(')') {
        let inner = &term[1..term.len() - 1];
        if polkit_split_top(inner, "||").len() == 1 && polkit_split_top(inner, "&&").len() == 1 {
            inner.trim()
        } else {
            term
        }
    } else {
        term
    };
    for op in ["===", "=="] {
        let parts = polkit_split_top(term, op);
        if parts.len() == 2 {
            let (a, b) = (parts[0].trim(), parts[1].trim());
            let ident_ok = |s: &str| matches!(s, "subject.user" | "action.id" | "unit" | "verb");
            let string_ok = |s: &str| -> Option<String> {
                let (v, end) = js_string_at(s, 0)?;
                if s[end..].trim().is_empty() {
                    Some(v)
                } else {
                    None
                }
            };
            if ident_ok(a) {
                return string_ok(b).map(|v| (a.to_string(), v));
            }
            if ident_ok(b) {
                return string_ok(a).map(|v| (b.to_string(), v));
            }
            return None;
        }
    }
    None
}

fn polkit_parse_cond(cond: &str) -> PolkitCond {
    let terms = polkit_split_top(cond, "&&");
    if terms.len() != 2 {
        return PolkitCond::Invalid;
    }
    let mut comparisons: Vec<(String, String)> = Vec::new();
    let mut verb_group: Option<Vec<String>> = None;
    for term in &terms {
        let t = term.trim();
        if t.starts_with('(') && t.ends_with(')') {
            let inner = &t[1..t.len() - 1];
            let ors = polkit_split_top(inner, "||");
            if ors.len() > 1 || inner.contains("||") {
                let mut verbs = Vec::new();
                for part in ors {
                    match polkit_parse_comparison(part) {
                        Some((id, v)) if id == "verb" => verbs.push(v),
                        _ => return PolkitCond::Invalid,
                    }
                }
                if verb_group.is_some() || verbs.is_empty() {
                    return PolkitCond::Invalid;
                }
                verb_group = Some(verbs);
                continue;
            }
        }
        match polkit_parse_comparison(t) {
            Some(c) => comparisons.push(c),
            None => return PolkitCond::Invalid,
        }
    }
    let get = |id: &str| -> Vec<String> {
        comparisons
            .iter()
            .filter(|(i, _)| i == id)
            .map(|(_, v)| v.clone())
            .collect()
    };
    if verb_group.is_none()
        && comparisons.len() == 2
        && get("action.id") == ["org.freedesktop.systemd1.manage-units"]
        && get("subject.user") == ["xboard"]
    {
        return PolkitCond::Outer;
    }
    let units = get("unit");
    let mut verbs = get("verb");
    if let Some(group) = verb_group {
        if !verbs.is_empty() {
            return PolkitCond::Invalid;
        }
        verbs = group;
    }
    if units.len() == 1 && !verbs.is_empty() && comparisons.len() <= 2 {
        // No subject/action smuggled into the inner condition.
        if !get("subject.user").is_empty() || !get("action.id").is_empty() {
            return PolkitCond::Invalid;
        }
        return PolkitCond::Inner(units[0].clone(), verbs);
    }
    PolkitCond::Invalid
}

/// Body is exactly `[polkit.log("...");]* return polkit.Result.YES;`
/// (the trailing `;` is inside braced bodies, outside single-
/// statement bodies where body_end stops at it).
fn polkit_body_is_return_yes(body: &str) -> bool {
    let mut rest = body.trim();
    while let Some(after) = polkit_strip_log_statement(rest) {
        rest = after.trim();
    }
    // Round-20 F20-P2-4 (`round20_polkit_asi`): `return` is a
    // JS restricted production -- a line terminator between
    // `return` and its expression triggers ASI, the function
    // returns undefined and polkit does NOT authorize. The
    // whitespace-erasing comparison below read
    // `return\npolkit.Result.YES;` (also the block-comment
    // and line-comment spellings, whose newlines comment
    // stripping preserves) as a YES grant. Require the gap
    // between `return` and `polkit` to hold no line
    // terminator.
    let Some(after_return) = rest.strip_prefix("return") else {
        return false;
    };
    let Some(gap_end) = after_return.find("polkit") else {
        return false;
    };
    let gap = &after_return[..gap_end];
    if gap.is_empty()
        || !gap.chars().all(|c| c.is_whitespace())
        || gap
            .chars()
            .any(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
    {
        return false;
    }
    let normalized: String = rest.chars().filter(|c| !c.is_whitespace()).collect();
    normalized == "returnpolkit.Result.YES;" || normalized == "returnpolkit.Result.YES"
}

/// If `text` starts with `polkit.log("...");`, return the rest.
fn polkit_strip_log_statement(text: &str) -> Option<&str> {
    let t = text.trim_start();
    let t = t.strip_prefix("polkit")?.trim_start();
    let t = t.strip_prefix('.')?.trim_start();
    let t = t.strip_prefix("log")?.trim_start();
    let t = t.strip_prefix('(')?.trim_start();
    let (_, end) = js_string_at(t, 0)?;
    let t = t[end..].trim_start();
    let t = t.strip_prefix(')')?.trim_start();
    t.strip_prefix(';')
}

/// Residual statements: only log statements, plus (outer body)
/// the two lookup declarations exactly once each.
fn polkit_residual_ok(residual: &str, allow_lookup_decls: bool) -> bool {
    let mut rest = residual.trim();
    let mut decls = 0;
    loop {
        if rest.is_empty() {
            break;
        }
        if let Some(after) = polkit_strip_log_statement(rest) {
            rest = after.trim();
            continue;
        }
        if allow_lookup_decls {
            let mut matched = false;
            for kw in ["var", "let", "const"] {
                for name in ["unit", "verb"] {
                    for q in ['"', '\''] {
                        let stmt = format!("{kw}{name}=action.lookup({q}{name}{q});");
                        let normalized: String =
                            rest.chars().filter(|c| !c.is_whitespace()).collect();
                        if normalized.starts_with(&stmt) {
                            // Advance `rest` past the statement by
                            // consuming its ';'.
                            if let Some(pos) = rest.find(';') {
                                rest = rest[pos + 1..].trim();
                                decls += 1;
                                matched = true;
                            }
                        }
                    }
                }
            }
            if matched {
                continue;
            }
        }
        return false;
    }
    !allow_lookup_decls || decls == 2
}

/// Whole-file construct whitelist on comment-stripped code:
/// identifier set, operator set, one addRule wrapper, returns
/// only YES, lookup bindings exactly the canonical pair.
fn polkit_whitelist_ok(code: &str) -> bool {
    // Blank string contents (keep quotes); reject escapes.
    let mut blanked = String::with_capacity(code.len());
    let mut quote: Option<char> = None;
    for ch in code.chars() {
        match quote {
            Some(q) => {
                if ch == '\\' {
                    return false;
                }
                // Round-22 F22-P2-2
                // (`round22_polkit_syntax_errors`): a bare
                // CR/LF inside a JS string literal is a
                // SyntaxError -- polkitd does not load the
                // file. Blanking used to swallow it and the
                // rule still reported grants. (U+2028/U+2029
                // are legal in modern JS strings; not rejected.)
                if ch == '\n' || ch == '\r' {
                    return false;
                }
                if ch == q {
                    quote = None;
                    blanked.push(ch);
                } else {
                    blanked.push(' ');
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                }
                blanked.push(ch);
            }
        }
    }
    if quote.is_some() {
        return false;
    }
    // Identifiers: closed set. Digits outside strings: none.
    const ALLOWED: &[&str] = &[
        "polkit", "addRule", "function", "action", "subject", "if", "var", "let", "const", "unit",
        "verb", "lookup", "id", "user", "return", "Result", "YES", "log",
    ];
    let mut ident = String::new();
    let check_ident = |ident: &mut String| -> bool {
        if ident.is_empty() {
            return true;
        }
        let ok = ALLOWED.contains(&ident.as_str());
        ident.clear();
        ok
    };
    for ch in blanked.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if ident.is_empty() && ch.is_ascii_digit() {
                return false;
            }
            ident.push(ch);
        } else if !check_ident(&mut ident) {
            return false;
        }
    }
    if !check_ident(&mut ident) {
        return false;
    }
    // Operators/punctuation: closed set; & and | only doubled,
    // = only in ==/=== or a lookup declaration (checked below
    // via residual parsing; a stray assignment also fails the
    // residual/cond/body exact-shape checks).
    let bytes = blanked.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\n' | b'\r' | b'(' | b')' | b'{' | b'}' | b';' | b'.' | b','
            | b'"' | b'\'' | b'=' => i += 1,
            b'&' | b'|' => {
                if bytes.get(i + 1) != Some(&b) {
                    return false;
                }
                i += 2;
            }
            _ if b.is_ascii_alphanumeric() || b == b'_' => i += 1,
            _ => return false,
        }
    }
    // Wrapper shape.
    let normalized: String = blanked.chars().filter(|c| !c.is_whitespace()).collect();
    if !normalized.starts_with("polkit.addRule(function(action,subject){")
        || !normalized.ends_with("});")
        || normalized.matches("polkit.addRule").count() != 1
        || normalized.matches("function").count() != 1
    {
        return false;
    }
    // Every return is the YES return.
    if normalized.matches("return").count()
        != normalized.matches("returnpolkit.Result.YES;").count()
    {
        return false;
    }
    // Lookup bindings: exactly the canonical pair (either quote
    // style / declaration keyword), no other lookup, no
    // reassignment of unit/verb.
    let code_norm: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    if code_norm.matches("action.lookup").count() != 2 {
        return false;
    }
    for name in ["unit", "verb"] {
        let mut decls = 0usize;
        for kw in ["var", "let", "const"] {
            for q in ['"', '\''] {
                decls += code_norm
                    .matches(&format!("{kw}{name}=action.lookup({q}{name}{q});"))
                    .count();
            }
        }
        if decls != 1 {
            return false;
        }
        // `name=` outside `name==` comparisons and the decl.
        let assigns = code_norm.matches(&format!("{name}=")).count()
            - code_norm.matches(&format!("{name}==")).count();
        if assigns != 1 {
            return false;
        }
    }
    true
}

/// Strip `//` and `/* */` comments outside string literals.
fn strip_js_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                let ch_len = utf8_len(b);
                out.push_str(&text[i..(i + ch_len).min(text.len())]);
                if b == b'\\' && i + 1 < bytes.len() {
                    let next_len = utf8_len(bytes[i + 1]);
                    out.push_str(&text[i + 1..(i + 1 + next_len).min(text.len())]);
                    i += 1 + next_len;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                // Round-11 F11-P1-1: advance by the full char,
                // not 1 byte -- i += 1 landed inside multi-byte
                // chars (e.g. a Chinese polkit.log string) and
                // the next slice panicked on a non-boundary.
                i += ch_len;
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                    out.push(b as char);
                    i += 1;
                } else if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    // Round-21 F21-P2-2 (`round21_polkit_comment_terminators`):
                    // a line comment ends at ANY JS line terminator
                    // (LF / CR / U+2028 / U+2029), and the
                    // terminator is preserved as LF so the ASI
                    // gap check downstream can see it.
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == b'\n' || bytes[i] == b'\r' {
                            if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                                i += 1;
                            }
                            out.push('\n');
                            i += 1;
                            break;
                        }
                        if bytes[i..].starts_with(&[0xE2, 0x80, 0xA8])
                            || bytes[i..].starts_with(&[0xE2, 0x80, 0xA9])
                        {
                            out.push('\n');
                            i += 3;
                            break;
                        }
                        i += 1;
                    }
                } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    i += 2;
                    let mut terminated = false;
                    while i + 1 < bytes.len() {
                        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                            terminated = true;
                            break;
                        }
                        // Round-21 F21-P2-2
                        // (`round21_polkit_comment_terminators`):
                        // preserve EVERY line terminator inside
                        // the block comment (CR / U+2028 /
                        // U+2029 were swallowed, so
                        // `return /*\r*/ polkit...` read as a
                        // same-line YES while JS ASI returns
                        // undefined). CRLF counts once.
                        if bytes[i] == b'\n' {
                            out.push('\n');
                            i += 1;
                        } else if bytes[i] == b'\r' {
                            out.push('\n');
                            i += if bytes.get(i + 1) == Some(&b'\n') {
                                2
                            } else {
                                1
                            };
                        } else if bytes[i..].starts_with(&[0xE2, 0x80, 0xA8])
                            || bytes[i..].starts_with(&[0xE2, 0x80, 0xA9])
                        {
                            out.push('\n');
                            i += 3;
                        } else {
                            i += 1;
                        }
                    }
                    if terminated {
                        i = (i + 2).min(bytes.len());
                        out.push(' ');
                    } else {
                        // Round-22 F22-P2-2
                        // (`round22_polkit_syntax_errors`): an
                        // unterminated block comment is a JS
                        // SyntaxError; stripping it to a space
                        // made the file read as canonical and
                        // grants were still reported. Emit a
                        // sentinel the whitelist always rejects
                        // (and which keeps the file unverified).
                        i = bytes.len();
                        out.push_str("\u{1}unterminated-comment");
                    }
                } else {
                    // Preserve UTF-8 by copying the full char.
                    let ch_len = utf8_len(b);
                    out.push_str(&text[i..(i + ch_len).min(text.len())]);
                    i += ch_len;
                }
            }
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

struct JsIfBlock {
    start: usize,
    cond: String,
    body_start: usize,
    body_end: usize,
}

/// Every `if (cond) { body }` / `if (cond) statement;` block.
fn js_if_blocks(code: &str) -> Vec<JsIfBlock> {
    let bytes = code.as_bytes();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i + 2 <= bytes.len() {
        // Round-12 F12-P1-1: never scan inside string literals --
        // a polkit.log('if (unit == ... ) { return ...YES; }')
        // string was parsed as a real inner if and granted verbs
        // the rule never grants (residual then saw a legal empty
        // log). Skip whole strings.
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            match js_string_at(code, i) {
                Some((_, end)) => {
                    i = end;
                    continue;
                }
                None => break,
            }
        }
        // word-boundary `if`
        let is_if = bytes[i] == b'i'
            && bytes.get(i + 1) == Some(&b'f')
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
            && (i + 2 >= bytes.len()
                || !(bytes[i + 2].is_ascii_alphanumeric() || bytes[i + 2] == b'_'));
        if !is_if {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if bytes.get(j) != Some(&b'(') {
            i += 2;
            continue;
        }
        let cond_start = j + 1;
        let Some(cond_end) = js_matching(code, j, b'(', b')') else {
            break;
        };
        let cond = code[cond_start..cond_end].to_string();
        let mut k = cond_end + 1;
        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
            k += 1;
        }
        let (body_start, body_end) = if bytes.get(k) == Some(&b'{') {
            match js_matching(code, k, b'{', b'}') {
                Some(end) => (k + 1, end),
                None => break,
            }
        } else {
            // Single statement up to ';'.
            let end = code[k..].find(';').map(|p| k + p).unwrap_or(code.len());
            (k, end)
        };
        blocks.push(JsIfBlock {
            start: i,
            cond,
            body_start,
            body_end,
        });
        i += 2;
    }
    blocks
}

/// Index of the closing delimiter matching the opener at `open`
/// (string-aware), or None.
fn js_matching(code: &str, open: usize, opener: u8, closer: u8) -> Option<usize> {
    let bytes = code.as_bytes();
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = open;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' {
                    i += 1;
                } else if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == opener {
                    depth += 1;
                } else if b == closer {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn js_string_at(text: &str, at: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let q = *bytes.get(at)?;
    if q != b'"' && q != b'\'' {
        return None;
    }
    let mut i = at + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        // Round-22 (`round22_polkit_syntax_errors`): bare
        // CR/LF ends a JS string as a SyntaxError, it does
        // not continue on the next line.
        if bytes[i] == b'\n' || bytes[i] == b'\r' {
            return None;
        }
        if bytes[i] == q {
            return Some((text[at + 1..i].to_string(), i + 1));
        }
        i += 1;
    }
    None
}

/// Shared systemd unit validation (admin status + updater CLI):
/// only `[A-Za-z0-9_.@-]+`, no leading `-`/`/`.
pub fn validate_systemd_unit(raw: &str) -> String {
    let unit = raw.trim();
    let ok = !unit.is_empty()
        && unit.len() <= 128
        && !unit.starts_with('-')
        && unit
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '-'));
    if ok {
        unit.to_string()
    } else {
        "xboard-api".to_string()
    }
}

/// Round-14 F14 polkit merged redesign: ONE rule, no per-shape
/// predicates. A file is verified iff it is the canonical
/// shipped shape (`polkit_grants` whitelist non-empty) or it
/// contains no code at all (empty / comment-only). ANY other
/// non-empty `*.rules` file is unverified -- obfuscated member
/// access (`polkit["add"+"Rule"]`, `polkit["Res"+"ult"]`),
/// unicode-escaped identifiers, and no-`return` global tampering
/// (`polkit.Result.YES = polkit.Result.NO;`) all warn instead
/// of false-greening. This is deliberately order-blind: polkit
/// evaluation order across files was not confirmed on staging,
/// so a non-canonical file warns even if it might sort after
/// the shipped grant (recorded residual; warning kept, never
/// guessed semantics). Distro default rules false-warn; that
/// cost stands over false assurance.
fn polkit_file_is_unverified(text: &str) -> bool {
    if !polkit_grants(text).is_empty() {
        return false;
    }
    let code = strip_js_comments(text);
    !code.trim().is_empty()
}

/// Round-23 F23-P2-1 (`round23_polkit_helper_shape`):
/// production-side shipped-rule assertion. The rule text is
/// embedded with `include_str!` -- there is no `text`
/// parameter to re-source, no binding to shadow, and the
/// unit/verb literals are compared against the grants of
/// the shipped file itself. The fixture test only calls
/// this; check-deploy pins the shape (exact include path,
/// no cfg/cfg_attr gating, unconditional call).
pub fn assert_shipped_polkit_grants_round23() {
    let text = include_str!("../../../deploy/host/polkit-49-xboard-api-restart.rules");
    assert!(
        !polkit_file_is_unverified(text),
        "shipped polkit rule must verify under the runtime whitelist"
    );
    let grants = polkit_grants(text);
    for (unit, verbs) in [
        (
            "xboard-api.service",
            &["stop", "restart", "start", "reset-failed"][..],
        ),
        ("xboard-migrate.service", &["start", "reset-failed"][..]),
    ] {
        for verb in verbs {
            assert!(
                grants
                    .iter()
                    .any(|(u, vs)| u == unit && vs.iter().any(|v| v == verb)),
                "shipped rule missing {verb} for {unit}"
            );
        }
    }
}

/// `Some(reason)` when the installed rule is missing/unreadable or
/// does not grant every verb the updater needs for both units.
/// The rules.d directory is 0750 root:polkitd on staging, so the
/// xboard user often CANNOT read the file -- that must warn too
/// (staging R1: the old `if let Ok` never warned).
/// Round-11 F11-P1-2: scan every `*.rules` in both rules.d dirs
/// (a grant installed under another name or in /usr/share must
/// not false-warn), union the whitelist-verified grants, and
/// treat any readable file that mentions manage-units + xboard
/// with a return but is not whitelist-verifiable as unverified
/// (it could be the rule polkit actually applies first).
pub fn polkit_rule_stale_reason(api_unit: &str) -> Option<String> {
    let mut texts: Vec<(String, String)> = Vec::new();
    for dir in ["/etc/polkit-1/rules.d", "/usr/share/polkit-1/rules.d"] {
        // Round-12 F12-P1-1: an unreadable rules.d / *.rules file
        // is unverified, never silently skipped -- it could hold
        // an early `return polkit.Result.NO` for manage-units
        // that polkit applies before the shipped grant. A
        // missing directory is fine (polkit may not use it).
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Some(format!(
                    "cannot read polkit rules directory {dir} ({err}); an unreadable rule could deny manage-units before the xboard grant, so automatic rollback after a crash loop is unverified"
                ));
            }
        };
        let mut paths: Vec<_> = Vec::new();
        for entry in entries {
            match entry {
                Ok(e) => {
                    let path = e.path();
                    if path.extension().is_some_and(|x| x == "rules") {
                        paths.push(path);
                    }
                }
                Err(err) => {
                    return Some(format!(
                        "cannot list polkit rules directory {dir} ({err}); automatic rollback after a crash loop is unverified"
                    ));
                }
            }
        }
        paths.sort();
        for path in paths {
            match std::fs::read_to_string(&path) {
                Ok(text) => texts.push((path.display().to_string(), text)),
                Err(err) => {
                    return Some(format!(
                        "cannot read polkit rule {} ({err}); it could deny manage-units before the xboard grant, so automatic rollback after a crash loop is unverified",
                        path.display()
                    ));
                }
            }
        }
    }
    if texts.is_empty() {
        return Some(
            "cannot read any polkit rule in /etc/polkit-1/rules.d or /usr/share/polkit-1/rules.d; if the rule is missing or stale, automatic rollback after a crash loop will be denied"
                .to_string(),
        );
    }
    let mut grants: Vec<(String, Vec<String>)> = Vec::new();
    for (path, text) in &texts {
        let file_grants = polkit_grants(text);
        // Round-12 F12-P1-1 + round-13 F13-P1-1: ANY
        // unverifiable file that can decide manage-units makes
        // the union unverified (see polkit_file_is_unverified;
        // spaced/AUTH_ADMIN/bracket/pkla forms included).
        if polkit_file_is_unverified(text) {
            return Some(format!(
                "installed polkit rule {path} is not in the verified canonical shape (any non-canonical rule file is unverified; evaluation order across files is not modelled); automatic rollback after a crash loop may be denied"
            ));
        }
        for (unit, verbs) in file_grants {
            match grants.iter_mut().find(|(u, _)| *u == unit) {
                Some((_, vs)) => {
                    for v in verbs {
                        if !vs.contains(&v) {
                            vs.push(v);
                        }
                    }
                }
                None => grants.push((unit, verbs)),
            }
        }
    }
    let api = if api_unit.ends_with(".service") {
        api_unit.to_string()
    } else {
        format!("{api_unit}.service")
    };
    for (unit, verbs) in [
        (
            api.as_str(),
            &["stop", "restart", "start", "reset-failed"][..],
        ),
        ("xboard-migrate.service", &["start", "reset-failed"][..]),
    ] {
        let granted: Vec<&String> = grants
            .iter()
            .filter(|(u, _)| u == unit)
            .flat_map(|(_, vs)| vs.iter())
            .collect();
        for verb in verbs {
            if !granted.iter().any(|v| v.as_str() == *verb) {
                return Some(format!(
                    "installed polkit rules do not grant verb {verb:?} for unit {unit:?}; automatic rollback after a crash loop will be denied"
                ));
            }
        }
    }
    None
}

/// Round-9 F9-P2-4 + round-10 F10-P2-2/3 + round-11 F11-P2-2:
/// systemd acceptance state for the migrate/api units, evaluated
/// the way systemd would: main unit file (first hit in
/// /etc > /run > /usr/local/lib > /usr/lib) then drop-ins in
/// filename order (same-name drop-in in a higher-precedence dir
/// masks lower ones), `[Service]` only, line continuations and
/// spaces around `=` tolerated, `Environment=` empty resets,
/// last assignment wins, `Environment=` overrides
/// `EnvironmentFile=`, `EnvironmentFile=` empty resets the list.
/// This covers every real source: hand-edited main unit,
/// migration.env/.env via the unit's EnvironmentFile chain,
/// /usr/lib drop-ins. Anything unreadable that systemd (root)
/// could read counts as present (fail-closed) -- a `.d`
/// directory or EnvironmentFile target we cannot read must not
/// read as "absent". A missing non-optional EnvironmentFile
/// breaks the unit instead of accepting, so it only warns.
pub fn legacy_migrate_dropin_present() -> bool {
    const ROOTS: &[&str] = &[
        "/etc/systemd/system",
        "/run/systemd/system",
        "/usr/local/lib/systemd/system",
        "/usr/lib/systemd/system",
    ];
    for unit in ["xboard-migrate.service", "xboard-api.service"] {
        let mut state = SystemdAcceptance::default();
        // Main unit: first existing file in precedence order.
        for root in ROOTS {
            let path = std::path::Path::new(root).join(unit);
            if std::fs::symlink_metadata(&path).is_ok() {
                match std::fs::read_to_string(&path) {
                    Ok(text) => state.apply_unit_text(&text),
                    Err(err) => {
                        warn!(path = %path.display(), %err, "systemd unit unreadable; treating acceptance as present (fail-closed)");
                        return true;
                    }
                }
                break;
            }
        }
        // Drop-ins: filename order, higher-precedence dir wins
        // per filename (masking), empty file masks too.
        let mut dropins: std::collections::BTreeMap<String, std::path::PathBuf> =
            std::collections::BTreeMap::new();
        for root in ROOTS {
            let dir = std::path::Path::new(root).join(format!("{unit}.d"));
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    warn!(path = %dir.display(), %err, "systemd drop-in dir unreadable; treating acceptance as present (fail-closed)");
                    return true;
                }
            };
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        warn!(path = %dir.display(), %err, "systemd drop-in entry unreadable; treating acceptance as present (fail-closed)");
                        return true;
                    }
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".conf") {
                    dropins.entry(name).or_insert_with(|| entry.path());
                }
            }
        }
        for path in dropins.values() {
            match std::fs::read_to_string(path) {
                Ok(text) => state.apply_unit_text(&text),
                Err(err) => {
                    warn!(path = %path.display(), %err, "legacy migrate drop-in unreadable; treating as present (fail-closed)");
                    return true;
                }
            }
        }
        // Manager DefaultEnvironment is the base layer; an
        // explicit unit-level value (either way) overrides it.
        if state.evaluate().or_else(manager_default_environment_flag) == Some(true) {
            return true;
        }
    }
    false
}

#[derive(Default)]
struct SystemdAcceptance {
    /// Last `Environment=` value for the flag, if ever set and
    /// not reset since. Overrides EnvironmentFile (systemd).
    env: Option<bool>,
    env_files: Vec<(String, bool)>, // (path, optional)
}

/// Join backslash continuations (systemd syntax), shared by
/// unit and manager-config parsing (round-13 F13-P2-3: manager
/// parsing did not join, so a continuation-written
/// DefaultEnvironment flag was missed).
fn join_systemd_continuations(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        let raw = raw.trim_end();
        if let Some(prev) = lines.last_mut()
            && prev.ends_with('\\')
        {
            prev.pop();
            prev.push(' ');
            prev.push_str(raw.trim());
        } else {
            lines.push(raw.to_string());
        }
    }
    lines
}

impl SystemdAcceptance {
    fn apply_unit_text(&mut self, text: &str) {
        let lines = join_systemd_continuations(text);
        let mut in_service = false;
        let mut seen_section = false;
        for raw_line in &lines {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                seen_section = true;
                in_service = line == "[Service]";
                continue;
            }
            // A fragment without any section header (legacy
            // drop-in shape) is treated as [Service] content.
            if seen_section && !in_service {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "Environment" => {
                    let value = value.trim();
                    if value.is_empty() {
                        self.env = None;
                        continue;
                    }
                    for assignment in split_systemd_assignments(value) {
                        if let Some((k, v)) = assignment.split_once('=')
                            && k.trim() == "MIGRATION_ALLOW_UNKNOWN_APPLIED"
                        {
                            self.env = Some(
                                parse_env_flag(v.trim().trim_matches('"').trim_matches('\''))
                                    == Some(true),
                            );
                        }
                    }
                }
                "EnvironmentFile" => {
                    let value = value.trim().trim_matches('"').trim_matches('\'');
                    if value.is_empty() {
                        self.env_files.clear();
                        continue;
                    }
                    let (optional, file) = match value.strip_prefix('-') {
                        Some(rest) => (true, rest.trim()),
                        None => (false, value),
                    };
                    if !file.is_empty() {
                        self.env_files.push((file.to_string(), optional));
                    }
                }
                _ => {}
            }
        }
    }

    fn evaluate(&self) -> Option<bool> {
        if let Some(accepted) = self.env {
            return Some(accepted);
        }
        let mut accepted: Option<bool> = None;
        for (file, optional) in &self.env_files {
            // Round-12 F12-P2-4: systemd expands specifiers
            // (%h/%u/...) and requires absolute paths; a literal
            // read here would miss the real file. Unverifiable
            // counts as accepting (fail-closed).
            if file.contains('%') || !file.starts_with('/') {
                warn!(path = %file, "systemd EnvironmentFile has specifiers or is relative; treating acceptance as present (fail-closed)");
                return Some(true);
            }
            match std::fs::read_to_string(file) {
                Ok(text) => {
                    if let Some(v) = parse_env_file_flag(&text) {
                        accepted = Some(v);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if !optional {
                        warn!(path = %file, "systemd EnvironmentFile missing; unit would fail to start, not an acceptance source");
                    }
                }
                Err(err) => {
                    warn!(path = %file, %err, "systemd EnvironmentFile unreadable; treating acceptance as present (fail-closed)");
                    return Some(true);
                }
            }
        }
        accepted
    }
}

/// Round-12 F12-P2-4: manager `DefaultEnvironment=` from
/// system.conf + system.conf.d drop-ins is the base environment
/// every unit inherits (unit Environment=/EnvironmentFile=
/// override it per-variable). `systemctl set-environment` writes
/// only to the running manager and cannot be read from disk --
/// docs state that limit. Unreadable manager config fails
/// closed. Returns the flag's manager-level value, if set.
fn manager_default_environment_flag() -> Option<bool> {
    let mut texts: Vec<String> = Vec::new();
    // Main file: first existing in precedence order; drop-ins
    // from all roots in filename order (higher precedence masks
    // same-name), applied after the main file.
    for root in [
        "/etc/systemd",
        "/run/systemd",
        "/usr/local/lib/systemd",
        "/usr/lib/systemd",
    ] {
        let path = std::path::Path::new(root).join("system.conf");
        if std::fs::symlink_metadata(&path).is_ok() {
            match std::fs::read_to_string(&path) {
                Ok(text) => texts.push(text),
                Err(err) => {
                    warn!(path = %path.display(), %err, "systemd manager config unreadable; treating acceptance as present (fail-closed)");
                    return Some(true);
                }
            }
            break;
        }
    }
    let mut dropins: std::collections::BTreeMap<String, std::path::PathBuf> =
        std::collections::BTreeMap::new();
    for root in [
        "/etc/systemd",
        "/run/systemd",
        "/usr/local/lib/systemd",
        "/usr/lib/systemd",
    ] {
        let dir = std::path::Path::new(root).join("system.conf.d");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                warn!(path = %dir.display(), %err, "systemd manager drop-in dir unreadable; treating acceptance as present (fail-closed)");
                return Some(true);
            }
        };
        for entry in entries {
            // Round-13 F13-P2-3: entry errors fail closed like
            // unit drop-ins (flatten() silently skipped them).
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    warn!(path = %dir.display(), %err, "systemd manager drop-in entry unreadable; treating acceptance as present (fail-closed)");
                    return Some(true);
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".conf") {
                dropins.entry(name).or_insert_with(|| entry.path());
            }
        }
    }
    for path in dropins.values() {
        match std::fs::read_to_string(path) {
            Ok(text) => texts.push(text),
            Err(err) => {
                warn!(path = %path.display(), %err, "systemd manager drop-in unreadable; treating acceptance as present (fail-closed)");
                return Some(true);
            }
        }
    }
    manager_flag_from_texts(&texts)
}

/// Manager DefaultEnvironment flag from config texts in
/// application order (continuations joined, [Manager] only).
fn manager_flag_from_texts(texts: &[String]) -> Option<bool> {
    let mut flag: Option<bool> = None;
    for text in texts {
        let mut in_manager = false;
        let mut seen_section = false;
        for raw in join_systemd_continuations(text) {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                seen_section = true;
                in_manager = line == "[Manager]";
                continue;
            }
            if seen_section && !in_manager {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key.trim() != "DefaultEnvironment" {
                continue;
            }
            let value = value.trim();
            if value.is_empty() {
                flag = None;
                continue;
            }
            for assignment in split_systemd_assignments(value) {
                if let Some((k, v)) = assignment.split_once('=')
                    && k.trim() == "MIGRATION_ALLOW_UNKNOWN_APPLIED"
                {
                    flag = Some(
                        parse_env_flag(v.trim().trim_matches('"').trim_matches('\'')) == Some(true),
                    );
                }
            }
        }
    }
    flag
}

/// Last flag assignment in an env file, `None` when never set.
fn parse_env_file_flag(text: &str) -> Option<bool> {
    let mut allowed: Option<bool> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "MIGRATION_ALLOW_UNKNOWN_APPLIED"
        {
            let value = value.split(" #").next().unwrap_or(value);
            let value = value.trim().trim_matches('"').trim_matches('\'');
            allowed = Some(parse_env_flag(value) == Some(true));
        }
    }
    allowed
}

/// Parse one drop-in's text for an acceptance assignment
/// (last-wins/reset semantics, EnvironmentFile followed).
pub fn dropin_text_accepts(text: &str) -> bool {
    let mut state = SystemdAcceptance::default();
    state.apply_unit_text(text);
    state.evaluate() == Some(true)
}

/// systemd `Environment=` value splitting: whitespace-separated
/// assignments, double/single quotes group (quotes removed).
fn split_systemd_assignments(rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in rest.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch.is_whitespace() {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                } else {
                    cur.push(ch);
                }
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Versions of the migrations embedded in this binary (round-8
/// F8-P1-3: marker clearing must verify applied subset-of embedded).
/// sqlx migration checksum (SHA-384 of the SQL text), as stored
/// in `_sqlx_migrations.checksum`. Round-11 F11-P2-3: the
/// install-tree embedded check compares content, not just
/// filenames, so an empty/planted `<version>_x.sql` cannot make
/// the acceptance marker clearable.
pub fn migration_sqlx_checksum(sql: &[u8]) -> Vec<u8> {
    use sha2::Digest as _;
    sha2::Sha384::digest(sql).to_vec()
}

pub fn embedded_migration_versions() -> Vec<i64> {
    sqlx::migrate!("../../migrations")
        .iter()
        .map(|m| m.version)
        .collect()
}

fn migrate_allow_unknown_marker_allows() -> bool {
    let path = migrate_allow_unknown_marker_path();
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return false;
    };
    if !meta.is_file() || meta.len() > 64 * 1024 {
        warn!(path = %path.display(), "migrate-allow-unknown marker is not a small regular file; ignoring (fail-closed)");
        return false;
    }
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let allowed = parse_migrate_allow_unknown_marker(&text);
            if allowed {
                warn!(path = %path.display(), "unknown-applied migrations accepted via rollback marker file");
            }
            allowed
        }
        Err(err) => {
            warn!(path = %path.display(), %err, "could not read migrate-allow-unknown marker; ignoring (fail-closed)");
            false
        }
    }
}

fn env_flag(name: &str) -> Option<bool> {
    match std::env::var(name) {
        Ok(v) => {
            let parsed = parse_env_flag(&v);
            if parsed.is_none() {
                warn!(var = name, value = %v, "unrecognised boolean env value; treating per fail-closed policy");
            }
            parsed
        }
        Err(_) => None,
    }
}

/// Round-8 B8-P1-2: production deployment is SINGLE instance
/// (host/systemd). Node-registry ack watermarks, resync marks and
/// admin notify are process-local, so a second API instance against
/// the same database silently breaks those guarantees. Detect it
/// with a session advisory lock held for the process lifetime:
/// the second instance logs a loud warning and surfaces
/// `multi_instance_detected` in admin status, but does NOT fail
/// closed -- a rolling restart briefly overlaps old+new processes,
/// and bricking the new one would be worse than the warning.
static MULTI_INSTANCE_DETECTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Round-9 B9-P2-8: 0=unknown (first check not done), 1=single,
/// 2=another instance detected.
static MULTI_INSTANCE_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn multi_instance_detected() -> bool {
    MULTI_INSTANCE_DETECTED.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn multi_instance_status() -> &'static str {
    match MULTI_INSTANCE_STATE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => "single",
        2 => "detected",
        _ => "unknown",
    }
}

fn set_multi_instance(detected: bool) {
    MULTI_INSTANCE_DETECTED.store(detected, std::sync::atomic::Ordering::Relaxed);
    MULTI_INSTANCE_STATE.store(
        if detected { 2 } else { 1 },
        std::sync::atomic::Ordering::Relaxed,
    );
}

pub fn spawn_single_instance_guard(pool: PgPool) {
    tokio::spawn(async move {
        // Round-9 B9-P2-8: dedicated 1-connection pool -- the guard
        // holds its connection for the process lifetime and must not
        // eat half of a small business pool.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with((*pool.connect_options()).clone())
            .await
            .unwrap_or(pool);
        loop {
            match pool.acquire().await {
                Ok(mut conn) => {
                    let locked: Result<bool, _> = sqlx::query_scalar(
                        "SELECT pg_try_advisory_lock(hashtext('xboard-single-instance'))",
                    )
                    .fetch_one(&mut *conn)
                    .await;
                    match locked {
                        Ok(true) => {
                            set_multi_instance(false);
                            // Hold the connection (and lock) for the
                            // process lifetime; ping so a dead conn
                            // is noticed and the lock re-taken.
                            loop {
                                tokio::time::sleep(Duration::from_secs(60)).await;
                                if sqlx::query_scalar::<_, i32>("SELECT 1")
                                    .fetch_one(&mut *conn)
                                    .await
                                    .is_err()
                                {
                                    // Close explicitly: returning a
                                    // possibly-live session to the pool
                                    // would keep the advisory lock held
                                    // by an idle pooled connection and
                                    // the re-take would false-positive.
                                    let detached = conn.detach();
                                    let _ = detached.close().await;
                                    break;
                                }
                            }
                        }
                        Ok(false) => {
                            set_multi_instance(true);
                            warn!(
                                "ANOTHER xboard-api instance is already running against this database. Single-instance deployment is required: node sync watermarks/resync/admin notify are process-local and will misbehave across instances. Stop the other instance."
                            );
                            tokio::time::sleep(Duration::from_secs(60)).await;
                        }
                        Err(err) => {
                            warn!(%err, "single-instance advisory lock check failed; retrying");
                            tokio::time::sleep(Duration::from_secs(60)).await;
                        }
                    }
                }
                Err(err) => {
                    warn!(%err, "single-instance guard could not acquire a connection; retrying");
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            }
        }
    });
}

/// Applies embedded SQLx migrations from `rust-xboard/migrations`.
///
/// M20 backup prompt: when migrations are actually pending this logs
/// a loud warning naming them and reminding the operator to have a
/// fresh backup; with `MIGRATION_REQUIRE_BACKUP_CONFIRM=1` it refuses
/// to proceed until `MIGRATION_BACKUP_CONFIRMED=1` is also set (for
/// supervised upgrades; the self-update path already takes its own
/// pg_dump before migrating, batch 4 H13/M50).
pub async fn run_migrations(pool: &PgPool) -> AppResult<()> {
    let mut migrator = sqlx::migrate!("../../migrations");
    // M21: never brick startup on an applied version this binary does
    // not embed (the 00006 gap, or a downgrade). Unknown applied
    // versions are reported below instead.
    migrator.set_ignore_missing(true);

    // D-M16 pre-flight, fail-closed: a fresh database has no
    // `_sqlx_migrations` table yet (42P01) -- that, and only that,
    // reads as "nothing applied". Any other query failure (auth,
    // connectivity, permissions) aborts startup instead of being
    // mistaken for a fresh DB and re-running migrations blind.
    let applied: Vec<i64> = match sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE success ORDER BY version",
    )
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("42P01") => {
            Vec::new()
        }
        Err(err) => {
            return Err(anyhow::anyhow!(
                "migration pre-flight query failed (refusing to treat the                  database as fresh): {err}"
            )
            .into());
        }
    };
    let embedded: Vec<i64> = migrator.iter().map(|m| m.version).collect();
    let pending: Vec<i64> = embedded
        .iter()
        .copied()
        .filter(|v| !applied.contains(v))
        .collect();
    let unknown_applied: Vec<i64> = applied
        .iter()
        .copied()
        .filter(|v| !embedded.contains(v))
        .collect();
    if !unknown_applied.is_empty() {
        // D-M16: the one known gap (00006, never shipped) warns and
        // continues. Any OTHER unknown applied version means schema
        // drift or a downgrade past a schema change -- refuse to
        // start unless the operator explicitly accepts it with
        // MIGRATION_ALLOW_UNKNOWN_APPLIED=1. `ignore_missing` above
        // is then the mechanism, not a blanket pass.
        let unexpected: Vec<i64> = unknown_applied
            .iter()
            .copied()
            .filter(|v| *v != KNOWN_MISSING_MIGRATION_VERSION)
            .collect();
        // Garbage/unset = do not allow (fail closed). Round-7
        // F7-P0-1: the marker file is read directly too, so an old
        // migrate unit (never reinstalled by self-update) cannot
        // strand a rollback; env and file are the same acceptance.
        let allow_unknown = env_flag("MIGRATION_ALLOW_UNKNOWN_APPLIED") == Some(true)
            || migrate_allow_unknown_marker_allows();
        if !unexpected.is_empty() && !allow_unknown {
            return Err(anyhow::anyhow!(
                "database has applied migrations this binary does not embed:                  {unexpected:?} (schema drift or downgrade). Refusing to start;                  verify per docs/migration-operations.md, or accept via                  MIGRATION_ALLOW_UNKNOWN_APPLIED=1 / the rollback marker                  file data/migrate-allow-unknown.env"
            )
            .into());
        }
        warn!(
            versions = ?unknown_applied,
            known_gap = KNOWN_MISSING_MIGRATION_VERSION,
            "database has applied migrations this binary does not embed (M21); \
             continuing with ignore_missing -- verify schema drift per docs/migration-operations.md"
        );
    }
    if !pending.is_empty() {
        warn!(
            pending = ?pending,
            "applying {} pending database migration(s); ensure a fresh backup exists first \
             (pg_dump) -- see docs/migration-operations.md",
            pending.len()
        );
        // A present-but-garbage REQUIRE value still requires
        // (fail closed); a garbage CONFIRMED never confirms.
        let require_confirm = match std::env::var("MIGRATION_REQUIRE_BACKUP_CONFIRM") {
            Ok(v) => parse_env_flag(&v) != Some(false),
            Err(_) => false,
        };
        if require_confirm
            && std::env::var("MIGRATION_REQUIRE_BACKUP_CONFIRM")
                .map(|v| parse_env_flag(&v).is_none())
                .unwrap_or(false)
        {
            warn!(
                "MIGRATION_REQUIRE_BACKUP_CONFIRM has an unrecognised value; requiring backup confirmation (fail closed)"
            );
        }
        let confirmed = env_flag("MIGRATION_BACKUP_CONFIRMED") == Some(true);
        if require_confirm && !confirmed {
            return Err(anyhow::anyhow!(
                "pending migrations {pending:?} not applied: MIGRATION_REQUIRE_BACKUP_CONFIRM=1 \
                 but MIGRATION_BACKUP_CONFIRMED is not set -- take a backup, then re-run with \
                 MIGRATION_BACKUP_CONFIRMED=1"
            )
            .into());
        }
    }

    migrator
        .run(pool)
        .await
        .map_err(|err| anyhow::anyhow!("Failed to run PostgreSQL migrations: {err}"))?;

    // Staging round-6 F7: migration NOTICE lines (e.g. scrub counts)
    // do not surface through sqlx, and the CLI has no tracing
    // subscriber -- print the counts plainly so journal shows what
    // ran. No sensitive values: versions and counts only.
    eprintln!(
        "migrations: {} embedded, {} previously applied, {} applied now, {} unknown-applied accepted",
        embedded.len(),
        applied.len(),
        pending.len(),
        unknown_applied.len()
    );
    if !pending.is_empty() {
        eprintln!("migrations applied now: {pending:?}");
    }
    info!("PostgreSQL migrations verified and up to date");
    Ok(())
}

// =============================================================================
// PostgreSQL Ephemeral KV Helpers (`v2_ephemeral_kv`)
// Shared source of truth for verification codes, one-time tokens, login fail
// counters, webhook/reminder dedup, and throttles — immune to Redis toggling.
// =============================================================================

/// Reads a non-expired value from `v2_ephemeral_kv`.
pub async fn pg_kv_get(pool: &PgPool, key: &str) -> AppResult<Option<String>> {
    let val: Option<String> = sqlx::query_scalar(
        "SELECT value FROM v2_ephemeral_kv WHERE key = $1 AND expires_at > NOW()",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(val)
}

/// Inserts or updates a key in `v2_ephemeral_kv` with `ttl_secs` expiration.
pub async fn pg_kv_set(pool: &PgPool, key: &str, value: &str, ttl_secs: u64) -> AppResult<()> {
    let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(i64::MAX) as f64;
    sqlx::query(
        r#"
        INSERT INTO v2_ephemeral_kv (key, value, expires_at)
        VALUES ($1, $2, NOW() + make_interval(secs => $3))
        ON CONFLICT (key)
        DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at
        "#,
    )
    .bind(key)
    .bind(value)
    .bind(ttl)
    .execute(pool)
    .await?;
    Ok(())
}

/// Deletes a key from `v2_ephemeral_kv`.
pub async fn pg_kv_del(pool: &PgPool, key: &str) -> AppResult<()> {
    sqlx::query("DELETE FROM v2_ephemeral_kv WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

/// Atomically consumes and returns a non-expired value (`DELETE ... RETURNING`)
/// preventing concurrent replay of one-time tokens and verification codes.
pub async fn pg_kv_take(pool: &PgPool, key: &str) -> AppResult<Option<String>> {
    let val: Option<String> = sqlx::query_scalar(
        "DELETE FROM v2_ephemeral_kv WHERE key = $1 AND expires_at > NOW() RETURNING value",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(val)
}

/// Atomically acquires a lease key only if absent or already expired (`SET key val NX EX ttl`).
/// Returns `true` if this caller newly acquired the key, `false` if still active.
pub async fn pg_kv_set_nx(pool: &PgPool, key: &str, value: &str, ttl_secs: u64) -> AppResult<bool> {
    let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(i64::MAX) as f64;
    let acquired: Option<String> = sqlx::query_scalar(
        r#"
        INSERT INTO v2_ephemeral_kv (key, value, expires_at)
        VALUES ($1, $2, NOW() + make_interval(secs => $3))
        ON CONFLICT (key) DO UPDATE
            SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at
            WHERE v2_ephemeral_kv.expires_at <= NOW()
        RETURNING key
        "#,
    )
    .bind(key)
    .bind(value)
    .bind(ttl)
    .fetch_optional(pool)
    .await?;
    Ok(acquired.is_some())
}

/// Atomically increments an integer counter in `v2_ephemeral_kv` inside a fixed TTL window.
/// If the key does not exist or has already expired, initializes the counter to `1` with `ttl_secs`;
/// otherwise increments the existing value in place while preserving the original expiration window.
pub async fn pg_kv_incr_with_ttl(pool: &PgPool, key: &str, ttl_secs: u64) -> AppResult<i64> {
    let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(i64::MAX) as f64;
    let count: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO v2_ephemeral_kv (key, value, expires_at)
        VALUES ($1, '1', NOW() + make_interval(secs => $2))
        ON CONFLICT (key) DO UPDATE
            SET value = (
                    CASE
                        WHEN v2_ephemeral_kv.expires_at <= NOW() THEN 1
                        -- Round-4 T6: length guard before cast so a
                        -- polluted over-bigint counter resets to 1
                        -- instead of erroring the caller; saturate
                        -- at bigint max instead of overflowing.
                        WHEN v2_ephemeral_kv.value ~ '^-?[0-9]{1,18}$'
                            THEN LEAST(v2_ephemeral_kv.value::bigint + 1, 9223372036854775807)
                        ELSE 1
                    END
                )::text,
                expires_at = CASE
                    WHEN v2_ephemeral_kv.expires_at <= NOW() THEN EXCLUDED.expires_at
                    ELSE v2_ephemeral_kv.expires_at
                END
        RETURNING value::bigint
        "#,
    )
    .bind(key)
    .bind(ttl)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// Atomically decrements an integer counter, floored at 0 (M06
/// incr-first claims: a successful attempt releases exactly its own
/// claim, never other attempts' failures sharing the key — L03).
/// Missing/expired/non-numeric keys are a no-op returning 0.
pub async fn pg_kv_decr_floor_zero(pool: &PgPool, key: &str) -> AppResult<i64> {
    let count: Option<i64> = sqlx::query_scalar(
        r#"
        UPDATE v2_ephemeral_kv
        SET value = GREATEST(
                CASE WHEN value ~ '^-?[0-9]{1,18}$' THEN value::bigint - 1 ELSE 0 END,
                0
            )::text
        WHERE key = $1 AND expires_at > NOW()
        RETURNING value::bigint
        "#,
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(count.unwrap_or(0))
}

/// Batch version of `pg_kv_set_nx`: returns a `Vec<bool>` aligned with `keys`.
pub async fn pg_kv_set_nx_batch(
    pool: &PgPool,
    keys: &[String],
    value: &str,
    ttl_secs: u64,
) -> AppResult<Vec<bool>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    // Round-4 T6: dedupe input keys — ON CONFLICT cannot affect
    // the same row twice in one statement.
    let mut seen = std::collections::HashSet::new();
    let unique_keys: Vec<String> = keys
        .iter()
        .filter(|k| seen.insert((*k).clone()))
        .cloned()
        .collect();
    let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(i64::MAX) as f64;
    let acquired_keys: Vec<String> = sqlx::query_scalar(
        r#"
        INSERT INTO v2_ephemeral_kv (key, value, expires_at)
        SELECT k, $2, NOW() + make_interval(secs => $3)
        FROM UNNEST($1::text[]) AS k
        ON CONFLICT (key) DO UPDATE
            SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at
            WHERE v2_ephemeral_kv.expires_at <= NOW()
        RETURNING key
        "#,
    )
    .bind(&unique_keys)
    .bind(value)
    .bind(ttl)
    .fetch_all(pool)
    .await?;
    let acquired_set: std::collections::HashSet<&str> =
        acquired_keys.iter().map(String::as_str).collect();
    Ok(keys
        .iter()
        .map(|k| acquired_set.contains(k.as_str()))
        .collect())
}

/// Deletes expired rows from `v2_ephemeral_kv` in bounded chunks.
pub async fn pg_kv_cleanup_expired(pool: &PgPool) -> AppResult<u64> {
    let res = sqlx::query(
        "DELETE FROM v2_ephemeral_kv \
         WHERE ctid IN (SELECT ctid FROM v2_ephemeral_kv WHERE expires_at <= NOW() LIMIT 5000)",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::{
        dropin_text_accepts, manager_flag_from_texts, parse_env_flag,
        parse_migrate_allow_unknown_marker, polkit_file_is_unverified, polkit_grants,
        validate_systemd_unit,
    };

    #[test]
    fn env_flag_spellings_and_garbage() {
        for v in ["1", "true", "TRUE", "Yes", "on", " ON "] {
            assert_eq!(parse_env_flag(v), Some(true), "{v}");
        }
        for v in ["0", "false", "FALSE", "no", "off", ""] {
            assert_eq!(parse_env_flag(v), Some(false), "{v}");
        }
        for v in ["ture", "2", "enabled", "-1"] {
            assert_eq!(parse_env_flag(v), None, "{v}");
        }
    }

    #[test]
    fn marker_file_parse_last_wins_fail_closed() {
        assert!(parse_migrate_allow_unknown_marker(
            "# c\nMIGRATION_ALLOW_UNKNOWN_APPLIED=1\n"
        ));
        assert!(!parse_migrate_allow_unknown_marker(
            "MIGRATION_ALLOW_UNKNOWN_APPLIED=1\nMIGRATION_ALLOW_UNKNOWN_APPLIED=0\n"
        ));
        assert!(parse_migrate_allow_unknown_marker(
            "export MIGRATION_ALLOW_UNKNOWN_APPLIED = 'true'\n"
        ));
        assert!(!parse_migrate_allow_unknown_marker("garbage\n"));
        assert!(!parse_migrate_allow_unknown_marker(
            "MIGRATION_ALLOW_UNKNOWN_APPLIED=maybe\n"
        ));
        assert!(!parse_migrate_allow_unknown_marker(""));
    }

    const SHIPPED_RULE: &str = r#"
polkit.addRule(function(action, subject) {
    if (action.id == "org.freedesktop.systemd1.manage-units" &&
        subject.user == "xboard") {
        var unit = action.lookup("unit");
        var verb = action.lookup("verb");
        if (unit == "xboard-api.service" &&
            (verb == "stop" || verb == "restart" || verb == "start" ||
             verb == "reset-failed")) {
            return polkit.Result.YES;
        }
        if (unit == "xboard-migrate.service" &&
            (verb == "start" || verb == "reset-failed")) {
            return polkit.Result.YES;
        }
    }
});
"#;

    #[test]
    fn polkit_shipped_rule_grants_both_units() {
        let grants = polkit_grants(SHIPPED_RULE);
        let api = grants
            .iter()
            .find(|(u, _)| u == "xboard-api.service")
            .unwrap();
        for v in ["stop", "restart", "start", "reset-failed"] {
            assert!(api.1.iter().any(|x| x == v), "{v}");
        }
        let mig = grants
            .iter()
            .find(|(u, _)| u == "xboard-migrate.service")
            .unwrap();
        assert_eq!(mig.1, vec!["start", "reset-failed"]);
    }

    #[test]
    fn polkit_return_newline_asi_grants_nothing_round20() {
        // F20-P2-4 / N21: `return` + line terminator is ASI
        // (returns undefined, polkit denies). All three
        // spellings must grant nothing and read unverified;
        // the canonical same-line form still grants (above).
        for (name, mutated) in [
            (
                "bare-newline",
                SHIPPED_RULE.replace(
                    "return polkit.Result.YES;",
                    "return\n            polkit.Result.YES;",
                ),
            ),
            (
                "block-comment-newline",
                SHIPPED_RULE.replace(
                    "return polkit.Result.YES;",
                    "return /*\n            */ polkit.Result.YES;",
                ),
            ),
            (
                "line-comment",
                SHIPPED_RULE.replace(
                    "return polkit.Result.YES;",
                    "return // yes\n            polkit.Result.YES;",
                ),
            ),
            (
                "crlf",
                SHIPPED_RULE.replace(
                    "return polkit.Result.YES;",
                    "return\r\n            polkit.Result.YES;",
                ),
            ),
            // Round-21 F21-P2-2
            // (`round21_polkit_comment_terminators`): non-LF
            // terminators inside a block comment were swallowed
            // by strip_js_comments, hiding the ASI gap.
            (
                "block-comment-cr",
                SHIPPED_RULE.replace(
                    "return polkit.Result.YES;",
                    "return /*\r*/ polkit.Result.YES;",
                ),
            ),
            (
                "block-comment-u2028",
                SHIPPED_RULE.replace(
                    "return polkit.Result.YES;",
                    "return /*\u{2028}*/ polkit.Result.YES;",
                ),
            ),
            (
                "block-comment-u2029",
                SHIPPED_RULE.replace(
                    "return polkit.Result.YES;",
                    "return /*\u{2029}*/ polkit.Result.YES;",
                ),
            ),
            (
                "block-comment-crlf",
                SHIPPED_RULE.replace(
                    "return polkit.Result.YES;",
                    "return /*\r\n*/ polkit.Result.YES;",
                ),
            ),
        ] {
            assert!(polkit_grants(&mutated).is_empty(), "{name} grants");
            assert!(polkit_file_is_unverified(&mutated), "{name} unverified");
        }
        // Same-line comment between return and polkit is fine.
        let same_line = SHIPPED_RULE.replace(
            "return polkit.Result.YES;",
            "return /* yes */ polkit.Result.YES;",
        );
        assert_eq!(polkit_grants(&same_line).len(), 2);
    }

    #[test]
    fn polkit_syntax_errors_grant_nothing_round22() {
        // F22-P2-2 (`round22_polkit_syntax_errors`): syntax
        // errors polkitd would reject must not read as grants.
        for (name, mutated) in [
            (
                "unterminated-block-comment",
                format!("{SHIPPED_RULE}\n/* unterminated"),
            ),
            (
                "log-string-cr",
                SHIPPED_RULE.replace(
                    "return polkit.Result.YES;",
                    "polkit.log(\"a\rb\"); return polkit.Result.YES;",
                ),
            ),
            (
                "log-string-lf",
                SHIPPED_RULE.replace(
                    "return polkit.Result.YES;",
                    "polkit.log(\"a\nb\"); return polkit.Result.YES;",
                ),
            ),
        ] {
            assert!(polkit_grants(&mutated).is_empty(), "{name} grants");
            assert!(polkit_file_is_unverified(&mutated), "{name} unverified");
        }
        // Canonical and same-line-comment forms still grant.
        assert_eq!(polkit_grants(SHIPPED_RULE).len(), 2);
        assert!(!polkit_file_is_unverified(SHIPPED_RULE));
    }

    #[test]
    fn polkit_return_no_and_comments_grant_nothing() {
        let no = SHIPPED_RULE.replace("polkit.Result.YES", "polkit.Result.NO");
        assert!(polkit_grants(&no).is_empty());
        let block_commented = format!("/* {SHIPPED_RULE} */");
        assert!(polkit_grants(&block_commented).is_empty());
        let line_commented = SHIPPED_RULE
            .lines()
            .map(|l| format!("// {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(polkit_grants(&line_commented).is_empty());
    }

    #[test]
    fn polkit_wrong_subject_or_action_grants_nothing() {
        let wrong_user =
            SHIPPED_RULE.replace("subject.user == \"xboard\"", "subject.user == \"root\"");
        assert!(polkit_grants(&wrong_user).is_empty());
        let wrong_action = SHIPPED_RULE.replace("manage-units", "manage-unit-files");
        assert!(polkit_grants(&wrong_action).is_empty());
        let no_subject = SHIPPED_RULE.replace("subject.user == \"xboard\"", "true");
        assert!(polkit_grants(&no_subject).is_empty());
    }

    #[test]
    fn polkit_compact_single_quotes_no_spaces() {
        let compact = "polkit.addRule(function(action,subject){if(action.id=='org.freedesktop.systemd1.manage-units'&&subject.user=='xboard'){var unit=action.lookup('unit');var verb=action.lookup('verb');if(unit=='xboard-api.service'&&(verb=='stop'||verb=='restart'||verb=='start'||verb=='reset-failed')){return polkit.Result.YES;}if(unit=='xboard-migrate.service'&&(verb=='start'||verb=='reset-failed')){return polkit.Result.YES;}}});";
        let grants = polkit_grants(compact);
        assert_eq!(grants.len(), 2);
        assert_eq!(grants[0].1.len(), 4);
        // Reversed comparisons inside the canonical wrapper.
        let reversed = "polkit.addRule(function(action, subject) { if (\"xboard\" == subject.user && \"org.freedesktop.systemd1.manage-units\" == action.id) { var unit = action.lookup(\"unit\"); var verb = action.lookup(\"verb\"); if (\"xboard-api.service\" == unit && \"stop\" == verb) return polkit.Result.YES; } });";
        let grants = polkit_grants(reversed);
        assert_eq!(
            grants,
            vec![("xboard-api.service".to_string(), vec!["stop".to_string()])]
        );
        // Round-11 whitelist: a bare if (no addRule/lookup
        // bindings) is unmodelled and grants nothing.
        let bare = "if (\"xboard\" == subject.user && \"org.freedesktop.systemd1.manage-units\" == action.id && \"xboard-api.service\" == unit && \"stop\" == verb) return polkit.Result.YES;";
        assert!(polkit_grants(bare).is_empty());
    }

    #[test]
    fn polkit_whitelist_semantic_tricks_grant_nothing_round11() {
        // F11-P1-1: non-ASCII log string must not panic; the
        // canonical rule with a Chinese log line still grants.
        let logged = SHIPPED_RULE.replace("var unit =", "polkit.log(\"重启 xboard\"); var unit =");
        assert_eq!(polkit_grants(&logged).len(), 2);
        // Arbitrary non-ASCII garbage: no panic, no grants.
        assert!(polkit_grants("中文🎉 polkit.log(\"未闭合").is_empty());
        assert!(polkit_grants("").is_empty());
        // F11-P1-2 semantic tricks, each unverified wholesale.
        let tricks = [
            // Negated subject.
            SHIPPED_RULE.replace(
                "subject.user == \"xboard\"",
                "!(subject.user == \"xboard\")",
            ),
            // Dead-code condition.
            SHIPPED_RULE.replace(
                "subject.user == \"xboard\"",
                "subject.user == \"xboard\" && false",
            ),
            // return NO before unreachable YES.
            SHIPPED_RULE.replace(
                "return polkit.Result.YES;",
                "return polkit.Result.NO; return polkit.Result.YES;",
            ),
            // Cross-product OR borrowing verbs across units.
            SHIPPED_RULE.replace(
                "if (unit == \"xboard-api.service\" &&\n            (verb == \"stop\" || verb == \"restart\" || verb == \"start\" ||\n             verb == \"reset-failed\")) {",
                "if ((unit == \"xboard-api.service\" && verb == \"stop\") || (unit == \"xboard-migrate.service\" && verb == \"start\")) {",
            ),
            // Swapped lookup bindings.
            SHIPPED_RULE
                .replace("action.lookup(\"unit\")", "action.lookup(\"verb\")")
                .replace(
                    "var verb = action.lookup(\"verb\");",
                    "var verb = action.lookup(\"unit\");",
                ),
            // Double-space return is fine (not a trick): handled
            // below separately.
        ];
        for (i, trick) in tricks.iter().enumerate() {
            assert!(polkit_grants(trick).is_empty(), "trick {i}");
        }
        let double_space =
            SHIPPED_RULE.replace("return polkit.Result.YES;", "return  polkit.Result.YES ;");
        assert_eq!(polkit_grants(&double_space).len(), 2);
    }

    #[test]
    fn polkit_log_string_fake_if_and_late_decl_round12() {
        // F12-P1-1①: fake inner if inside a log string must not
        // grant restart; the real rule grants only stop.
        let fake = "polkit.addRule(function(action, subject) { if (action.id == \"org.freedesktop.systemd1.manage-units\" && subject.user == \"xboard\") { var unit = action.lookup(\"unit\"); var verb = action.lookup(\"verb\"); polkit.log('if(unit==\"xboard-api.service\"&&(verb==\"restart\")){return polkit.Result.YES;}'); if (unit == \"xboard-api.service\" && verb == \"stop\") { return polkit.Result.YES; } } });";
        assert_eq!(
            polkit_grants(fake),
            vec![("xboard-api.service".to_string(), vec!["stop".to_string()])]
        );
        // F12-P1-1②: lookup declarations after the inner ifs
        // (var-hoisted but undefined at test time) verify nothing.
        let late = "polkit.addRule(function(action, subject) { if (action.id == \"org.freedesktop.systemd1.manage-units\" && subject.user == \"xboard\") { if (unit == \"xboard-api.service\" && verb == \"stop\") { return polkit.Result.YES; } var unit = action.lookup(\"unit\"); var verb = action.lookup(\"verb\"); } });";
        assert!(polkit_grants(late).is_empty());
        // One decl before, one after: also unverified.
        let split = "polkit.addRule(function(action, subject) { if (action.id == \"org.freedesktop.systemd1.manage-units\" && subject.user == \"xboard\") { var unit = action.lookup(\"unit\"); if (unit == \"xboard-api.service\" && verb == \"stop\") { return polkit.Result.YES; } var verb = action.lookup(\"verb\"); } });";
        assert!(polkit_grants(split).is_empty());
    }

    #[test]
    fn polkit_cross_file_predicate_forms_round13() {
        // F13-P1-1 four forms that false-greened the literal
        // predicate; all must be unverified (warning), never a
        // silent skip with the union reporting full grants.
        let forms = [
            // Spaced NO, no manage-units literal.
            "polkit.addRule(function(action, subject) { if (subject.user == \"xboard\") { return polkit . Result . NO; } });",
            // AUTH_ADMIN via endsWith fragment.
            "polkit.addRule(function(action, subject) { if (action.id.endsWith(\"manage-units\")) { return polkit.Result.AUTH_ADMIN; } });",
            // AUTH_ADMIN_KEEP via concatenated action id.
            "polkit.addRule(function(action, subject) { if (action.id == \"org.freedesktop.systemd1.\" + \"manage-units\") { return polkit.Result.AUTH_ADMIN_KEEP; } });",
            // Bracket Result access.
            "polkit.addRule(function(action, subject) { return polkit.Result[\"NO\"]; });",
            // pkla-compat shape: decides via spawn, no literals.
            "polkit.addRule(function(action, subject) { var r = polkit.spawn([\"pkla\", action.id, subject.user]); return r; });",
        ];
        for (i, form) in forms.iter().enumerate() {
            assert!(polkit_grants(form).is_empty(), "form {i} grants");
            assert!(polkit_file_is_unverified(form), "form {i} unverified");
        }
        // Canonical shipped rule verifies; empty/comment-only
        // files cannot decide anything.
        assert!(!polkit_file_is_unverified(SHIPPED_RULE));
        assert!(!polkit_file_is_unverified(""));
        assert!(!polkit_file_is_unverified("// return polkit.Result.NO\n"));
        // Accepted false-warn: distro-style return YES.
        assert!(polkit_file_is_unverified(
            "polkit.addRule(function(action, subject) { if (subject.isInGroup(\"wheel\")) return polkit.Result.YES; });"
        ));
    }

    #[test]
    fn shipped_polkit_rule_file_grants_round14() {
        // Round-23 (`round23_polkit_helper_shape`): the
        // assertion lives in production code over the
        // include_str!-embedded shipped file; this fixture
        // only invokes it.
        super::assert_shipped_polkit_grants_round23();
    }
    #[test]
    fn polkit_any_noncanonical_nonempty_unverified_round14() {
        // F14 merged: obfuscated / unicode / no-return forms
        // that per-shape predicates kept missing.
        let forms = [
            // Concatenated member access, no literal addRule/Result.
            "polkit[\"add\"+\"Rule\"](function(action, subject) { return polkit[\"Res\"+\"ult\"][\"N\"+\"O\"]; });",
            // Unicode-escaped identifier (legal JS: polkit).
            "pol\\u006b\\u0069t.addRule(function(action, subject) { return polkit.Result.NO; });",
            // No return at all: global tampering of the Result enum.
            "polkit.Result.YES = polkit.Result.NO;",
            // Bare side effect, no polkit mention.
            "var x = 1;",
        ];
        for (i, form) in forms.iter().enumerate() {
            assert!(polkit_grants(form).is_empty(), "form {i} grants");
            assert!(polkit_file_is_unverified(form), "form {i} unverified");
        }
        // Empty / comment-only stay exempt; canonical verifies.
        assert!(!polkit_file_is_unverified("  \n\t "));
        assert!(!polkit_file_is_unverified("/* polkit.Result.NO */"));
        assert!(!polkit_file_is_unverified(SHIPPED_RULE));
    }

    #[test]
    fn dropin_parse_comments_and_multi_assignment() {
        assert!(!dropin_text_accepts(
            "# Environment=MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n; Environment=MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n"
        ));
        assert!(dropin_text_accepts(
            "[Service]\nEnvironment=FOO=bar MIGRATION_ALLOW_UNKNOWN_APPLIED=1 BAZ=qux\n"
        ));
        assert!(dropin_text_accepts(
            "Environment=\"MIGRATION_ALLOW_UNKNOWN_APPLIED=1\"\n"
        ));
        assert!(!dropin_text_accepts(
            "Environment=MIGRATION_ALLOW_UNKNOWN_APPLIED=0\n"
        ));
        assert!(!dropin_text_accepts("Environment=OTHER=1\n"));
    }

    #[test]
    fn dropin_last_wins_reset_and_forms_round11() {
        // F11-P2-2: later =0 overrides earlier =1 (systemd).
        assert!(!dropin_text_accepts(
            "[Service]\nEnvironment=MIGRATION_ALLOW_UNKNOWN_APPLIED=1\nEnvironment=MIGRATION_ALLOW_UNKNOWN_APPLIED=0\n"
        ));
        assert!(dropin_text_accepts(
            "[Service]\nEnvironment=MIGRATION_ALLOW_UNKNOWN_APPLIED=0\nEnvironment=MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n"
        ));
        // Environment= empty resets; nothing after -> absent.
        assert!(!dropin_text_accepts(
            "[Service]\nEnvironment=MIGRATION_ALLOW_UNKNOWN_APPLIED=1\nEnvironment=\n"
        ));
        // Spaces around '=' and backslash continuation.
        assert!(dropin_text_accepts(
            "[Service]\nEnvironment = MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n"
        ));
        assert!(dropin_text_accepts(
            "[Service]\nEnvironment=FOO=bar \\\n  MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n"
        ));
        // Wrong section does not count.
        assert!(!dropin_text_accepts(
            "[Unit]\nEnvironment=MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n"
        ));
        // EnvironmentFile reset clears the chain; a missing
        // non-optional file is not acceptance.
        assert!(!dropin_text_accepts(
            "[Service]\nEnvironmentFile=/nonexistent/accept.env\nEnvironmentFile=\n"
        ));
        assert!(!dropin_text_accepts(
            "[Service]\nEnvironmentFile=/nonexistent/accept.env\n"
        ));
    }

    #[test]
    fn manager_default_environment_continuation_round13() {
        // F13-P2-3: continuation-written flag must be read.
        let texts = vec![
            "[Manager]\nDefaultEnvironment=FOO=bar \\\n  MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n"
                .to_string(),
        ];
        assert_eq!(manager_flag_from_texts(&texts), Some(true));
        let texts = vec![
            "[Manager]\nDefaultEnvironment=MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n".to_string(),
            "[Manager]\nDefaultEnvironment=MIGRATION_ALLOW_UNKNOWN_APPLIED=0\n".to_string(),
        ];
        assert_eq!(manager_flag_from_texts(&texts), Some(false));
        let texts =
            vec!["[Other]\nDefaultEnvironment=MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n".to_string()];
        assert_eq!(manager_flag_from_texts(&texts), None);
    }

    #[test]
    fn systemd_unit_validation_shared() {
        assert_eq!(validate_systemd_unit("xboard-api"), "xboard-api");
        assert_eq!(
            validate_systemd_unit(" xboard-api.service "),
            "xboard-api.service"
        );
        assert_eq!(validate_systemd_unit("-evil"), "xboard-api");
        assert_eq!(validate_systemd_unit("a/b"), "xboard-api");
        assert_eq!(validate_systemd_unit(""), "xboard-api");
    }
}
