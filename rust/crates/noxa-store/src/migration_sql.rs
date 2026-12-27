//! PostgreSQL SQL statement splitting, canonicalization, and concurrent-index
//! parsing (port of `internal/store/migration_sql.go`).

use noxa_gocompat_strconv::quote;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqlTokenKind {
    Identifier,
    QuotedIdentifier,
    Literal,
    Symbol,
}

#[derive(Debug, Clone)]
struct SqlToken {
    kind: SqlTokenKind,
    raw: String,
    value: String,
    start: usize,
    end: usize,
}

impl SqlToken {
    fn is_identifier(&self) -> bool {
        matches!(
            self.kind,
            SqlTokenKind::Identifier | SqlTokenKind::QuotedIdentifier
        )
    }

    fn is_keyword(&self, keyword: &str) -> bool {
        self.kind == SqlTokenKind::Identifier && self.value == keyword
    }
}

/// Optional schema plus identifier name parsed from PostgreSQL DDL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualifiedIdentifier {
    pub schema: String,
    pub name: String,
}

/// Parsed single-statement `CREATE [UNIQUE] INDEX CONCURRENTLY` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcurrentIndexSpec {
    pub statement: String,
    pub unique: bool,
    pub index: QualifiedIdentifier,
    pub table: QualifiedIdentifier,
    pub probe_suffix: String,
    pub tablespace_name: String,
}

/// Normalizes CRLF and CR line endings to LF in one pass, matching Go's
/// `canonicalMigrationSQL`.
#[must_use]
pub fn canonical_migration_sql(content: &[u8]) -> Vec<u8> {
    let Some(first_cr) = content.iter().position(|&b| b == b'\r') else {
        return content.to_vec();
    };
    let mut canonical = Vec::with_capacity(content.len());
    canonical.extend_from_slice(&content[..first_cr]);
    let mut i = first_cr;
    while i < content.len() {
        if content[i] != b'\r' {
            canonical.push(content[i]);
            i += 1;
            continue;
        }
        canonical.push(b'\n');
        if i + 1 < content.len() && content[i + 1] == b'\n' {
            i += 2;
        } else {
            i += 1;
        }
    }
    canonical
}

/// Reports whether a migration file's first non-whitespace line is
/// `-- voicx:no-transaction` (matching Go's `noTransactionMigration`).
#[must_use]
pub fn no_transaction_migration(content: &[u8]) -> bool {
    let text = String::from_utf8_lossy(content);
    let mut remaining = text.as_ref();
    while !remaining.is_empty() {
        let line = if let Some(end) = remaining.find('\n') {
            let (head, tail) = remaining.split_at(end);
            remaining = &tail[1..];
            head
        } else {
            let head = remaining;
            remaining = "";
            head
        };
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return trimmed == "-- voicx:no-transaction";
        }
    }
    false
}

/// Quotes a PostgreSQL identifier identically to `github.com/lib/pq.QuoteIdentifier`.
#[must_use]
pub fn quote_identifier(name: &str) -> String {
    let end = name.find('\0').unwrap_or(name.len());
    let clean = &name[..end];
    format!("\"{}\"", clean.replace('"', "\"\""))
}

/// Accepts exactly one supported `CREATE [UNIQUE] INDEX CONCURRENTLY` statement
/// (matching Go's `parseNonTransactionalMigration`).
pub fn parse_non_transactional_migration(content: &str) -> Result<ConcurrentIndexSpec, String> {
    let statements = split_postgresql_statements(content)?;
    if statements.len() != 1 {
        return Err(format!(
            "non-transactional migration contains {} SQL statements, want exactly 1",
            statements.len()
        ));
    }
    parse_concurrent_index_statement(&statements[0])
        .map_err(|err| format!("unsupported non-transactional migration: {err}"))
}

