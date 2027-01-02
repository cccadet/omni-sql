//! A tolerant SQL lexer. It never fails: unterminated strings, quotes and
//! comments run to the end of the input, which is what an editor needs
//! while the user is typing. Offsets are byte offsets into the input.

use crate::dialect::SqlDialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Ident,
    QuotedIdent,
    Keyword,
    String,
    Number,
    /// Bind parameter or variable: `?`, `$1`, `:name`, `@name`.
    Param,
    Punct,
    Operator,
    Comment,
    Whitespace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
    /// Identifier text without quotes (escapes undone); keyword in upper
    /// case; otherwise the source text.
    pub text: String,
}

impl Token {
    pub fn is_trivia(&self) -> bool {
        matches!(self.kind, TokenKind::Whitespace | TokenKind::Comment)
    }

    pub fn is_name(&self) -> bool {
        matches!(self.kind, TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword)
    }

    pub fn is_kw(&self, kw: &str) -> bool {
        self.kind == TokenKind::Keyword && self.text == kw
    }

    pub fn is_punct(&self, p: &str) -> bool {
        self.kind == TokenKind::Punct && self.text == p
    }

    pub fn quoted(&self) -> bool {
        self.kind == TokenKind::QuotedIdent
    }
}

fn ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn ident_cont(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

pub fn tokenize(input: &str, d: &SqlDialect) -> Vec<Token> {
    let bytes = input.as_bytes();
    let n = input.len();
    let mut out = Vec::new();
    let mut i = 0;
    let at = |i: usize, s: &str| input[i..].starts_with(s);
    while i < n {
        let c = input[i..].chars().next().unwrap();
        let start = i;
        let push = |out: &mut Vec<Token>, kind, end: usize, text: String| out.push(Token { kind, start, end, text });

        if c.is_whitespace() {
            let mut j = i;
            while let Some(ch) = input[j..].chars().next().filter(|ch| ch.is_whitespace()) {
                j += ch.len_utf8();
            }
            push(&mut out, TokenKind::Whitespace, j, input[i..j].to_string());
            i = j;
            continue;
        }
        if at(i, "/*") {
            let mut j = i + 2;
            let mut depth = 1;
            while j < n && depth > 0 {
                if d.nested_comments && at(j, "/*") {
                    depth += 1;
                    j += 2;
                } else if at(j, "*/") {
                    depth -= 1;
                    j += 2;
                } else {
                    j += input[j..].chars().next().unwrap().len_utf8();
                }
            }
            push(&mut out, TokenKind::Comment, j.min(n), input[i..j.min(n)].to_string());
            i = j.min(n);
            continue;
        }
        if at(i, "--") || (d.hash_comments && c == '#') || (d.slash_comments && at(i, "//")) {
            let j = input[i..].find('\n').map_or(n, |p| i + p);
            push(&mut out, TokenKind::Comment, j, input[i..j].to_string());
            i = j;
            continue;
        }
        // PostgreSQL dollar quoting: $$...$$ or $tag$...$tag$
        if d.dollar_strings && c == '$' && (i == 0 || !input[..i].chars().next_back().is_some_and(ident_cont)) {
            let rest = &input[i + 1..];
            let tag_len = rest.find(|ch: char| !(ch.is_alphanumeric() || ch == '_')).unwrap_or(rest.len());
            let tag_ok = rest[..tag_len].chars().next().is_none_or(|ch| !ch.is_ascii_digit());
            if tag_ok && rest[tag_len..].starts_with('$') {
                let delim = &input[i..i + tag_len + 2];
                let body = i + delim.len();
                let j = input[body..].find(delim).map_or(n, |p| body + p + delim.len());
                push(&mut out, TokenKind::String, j, input[i..j].to_string());
                i = j;
                continue;
            }
        }
        // BigQuery: '''…''' and """…""" run over lines and quotes, and "…" is a string.
        if d.double_quoted_strings && matches!(c, '\'' | '"') {
            let triple = bytes[i..].starts_with(&[bytes[i]; 3]);
            let close = if triple { &input[i..i + 3] } else { &input[i..i + 1] };
            let mut j = i + close.len();
            while j < n && !input.as_bytes()[j..].starts_with(close.as_bytes()) {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            let j = (j + close.len()).min(n);
            let j = (j..=n).find(|k| input.is_char_boundary(*k)).unwrap_or(n);
            push(&mut out, TokenKind::String, j, input[i..j].to_string());
            i = j;
            continue;
        }
        // Strings, with dialect prefixes: E'' (pg), N'' (mssql), X''/B''.
        let prefix = if matches!(c, 'e' | 'E' | 'n' | 'N' | 'x' | 'X' | 'b' | 'B') && bytes.get(i + 1) == Some(&b'\'') {
            1
        } else {
            0
        };
        if c == '\'' || prefix == 1 {
            let backslash = d.backslash_strings || (prefix == 1 && matches!(c, 'e' | 'E'));
            let mut j = i + prefix + 1;
            while j < n {
                match bytes[j] {
                    b'\\' if backslash => j += 2,
                    b'\'' if bytes.get(j + 1) == Some(&b'\'') => j += 2,
                    b'\'' => {
                        j += 1;
                        break;
                    }
                    _ => j += 1,
                }
            }
            let j = j.min(n);
            // Keep char boundaries even after a backslash before a multibyte char.
            let j = (j..=n).find(|k| input.is_char_boundary(*k)).unwrap_or(n);
            push(&mut out, TokenKind::String, j, input[i..j].to_string());
            i = j;
            continue;
        }
        if let Some(&(open, close)) = d.quotes.iter().find(|(o, _)| *o == c) {
            let mut j = i + open.len_utf8();
            let mut text = String::new();
            loop {
                match input[j..].chars().next() {
                    None => break,
                    Some(ch) if ch == close => {
                        if input[j + ch.len_utf8()..].starts_with(close) {
                            text.push(close);
                            j += 2 * ch.len_utf8();
                        } else {
                            j += ch.len_utf8();
                            break;
                        }
                    }
                    Some(ch) => {
                        text.push(ch);
                        j += ch.len_utf8();
                    }
                }
            }
            push(&mut out, TokenKind::QuotedIdent, j, text);
            i = j;
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let mut j = i + 1;
            while j < n {
                let ch = bytes[j];
                let exp_sign = matches!(ch, b'+' | b'-') && matches!(bytes[j - 1], b'e' | b'E');
                if ch.is_ascii_alphanumeric() || ch == b'.' || ch == b'_' || exp_sign {
                    j += 1;
                } else {
                    break;
                }
            }
            push(&mut out, TokenKind::Number, j, input[i..j].to_string());
            i = j;
            continue;
        }
        if ident_start(c) {
            let mut j = i;
            while let Some(ch) = input[j..].chars().next().filter(|ch| ident_cont(*ch)) {
                j += ch.len_utf8();
            }
            let word = &input[i..j];
            let upper = word.to_ascii_uppercase();
            if d.is_keyword(&upper) {
                push(&mut out, TokenKind::Keyword, j, upper);
            } else {
                push(&mut out, TokenKind::Ident, j, word.to_string());
            }
            i = j;
            continue;
        }
        // Parameters and variables.
        if matches!(c, '?' | '$' | ':' | '@') {
            let mut j = i + 1;
            if c == ':' && at(i, "::") {
                push(&mut out, TokenKind::Operator, i + 2, "::".into());
                i += 2;
                continue;
            }
            if c == '@' && at(i, "@@") {
                j += 1;
            }
            while let Some(ch) = input[j..].chars().next().filter(|ch| ident_cont(*ch)) {
                j += ch.len_utf8();
            }
            if j > i + 1 || c == '?' {
                push(&mut out, TokenKind::Param, j, input[i..j].to_string());
                i = j;
                continue;
            }
        }
        if matches!(c, '(' | ')' | ',' | ';' | '.' | '[' | ']' | '{' | '}') {
            push(&mut out, TokenKind::Punct, i + 1, c.to_string());
            i += 1;
            continue;
        }
        // Operators: greedy run of operator characters.
        let mut j = i;
        while let Some(ch) = input[j..].chars().next().filter(|ch| "+-*/<>=~!%^&|#@:?".contains(*ch)) {
            j += ch.len_utf8();
            if j - i >= 3 {
                break;
            }
        }
        if j == i {
            j = i + c.len_utf8();
        }
        push(&mut out, TokenKind::Operator, j, input[i..j].to_string());
        i = j;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_core::Dialect;

    fn kinds(sql: &str, d: Dialect) -> Vec<(TokenKind, String)> {
        tokenize(sql, SqlDialect::get(d)).into_iter().filter(|t| !t.is_trivia()).map(|t| (t.kind, t.text)).collect()
    }

    #[test]
    fn lexes_dialect_specifics() {
        use TokenKind::*;
        assert_eq!(
            kinds("select [a]]b], N'x''y' from t", Dialect::SqlServer),
            vec![
                (Keyword, "SELECT".into()),
                (QuotedIdent, "a]b".into()),
                (Punct, ",".into()),
                (String, "N'x''y'".into()),
                (Keyword, "FROM".into()),
                (Ident, "t".into())
            ]
        );
        let pg = kinds("select $tag$ ; ' $tag$, E'a\\'b', x::int /* a /* b */ c */ from \"T\"", Dialect::Postgres);
        assert_eq!(pg[1], (String, "$tag$ ; ' $tag$".into()));
        assert_eq!(pg[3], (String, "E'a\\'b'".into()));
        assert_eq!(pg[6], (Operator, "::".into()));
        assert_eq!(pg[8], (Keyword, "FROM".into()));
        assert_eq!(pg[9], (QuotedIdent, "T".into()));
        let my = kinds("select 'a\\'b' # c\n, `x`", Dialect::MySql);
        assert_eq!(my.len(), 4);
        // BigQuery: double quotes are strings, triple ones hold quotes and semicolons.
        let bq = kinds("select \"a;'\", '''x'; \"y\"''', `p-1.d.t` # c", Dialect::BigQuery);
        assert_eq!(bq.iter().map(|t| t.0).collect::<Vec<_>>(), [Keyword, String, Punct, String, Punct, QuotedIdent]);
        assert_eq!(kinds("select 'a\\'b' // c\n, $$ ; $$", Dialect::Snowflake).len(), 4);
        assert_eq!(kinds("select a // c\nfrom t", Dialect::Cassandra).len(), 4);
        assert_eq!(kinds("where a = $1 and b = :name and c = ?", Dialect::Postgres).iter().filter(|t| t.0 == Param).count(), 3);
    }

    #[test]
    fn is_tolerant_of_unterminated_input() {
        let toks = tokenize("select 'abc", SqlDialect::get(Dialect::Postgres));
        assert_eq!(toks.last().unwrap().kind, TokenKind::String);
        let toks = tokenize("select \"ab", SqlDialect::get(Dialect::Postgres));
        assert_eq!(toks.last().unwrap().text, "ab");
        let toks = tokenize("é ç 'ã\\", SqlDialect::get(Dialect::MySql));
        assert_eq!(toks.last().unwrap().end, "é ç 'ã\\".len());
    }
}
