//! Lint test enforcing that every data-changing statement in
//! `crates/visibooks-store/migrations/*.sql` against a forced-RLS table runs
//! through `visibooks_without_forced_rls` or `visibooks_without_forced_rls_tables`.
//!
//! Migrations execute as the non-bypass app role with no `visibooks.company_id`
//! set, so bare `UPDATE` / `INSERT` / `DELETE` / `MERGE` statements against a
//! table protected by `FORCE ROW LEVEL SECURITY` silently match zero rows.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// Existing migrations on `main` prior to issue #291 that are explicitly
/// allowlisted, each with a one-line reason. Never add new migrations here;
/// wrap backfills in `visibooks_without_forced_rls` /
/// `visibooks_without_forced_rls_tables` instead.
const ALLOWLIST: &[(&str, &str)] = &[
    (
        "20261222032403_242_application_voided_on.sql",
        "predates #291; missed forced RLS on its four voided_on updates, but its CHECK constraint would have failed loudly had pre-existing voided rows existed and no deployed DB predates it",
    ),
    (
        "20261229143825_286_owner_decisions.sql",
        "predates #291; manually pairs NO FORCE / FORCE ROW LEVEL SECURITY on company_settings and events around its autopilot backfill",
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Word(String),         // unquoted keyword or identifier (original case)
    QuotedIdent(String),  // "..." with "" unescaped
    StringLit(String),    // '...' or E'...' with escapes decoded
    DollarString(String), // $$...$$ or $tag$...$tag$ with delimiters stripped
    Symbol(char),
    Semicolon,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    line: usize,
}

impl Token {
    fn word_upper(&self) -> Option<String> {
        match &self.kind {
            TokenKind::Word(w) => Some(w.to_ascii_uppercase()),
            _ => None,
        }
    }

    fn is_word(&self, kw: &str) -> bool {
        matches!(&self.kind, TokenKind::Word(w) if w.eq_ignore_ascii_case(kw))
    }

    fn is_symbol(&self, ch: char) -> bool {
        matches!(&self.kind, TokenKind::Symbol(c) if *c == ch)
    }

    fn ident_lower(&self) -> Option<String> {
        match &self.kind {
            TokenKind::Word(w) => Some(w.to_ascii_lowercase()),
            TokenKind::QuotedIdent(s) => Some(s.to_ascii_lowercase()),
            _ => None,
        }
    }

    fn string_value(&self) -> Option<&str> {
        match &self.kind {
            TokenKind::StringLit(s) | TokenKind::DollarString(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

fn tokenize_sql(sql: &str) -> Vec<Token> {
    let bytes = sql.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut line = 1usize;
    let mut tokens = Vec::new();

    while i < n {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment: -- ...
        if b == b'-' && i + 1 < n && bytes[i + 1] == b'-' {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment (nested in Postgres): /* ... */
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Escape string literal: E'...' or e'...'
        if (b == b'E' || b == b'e') && i + 1 < n && bytes[i + 1] == b'\'' {
            let start_line = line;
            i += 2;
            let mut out = String::new();
            while i < n {
                let c = sql[i..].chars().next().unwrap();
                if c == '\n' {
                    line += 1;
                }
                if c == '\\' && i + 1 < n {
                    i += 1;
                    let next = sql[i..].chars().next().unwrap();
                    if next == '\n' {
                        line += 1;
                    }
                    out.push(next);
                    i += next.len_utf8();
                    continue;
                }
                if c == '\'' {
                    if i + 1 < n && bytes[i + 1] == b'\'' {
                        out.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                out.push(c);
                i += c.len_utf8();
            }
            tokens.push(Token {
                kind: TokenKind::StringLit(out),
                line: start_line,
            });
            continue;
        }
        // Standard single-quoted string literal: '...'
        if b == b'\'' {
            let start_line = line;
            i += 1;
            let mut out = String::new();
            while i < n {
                let c = sql[i..].chars().next().unwrap();
                if c == '\n' {
                    line += 1;
                }
                if c == '\'' {
                    if i + 1 < n && bytes[i + 1] == b'\'' {
                        out.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                out.push(c);
                i += c.len_utf8();
            }
            tokens.push(Token {
                kind: TokenKind::StringLit(out),
                line: start_line,
            });
            continue;
        }
        // Double-quoted identifier: "..."
        if b == b'"' {
            let start_line = line;
            i += 1;
            let mut out = String::new();
            while i < n {
                let c = sql[i..].chars().next().unwrap();
                if c == '\n' {
                    line += 1;
                }
                if c == '"' {
                    if i + 1 < n && bytes[i + 1] == b'"' {
                        out.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                out.push(c);
                i += c.len_utf8();
            }
            tokens.push(Token {
                kind: TokenKind::QuotedIdent(out),
                line: start_line,
            });
            continue;
        }
        // Dollar-quoted string: $$...$$ or $tag$...$tag$
        if b == b'$'
            && let Some(tag_len) = match_dollar_tag(&bytes[i..])
        {
            let tag = &sql[i..i + tag_len];
            let start_line = line;
            let body_start = i + tag_len;
            if let Some(rel_end) = sql[body_start..].find(tag) {
                let body = &sql[body_start..body_start + rel_end];
                line += body.bytes().filter(|&x| x == b'\n').count();
                tokens.push(Token {
                    kind: TokenKind::DollarString(body.to_owned()),
                    line: start_line,
                });
                i = body_start + rel_end + tag_len;
                continue;
            } else {
                let body = &sql[body_start..];
                line += body.bytes().filter(|&x| x == b'\n').count();
                tokens.push(Token {
                    kind: TokenKind::DollarString(body.to_owned()),
                    line: start_line,
                });
                i = n;
                continue;
            }
        }
        if b == b';' {
            tokens.push(Token {
                kind: TokenKind::Semicolon,
                line,
            });
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$') {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Word(sql[start..i].to_owned()),
                line,
            });
            continue;
        }
        let c = sql[i..].chars().next().unwrap();
        tokens.push(Token {
            kind: TokenKind::Symbol(c),
            line,
        });
        i += c.len_utf8();
    }

    tokens
}

fn match_dollar_tag(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 2 || bytes[0] != b'$' {
        return None;
    }
    if bytes[1] == b'$' {
        return Some(2);
    }
    if !(bytes[1].is_ascii_alphabetic() || bytes[1] == b'_') {
        return None;
    }
    let mut j = 2;
    while j < bytes.len() {
        let c = bytes[j];
        if c == b'$' {
            return Some(j + 1);
        }
        if !(c.is_ascii_alphanumeric() || c == b'_') {
            return None;
        }
        j += 1;
    }
    None
}

fn split_statements(tokens: Vec<Token>) -> Vec<Vec<Token>> {
    let mut stmts = Vec::new();
    let mut cur = Vec::new();
    for tok in tokens {
        if matches!(tok.kind, TokenKind::Semicolon) {
            if !cur.is_empty() {
                stmts.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(tok);
        }
    }
    if !cur.is_empty() {
        stmts.push(cur);
    }
    stmts
}

fn normalize_table_literal(raw: &str) -> String {
    let trimmed = raw.trim();
    let parts: Vec<&str> = trimmed.split('.').collect();
    let last = match parts.as_slice() {
        [schema, table] if schema.trim_matches('"').eq_ignore_ascii_case("public") => table,
        [table] => table,
        _ => trimmed,
    };
    last.trim().trim_matches('"').to_ascii_lowercase()
}

/// Parses an optionally schema-qualified table name starting at `idx`.
/// Returns `(normalized_table_name, next_index)`.
fn parse_table_name(stmt: &[Token], idx: usize) -> Option<(String, usize)> {
    let first = stmt.get(idx)?.ident_lower()?;
    if stmt.get(idx + 1).is_some_and(|t| t.is_symbol('.'))
        && let Some(second) = stmt.get(idx + 2).and_then(Token::ident_lower)
    {
        if first == "public" {
            return Some((second, idx + 3));
        }
        return Some((format!("{first}.{second}"), idx + 3));
    }
    Some((first, idx + 1))
}

fn skip_only(stmt: &[Token], mut idx: usize) -> usize {
    if stmt.get(idx).is_some_and(|t| t.is_word("ONLY")) {
        idx += 1;
    }
    idx
}

fn skip_if_exists(stmt: &[Token], idx: usize) -> usize {
    if stmt.get(idx).is_some_and(|t| t.is_word("IF")) && stmt.get(idx + 1).is_some_and(|t| t.is_word("EXISTS")) {
        idx + 2
    } else {
        idx
    }
}

/// Finds the matching `)` index for a `(` at `open_idx`.
fn matching_paren(stmt: &[Token], open_idx: usize) -> Option<usize> {
    if !stmt.get(open_idx)?.is_symbol('(') {
        return None;
    }
    let mut depth = 0usize;
    for (i, tok) in stmt.iter().enumerate().skip(open_idx) {
        if tok.is_symbol('(') {
            depth += 1;
        } else if tok.is_symbol(')') {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn is_clause_boundary(tok: &Token) -> bool {
    const BOUNDARIES: &[&str] = &[
        "WHERE",
        "SET",
        "GROUP",
        "HAVING",
        "ORDER",
        "LIMIT",
        "OFFSET",
        "FETCH",
        "FOR",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "RETURNING",
        "ON",
        "USING",
        "INNER",
        "LEFT",
        "RIGHT",
        "FULL",
        "CROSS",
        "NATURAL",
        "JOIN",
        "VALUES",
        "WINDOW",
        "INTO",
        "WHEN",
        "THEN",
        "ELSE",
        "END",
    ];
    matches!(&tok.kind, TokenKind::Word(w) if BOUNDARIES.iter().any(|b| w.eq_ignore_ascii_case(b)))
        || tok.is_symbol(')')
}

/// Collects CTE names defined by a leading `WITH [RECURSIVE] ...` clause.
fn collect_cte_names(stmt: &[Token]) -> BTreeSet<String> {
    let mut ctes = BTreeSet::new();
    let mut i = 0;
    if !stmt.get(i).is_some_and(|t| t.is_word("WITH")) {
        return ctes;
    }
    i += 1;
    if stmt.get(i).is_some_and(|t| t.is_word("RECURSIVE")) {
        i += 1;
    }
    while i < stmt.len() {
        let Some(name) = stmt.get(i).and_then(Token::ident_lower) else {
            break;
        };
        ctes.insert(name);
        i += 1;
        // Optional column list: (col1, col2)
        if stmt.get(i).is_some_and(|t| t.is_symbol('(')) {
            let Some(close) = matching_paren(stmt, i) else {
                break;
            };
            i = close + 1;
        }
        if !stmt.get(i).is_some_and(|t| t.is_word("AS")) {
            break;
        }
        i += 1;
        if stmt.get(i).is_some_and(|t| t.is_word("NOT")) {
            i += 1;
        }
        if stmt.get(i).is_some_and(|t| t.is_word("MATERIALIZED")) {
            i += 1;
        }
        if stmt.get(i).is_some_and(|t| t.is_symbol('(')) {
            let Some(close) = matching_paren(stmt, i) else {
                break;
            };
            i = close + 1;
        } else {
            break;
        }
        if stmt.get(i).is_some_and(|t| t.is_symbol(',')) {
            i += 1;
        } else {
            break;
        }
    }
    ctes
}

/// Returns `true` if `stmt` is a data-changing SQL statement (or CTAS/matview
/// that reads tables at migration time).
fn is_dml_or_data_reading_stmt(stmt: &[Token]) -> bool {
    let Some(first) = stmt.first().and_then(Token::word_upper) else {
        return false;
    };
    match first.as_str() {
        "UPDATE" | "INSERT" | "DELETE" | "MERGE" | "TRUNCATE" | "COPY" => true,
        "WITH" => stmt.iter().any(|t| {
            matches!(
                t.word_upper().as_deref(),
                Some("UPDATE" | "INSERT" | "DELETE" | "MERGE")
            )
        }),
        "CREATE" => {
            // `CREATE [TEMP|TEMPORARY|UNLOGGED] TABLE ... AS SELECT ...` or
            // `CREATE MATERIALIZED VIEW ... AS SELECT ...`
            let mut idx = 1;
            while stmt
                .get(idx)
                .is_some_and(|t| t.is_word("TEMP") || t.is_word("TEMPORARY") || t.is_word("UNLOGGED"))
            {
                idx += 1;
            }
            let is_table = stmt.get(idx).is_some_and(|t| t.is_word("TABLE"));
            let is_matview = stmt.get(idx).is_some_and(|t| t.is_word("MATERIALIZED"))
                && stmt.get(idx + 1).is_some_and(|t| t.is_word("VIEW"));
            (is_table || is_matview)
                && stmt
                    .windows(2)
                    .any(|w| w[0].is_word("AS") && (w[1].is_word("SELECT") || w[1].is_word("WITH")))
        }
        _ => false,
    }
}

/// Extracts every table referenced by a DML (or CTAS) statement: target tables
/// and `FROM` / `JOIN` / `USING` source tables, excluding CTE names, subqueries,
/// set-returning function calls, `IS [NOT] DISTINCT FROM`, and expression-level
/// `FROM` inside `EXTRACT`/`TRIM`/`SUBSTRING`/`OVERLAY`/`POSITION`.
fn extract_referenced_tables(stmt: &[Token]) -> BTreeSet<String> {
    let ctes = collect_cte_names(stmt);
    let mut tables = BTreeSet::new();

    // Track whether the innermost open parenthesis belongs to an expression
    // function that accepts `FROM` syntax (`EXTRACT`, `TRIM`, `SUBSTRING`,
    // `OVERLAY`, `POSITION`).
    let mut paren_stack: Vec<bool> = Vec::new();
    let mut i = 0;

    while i < stmt.len() {
        let tok = &stmt[i];
        if tok.is_symbol('(') {
            let is_expr_from_fn = i > 0
                && matches!(
                    stmt[i - 1].word_upper().as_deref(),
                    Some("EXTRACT" | "TRIM" | "SUBSTRING" | "OVERLAY" | "POSITION")
                );
            paren_stack.push(is_expr_from_fn);
            i += 1;
            continue;
        }
        if tok.is_symbol(')') {
            paren_stack.pop();
            i += 1;
            continue;
        }

        let Some(kw) = tok.word_upper() else {
            i += 1;
            continue;
        };

        match kw.as_str() {
            "UPDATE" => {
                // Skip `ON CONFLICT ... DO UPDATE` (targets the INSERT table) and `FOR UPDATE`.
                let prev = i.checked_sub(1).and_then(|p| stmt[p].word_upper());
                if matches!(prev.as_deref(), Some("DO" | "FOR" | "NO")) {
                    i += 1;
                    continue;
                }
                let next = skip_only(stmt, i + 1);
                if let Some((t, after)) = parse_table_name(stmt, next) {
                    if !ctes.contains(&t) {
                        tables.insert(t);
                    }
                    i = after;
                    continue;
                }
            }
            "INSERT" => {
                if stmt.get(i + 1).is_some_and(|t| t.is_word("INTO"))
                    && let Some((t, after)) = parse_table_name(stmt, i + 2)
                {
                    if !ctes.contains(&t) {
                        tables.insert(t);
                    }
                    i = after;
                    continue;
                }
            }
            "DELETE" => {
                if stmt.get(i + 1).is_some_and(|t| t.is_word("FROM")) {
                    let next = skip_only(stmt, i + 2);
                    if let Some((t, after)) = parse_table_name(stmt, next) {
                        if !ctes.contains(&t) {
                            tables.insert(t);
                        }
                        i = after;
                        continue;
                    }
                }
            }
            "MERGE" => {
                if stmt.get(i + 1).is_some_and(|t| t.is_word("INTO")) {
                    let next = skip_only(stmt, i + 2);
                    if let Some((t, after)) = parse_table_name(stmt, next) {
                        if !ctes.contains(&t) {
                            tables.insert(t);
                        }
                        i = after;
                        continue;
                    }
                }
            }
            "TRUNCATE" => {
                let mut cur = i + 1;
                if stmt.get(cur).is_some_and(|t| t.is_word("TABLE")) {
                    cur += 1;
                }
                loop {
                    cur = skip_only(stmt, cur);
                    let Some((t, after)) = parse_table_name(stmt, cur) else {
                        break;
                    };
                    if !ctes.contains(&t) {
                        tables.insert(t);
                    }
                    cur = after;
                    if stmt.get(cur).is_some_and(|t| t.is_symbol(',')) {
                        cur += 1;
                    } else {
                        break;
                    }
                }
                i = cur;
                continue;
            }
            "COPY" => {
                if let Some((t, after)) = parse_table_name(stmt, i + 1) {
                    if !ctes.contains(&t) {
                        tables.insert(t);
                    }
                    i = after;
                    continue;
                }
            }
            "FROM" | "USING" => {
                // Skip `IS [NOT] DISTINCT FROM` and expression functions like `EXTRACT(... FROM ...)`.
                let prev = i.checked_sub(1).and_then(|p| stmt[p].word_upper());
                if kw == "FROM"
                    && (prev.as_deref() == Some("DISTINCT")
                        || prev.as_deref() == Some("DELETE")
                        || paren_stack.last().copied().unwrap_or(false))
                {
                    i += 1;
                    continue;
                }
                // Skip `JOIN t USING (col1, col2)` where USING is followed by `(`.
                if kw == "USING" && stmt.get(i + 1).is_some_and(|t| t.is_symbol('(')) {
                    i += 1;
                    continue;
                }
                // Parse comma-separated table references in FROM/USING clause.
                let mut cur = i + 1;
                loop {
                    cur = skip_only(stmt, cur);
                    if stmt.get(cur).is_some_and(|t| t.is_word("LATERAL")) {
                        cur += 1;
                    }
                    if stmt.get(cur).is_some_and(|t| t.is_symbol('(')) {
                        // Subquery or parenthesized join: let the outer loop
                        // descend inside it so inner FROM/JOIN tables are found.
                        i += 1;
                        break;
                    }
                    let Some((t, after)) = parse_table_name(stmt, cur) else {
                        i = cur;
                        break;
                    };
                    // Skip set-returning function calls like `FROM unnest(...)`.
                    if stmt.get(after).is_some_and(|tok| tok.is_symbol('(')) {
                        let Some(close) = matching_paren(stmt, after) else {
                            i = after;
                            break;
                        };
                        cur = close + 1;
                    } else {
                        if !ctes.contains(&t) {
                            tables.insert(t);
                        }
                        cur = after;
                    }
                    // Skip optional alias: [AS] alias [(col1, col2)]
                    if stmt.get(cur).is_some_and(|tok| tok.is_word("AS")) {
                        cur += 1;
                        if stmt.get(cur).and_then(Token::ident_lower).is_some() {
                            cur += 1;
                        }
                    } else if let Some(tok) = stmt.get(cur)
                        && !is_clause_boundary(tok)
                        && !tok.is_symbol(',')
                        && tok.ident_lower().is_some()
                    {
                        cur += 1;
                    }
                    if stmt.get(cur).is_some_and(|tok| tok.is_symbol('('))
                        && let Some(close) = matching_paren(stmt, cur)
                    {
                        cur = close + 1;
                    }
                    if stmt.get(cur).is_some_and(|tok| tok.is_symbol(',')) {
                        cur += 1;
                        continue;
                    }
                    i = cur;
                    break;
                }
                continue;
            }
            "JOIN" => {
                let mut cur = skip_only(stmt, i + 1);
                if stmt.get(cur).is_some_and(|t| t.is_word("LATERAL")) {
                    cur += 1;
                }
                if stmt.get(cur).is_some_and(|t| t.is_symbol('(')) {
                    i += 1;
                    continue;
                }
                if let Some((t, after)) = parse_table_name(stmt, cur) {
                    if !stmt.get(after).is_some_and(|tok| tok.is_symbol('(')) && !ctes.contains(&t) {
                        tables.insert(t);
                    }
                    i = after;
                    continue;
                }
            }
            _ => {}
        }

        i += 1;
    }

    tables
}

#[derive(Debug, Clone)]
struct Violation {
    file: String,
    line: usize,
    message: String,
    /// Hard errors (such as leaving `NO FORCE ROW LEVEL SECURITY` active at
    /// the end of a migration) can never be silenced by the allowlist.
    allowlistable: bool,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}: {}", self.file, self.line, self.message)
    }
}

struct LintState {
    forced_rls: BTreeSet<String>,
    violations: Vec<Violation>,
}

impl LintState {
    fn new() -> Self {
        Self {
            forced_rls: BTreeSet::new(),
            violations: Vec::new(),
        }
    }

    fn record(&mut self, file: &str, line: usize, message: impl Into<String>, allowlistable: bool) {
        self.violations.push(Violation {
            file: file.to_owned(),
            line,
            message: message.into(),
            allowlistable,
        });
    }

    fn lint_migration(&mut self, file: &str, sql: &str) {
        let mut manually_lifted: BTreeSet<String> = BTreeSet::new();
        let stmts = split_statements(tokenize_sql(sql));

        for stmt in &stmts {
            self.process_statement(file, stmt, &mut manually_lifted, None);
        }

        if !manually_lifted.is_empty() {
            let names: Vec<_> = manually_lifted.into_iter().collect();
            self.record(
                file,
                1,
                format!(
                    "migration ends with NO FORCE ROW LEVEL SECURITY still active on: {}",
                    names.join(", ")
                ),
                false,
            );
        }
    }

    fn process_statement(
        &mut self,
        file: &str,
        stmt: &[Token],
        manually_lifted: &mut BTreeSet<String>,
        helper_lifted: Option<&BTreeSet<String>>,
    ) {
        let Some(first) = stmt.first() else {
            return;
        };
        let line = first.line;
        let Some(head) = first.word_upper() else {
            return;
        };

        // 1. `SELECT visibooks_enable_rls('tbl')`
        if (head == "SELECT" || head == "PERFORM")
            && stmt.get(1).is_some_and(|t| t.is_word("visibooks_enable_rls"))
            && stmt.get(2).is_some_and(|t| t.is_symbol('('))
            && let Some(tbl) = stmt.get(3).and_then(Token::string_value)
        {
            self.forced_rls.insert(normalize_table_literal(tbl));
            return;
        }

        // 2. `SELECT visibooks_without_forced_rls(...)` or `visibooks_without_forced_rls_tables(...)`
        if (head == "SELECT" || head == "PERFORM")
            && let Some(fn_name) = stmt.get(1).and_then(Token::word_upper)
            && (fn_name == "VISIBOOKS_WITHOUT_FORCED_RLS" || fn_name == "VISIBOOKS_WITHOUT_FORCED_RLS_TABLES")
        {
            self.check_helper_call(file, stmt, &fn_name, manually_lifted);
            return;
        }

        // 3. `ALTER TABLE ...` (track FORCE / NO FORCE / DISABLE / RENAME)
        if head == "ALTER" && stmt.get(1).is_some_and(|t| t.is_word("TABLE")) {
            let mut idx = skip_if_exists(stmt, 2);
            idx = skip_only(stmt, idx);
            if let Some((tbl, rest_idx)) = parse_table_name(stmt, idx) {
                let rest = &stmt[rest_idx..];
                if contains_word_seq(rest, &["NO", "FORCE", "ROW", "LEVEL", "SECURITY"]) {
                    if self.forced_rls.contains(&tbl) {
                        manually_lifted.insert(tbl.clone());
                    }
                    self.record(
                        file,
                        line,
                        format!(
                            "raw `ALTER TABLE {tbl} NO FORCE ROW LEVEL SECURITY` is forbidden; use `SELECT visibooks_without_forced_rls(...)` instead"
                        ),
                        true,
                    );
                } else if contains_word_seq(rest, &["FORCE", "ROW", "LEVEL", "SECURITY"]) {
                    manually_lifted.remove(&tbl);
                    self.forced_rls.insert(tbl.clone());
                }
                if contains_word_seq(rest, &["DISABLE", "ROW", "LEVEL", "SECURITY"]) && self.forced_rls.contains(&tbl) {
                    self.record(
                        file,
                        line,
                        format!("`ALTER TABLE {tbl} DISABLE ROW LEVEL SECURITY` is forbidden on forced-RLS tables"),
                        false,
                    );
                }
                if rest.len() >= 3
                    && rest[0].is_word("RENAME")
                    && rest[1].is_word("TO")
                    && let Some(new_name) = rest[2].ident_lower()
                {
                    if self.forced_rls.remove(&tbl) {
                        self.forced_rls.insert(new_name.clone());
                    }
                    if manually_lifted.remove(&tbl) {
                        manually_lifted.insert(new_name);
                    }
                }
            }
            return;
        }

        // 4. `DROP TABLE [IF EXISTS] t1 [, t2 ...]`
        if head == "DROP" && stmt.get(1).is_some_and(|t| t.is_word("TABLE")) {
            let mut idx = skip_if_exists(stmt, 2);
            while let Some((tbl, after)) = parse_table_name(stmt, idx) {
                self.forced_rls.remove(&tbl);
                manually_lifted.remove(&tbl);
                idx = after;
                if stmt.get(idx).is_some_and(|t| t.is_symbol(',')) {
                    idx += 1;
                } else {
                    break;
                }
            }
            return;
        }

        // 5. `DO [LANGUAGE ...] $$ ... $$`
        if head == "DO" {
            if let Some(body) = stmt.iter().find_map(Token::string_value) {
                self.lint_plpgsql_block(file, line, body, manually_lifted, helper_lifted);
            }
            return;
        }

        // 6. Data-changing statements (and CTAS/matview reading tables)
        if is_dml_or_data_reading_stmt(stmt) {
            let referenced = extract_referenced_tables(stmt);
            let mut unguarded = Vec::new();
            for tbl in referenced {
                if !self.forced_rls.contains(&tbl) {
                    continue;
                }
                if manually_lifted.contains(&tbl) {
                    continue;
                }
                if helper_lifted.is_some_and(|lifted| lifted.contains(&tbl)) {
                    continue;
                }
                unguarded.push(tbl);
            }
            if !unguarded.is_empty() {
                let msg = if helper_lifted.is_some() {
                    format!(
                        "{head} inside `visibooks_without_forced_rls*` references forced-RLS table(s) not listed in its table argument: {}; pass all referenced forced-RLS tables via `visibooks_without_forced_rls_tables(ARRAY[...]::regclass[], $$ ... $$)`",
                        unguarded.join(", ")
                    )
                } else {
                    format!(
                        "{head} touches forced-RLS table(s) without `visibooks_without_forced_rls`: {}",
                        unguarded.join(", ")
                    )
                };
                self.record(file, line, msg, true);
            }
        }
    }

    fn check_helper_call(&mut self, file: &str, stmt: &[Token], fn_name: &str, manually_lifted: &mut BTreeSet<String>) {
        let line = stmt[0].line;
        let Some(open_idx) = stmt.get(2).and_then(|t| t.is_symbol('(').then_some(2)) else {
            self.record(file, line, format!("malformed call to {fn_name}"), false);
            return;
        };
        let Some(close_idx) = matching_paren(stmt, open_idx) else {
            self.record(file, line, format!("unclosed call to {fn_name}"), false);
            return;
        };
        let args = split_top_level_args(&stmt[open_idx + 1..close_idx]);
        if args.len() != 2 {
            self.record(
                file,
                line,
                format!("{fn_name} expects 2 arguments (tables, stmt), got {}", args.len()),
                false,
            );
            return;
        }

        let lifted: BTreeSet<String> = if fn_name == "VISIBOOKS_WITHOUT_FORCED_RLS" {
            match extract_single_table_arg(args[0]) {
                Some(t) => [t].into_iter().collect(),
                None => {
                    self.record(
                        file,
                        line,
                        "first argument to `visibooks_without_forced_rls` must be a static table name string literal",
                        false,
                    );
                    return;
                }
            }
        } else {
            match extract_table_array_arg(args[0]) {
                Some(ts) if !ts.is_empty() => ts.into_iter().collect(),
                _ => {
                    self.record(
                        file,
                        line,
                        "first argument to `visibooks_without_forced_rls_tables` must be a non-empty static `ARRAY['t1', ...]` of table names",
                        false,
                    );
                    return;
                }
            }
        };

        for tbl in &lifted {
            if !self.forced_rls.contains(tbl) {
                self.record(
                    file,
                    line,
                    format!(
                        "`{fn_name}` lists `{tbl}`, which does not have forced RLS at this point in the migrations"
                    ),
                    false,
                );
            }
        }

        let Some(inner_sql) = extract_single_string_arg(args[1]) else {
            self.record(
                file,
                line,
                format!(
                    "second argument to `{fn_name}` must be a static SQL string literal so the lint can inspect it"
                ),
                false,
            );
            return;
        };

        let inner_stmts = split_statements(tokenize_sql(inner_sql));
        for inner in &inner_stmts {
            self.process_statement(file, inner, manually_lifted, Some(&lifted));
        }
    }

    fn lint_plpgsql_block(
        &mut self,
        file: &str,
        block_line: usize,
        body: &str,
        manually_lifted: &mut BTreeSet<String>,
        helper_lifted: Option<&BTreeSet<String>>,
    ) {
        let stmts = split_statements(tokenize_sql(body));
        for stmt in &stmts {
            // Strip leading PL/pgSQL control-flow prefixes (`BEGIN`, `THEN`, `ELSE`, `LOOP`, `DECLARE ... BEGIN`).
            let stripped = strip_plpgsql_prefix(stmt);
            if stripped.is_empty() {
                continue;
            }
            if stripped[0].is_word("EXECUTE") {
                if let Some(dyn_sql) = stripped.get(1).and_then(Token::string_value) {
                    for dyn_stmt in &split_statements(tokenize_sql(dyn_sql)) {
                        self.process_statement(file, dyn_stmt, manually_lifted, helper_lifted);
                    }
                } else {
                    self.record(
                        file,
                        block_line,
                        "dynamic `EXECUTE` inside a `DO` block cannot be verified for forced-RLS safety; use `visibooks_without_forced_rls` with a static SQL string instead",
                        true,
                    );
                }
                continue;
            }
            self.process_statement(file, stripped, manually_lifted, helper_lifted);
        }
    }
}

fn strip_plpgsql_prefix(mut stmt: &[Token]) -> &[Token] {
    // If a statement contains `BEGIN` before its SQL body (e.g. `DECLARE x int; ... BEGIN UPDATE ...`),
    // advance past the last `BEGIN` keyword outside parentheses.
    let mut depth = 0usize;
    let mut after_begin = None;
    for (i, tok) in stmt.iter().enumerate() {
        if tok.is_symbol('(') {
            depth += 1;
        } else if tok.is_symbol(')') {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && tok.is_word("BEGIN") {
            after_begin = Some(i + 1);
        }
    }
    if let Some(idx) = after_begin {
        stmt = &stmt[idx..];
    }
    // Strip `IF ... THEN`, `ELSIF ... THEN`, `ELSE`, `LOOP`, `EXCEPTION WHEN ... THEN`.
    while let Some(first) = stmt.first().and_then(Token::word_upper) {
        match first.as_str() {
            "ELSE" | "LOOP" => stmt = &stmt[1..],
            "IF" | "ELSIF" | "EXCEPTION" | "WHEN" => {
                if let Some(pos) = stmt.iter().position(|t| t.is_word("THEN")) {
                    stmt = &stmt[pos + 1..];
                } else {
                    break;
                }
            }
            "FOR" => {
                if let Some(pos) = stmt.iter().position(|t| t.is_word("LOOP")) {
                    stmt = &stmt[pos + 1..];
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    stmt
}

fn contains_word_seq(tokens: &[Token], seq: &[&str]) -> bool {
    if tokens.len() < seq.len() {
        return false;
    }
    tokens
        .windows(seq.len())
        .any(|w| w.iter().zip(seq).all(|(tok, kw)| tok.is_word(kw)))
}

fn split_top_level_args(tokens: &[Token]) -> Vec<&[Token]> {
    let mut args = Vec::new();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut start = 0usize;
    for (i, tok) in tokens.iter().enumerate() {
        if tok.is_symbol('(') {
            paren += 1;
        } else if tok.is_symbol(')') {
            paren = paren.saturating_sub(1);
        } else if tok.is_symbol('[') {
            bracket += 1;
        } else if tok.is_symbol(']') {
            bracket = bracket.saturating_sub(1);
        } else if tok.is_symbol(',') && paren == 0 && bracket == 0 {
            args.push(&tokens[start..i]);
            start = i + 1;
        }
    }
    if start <= tokens.len() && !tokens[start..].is_empty() {
        args.push(&tokens[start..]);
    }
    args
}

fn extract_single_table_arg(arg: &[Token]) -> Option<String> {
    // Accepts `'tbl'` or `'tbl'::regclass` or `CAST('tbl' AS regclass)`.
    let lit = if let Some(s) = arg.first().and_then(Token::string_value) {
        s
    } else if arg.first().is_some_and(|t| t.is_word("CAST"))
        && arg.get(1).is_some_and(|t| t.is_symbol('('))
        && let Some(s) = arg.get(2).and_then(Token::string_value)
    {
        s
    } else {
        return None;
    };
    Some(normalize_table_literal(lit))
}

fn extract_table_array_arg(arg: &[Token]) -> Option<Vec<String>> {
    // Accepts `ARRAY['t1', 't2']::regclass[]` or `ARRAY['t1'::regclass, 't2'::regclass]`.
    if !arg.first()?.is_word("ARRAY") || !arg.get(1)?.is_symbol('[') {
        return None;
    }
    let close = arg.iter().position(|t| t.is_symbol(']'))?;
    let elems = split_top_level_args(&arg[2..close]);
    let mut out = Vec::with_capacity(elems.len());
    for elem in elems {
        out.push(extract_single_table_arg(elem)?);
    }
    Some(out)
}

fn extract_single_string_arg(arg: &[Token]) -> Option<&str> {
    if arg.len() == 1 {
        return arg[0].string_value();
    }
    // Allow trailing `::text` cast.
    if arg.len() == 4 && arg[1].is_symbol(':') && arg[2].is_symbol(':') && arg[3].is_word("TEXT") {
        return arg[0].string_value();
    }
    None
}

fn lint_migrations(migrations: &[(&str, &str)], allowlist: &[(&str, &str)]) -> Result<(), Vec<String>> {
    let allow_map: BTreeMap<&str, &str> = allowlist.iter().copied().collect();
    let mut state = LintState::new();
    for (file, sql) in migrations {
        state.lint_migration(file, sql);
    }

    let mut used_allowlist: BTreeSet<&str> = BTreeSet::new();
    let mut errors = Vec::new();

    for v in &state.violations {
        if v.allowlistable && allow_map.contains_key(v.file.as_str()) {
            used_allowlist.insert(allowlist.iter().find(|(f, _)| *f == v.file.as_str()).unwrap().0);
            continue;
        }
        errors.push(v.to_string());
    }

    let migration_files: BTreeSet<&str> = migrations.iter().map(|(f, _)| *f).collect();
    for (allowed_file, reason) in allowlist {
        if reason.trim().is_empty() {
            errors.push(format!("allowlist entry `{allowed_file}` must have a non-empty reason"));
        }
        if !migration_files.contains(allowed_file) {
            errors.push(format!(
                "allowlist entry `{allowed_file}` does not exist in migrations/"
            ));
        } else if !used_allowlist.contains(allowed_file) {
            errors.push(format!(
                "allowlist entry `{allowed_file}` is stale (no allowlisted findings in that migration)"
            ));
        }
    }

    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

#[test]
fn migrations_guard_backfills_against_forced_rls() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut entries: Vec<(String, String)> = fs::read_dir(&dir)
        .expect("read migrations directory")
        .map(|e| e.expect("read dir entry").path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "sql"))
        .map(|p| {
            let name = p
                .file_name()
                .expect("migration file name")
                .to_string_lossy()
                .into_owned();
            let content = fs::read_to_string(&p).expect("read migration sql");
            (name, content)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(!entries.is_empty(), "expected at least one migration file");

    let refs: Vec<(&str, &str)> = entries.iter().map(|(n, s)| (n.as_str(), s.as_str())).collect();
    if let Err(errors) = lint_migrations(&refs, ALLOWLIST) {
        panic!(
            "forced-RLS migration lint failed ({} violation(s)):\n  - {}",
            errors.len(),
            errors.join("\n  - ")
        );
    }
}

#[test]
fn lint_flags_bare_dml_on_forced_rls_table() {
    let migs = [
        (
            "001_init.sql",
            "CREATE TABLE items (id uuid, company_id uuid); SELECT visibooks_enable_rls('items');",
        ),
        ("002_bad_update.sql", "UPDATE items SET id = id;"),
        (
            "003_bad_insert.sql",
            "INSERT INTO items SELECT id, company_id FROM items;",
        ),
        ("004_bad_delete.sql", "DELETE FROM items WHERE id IS NULL;"),
        (
            "005_bad_cte.sql",
            "WITH todo AS (SELECT id FROM items) UPDATE items SET id = todo.id FROM todo WHERE items.id = todo.id;",
        ),
        ("006_bad_do.sql", "DO $$ BEGIN UPDATE items SET id = id; END $$;"),
        (
            "007_bad_raw_no_force.sql",
            "ALTER TABLE items NO FORCE ROW LEVEL SECURITY; UPDATE items SET id = id; ALTER TABLE items FORCE ROW LEVEL SECURITY;",
        ),
    ];

    let errs = lint_migrations(&migs, &[]).expect_err("expected lint failures");
    assert_eq!(errs.len(), 6, "got errors: {errs:#?}");
    assert!(errs[0].contains("002_bad_update.sql"));
    assert!(errs[1].contains("003_bad_insert.sql"));
    assert!(errs[2].contains("004_bad_delete.sql"));
    assert!(errs[3].contains("005_bad_cte.sql"));
    assert!(errs[4].contains("006_bad_do.sql"));
    assert!(errs[5].contains("007_bad_raw_no_force.sql"));
}

#[test]
fn lint_flags_helper_omitting_joined_forced_rls_table() {
    let migs = [
        (
            "001_init.sql",
            "CREATE TABLE company_settings (company_id uuid, flag bool);
             SELECT visibooks_enable_rls('company_settings');
             CREATE TABLE events (company_id uuid, kind text);
             SELECT visibooks_enable_rls('events');",
        ),
        (
            "002_missing_events.sql",
            "SELECT visibooks_without_forced_rls(
                 'company_settings',
                 $$ UPDATE company_settings cs SET flag = false
                    WHERE NOT EXISTS (SELECT 1 FROM events e WHERE e.company_id = cs.company_id) $$
             );",
        ),
    ];

    let errs = lint_migrations(&migs, &[]).expect_err("expected missing joined table error");
    assert_eq!(errs.len(), 1, "got errors: {errs:#?}");
    assert!(errs[0].contains("events"), "{}", errs[0]);
}

#[test]
fn lint_accepts_helper_for_single_and_multi_table_backfills_and_non_rls_tables() {
    let migs = [
        (
            "001_init.sql",
            "CREATE TABLE access_keys (id uuid, updated_at timestamptz);
             CREATE TABLE company_settings (company_id uuid, flag bool);
             SELECT visibooks_enable_rls('company_settings');
             CREATE TABLE events (company_id uuid, kind text);
             SELECT visibooks_enable_rls('events');
             CREATE TABLE digest_emails (id uuid, person_id uuid);
             ALTER TABLE digest_emails ENABLE ROW LEVEL SECURITY;
             ALTER TABLE digest_emails FORCE ROW LEVEL SECURITY;",
        ),
        (
            "002_non_rls_ok.sql",
            "UPDATE access_keys SET updated_at = now() WHERE updated_at IS NULL;",
        ),
        (
            "003_single_helper_ok.sql",
            "SELECT visibooks_without_forced_rls(
                 'company_settings',
                 $$ UPDATE company_settings SET flag = false WHERE flag IS DISTINCT FROM false $$
             );",
        ),
        (
            "004_multi_helper_ok.sql",
            "SELECT visibooks_without_forced_rls_tables(
                 ARRAY['company_settings', 'events']::regclass[],
                 $$ UPDATE company_settings cs SET flag = false
                    WHERE NOT EXISTS (SELECT 1 FROM events e WHERE e.company_id = cs.company_id) $$
             );",
        ),
        (
            "005_function_and_comments_ok.sql",
            "-- UPDATE company_settings SET flag = false;
             /* DELETE FROM events; */
             CREATE FUNCTION touch_settings() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 UPDATE company_settings SET flag = true WHERE company_id = NEW.company_id;
                 RETURN NEW;
             END $$;",
        ),
    ];

    if let Err(errs) = lint_migrations(&migs, &[]) {
        panic!("expected clean lint, got: {errs:#?}");
    }
}

#[test]
fn lint_tracks_manual_force_rls_and_rejects_unbalanced_no_force_even_when_allowlisted() {
    let migs = [
        (
            "001_init.sql",
            "CREATE TABLE digest_emails (id uuid, person_id uuid);
             ALTER TABLE digest_emails ENABLE ROW LEVEL SECURITY;
             ALTER TABLE digest_emails FORCE ROW LEVEL SECURITY;",
        ),
        (
            "002_forgot_restore.sql",
            "ALTER TABLE digest_emails NO FORCE ROW LEVEL SECURITY;
             UPDATE digest_emails SET person_id = person_id;",
        ),
    ];

    let errs = lint_migrations(&migs, &[("002_forgot_restore.sql", "legacy")])
        .expect_err("unbalanced NO FORCE must never be allowlistable");
    assert!(
        errs.iter().any(|e| e.contains("still active on: digest_emails")),
        "got: {errs:#?}"
    );
}