/// Splits PostgreSQL SQL honoring single-quoted strings, `E'...'` escape
/// strings, double-quoted identifiers, dollar-quoted strings, `--` line
/// comments, and nested `/* ... */` block comments.
pub fn split_postgresql_statements(source: &str) -> Result<Vec<String>, String> {
    let bytes = source.as_bytes();
    let mut statements = Vec::with_capacity(1);
    let mut statement_start = 0usize;
    let mut has_sql = false;
    let mut i = 0usize;

    while i < bytes.len() {
        if is_sql_space(bytes[i]) {
            i += 1;
        } else if source[i..].starts_with("--") {
            i = skip_line_comment(bytes, i + 2);
        } else if source[i..].starts_with("/*") {
            i = skip_block_comment(source, i)?;
        } else if bytes[i] == b'\'' {
            has_sql = true;
            i = skip_single_quoted_string(bytes, i, is_escape_string_prefix(bytes, i))?;
        } else if bytes[i] == b'"' {
            has_sql = true;
            let (end, _) = scan_quoted_identifier(source, i)?;
            i = end;
        } else if bytes[i] == b'$' {
            if let Some(delimiter) = dollar_quote_delimiter(source, i) {
                has_sql = true;
                let after = i + delimiter.len();
                let Some(rel_end) = source[after..].find(delimiter) else {
                    return Err(format!("unterminated dollar-quoted string {delimiter}"));
                };
                i = after + rel_end + delimiter.len();
            } else {
                has_sql = true;
                i += 1;
            }
        } else if bytes[i] == b';' {
            if !has_sql {
                return Err(format!("empty SQL statement at byte {i}"));
            }
            statements.push(source[statement_start..i].trim().to_owned());
            i += 1;
            statement_start = i;
            has_sql = false;
        } else {
            has_sql = true;
            i += 1;
        }
    }

    if has_sql {
        statements.push(source[statement_start..].trim().to_owned());
    }
    Ok(statements)
}

/// Parses one `CREATE [UNIQUE] INDEX CONCURRENTLY` statement into its
/// structured identity and probe suffix.
pub fn parse_concurrent_index_statement(statement: &str) -> Result<ConcurrentIndexSpec, String> {
    let tokens = lex_postgresql_tokens(statement)?;
    let mut position = 0usize;

    let expect_keyword =
        |tokens: &[SqlToken], position: &mut usize, keyword: &str| -> Result<(), String> {
            if *position >= tokens.len() || !tokens[*position].is_keyword(keyword) {
                return Err(format!("expected {keyword}"));
            }
            *position += 1;
            Ok(())
        };

    expect_keyword(&tokens, &mut position, "create")?;
    let mut unique = false;
    if position < tokens.len() && tokens[position].is_keyword("unique") {
        unique = true;
        position += 1;
    }
    expect_keyword(&tokens, &mut position, "index")?;
    expect_keyword(&tokens, &mut position, "concurrently")?;
    if position < tokens.len() && tokens[position].is_keyword("if") {
        position += 1;
        expect_keyword(&tokens, &mut position, "not")?;
        expect_keyword(&tokens, &mut position, "exists")?;
    }

    let (index, next) = parse_qualified_identifier(&tokens, position)
        .map_err(|err| format!("index identity: {err}"))?;
    position = next;
    expect_keyword(&tokens, &mut position, "on")?;
    if position < tokens.len() && tokens[position].is_keyword("only") {
        position += 1;
    }
    let (table, next) = parse_qualified_identifier(&tokens, position)
        .map_err(|err| format!("target table identity: {err}"))?;
    if table.schema.is_empty() {
        return Err(errors_at_token(
            &tokens,
            position,
            "concurrent-index target table must be schema-qualified",
        ));
    }
    position = next;
    let suffix_position = position;

    if position < tokens.len() && tokens[position].is_keyword("using") {
        position += 1;
        if position >= tokens.len() || !tokens[position].is_identifier() {
            return Err(errors_at_token(
                &tokens,
                position,
                "expected index access method",
            ));
        }
        position += 1;
    }
    if position >= tokens.len() || tokens[position].raw != "(" {
        return Err(errors_at_token(
            &tokens,
            position,
            "expected index key list",
        ));
    }

    let (probe_suffix, tablespace_name) =
        probe_suffix_and_tablespace(statement, &tokens, suffix_position)?;
    if probe_suffix.trim().is_empty() || tokens[suffix_position].start >= statement.len() {
        return Err(errors_at_token(&tokens, position, "empty index definition"));
    }

    Ok(ConcurrentIndexSpec {
        statement: statement.to_owned(),
        unique,
        index,
        table,
        probe_suffix,
        tablespace_name,
    })
}

fn lex_postgresql_tokens(source: &str) -> Result<Vec<SqlToken>, String> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::with_capacity(32);
    let mut i = 0usize;

    while i < bytes.len() {
        if is_sql_space(bytes[i]) {
            i += 1;
        } else if source[i..].starts_with("--") {
            i = skip_line_comment(bytes, i + 2);
        } else if source[i..].starts_with("/*") {
            i = skip_block_comment(source, i)?;
        } else if bytes[i] == b'"' {
            let (end, value) = scan_quoted_identifier(source, i)?;
            tokens.push(SqlToken {
                kind: SqlTokenKind::QuotedIdentifier,
                raw: source[i..end].to_owned(),
                value,
                start: i,
                end,
            });
            i = end;
        } else if bytes[i] == b'\'' {
            let end = skip_single_quoted_string(bytes, i, is_escape_string_prefix(bytes, i))?;
            let raw = source[i..end].to_owned();
            tokens.push(SqlToken {
                kind: SqlTokenKind::Literal,
                raw: raw.clone(),
                value: raw,
                start: i,
                end,
            });
            i = end;
        } else if bytes[i] == b'$' {
            if let Some(delimiter) = dollar_quote_delimiter(source, i) {
                let after = i + delimiter.len();
                let Some(end_offset) = source[after..].find(delimiter) else {
                    return Err(format!("unterminated dollar-quoted string {delimiter}"));
                };
                let end = after + end_offset + delimiter.len();
                let raw = source[i..end].to_owned();
                tokens.push(SqlToken {
                    kind: SqlTokenKind::Literal,
                    raw: raw.clone(),
                    value: raw,
                    start: i,
                    end,
                });
                i = end;
            } else {
                let raw = source[i..i + 1].to_owned();
                tokens.push(SqlToken {
                    kind: SqlTokenKind::Symbol,
                    raw: raw.clone(),
                    value: raw,
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
        } else if is_identifier_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_identifier_continue(bytes[i]) {
                i += 1;
            }
            let raw = source[start..i].to_owned();
            let value = raw.to_lowercase();
            tokens.push(SqlToken {
                kind: SqlTokenKind::Identifier,
                raw,
                value,
                start,
                end: i,
            });
        } else if bytes[i] == b';' {
            return Err(format!("unexpected statement separator at byte {i}"));
        } else {
            let ch_len = source[i..].chars().next().map_or(1, char::len_utf8);
            let raw = source[i..i + ch_len].to_owned();
            tokens.push(SqlToken {
                kind: SqlTokenKind::Symbol,
                raw: raw.clone(),
                value: raw,
                start: i,
                end: i + ch_len,
            });
            i += ch_len;
        }
    }

    Ok(tokens)
}

fn parse_qualified_identifier(
    tokens: &[SqlToken],
    mut position: usize,
) -> Result<(QualifiedIdentifier, usize), String> {
    if position >= tokens.len() || !tokens[position].is_identifier() {
        return Err(errors_at_token(tokens, position, "expected identifier"));
    }
    let first = tokens[position].value.clone();
    if !valid_concurrent_index_name(&first) {
        return Err(format!("invalid identifier {}", quote(first.as_bytes())));
    }
    position += 1;
    if position >= tokens.len() || tokens[position].raw != "." {
        return Ok((
            QualifiedIdentifier {
                schema: String::new(),
                name: first,
            },
            position,
        ));
    }
    position += 1;
    if position >= tokens.len() || !tokens[position].is_identifier() {
        return Err(errors_at_token(
            tokens,
            position,
            "expected identifier after schema qualifier",
        ));
    }
    let second = tokens[position].value.clone();
    if !valid_concurrent_index_name(&second) {
        return Err(format!("invalid identifier {}", quote(second.as_bytes())));
    }
    position += 1;
    if position < tokens.len() && tokens[position].raw == "." {
        return Err(errors_at_token(
            tokens,
            position,
            "more than one schema qualifier",
        ));
    }
    Ok((
        QualifiedIdentifier {
            schema: first,
            name: second,
        },
        position,
    ))
}

fn valid_concurrent_index_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 63 {
        return false;
    }
    for r in name.chars() {
        if r < ' ' || r == '\x7f' {
            return false;
        }
    }
    true
}

fn probe_suffix_and_tablespace(
    statement: &str,
    tokens: &[SqlToken],
    start: usize,
) -> Result<(String, String), String> {
    let mut depth = 0isize;
    let mut remove_start: Option<usize> = None;
    let mut remove_end: Option<usize> = None;
    let mut tablespace = String::new();

    let mut position = start;
    while position < tokens.len() {
        let token = &tokens[position];
        match token.raw.as_str() {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth < 0 {
                    return Err(errors_at_token(
                        tokens,
                        position,
                        "unbalanced closing parenthesis",
                    ));
                }
            }
            _ => {
                if depth != 0 || !token.is_keyword("tablespace") {
                    if depth == 0 && token.is_keyword("where") {
                        break;
                    }
                    position += 1;
                    continue;
                }
                if remove_start.is_some() {
                    return Err(errors_at_token(
                        tokens,
                        position,
                        "multiple TABLESPACE clauses",
                    ));
                }
                if position + 1 >= tokens.len() || !tokens[position + 1].is_identifier() {
                    return Err(errors_at_token(
                        tokens,
                        position + 1,
                        "expected tablespace identifier",
                    ));
                }
                tablespace = tokens[position + 1].value.clone();
                remove_start = Some(token.start);
                remove_end = Some(tokens[position + 1].end);
                position += 1;
            }
        }
        position += 1;
    }

    if depth != 0 {
        return Err("unbalanced index-definition parentheses".to_owned());
    }

    let suffix_start = tokens[start].start;
    match (remove_start, remove_end) {
        (Some(rs), Some(re)) => {
            let combined = format!("{} {}", &statement[suffix_start..rs], &statement[re..]);
            Ok((combined.trim().to_owned(), tablespace))
        }
        _ => Ok((statement[suffix_start..].trim().to_owned(), String::new())),
    }
}

fn errors_at_token(tokens: &[SqlToken], position: usize, message: &str) -> String {
    if position >= tokens.len() {
        format!("{message} at end of statement")
    } else {
        format!("{message} near {}", quote(tokens[position].raw.as_bytes()))
    }
}

fn skip_line_comment(bytes: &[u8], mut position: usize) -> usize {
    while position < bytes.len() && bytes[position] != b'\n' {
        position += 1;
    }
    position
}

fn skip_block_comment(source: &str, mut position: usize) -> Result<usize, String> {
    let mut depth = 1usize;
    position += 2;
    while position < source.len() {
        if source[position..].starts_with("/*") {
            depth += 1;
            position += 2;
        } else if source[position..].starts_with("*/") {
            depth -= 1;
            position += 2;
            if depth == 0 {
                return Ok(position);
            }
        } else {
            position += 1;
        }
    }
    Err("unterminated block comment".to_owned())
}

fn skip_single_quoted_string(
    bytes: &[u8],
    mut position: usize,
    escape_backslash: bool,
) -> Result<usize, String> {
    position += 1;
    while position < bytes.len() {
        if escape_backslash && bytes[position] == b'\\' {
            position += 2;
            continue;
        }
        if bytes[position] != b'\'' {
            position += 1;
            continue;
        }
        if position + 1 < bytes.len() && bytes[position + 1] == b'\'' {
            position += 2;
            continue;
        }
        return Ok(position + 1);
    }
    Err("unterminated single-quoted string".to_owned())
}

fn scan_quoted_identifier(source: &str, mut position: usize) -> Result<(usize, String), String> {
    let bytes = source.as_bytes();
    let mut decoded = Vec::new();
    position += 1;
    while position < bytes.len() {
        if bytes[position] != b'"' {
            decoded.push(bytes[position]);
            position += 1;
            continue;
        }
        if position + 1 < bytes.len() && bytes[position + 1] == b'"' {
            decoded.push(b'"');
            position += 2;
            continue;
        }
        let value = String::from_utf8(decoded)
            .map_err(|_| "invalid UTF-8 in quoted identifier".to_owned())?;
        return Ok((position + 1, value));
    }
    Err("unterminated quoted identifier".to_owned())
}

fn dollar_quote_delimiter(source: &str, position: usize) -> Option<&str> {
    let bytes = source.as_bytes();
    if position > 0 && is_identifier_continue(bytes[position - 1]) {
        return None;
    }
    let mut end = position + 1;
    if end < bytes.len() && bytes[end] == b'$' {
        return Some("$$");
    }
    if end >= bytes.len() || !is_identifier_start(bytes[end]) {
        return None;
    }
    end += 1;
    while end < bytes.len() && is_identifier_continue_without_dollar(bytes[end]) {
        end += 1;
    }
    if end >= bytes.len() || bytes[end] != b'$' {
        return None;
    }
    Some(&source[position..=end])
}

fn is_escape_string_prefix(bytes: &[u8], quote_position: usize) -> bool {
    if quote_position == 0
        || (bytes[quote_position - 1] != b'e' && bytes[quote_position - 1] != b'E')
    {
        return false;
    }
    quote_position == 1 || !is_identifier_continue(bytes[quote_position - 2])
}

fn is_sql_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
}

fn is_identifier_start(b: u8) -> bool {
    b == b'_' || b >= 0x80 || b.is_ascii_alphabetic()
}

fn is_identifier_continue(b: u8) -> bool {
    is_identifier_continue_without_dollar(b) || b == b'$'
}

fn is_identifier_continue_without_dollar(b: u8) -> bool {
    is_identifier_start(b) || b.is_ascii_digit()
}
