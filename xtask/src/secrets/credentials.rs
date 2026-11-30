use std::{ops::Range, sync::LazyLock};

use pulldown_cmark::{Event, Parser};

use regex::Regex;
use yaml_rust2::{Yaml, YamlLoader};

pub(super) type Match = (usize, usize, &'static str);

fn literal(value: &str) -> bool {
    static TEMPLATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\A(?:\$[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$\([^()\r\n]+\)|\$?\{\{[^{}\r\n]+\}\}|<[^<>\r\n]+>|%[A-Za-z_][A-Za-z0-9_]*%)\z",
        )
        .expect("placeholder regex")
    });
    let value = value.trim();
    // Every placeholder is confined to a single line.
    if memchr::memchr2(b'\r', b'\n', value.as_bytes()).is_some() {
        return true;
    }
    !value.is_empty()
        && !TEMPLATE.is_match(value)
        && ![
            "password",
            "secret",
            "token",
            "placeholder",
            "example",
            "changeme",
            "redacted",
            "your_password",
            "your-password",
            "xxxxx",
            "*****",
            "...",
        ]
        .iter()
        .any(|placeholder| value.eq_ignore_ascii_case(placeholder))
}

fn yaml_credentials(node: &Yaml, user: bool) -> bool {
    match node {
        Yaml::Hash(map) => map.iter().any(|(key, value)| {
            let key = key.as_str().unwrap_or("");
            let credential = key == "client-key-data"
                || (user
                    && [
                        "token",
                        "password",
                        "id-token",
                        "refresh-token",
                        "access-token",
                        "client-secret",
                    ]
                    .contains(&key));
            (credential && value.as_str().is_some_and(literal))
                || yaml_credentials(value, user || key == "user")
        }),
        Yaml::Array(items) => items.iter().any(|item| yaml_credentials(item, user)),
        _ => false,
    }
}

fn pgpass(line: &str) -> Option<Vec<String>> {
    if line.starts_with('#') || line.bytes().filter(|&byte| byte == b':').take(4).count() < 4 {
        return None;
    }
    let mut fields = vec![String::new()];
    let mut chars = line.chars();
    while let Some(character) = chars.next() {
        if character == ':' && fields.len() < 5 {
            fields.push(String::new());
        } else {
            let character = if character == '\\' {
                chars.next()?
            } else {
                character
            };
            fields.last_mut().expect("one field").push(character);
        }
    }
    (fields.len() == 5).then_some(fields)
}

struct Tokens<'a> {
    text: &'a str,
    offset: usize,
}

impl Tokens<'_> {
    fn next(&mut self) -> Option<(usize, String)> {
        let bytes = self.text.as_bytes();
        loop {
            while bytes.get(self.offset).is_some_and(u8::is_ascii_whitespace) {
                self.offset += 1;
            }
            if bytes.get(self.offset) != Some(&b'#') {
                break;
            }
            while bytes
                .get(self.offset)
                .is_some_and(|byte| !matches!(*byte, b'\r' | b'\n'))
            {
                self.offset += 1;
            }
        }
        if self.offset == bytes.len() {
            return None;
        }
        let start = self.offset;
        let quoted = bytes[self.offset] == b'"';
        self.offset += usize::from(quoted);
        let mut value = String::new();
        while let Some(character) = self.text[self.offset..].chars().next() {
            if !quoted && character.is_ascii_whitespace() {
                break;
            }
            self.offset += character.len_utf8();
            if quoted && character == '"' {
                return Some((start, value));
            }
            if character == '\\' {
                let escaped = self.text[self.offset..].chars().next()?;
                self.offset += escaped.len_utf8();
                value.push(match escaped {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    other => other,
                });
            } else {
                value.push(character);
            }
        }
        (!quoted).then_some((start, value))
    }

    fn skip_macro(&mut self) {
        // Consume CRLF as one terminator; CR-only files use the same grammar.
        let next_line = |rest: &str| {
            rest.find(['\r', '\n']).map_or(rest.len(), |end| {
                end + if rest[end..].starts_with("\r\n") {
                    2
                } else {
                    1
                }
            })
        };
        self.offset += next_line(&self.text[self.offset..]);
        while self.offset < self.text.len() {
            let rest = &self.text[self.offset..];
            let length = next_line(rest);
            self.offset += length;
            if rest[..length].trim().is_empty() {
                break;
            }
        }
    }
}

fn netrc(text: &str, found: &mut Vec<Match>) {
    let mut tokens = Tokens { text, offset: 0 };
    let mut record = None;
    while let Some((start, token)) = tokens.next() {
        match token.as_str() {
            "machine" => record = tokens.next().map(|_| start),
            "default" => record = Some(start),
            "login" | "account" if record.is_some() => {
                tokens.next();
            }
            "password" if record.is_some() => {
                if let Some((_, value)) = tokens.next()
                    && literal(&value)
                {
                    found.push((
                        record.unwrap_or(start),
                        tokens.offset,
                        "local-netrc-credentials",
                    ));
                }
            }
            "macdef" if record.is_some() => {
                tokens.next();
                tokens.skip_macro();
            }
            _ => record = None,
        }
    }
}

fn code_spans(text: &str) -> Vec<Range<usize>> {
    if !text.contains('`') {
        return Vec::new();
    }
    Parser::new(text)
        .into_offset_iter()
        .filter_map(|(event, range)| {
            if !matches!(event, Event::Code(_)) {
                return None;
            }
            let source = &text[range.clone()];
            let delimiter = source.bytes().take_while(|byte| *byte == b'`').count();
            let content = range.start + delimiter..range.end - delimiter;
            // Even within a real CommonMark span, embedded unequal runs require
            // strict format extraction rather than a presentation exemption.
            (!text[content.clone()].contains('`')).then_some(content)
        })
        .collect()
}

fn assignment_value(text: &str) -> (String, usize) {
    grammar_value(text, ";")
}

fn credential_text<'a>(
    text: &'a str,
    spans: &[Range<usize>],
    key_start: usize,
    value_start: usize,
    limit: usize,
) -> &'a str {
    let prefix = &text[..key_start];
    let end = spans
        .get(spans.partition_point(|span| span.start < key_start))
        .filter(|span| span.start == key_start && span.end >= value_start)
        .map_or(text.len(), |span| span.end)
        .min(limit.max(value_start));
    let value = &text[value_start..end];
    if let Some(quote @ ('\'' | '"')) = prefix.chars().next_back()
        && !text[key_start..value_start].contains(quote)
    {
        &value[..value.find(quote).unwrap_or(value.len())]
    } else {
        value
    }
}

/// Longest multi-line (quoted or braced) value examined after a key. Real
/// credentials are far shorter; the cap keeps an unclosed quote or brace from
/// scanning to the end of the text once per key.
const VALUE_WINDOW: usize = 1024;

/// `start + window` rounded up to a char boundary and clamped to `text`.
fn window_end(text: &str, start: usize, window: usize) -> usize {
    let mut end = start.saturating_add(window).min(text.len());
    while !text.is_char_boundary(end) {
        end += 1;
    }
    end
}

fn grammar_value(text: &str, delimiters: &str) -> (String, usize) {
    let mut chars = text.char_indices();
    let Some((_, first)) = chars.next() else {
        return (String::new(), 0);
    };
    let end_quote = match first {
        '{' if !text.starts_with("{{") => Some('}'),
        '\'' | '"' => Some(first),
        _ => None,
    };
    if let Some(quote) = end_quote {
        // An unclosed value takes the whole (bounded) text; check with a
        // fast byte search before building the value char by char.
        if memchr::memchr(quote as u8, &text.as_bytes()[first.len_utf8()..]).is_none() {
            return (text.to_owned(), text.len());
        }
        let mut value = String::new();
        let mut chars = chars.peekable();
        while let Some((offset, character)) = chars.next() {
            if character == quote {
                if chars.peek().is_some_and(|(_, next)| *next == quote) {
                    chars.next();
                } else {
                    return (value, offset + character.len_utf8());
                }
            }
            value.push(character);
        }
        (text.to_owned(), text.len())
    } else {
        let length = text
            .find(|character: char| {
                ['\r', '\n'].contains(&character) || delimiters.contains(character)
            })
            .unwrap_or(text.len());
        (text[..length].trim().to_owned(), length)
    }
}

fn percent_decode(text: &str) -> String {
    let mut bytes = Vec::new();
    let mut offset = 0;
    while offset < text.len() {
        if text.as_bytes()[offset] == b'%'
            && let Some(pair) = text.get(offset + 1..offset + 3)
            && let Ok(byte) = u8::from_str_radix(pair, 16)
        {
            bytes.push(byte);
            offset += 3;
            continue;
        }
        bytes.push(text.as_bytes()[offset]);
        offset += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

// Key normalization is deliberately conservative, not a driver parser. Decode
// nested escapes only while the byte length shrinks; values still decode once
// so an encoded literal cannot turn into an exempt placeholder.
fn credential_key(raw: &str) -> String {
    let mut key = raw.to_ascii_lowercase();
    // Bounded: each pass is linear and real keys never nest this deep.
    for _ in 0..4 {
        if !key.contains('%') {
            break;
        }
        let decoded = percent_decode(&key).to_ascii_lowercase();
        if decoded.len() >= key.len() {
            break;
        }
        key = decoded;
    }
    key
}

fn password_key(key: &str) -> bool {
    simple_password_key(
        key.rsplit_once(['.', '-'])
            .map_or(key, |(_, segment)| segment),
    )
}

fn simple_password_key(key: &str) -> bool {
    ["password", "pwd", "pass", "passphrase"].contains(&key)
        || ["_pass", "_pwd", "_password", "_passphrase"]
            .iter()
            .any(|suffix| key.ends_with(suffix))
}

fn malformed_password_key(key: &str) -> bool {
    // Reject credential names with invalid/incomplete escapes or decoded
    // delimiters. These spellings need not authenticate to expose a literal.
    let mut skeleton = String::new();
    let mut chars = key.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '%' {
            for _ in 0..2 {
                if chars.peek().is_some_and(char::is_ascii_alphanumeric) {
                    chars.next();
                }
            }
        } else if character.is_ascii_alphanumeric() || character == '_' {
            skeleton.push(character);
        }
    }
    password_key(&skeleton)
        || key
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(password_key)
}

/// Whether a line prefix ends with a batch `if [/i] [not] ["]` directly
/// before a comparison operand. Callers pass the prefix from the line's
/// first non-blank byte, so a cut window never starts inside the indentation
/// and the sentinel cannot hide a real line start. Only a bounded tail is
/// examined.
fn batch_if(prefix: &str) -> bool {
    static BATCH_IF: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?:^[ \t]*|[(&|][ \t]*|\)[ \t]*else[ \t]+|\bdo[ \t]+|\bexist[ \t]+\S+[ \t]+)@?if(?:\s+/i)?(?:\s+not)?\s+["']?$"#)
            .expect("batch if regex")
    });
    const WINDOW: usize = 256;
    if prefix.len() <= WINDOW {
        return BATCH_IF.is_match(prefix);
    }
    let mut start = prefix.len() - WINDOW;
    while !prefix.is_char_boundary(start) {
        start += 1;
    }
    // A sentinel stops `^` from matching at the cut.
    BATCH_IF.is_match(&format!("x{}", &prefix[start..]))
}

/// A whole batch expansion operand: `%NAME%`, or `!NAME!` under delayed
/// expansion. Returns the variable name.
fn batch_variable_name(operand: &str) -> Option<&str> {
    let inner = operand
        .strip_prefix('%')
        .and_then(|rest| rest.strip_suffix('%'))
        .or_else(|| {
            operand
                .strip_prefix('!')
                .and_then(|rest| rest.strip_suffix('!'))
        })?;
    (!inner.is_empty() && !inner.contains(['%', '!', ' ', '\t'])).then_some(inner)
}

/// Batch `if` comparisons (`==`, `EQU`, `NEQ`) of a password variable with a
/// literal, in either operand order.
fn batch_comparisons(
    text: &str,
    lines: &[(usize, usize)],
    indents: &[usize],
    found: &mut Vec<Match>,
) {
    static COMPARISON: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?-u:\b)if(?:[ \t]+/i)?(?:[ \t]+not)?[ \t]+(?P<left>"[^"\r\n]*"|[^\s"=]+)(?:[ \t]*==[ \t]*|[ \t]+(?:equ|neq)[ \t]+)(?P<right>"[^"\r\n]*"|[^\s"()&|]+)"#)
            .expect("batch comparison regex")
    });
    let unquote = |operand: &str| {
        operand
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(operand)
            .to_owned()
    };
    for capture in COMPARISON.captures_iter(text) {
        let (left, right) = (
            capture.name("left").expect("left operand"),
            capture.name("right").expect("right operand"),
        );
        let operand_start = left.start() + usize::from(left.as_str().starts_with('"'));
        let content_start = indents[line_index(lines, left.start())];
        if !batch_if(&text[content_start..operand_start]) {
            continue;
        }
        let (left_value, right_value) = (unquote(left.as_str()), unquote(right.as_str()));
        if [(&left_value, &right_value), (&right_value, &left_value)]
            .into_iter()
            .any(|(variable, other)| {
                batch_variable_name(variable)
                    .is_some_and(|name| password_key(&credential_key(name)))
                    && batch_variable_name(other).is_none()
                    && literal(other)
            })
        {
            found.push((left.start(), right.end(), "local-connection-password"));
        }
    }
}

/// `(start, end)` of every line, excluding its terminator (CR, LF or CRLF).
fn line_bounds(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let (mut start, mut index) = (0, 0);
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                lines.push((start, index));
                index += if bytes.get(index + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                start = index;
            }
            b'\n' => {
                lines.push((start, index));
                index += 1;
                start = index;
            }
            _ => index += 1,
        }
    }
    lines.push((start, bytes.len()));
    lines
}

fn line_index(lines: &[(usize, usize)], position: usize) -> usize {
    lines
        .partition_point(|&(start, _)| start <= position)
        .saturating_sub(1)
}

/// Words that mark an unquoted Authorization value as prose.
const PROSE_STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "be", "but", "by", "can", "for", "from", "has", "have", "in",
    "is", "it", "may", "must", "of", "on", "or", "should", "that", "the", "then", "this", "to",
    "was", "were", "when", "which", "will", "with",
];

/// Lowercase words that name a scheme's parts rather than a token.
const PROSE_NOUNS: &[&str] = &[
    "auth",
    "authentication",
    "credential",
    "credentials",
    "header",
    "headers",
    "scheme",
    "token",
    "tokens",
    "value",
];

/// Longest Authorization value examined, folds included.
const AUTH_WINDOW: usize = 8 * 1024;

pub(super) fn scan(text: &str) -> Vec<Match> {
    static AUTH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?-u:\b)authorization(?:["']|`+)?[ \t]*:[ \t]*(?:(?:(?:![^\s]*[ \t]+)?[|>](?:[+-]?[1-9]?|[1-9][+-])(?:[ \t]+#[^\r\n]*)?[ \t]*)?(?:\r\n?|\n)[ \t]+)?(?P<quote>["']?)(?P<scheme>basic|bearer)(?:[ \t]+(?:(?:\r\n?|\n)[ \t]+)?|(?:\r\n?|\n)[ \t]+)"#)
            .expect("header regex")
    });
    static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)((?:(?-u:\b)[a-z_]|%)[a-z0-9_.%\-]*)["']?[ \t]*=[ \t]*"#)
            .expect("assignment regex")
    });
    // A value that reads the secret from the environment or a prompt, or
    // (in code) is computed by a call without string literals, is not itself
    // a credential. Lookups with a default value are not exempt: the default
    // can be the secret.
    static ENVIRONMENT_LOOKUP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\A(?:(?:os\.environ|process\.env|ENV)\[(?:"[A-Za-z_][A-Za-z_0-9]*"|'[A-Za-z_][A-Za-z_0-9]*')\]|process\.env\.[A-Za-z_][A-Za-z_0-9]*|(?:os\.environ\.get|os\.getenv|ENV\.fetch|System\.getenv|std::env::var|env::var)\((?:"[A-Za-z_][A-Za-z_0-9]*"|'[A-Za-z_][A-Za-z_0-9]*')\)[?!]?|(?:getpass\.)?getpass\((?:"[^"\r\n]*"|'[^'\r\n]*')?\))\z"#)
            .expect("environment regex")
    });
    static CALL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\A[A-Za-z_][A-Za-z0-9_.:]*\([^"'`]*\)[?!]?\z"#).expect("call regex")
    });
    static URI: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:[A-Za-z][A-Za-z0-9+.-]*|<scheme>)://[^\s:@/?#"'\\]*:"#)
            .expect("URI userinfo regex")
    });
    static AUTHORITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:^|[\s"'`(<;])(?P<key>[A-Za-z0-9_.-]+):"#).expect("bare authority regex")
    });
    let mut found = Vec::new();
    let spans = code_spans(text);
    let lines = line_bounds(text);
    // Where each line's content starts, after its leading blanks.
    let indents: Vec<usize> = lines
        .iter()
        .map(|&(start, end)| {
            start + text[start..end].len() - text[start..end].trim_start_matches([' ', '\t']).len()
        })
        .collect();
    if text.contains(['%', '!']) {
        batch_comparisons(text, &lines, &indents, &mut found);
    }
    if (text.contains("client-key-data") || text.contains("user"))
        && let Ok(documents) = YamlLoader::load_from_str(text)
        && documents
            .iter()
            .any(|document| yaml_credentials(document, false))
    {
        let id = if text.contains("client-key-data") {
            "local-kubeconfig-client-key"
        } else {
            "local-kubeconfig-user-credential"
        };
        found.push((0, text.len(), id));
    }
    let mut offset = 0;
    for line in text.split_inclusive(['\r', '\n']) {
        if let Some(fields) = pgpass(line.trim_end_matches(['\r', '\n']))
            && (fields[1] == "*" || fields[1].parse::<u16>().is_ok())
            && !fields[0].contains(['\'', '"', '`'])
            && (fields[0].starts_with('/') || !fields[0].contains(char::is_whitespace))
            && literal(&fields[4])
        {
            found.push((
                offset,
                offset + line.trim_end_matches(['\r', '\n']).len(),
                "local-pgpass-credentials",
            ));
        }
        offset += line.len();
    }
    if text.contains("machine") || text.contains("default") {
        netrc(text, &mut found);
    }
    for capture in AUTH.captures_iter(text) {
        let matched = capture.get(0).expect("whole match");
        let quote = &capture["quote"];
        // Only deeper indentation continues this header, including folds
        // consumed by AUTH before the value. Bound allocation to this value.
        let header_line = line_index(&lines, matched.start());
        let line_start = lines[header_line].0;
        let blanks = |s: &str| s.bytes().take_while(|b| matches!(b, b' ' | b'\t')).count();
        let base = indents[header_line] - line_start;
        // A YAML/Markdown list marker (`-`, `*`, `+`, `1.`, `1)`) puts the
        // item content at a deeper column. A line between the marker and the
        // content column ends the header only when it starts a new header;
        // otherwise it is a scalar continuation (a quoted fold may sit there).
        let rest = &text[line_start + base..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let marker_len = if digits > 0 {
            usize::from(matches!(rest.as_bytes().get(digits), Some(b'.' | b')'))) * (digits + 1)
        } else {
            usize::from(matches!(rest.as_bytes().first(), Some(b'-' | b'*' | b'+')))
        };
        let content = if marker_len > 0 && blanks(&rest[marker_len..]) > 0 {
            base + marker_len + blanks(&rest[marker_len..])
        } else {
            base
        };
        let starts_header = |line: &str| {
            if let Some(quote @ ('"' | '\'')) = line.chars().next() {
                return line[1..].split_once(quote).is_some_and(|(_, rest)| {
                    rest.trim_start_matches([' ', '\t']).starts_with(':')
                });
            }
            let name = line
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
                .count();
            name > 0
                && line[name..]
                    .trim_start_matches([' ', '\t'])
                    .starts_with(':')
        };
        let continues = |line: usize, limit: usize| {
            let n = indents[line] - lines[line].0;
            n > content
                || (n > base
                    && !starts_header(
                        &text[indents[line]..lines[line].1.min(limit).max(indents[line])],
                    ))
        };
        let folds = |start: usize, end: usize| {
            text[start..end]
                .match_indices(['\r', '\n'])
                .filter_map(move |(index, newline)| {
                    let next = start + index + 1;
                    if newline == "\n" && next >= 2 && text.as_bytes()[next - 2] == b'\r' {
                        return None;
                    }
                    let next = next
                        + usize::from(newline == "\r" && text.as_bytes().get(next) == Some(&b'\n'));
                    Some((index, next))
                })
        };
        let scheme = capture.name("scheme").expect("header scheme");
        let preceding_byte = text.as_bytes()[..matched.start()].last();
        let quoted = !quote.is_empty() || matches!(preceding_byte, Some(b'"' | b'\''));
        let window = window_end(text, matched.end(), AUTH_WINDOW);
        if folds(matched.start(), matched.end()).any(|(_, next)| {
            let line = line_index(&lines, next);
            !continues(line, window)
                || (next <= scheme.start() && !quoted && indents[line] - next <= content)
        }) {
            continue;
        }
        // Cut the value at the end of its continuation block before any
        // per-value search, so each header costs only its own lines. The walk
        // stops after a fixed byte window: rising indentation would otherwise
        // make every header walk all of the lines after it.
        let value_line = line_index(&lines, matched.end());
        let mut block_end = lines[value_line].1.min(window);
        for (line, &(start, end)) in lines.iter().enumerate().skip(value_line + 1) {
            if start >= window || !continues(line, window) {
                break;
            }
            block_end = end.min(window);
        }
        let raw = credential_text(text, &spans, matched.start(), matched.end(), block_end);
        let raw = if quote.is_empty() {
            raw
        } else {
            &raw[..raw.find(quote).unwrap_or(raw.len())]
        };
        // Preserve byte lengths so finding offsets still refer to the input.
        let unfolded = raw.replace(['\r', '\n'], " ");
        let (value, length) = grammar_value(&unfolded, "");
        let value = value.trim_end_matches(r"\n").trim_end_matches(r"\r");
        // Unquoted prose such as "the Authorization: Bearer header is ..."
        // names the scheme: a lowercase word that is a stop-word or a scheme
        // noun, or is followed by a stop-word, is not a token. A lowercase
        // token followed by other text (`abcdefghijklmnop -H ...`) still is.
        let prose = !quoted && {
            let mut words = value.split_whitespace();
            let first = words.next().unwrap_or("");
            let second = words
                .next()
                .unwrap_or("")
                .trim_end_matches(['.', ',', ';', ':'])
                .to_ascii_lowercase();
            !first.is_empty()
                && first.bytes().all(|b| b.is_ascii_lowercase())
                && (PROSE_STOP_WORDS.contains(&first)
                    || (!second.is_empty()
                        && (PROSE_NOUNS.contains(&first)
                            || PROSE_STOP_WORDS.contains(&second.as_str()))))
        };
        let short = !quoted && (value.len() < 5 || PROSE_NOUNS.contains(&value));
        if !prose && !short && literal(value) {
            found.push((
                matched.start(),
                matched.end() + length,
                "local-http-authorization",
            ));
        }
    }
    for capture in ASSIGNMENT.captures_iter(text) {
        // A batch expansion on the left of == is a value, not a key.
        let raw_key = &capture[1];
        let matched = capture.get(0).expect("whole match");
        let line = line_index(&lines, matched.start());
        let (line_start, line_end) = lines[line];
        let content_start = indents[line];
        // `==` and `===` compare; only adjacent signs count, so `= =`
        // stays an assignment of a value that starts with `=`.
        let comparison = text[matched.end()..].starts_with('=') && matched.as_str().ends_with('=');
        let batch_variable = raw_key.len() > 2
            && raw_key.starts_with('%')
            && raw_key.ends_with('%')
            && raw_key[1..raw_key.len() - 1]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'%' | b'.'));
        if !batch_variable && comparison {
            continue;
        }
        // The match already consumed blanks after the first =, so this
        // accepts == and = = but not a lone = assignment. Batch comparisons
        // are checked separately, with both operands, by `batch_comparisons`.
        if batch_variable
            && text[matched.end()..].starts_with('=')
            && batch_if(&text[content_start..matched.start()])
        {
            continue;
        }
        let key = credential_key(raw_key);
        if password_key(&key) || (capture[1].contains('%') && malformed_password_key(&key)) {
            let prefix = &text[..matched.start()];
            // Only a bounded stretch before the key decides its context
            // (quote, JDBC prefix, `;`); rescanning the whole line prefix
            // for every key on a long line would be quadratic.
            let mut lookback = matched.start().saturating_sub(VALUE_WINDOW).max(line_start);
            while !text.is_char_boundary(lookback) {
                lookback += 1;
            }
            let window = &text[lookback..matched.start()];
            let line = &window
                [memchr::memrchr2(b'\'', b'"', window.as_bytes()).map_or(0, |quote| quote + 1)..];
            let line_offset = matched.start() - line.len();
            let jdbc_offset = memchr::memrchr_iter(b':', line.as_bytes())
                .filter_map(|colon| colon.checked_sub(4))
                .find(|&start| line.as_bytes()[start..start + 4].eq_ignore_ascii_case(b"jdbc"));
            // A password-like key that is itself a JDBC query parameter
            // (including percent-encoded or malformed spellings) uses the
            // JDBC value grammar.
            let jdbc = (["password", "pwd"].contains(&key.as_str())
                || line.trim_end_matches('`').ends_with(['?', '&']))
                && jdbc_offset.is_some()
                && line.contains('?');
            let query = jdbc || line.trim_end_matches('`').ends_with(['?', '&']);
            let connection =
                line.contains(';') || ["password", "pwd", "pass"].contains(&key.as_str());
            let window = window_end(text, matched.end(), VALUE_WINDOW);
            let limit = if jdbc { line_end.min(window) } else { window };
            let value_text = credential_text(text, &spans, matched.start(), matched.end(), limit);
            let jdbc_quote = jdbc_offset
                .filter(|_| jdbc)
                .and_then(|offset| prefix[..line_offset + offset].chars().next_back())
                .filter(|quote| matches!(quote, '\'' | '"'));
            let value_text = if jdbc {
                if let Some(quote) = jdbc_quote {
                    &value_text[..value_text.find(quote).unwrap_or(value_text.len())]
                } else {
                    value_text
                }
            } else {
                value_text
            };
            let (value, length) = if jdbc {
                let length = value_text
                    .find(|c: char| c == '&' || (jdbc_quote.is_none() && c.is_whitespace()))
                    .unwrap_or(value_text.len());
                (value_text[..length].to_owned(), length)
            } else if query {
                grammar_value(value_text, "&#")
            } else if connection {
                assignment_value(value_text)
            } else {
                grammar_value(value_text, "")
            };
            let value = if query { percent_decode(&value) } else { value };
            // Qualified pass settings also describe modes and test outcomes.
            if !query
                && key
                    .rsplit_once(['.', '-'])
                    .is_some_and(|(_, segment)| segment == "pass" || segment.ends_with("_pass"))
                && ["true", "false", "enabled", "disabled", "ok"]
                    .iter()
                    .any(|flag| value.trim().eq_ignore_ascii_case(flag))
            {
                continue;
            }
            // A `;` before the key marks a connection string, whose values
            // may contain parentheses that only look like a call.
            if !query && line_end <= window {
                let rhs = text[matched.end()..line_end].trim_end();
                let expression = rhs.trim_end_matches(';').trim_end();
                let code = rhs.ends_with(';')
                    || ["let ", "const ", "var "]
                        .iter()
                        .any(|keyword| text[content_start..].starts_with(keyword));
                if ENVIRONMENT_LOOKUP.is_match(expression)
                    || code && !line.contains(';') && CALL.is_match(expression)
                {
                    continue;
                }
            }
            if literal(&value) {
                found.push((
                    matched.start(),
                    matched.end() + length,
                    if jdbc {
                        "local-jdbc-password"
                    } else {
                        "local-connection-password"
                    },
                ));
            }
        }
    }
    if !text.contains('@') {
        return found;
    }
    for (start, end, uri) in URI
        .find_iter(text)
        .map(|matched| (matched.start(), matched.end(), true))
        .chain(AUTHORITY.captures_iter(text).filter_map(|capture| {
            let key = capture.name("key")?;
            (key.as_str() != "mailto").then_some((key.start(), capture.get(0)?.end(), false))
        }))
    {
        // Userinfo and host fit in a fixed window; searching to the line end
        // for `@` would cost the rest of a long line on every match.
        let limit = lines[line_index(&lines, end)]
            .1
            .min(window_end(text, end, VALUE_WINDOW));
        let raw = credential_text(text, &spans, start, end, limit);
        if !uri && (raw.starts_with("//") || raw.starts_with(char::is_whitespace)) {
            continue;
        }
        let Some(at) = raw.find('@') else { continue };
        if !uri && raw[..at].contains(char::is_whitespace) {
            continue;
        }
        if raw[..at].contains(['\r', '\n', '\'', '"', '/', '\\']) {
            continue;
        }
        let host = raw[at + 1..]
            .split(|character: char| {
                character.is_whitespace()
                    || ['/', '?', '#', '\'', '"', '`', ')', '>'].contains(&character)
            })
            .next()
            .unwrap_or("");
        let decoded_host = percent_decode(host);
        if decoded_host.is_empty()
            || (!uri
                && !decoded_host.starts_with(|character: char| {
                    character.is_ascii_alphanumeric() || character == '[' || character == '/'
                }))
        {
            continue;
        }
        let expression = format!("{}{}@{host}", &text[start..end], &raw[..at]);
        let template = [
            "scheme://user:password@host",
            "<scheme>://user:password@host",
            "user:password@host",
        ]
        .contains(&expression.as_str());
        let decoded = percent_decode(&raw[..at]);
        let placeholder =
            !literal(&decoded) && (decoded.starts_with(['<', '$', '%', '{']) || decoded == "...");
        if !template && !placeholder && !decoded.is_empty() {
            found.push((
                start,
                end + at + 1 + host.len(),
                if uri {
                    "local-uri-credentials"
                } else {
                    "local-bare-authority-credentials"
                },
            ));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{secrets::Ruleset, util::Ctx};

    fn check(text: &str, expected: Option<&str>) {
        check_bytes(text.as_bytes(), expected);
    }

    fn check_bytes(bytes: &[u8], expected: Option<&str>) {
        static RULES: LazyLock<Ruleset> = LazyLock::new(|| {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
            Ruleset::load(&Ctx::local(&root)).expect("rules")
        });
        let hits = RULES.scan("docs/notes.txt", bytes);
        let text = String::from_utf8_lossy(bytes);
        if let Some(id) = expected {
            assert!(
                hits.iter().any(|hit| hit.message.contains(id)),
                "{text:?}: {hits:?}"
            );
        } else {
            assert!(hits.is_empty(), "{text:?}: {hits:?}");
        }
    }

    #[test]
    fn authorization_folds_support_all_line_endings() {
        let header = "Authorization";
        for newline in ["\n", "\r\n", "\r"] {
            for text in [
                format!("  {header}:{newline}    Bearer fixture-value"),
                format!("  {header}: Bearer{newline}    fixture-value"),
                format!("  {header}: Bearer <token>{newline}    fixture-value"),
            ] {
                let hits = scan(&text);
                assert!(
                    hits.contains(&(2, text.len(), "local-http-authorization")),
                    "{text:?}: {hits:?}"
                );
            }
        }
    }

    #[test]
    fn list_header_siblings_end_empty_and_placeholder_values() {
        let header = "Authorization";
        for newline in ["\n", "\r\n", "\r"] {
            for sibling in ["Accept", "'Accept'", "\"Accept\"", "X_Accept"] {
                for token in ["", " <token>"] {
                    check(
                        &format!("- {header}: Bearer{token}{newline}  {sibling}: application/json"),
                        None,
                    );
                }
            }
            check(
                &format!("- {header}:{newline}  Bearer tokens are rotated"),
                None,
            );
        }
    }

    #[test]
    fn many_ordinary_assignments_on_one_line() {
        assert!(scan(&"limit=10;".repeat(1_000)).is_empty());
    }

    #[test]
    fn jdbc_query_checks_the_whole_value_before_exempting_placeholders() {
        let key = "password";
        let url = "jdbc:postgresql://host/db";
        for suffix in ["", "&ssl=true", "#fragment"] {
            check(
                &format!("{url}?{key}='changeme'fixture{suffix}"),
                Some("local-jdbc-password"),
            );
            // C5-92-02: `#` belongs to a JDBC value, so it is no longer a
            // placeholder that ends there.
            check(
                &format!("url: \"{url}?{key}=%63hangeme{suffix}\""),
                (suffix == "#fragment").then_some("local-jdbc-password"),
            );
        }
    }

    #[test]
    fn batch_comparisons_allow_echo_suppression_and_dotted_variables() {
        for key in ["%DB_PASSWORD%", "%DB.PASSWORD%"] {
            for command in ["@if", "if", "  @if"] {
                check(&format!("{command} \"{key}\"==\"\" echo missing"), None);
            }
            for line in [
                format!("{key}==fixture-value"),
                format!("@if {key}=fixture-value"),
                format!("echo if {key}==fixture-value"),
            ] {
                check(&line, Some("local-connection-password"));
            }
        }
    }

    #[test]
    fn list_prefixed_headers_end_at_same_level_lines() {
        let auth = ["Author", "ization"].concat();
        for newline in ["\n", "\r\n"] {
            check(
                &format!("- {auth}: Bearer <token>{newline}  Accept: application/json"),
                None,
            );
            check(
                &format!("1. {auth}: Bearer <token>{newline}   Accept: application/json"),
                None,
            );
            // A quoted scalar may fold at the list content column.
            check(
                &format!("- \"{auth}: Bearer{newline}  batch-synthetic-value\"{newline}"),
                Some("local-http-authorization"),
            );
        }
    }

    #[test]
    fn indented_headers_preserve_boundaries_and_fold_offsets() {
        let header = "Authorization";
        for newline in ["\n", "\r\n"] {
            for prefix in ["headers:\n", "", "- item\n  ```http\n"] {
                for indent in ["  ", "    ", "\t"] {
                    let text = format!(
                        "{prefix}{indent}{header}: Bearer <token>{newline}{indent}Accept: application/json"
                    );
                    check(&text, None);
                    check(
                        &format!("{indent}{header}:{newline}{indent}Bearer tokens are rotated"),
                        None,
                    );
                    let text = format!(
                        "{indent}{header}: Bearer <token>{newline}{indent}  suffix{newline}{indent}Accept: application/json"
                    );
                    let hits = scan(&text);
                    let hit = hits
                        .iter()
                        .find(|hit| hit.2 == "local-http-authorization")
                        .expect("folded literal");
                    assert_eq!(
                        &text[hit.0..hit.1],
                        format!("{header}: Bearer <token>{newline}{indent}  suffix")
                    );
                }
            }
        }
        let block = format!("{header}: Bearer <token>\nAccept: application/json\n").repeat(10_000);
        check(&block, None);
    }

    #[test]
    fn batch_expansions_and_netrc_macros() {
        for key in ["PASSWORD", "DB_PASS"] {
            check(&format!("if \"%{key}%\"==\"\" echo missing"), None);
        }
        let key = "password";
        for newline in ["\r", "\n", "\r\n"] {
            let text = format!(
                "machine initial login user {key} <secret>{newline}macdef setup{newline}echo ignored{newline}{newline}machine host login user {key} <secret>{newline}"
            );
            check(&text, None);
            let text = text.replace(
                &format!("machine host login user {key} <secret>"),
                &format!("machine host login user {key} synthetic-value"),
            );
            check(&text, Some("local-netrc-credentials"));
        }
    }

    #[test]
    fn percent_wrapped_password_assignments_are_not_batch_comparisons() {
        let value = ["batch", "-synthetic-value"].concat();
        for key in ["%70assword%", "%70wd%", "%password%", "%DB_PASSWORD%"] {
            for prefix in ["", "?", "jdbc:postgresql://host/db?"] {
                check(&format!("{prefix}{key}={value}"), Some("password"));
                check(&format!("{prefix}{key}=<secret>"), None);
            }
            check(&format!("if {key}= ={value} echo x"), None);
            check(&format!("{key}= ={value}"), Some("password"));
            check(&format!("{key} == {value}"), Some("password"));
            check(&format!("[connection]\n{key}=={value}"), Some("password"));
        }
        for key in ["PASSWORD", "DB_PASS", "DB_PASSWORD"] {
            check(&format!("if \"%{key}%\"==\"\" echo missing"), None);
            // C5-92-01: a literal right-hand side is a credential.
            check(
                &format!("if %{key}%==defined echo present"),
                Some("local-connection-password"),
            );
            check(&format!("if \"%USER%_%{key}%\" == \"\" echo missing"), None);
        }
        for key in ["%70assword%", "password%GG", "%password%"] {
            for placeholder in ["<secret>", "%3Cpassword%3E"] {
                check(
                    &format!("url = \"jdbc:postgresql://host/db?{key}={placeholder}\""),
                    None,
                );
            }
            check(
                &format!("url = \"jdbc:postgresql://host/db?{key}=batch-synthetic\""),
                Some("password"),
            );
        }
    }

    #[test]
    fn source_fixtures_do_not_embed_credentials() {
        let text = include_str!("credentials.rs");
        let matches: Vec<_> = scan(text)
            .into_iter()
            .map(|(start, end, rule)| (rule, &text[start..end]))
            .collect();
        assert!(matches.is_empty(), "{matches:?}");
    }

    #[test]
    fn deferred_line_terminators_and_header_variants() {
        let value = ["followup", "-synthetic-value"].concat();
        let password_key = "Password";
        let short_key = "Pwd";
        let header = "Authorization";
        for newline in ["\n", "\r", "\r\n"] {
            let pg =
                format!("host:5432:db:user:<secret>{newline}host:5432:db:user:{value}{newline}");
            check(&pg, Some("local-pgpass-credentials"));
            let netrc = format!("# comment{newline}machine host login user password {value}");
            check(&netrc, Some("local-netrc-credentials"));
            check(
                &format!("{password_key}=<secret>{newline}{short_key}={value}"),
                Some("local-connection-password"),
            );
        }
        for field in [
            "Authorization",
            "authorization",
            "Proxy-Authorization",
            "`Authorization`",
            "\"Authorization\"",
        ] {
            for gap in [" ", "\t", "\r\n "] {
                for scheme in ["Basic", "Bearer"] {
                    let prefix = format!("{field}:{gap}{scheme}{gap}");
                    check(
                        &format!("{prefix}{value}"),
                        Some("local-http-authorization"),
                    );
                    check(&format!("{prefix}<token>"), None);
                    check(
                        &format!("{prefix}<token>\r\n {value}"),
                        Some("local-http-authorization"),
                    );
                }
            }
        }
        for suffix in ["&literal", "'literal", "\"literal", "`literal"] {
            check(
                &format!("{short_key}=<secret>{suffix};"),
                Some("local-connection-password"),
            );
            check(
                &format!("{header}: Bearer <token>{suffix}"),
                Some("local-http-authorization"),
            );
        }
    }

    #[test]
    fn deferred_encoded_and_malformed_credential_keys() {
        let value = ["followup", "-synthetic-value"].concat();
        for key in [
            "%2570assword",
            "%2570%2577%2564",
            "p%2561ssword",
            "password%",
            "password%2",
            "password%GG",
            "pass%ZZword",
            "%ZZpassword",
            "password%3D",
            "password%26",
            "pass%00word",
        ] {
            let prefix = format!("jdbc:postgresql://host/db?{key}");
            check(&format!("{prefix}={value}"), Some("password"));
            check(&format!("{prefix}=<secret>"), None);
        }
        for key in ["sslmode", "%2573slmode", "compass", "password_hint"] {
            check(&format!("jdbc:postgresql://host/db?{key}=require"), None);
        }
    }

    #[test]
    fn r15v5_01_encoded_uri_hosts_and_text_encodings() {
        let synthetic = ["r15v5", "-synthetic-credential"].concat();
        for host in ["%2Fvar%2Frun%2Fpostgresql", "%68ost", "_host", "[::1]"] {
            let prefix = ["postgresql", "://operator:"].concat();
            let uri = format!("{prefix}{synthetic}@{host}/db");
            for text in [uri.clone(), format!("let uri = \"{uri}\";\n")] {
                check(&text, Some("local-uri-credentials"));
                for width in [1, 2, 4] {
                    for big_endian in [false, true] {
                        let encoded: Vec<u8> = match width {
                            1 => text.as_bytes().to_vec(),
                            2 => text
                                .encode_utf16()
                                .flat_map(|unit| {
                                    if big_endian {
                                        unit.to_be_bytes()
                                    } else {
                                        unit.to_le_bytes()
                                    }
                                })
                                .collect(),
                            _ => text
                                .chars()
                                .flat_map(|character| {
                                    let unit = u32::from(character);
                                    if big_endian {
                                        unit.to_be_bytes()
                                    } else {
                                        unit.to_le_bytes()
                                    }
                                })
                                .collect(),
                        };
                        for alignment in 0..4 {
                            let mut bytes = vec![b'x'; alignment];
                            bytes.extend_from_slice(&encoded);
                            check_bytes(&bytes, Some("local-uri-credentials"));
                        }
                    }
                }
            }
            check(
                &format!("postgresql://operator:${{PASSWORD}}@{host}/db"),
                None,
            );
        }
    }

    #[test]
    fn cr_netrc_comments_and_quoted_header_names() {
        let value = ["followup", "-synthetic-credential"].concat();
        for newline in ["\n", "\r\n", "\r"] {
            check(
                &format!("# comment{newline}machine host login user password {value}"),
                Some("local-netrc-credentials"),
            );
            check(
                &format!("# comment{newline}machine host login user password <secret>"),
                None,
            );
        }
        for name in [
            "`Authorization`",
            "``Authorization``",
            "\"Authorization\"",
            "'Proxy-Authorization'",
        ] {
            for scheme in ["Basic", "Bearer"] {
                check(
                    &format!("{name}: {scheme} {value}"),
                    Some("local-http-authorization"),
                );
                check(&format!("{name}: {scheme} <token>"), None);
                for newline in ["\n", "\r\n"] {
                    check(
                        &format!("{name}: {scheme}{newline}\t{value}"),
                        Some("local-http-authorization"),
                    );
                    check(&format!("{name}: {scheme}{newline}\t<token>"), None);
                }
            }
        }
    }

    #[test]
    fn nested_keys_outside_jdbc_and_values_decode_once() {
        let value = ["followup", "-synthetic-credential"].concat();
        for key in ["%252570assword", "%252570wd", "DB_%252550ASS"] {
            check(&format!("{key}={value}"), Some("local-connection-password"));
        }
        for key in ["%25252570assword", "%25252570wd"] {
            let prefix = format!("jdbc:postgresql://localhost/db?{key}");
            check(&format!("{prefix}={value}"), Some("local-jdbc-password"));
            check(
                &format!("{prefix}=%253Cpassword%253E"),
                Some("local-jdbc-password"),
            );
        }
    }

    #[test]
    fn r15v5_02_encoded_jdbc_password_keys() {
        let synthetic = ["r15v5", "-synthetic-credential"].concat();
        for scheme in ["postgresql", "mysql"] {
            for key in [
                "%70assword",
                "%70wd",
                "%70%61%73%73%77%6f%72%64",
                "%70%77%64",
                "p%61ssword",
            ] {
                let prefix = format!("jdbc:{scheme}://localhost/db?user=grid&{key}");
                check(
                    &format!("url = \"{prefix}={synthetic}\""),
                    Some("local-jdbc-password"),
                );
                check(&format!("url = \"{prefix}=%3Cpassword%3E\""), None);
            }
        }
    }

    #[test]
    fn r15v5_03_nested_unequal_and_fenced_spans_use_strict_values() {
        let key = "DB_PASS";
        for text in [
            format!("Use `` `{key}=<password>`literal `` in examples."),
            format!("Use ``{key}=<password>`literal`` in examples."),
            format!("Use `{key}=<password>``literal` in examples."),
            format!("```text\n`{key}=<password>`literal\n```\n"),
            format!("~~~text\n`{key}=<password>`literal\n~~~\n"),
        ] {
            check(&text, Some("local-connection-password"));
        }
        for delimiter in ["`", "``", "```"] {
            check(
                &format!("Use {delimiter}{key}=<password>{delimiter} in examples."),
                None,
            );
        }
    }

    #[test]
    fn r15_kubeconfig_yaml_scalar_forms_and_placeholders() {
        for key in [
            "client-key-data",
            "token",
            "password",
            "id-token",
            "refresh-token",
            "access-token",
            "client-secret",
        ] {
            for style in ["|", "|-", "|+", ">", ">-", ">2-"] {
                for newline in ["\n", "\r\n"] {
                    for (value, detected) in [
                        ("c2Vuc2l0aXZlLWtleS1ieXRlcw==", true),
                        ("${VAR}", false),
                        ("<password>", false),
                    ] {
                        let text = format!("apiVersion: v1\nkind: Config\nusers:\n- name: admin\n  user:\n    {key}: {style}\n      {value}\n").replace('\n', newline);
                        let expected = detected.then_some(if key == "client-key-data" {
                            "local-kubeconfig-client-key"
                        } else {
                            "local-kubeconfig-user-credential"
                        });
                        check(&text, expected);
                    }
                }
            }
            for value in ["s3cr3t!", "${VAR}", "<password>"] {
                let json = serde_json::json!({"users": [{"user": {key: value}}]}).to_string();
                check(
                    &json,
                    (value == "s3cr3t!").then_some(if key == "client-key-data" {
                        "local-kubeconfig-client-key"
                    } else {
                        "local-kubeconfig-user-credential"
                    }),
                );
            }
        }
    }

    #[test]
    fn r15_pgpass_grammar_and_placeholders() {
        for prefix in [
            "postgres.prod.internal:5432:energy_grid:grid_user",
            "*:*:*:*",
            r"prod\:host:5432:db\:name:user name",
            r"localhost:5432:db:user\\name",
        ] {
            for password in [
                "my database password",
                "s3cr3t!",
                r"escaped\:colon\\slash",
                "p$a$$word",
                "${VAR}",
                "<password>",
            ] {
                let text = format!("{prefix}:{password}\r\n");
                check(
                    &text,
                    literal(password).then_some("local-pgpass-credentials"),
                );
            }
        }
        check("host:5432:database:user\n", None);
        check("ordinary prose: not a credential record\n", None);
        check(
            &format!(
                "#{}:{}:{}:{}:{}\n",
                "localhost", "5432", "db", "user", "s3cr3t!"
            ),
            None,
        );
    }

    #[test]
    fn r15_netrc_grammar_and_placeholders() {
        for prefix in [
            "machine energy-api.example.com",
            "default",
            "machine \"host with spaces\" login \"service user\"",
            "machine host\naccount service",
        ] {
            for password in [
                "s3cr3t!",
                "\"my database password\"",
                "\"escaped \\\"quote\\\" \\\\slash\"",
                "${VAR}",
                "\"<password>\"",
            ] {
                let text = format!("{prefix}\npassword {password}\n");
                check(
                    &text,
                    (!password.contains("VAR") && !password.contains("<password>"))
                        .then_some("local-netrc-credentials"),
                );
            }
        }
        check(
            "machine host login service\ndefault login anonymous\n",
            None,
        );
        check("machine learning is not password syntax\n", None);
        check(
            &format!(
                "machine host\nmacdef init\npassword {}\n\nlogin anonymous\n",
                "s3cr3t!"
            ),
            None,
        );
        check(
            &format!(
                "machine host\nmacdef init\nignored\n\npassword {}\n",
                "s3cr3t!"
            ),
            Some("local-netrc-credentials"),
        );
    }

    #[test]
    fn r15_http_authorization_literals_and_placeholders() {
        for scheme in ["Basic", "Bearer", "bEaReR"] {
            for value in [
                "dXNlcjpzM2NyM3Qh",
                "s3cr3t!",
                "${VAR}",
                "<password>",
                "$TOKEN",
                "{{ token }}",
            ] {
                check(
                    &format!("Authorization: {scheme} {value}\r\n"),
                    literal(value).then_some("local-http-authorization"),
                );
                check(
                    &format!("{{\"Authorization\": \"{scheme} {value}\"}}"),
                    literal(value).then_some("local-http-authorization"),
                );
            }
        }
        check("Authorization: negotiate\n", None);
    }

    #[test]
    fn r15_jdbc_password_query_and_placeholders() {
        for scheme in ["postgresql", "mysql", "sqlserver"] {
            for key in ["password", "PASSWORD", "pwd", "pass%77ord"] {
                for value in [
                    "s3cr3t!",
                    "p%40ss%20word",
                    "${VAR}",
                    "<password>",
                    "%24%7BVAR%7D",
                    "%3Cpassword%3E",
                ] {
                    check(
                        &format!("jdbc:{scheme}://localhost/db?user=grid&{key}={value}\n"),
                        literal(&percent_decode(value)).then_some("local-jdbc-password"),
                    );
                }
            }
        }
        check("jdbc:postgresql://localhost/db?user=grid&ssl=true\n", None);
    }

    #[test]
    fn r15_connection_strings_env_keys_and_placeholders() {
        for key in [
            "Password",
            "Pwd",
            "DB_PASS",
            "DB_PWD",
            "PWD",
            "PASSPHRASE",
            "DB_PASSWORD",
            "SSL_PASSPHRASE",
        ] {
            for value in [
                "s3cr3t!",
                "'my password'",
                "\"semi;colon\"",
                "{semi;colon}}brace}",
                "${VAR}",
                "<password>",
                "{<password>}",
                "\"${VAR}\"",
                "{{password}}",
                "%PASSWORD%",
            ] {
                let (parsed, _) = assignment_value(value);
                let text = format!("Server=localhost;User ID=grid;{key}={value};Database=grid\n");
                check(
                    &text,
                    literal(&parsed).then_some("local-connection-password"),
                );
                check(
                    &format!("export {key}={value}\n"),
                    literal(&parsed).then_some("local-connection-password"),
                );
            }
        }
        check(
            "Server=localhost;Database=grid;Integrated Security=true\n",
            None,
        );
    }

    #[test]
    fn r15v2_01_unquoted_multiword_connection_password() {
        let prefix = "Server=database.internal;Uid=operator;Pwd";
        for value in [
            "secret meadow2026",
            "<secret> meadow2026",
            "... meadow2026",
            "...`meadow2026",
            "<secret>`meadow2026",
            "ordinary meadow2026",
        ] {
            for ending in ["", ";", "\n", "\r\n", ";Database=grid"] {
                check(
                    &format!("{prefix}={value}{ending}"),
                    Some("local-connection-password"),
                );
            }
            check(
                &format!("`{prefix}={value};`"),
                Some("local-connection-password"),
            );
        }
    }

    #[test]
    fn r15v2_unquoted_assignment_consumes_the_complete_value() {
        for value in [
            "secret meadow2026",
            "<secret> meadow2026",
            "... meadow2026",
            "...`meadow2026",
            "<secret>`meadow2026",
            "realvalue`",
            "realvalue...",
            "real multiword password",
        ] {
            for ending in ["", ";Database=grid", "\nnext line", "\r\nnext line"] {
                let (parsed, length) = assignment_value(&format!("{value}{ending}"));
                assert_eq!(parsed, value);
                assert_eq!(length, value.len());
                assert!(literal(&parsed));
            }
        }
    }

    #[test]
    fn r15v2_placeholder_classification_is_anchored() {
        for template in [
            "<secret>",
            "...",
            "${VAR}",
            "$VAR",
            "$(command)",
            "{{password}}",
            "${{ secrets.PASSWORD }}",
            "%PASSWORD%",
            "secret",
        ] {
            assert!(!literal(template), "{template:?}");
            for value in [
                format!("{template} meadow2026"),
                format!("meadow2026 {template}"),
                format!("{template}-meadow2026"),
                format!("meadow2026-{template}"),
                format!("{template}`meadow2026"),
            ] {
                assert!(literal(&value), "{value:?}");
            }
        }
    }

    #[test]
    fn r15v2_markdown_connection_placeholder_controls() {
        let key = "Pwd";
        for delimiter in ["`", "``", "```"] {
            for template in ["<secret>", "...", "${VAR}", "${{ secrets.PASSWORD }}"] {
                for wrapper in [("", ""), ("\"", "\""), ("'", "'"), ("{", "}")] {
                    let escaped = if wrapper.0 == "{" {
                        template.replace('}', "}}")
                    } else {
                        template.to_owned()
                    };
                    let value = format!("{}{escaped}{}", wrapper.0, wrapper.1);
                    for ending in [".", ",", ";", ")", "", "\nMore documentation."] {
                        check(
                            &format!("Use {delimiter}{key}={value}{delimiter}{ending}"),
                            None,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn r15v2_literal_assignment_boundaries() {
        let key = "Pwd";
        for value in ["realvalue`", "realvalue...", "real multiword password"] {
            check(&format!("{key}={value}"), Some("local-connection-password"));
            check(
                &format!("Use `{key}={value}` in a fixture."),
                Some("local-connection-password"),
            );
        }
        check(
            &format!("Use ``{key}=...`meadow2026`` in a fixture."),
            Some("local-connection-password"),
        );
    }

    #[test]
    fn r15v2_whole_value_placeholders_only() {
        let key = "Pwd";
        let header = "Authorization";
        for template in [
            "<secret>",
            "...",
            "${VAR}",
            "$VAR",
            "$(command)",
            "{{password}}",
            "${{ secrets.PASSWORD }}",
            "%PASSWORD%",
            "secret",
        ] {
            check(&format!("{header}: Bearer {template}"), None);
            for value in [
                format!("{template}-meadow2026"),
                format!("meadow2026{template}"),
            ] {
                check(
                    &format!("{header}: Bearer {value}"),
                    Some("local-http-authorization"),
                );
            }
            for wrapper in ["", "\"", "'"] {
                let value = format!("{wrapper}{template}{wrapper}");
                check(&format!("{key}={value};"), None);
                check(&format!("Use `{key}={value}` in examples."), None);
                check(&format!("Use ``{key}={value}`` in examples."), None);
                for literal in [
                    format!("{template}-meadow2026"),
                    format!("meadow2026{template}"),
                    format!("{template} meadow2026"),
                    format!("{template}meadow2026{template}"),
                ] {
                    check(
                        &format!("{key}={wrapper}{literal}{wrapper};"),
                        Some("local-connection-password"),
                    );
                }
            }
        }
    }

    #[test]
    fn r15v2_bare_authority_password_boundary() {
        let authority = ["user:", "realpass", "@host"].concat();
        for text in [
            authority.clone(),
            format!("Use `{authority}` in a fixture."),
        ] {
            check(&text, Some("local-bare-authority-credentials"));
        }
        let template = ["user:", "password", "@host"].concat();
        check(&format!("Use `{template}` in examples."), None);
    }

    #[test]
    fn r15v3_01_review_authority_requires_redaction() {
        let authority = ["user:", "realpass", "@host"].concat();
        check(
            &format!("The authority text `{authority}` is accepted without a scheme at both"),
            Some("local-bare-authority-credentials"),
        );
        check(
            "The authority text `user:password@host` is accepted without a scheme at both",
            None,
        );
    }

    #[test]
    fn r15v3_02_unrelated_backticks_cannot_truncate_passwords() {
        let prefix = "Server=database.internal;Uid=operator;";
        let key = "Pwd";
        let value = ["secret", "`", " meadow2026"].concat();
        for marker in ["`", "|", "``"] {
            let text = format!(
                "fn main() {{ let marker = \"{marker}\"; let connection = \"{prefix}{key}={value};\"; let _ = (marker, connection); }}\n"
            );
            check(&text, Some("local-connection-password"));
        }
        check(
            &format!(r"Use \`{key}={value};"),
            Some("local-connection-password"),
        );
        for (opening, closing) in [("{", "}"), ("\"", "\""), ("'", "'")] {
            check(
                &format!("Use `{key}={opening}{value}{closing}` in a fixture."),
                Some("local-connection-password"),
            );
        }
        for delimiter in ["`", "``", "```"] {
            for attribute in ["Pwd", "password"] {
                check(
                    &format!("Use {delimiter}{attribute}=...{delimiter} in examples."),
                    None,
                );
            }
            for attribute in ["&password", "?password", "Server=...;Pwd"] {
                check(
                    &format!("Use {delimiter}{attribute}=...{delimiter} in examples."),
                    Some("local-connection-password"),
                );
            }
        }
    }

    #[test]
    fn r15v4_01_backtick_in_earlier_connection_attribute() {
        let value = ["secret", "` meadow2026"].concat();
        let connection = format!("Server=database.internal;Uid=`x=y;{}={value};", "Pwd");
        let source = format!(
            "fn main() {{ let connection = \"{connection}\"; assert!(connection.ends_with(\"{value};\")); }}\n"
        );
        for text in [
            source.clone(),
            format!("{connection}\n"),
            source.replace("Uid=`x=y;", "Uid=operator;"),
            source.replace(&format!("={value};"), &format!("={{{value}}};")),
        ] {
            check(&text, Some("local-connection-password"));
        }
    }

    #[test]
    fn backtick_positions_across_credential_grammars() {
        for (key, prefix, suffix, rule) in [
            (
                ["Pwd", "="].concat(),
                "Server=host;Uid=operator;",
                ";Database=grid",
                "local-connection-password",
            ),
            (
                ["password", "="].concat(),
                "jdbc:postgresql://host/db?user=operator&",
                "&ssl=true#fragment",
                "local-jdbc-password",
            ),
            (
                ["DB_PASS", "="].concat(),
                "export ",
                "\n",
                "local-connection-password",
            ),
            (
                ["Authorization", ": Bearer "].concat(),
                "",
                "\n",
                "local-http-authorization",
            ),
            (
                ["postgres", "://user:"].concat(),
                "",
                "@host/db\n",
                "local-uri-credentials",
            ),
            (
                ["user", ":"].concat(),
                "",
                "@host\n",
                "local-bare-authority-credentials",
            ),
        ] {
            for value in ["s3cr3t!", "${VAR}"] {
                let expected = (value != "${VAR}").then_some(rule);
                for position in [
                    "before-key",
                    "earlier-attribute",
                    "inside-value",
                    "after-value",
                ] {
                    let text = match position {
                        "before-key" if key.ends_with(':') => {
                            format!("{prefix}`{key}{value}{}`\n", suffix.trim_end())
                        }
                        "before-key" => format!("{prefix}`{key}{value}`{suffix}"),
                        "earlier-attribute" => format!("{prefix}earlier=`x=y;{key}{value}{suffix}"),
                        "inside-value" => {
                            format!("{prefix}{key}{}`{}{suffix}", &value[..1], &value[1..])
                        }
                        _ => format!("{prefix}{key}{value}`{suffix}"),
                    };
                    let result = if ["inside-value", "after-value"].contains(&position) {
                        Some(rule)
                    } else {
                        expected
                    };
                    check(&text, result);
                }
                for delimiter in ["`", "``", "```"] {
                    let (inside_suffix, outside_suffix) = if key.ends_with(':') {
                        (suffix.trim_end(), "\n")
                    } else {
                        ("", suffix)
                    };
                    check(
                        &format!(
                            "{prefix}{delimiter}{key}{value}{inside_suffix}{delimiter}{outside_suffix}"
                        ),
                        expected,
                    );
                    let internal = "`".repeat(delimiter.len() + 1);
                    check(
                        &format!(
                            "{prefix}{delimiter}{key}{value}{internal}literal{inside_suffix}{delimiter}{outside_suffix}"
                        ),
                        Some(rule),
                    );
                }
            }
        }
    }

    #[test]
    fn code_spans_require_an_immediate_key_and_exact_run_length() {
        let key = "Pwd";
        for text in [
            format!("Use ` {key}=<secret>` in examples."),
            format!("Use `Server=host;{key}=<secret>` in examples."),
            format!(r"Use \`{key}=<secret>` in examples."),
            format!("Use ``{key}=<secret>`literal`` in examples."),
            format!("Use `{key}=<secret>``literal` in examples."),
            format!("{key}=<secret>`"),
        ] {
            check(&text, Some("local-connection-password"));
        }
        check(&format!("Use `{key}=<secret>`arbitrary prose."), None);
        check(&format!("Use ``{key}=<secret>``arbitrary prose."), None);
    }

    #[test]
    fn credential_formats_keep_their_own_delimiters_and_encoding() {
        let connection_key = "Pwd";
        let env_key = "DB_PASS";
        let query = "jdbc:postgresql://host/db?password";
        let header = "Authorization";
        let uri = "postgres://user";
        for quote in ['\'', '"'] {
            check(
                &format!(
                    "Server=host;Uid=oper{quote}ator;{connection_key}=<secret>{quote}literal;"
                ),
                Some("local-connection-password"),
            );
        }
        for suffix in ["&literal", "#literal", "'literal", "\"literal", "`literal"] {
            check(
                &format!("{connection_key}=<secret>{suffix};"),
                Some("local-connection-password"),
            );
        }
        for suffix in [";literal", "`literal"] {
            check(
                &format!("{query}=<secret>{suffix}"),
                Some("local-jdbc-password"),
            );
            check(
                &format!("{env_key}=<secret>{suffix}"),
                Some("local-connection-password"),
            );
            check(
                &format!("{header}: Bearer <secret>{suffix}"),
                Some("local-http-authorization"),
            );
        }
        check(&format!("{query}=<secret>&ssl=true"), None);
        // C5-92-02: `#` does not end a JDBC value.
        check(
            &format!("{query}=<secret>#fragment"),
            Some("local-jdbc-password"),
        );
        for template in ["<secret>", "${VAR}", "$VAR", "%VAR%", "..."] {
            check(&format!("{env_key}={template}\n"), None);
            check(&format!("{env_key}=\"{template}\"\n"), None);
            check(&format!("{uri}:{template}@host/db"), None);
        }
        check(&format!("{query}=%3Csecret%3E"), None);
        check(&format!("url = \"{query}=<secret>\""), None);
        check(&format!("{uri}:%3Csecret%3E@host/db"), None);
        check(
            &format!("{env_key}=%3Csecret%3E"),
            Some("local-connection-password"),
        );
        check(
            &format!("{header}: Bearer %3Csecret%3E"),
            Some("local-http-authorization"),
        );
        check(
            &format!("{uri}:%253Csecret%253E@host/db"),
            Some("local-uri-credentials"),
        );
    }

    #[test]
    fn documentation_authorization_placeholders_and_descriptions() {
        for scheme in ["Basic", "Bearer"] {
            for value in ["<token>", "<EXAMPLE_TOKEN>", "<EXAMPLE_BASE64>", "..."] {
                check(&format!("Use `Authorization: {scheme} {value}`."), None);
                for newline in [r"\n", r"\r\n"] {
                    check(
                        &format!("printf 'Authorization: {scheme} {value}{newline}'"),
                        None,
                    );
                }
            }
            check(
                &format!("Rule descriptions mention `Authorization: {scheme}` headers."),
                None,
            );
            check(
                &format!("Use `Authorization: {scheme} s3cr3t!` instead."),
                Some("local-http-authorization"),
            );
            check(
                &format!("Use `Authorization: {scheme} <token>s3cr3t!` instead."),
                Some("local-http-authorization"),
            );
            check(
                &format!(r"printf 'Authorization: {scheme} s3cr3t!\n'"),
                Some("local-http-authorization"),
            );
        }
        check("`Authorization: Bearer` and `Authorization: Basic`", None);
        check(
            &["Authorization", ": Bearer\nordinary prose\n"].concat(),
            None,
        );
        let header = "Authorization";
        check(
            &format!("`{header}: Bearer <token>`; `{header}: Bearer s3cr3t!`"),
            Some("local-http-authorization"),
        );
    }

    #[test]
    fn documentation_connection_placeholders_and_descriptions() {
        for key in ["Password", "Pwd", "DB_PASS", "DB_PWD", "PASSPHRASE"] {
            for value in ["<secret>", "<EXAMPLE_PASSWORD>", "...", "\"...\"", "{...}"] {
                check(
                    &format!("The `{key}={value}` attribute is documented."),
                    None,
                );
            }
            check(&format!("Describe `{key}=` without a value."), None);
            check(
                &format!("A literal `{key}=s3cr3t!` remains forbidden."),
                Some("local-connection-password"),
            );
            check(
                &format!("`{key}=<secret>` and `{key}=s3cr3t!`"),
                Some("local-connection-password"),
            );
        }
        let key = "Password";
        let abbreviation = "Pwd";
        check(
            &format!("Parameters `{key}=...`, `{abbreviation}=...` are examples."),
            None,
        );
        check(
            &format!("`{key}=`, `{abbreviation}=` name the attributes."),
            None,
        );
        check(
            &format!(
                "`{key}=<secret>` or `{abbreviation}=<secret>` (e.g., `Server=...;{abbreviation}=...;`)."
            ),
            None,
        );
    }

    #[test]
    fn documentation_jdbc_placeholders_and_literals() {
        let url = "jdbc:postgresql://host/db";
        let key = "password";
        for value in [
            "<password>",
            "<EXAMPLE_PASSWORD>",
            "%3Cpassword%3E",
            "...",
            "%2E%2E%2E",
        ] {
            check(&format!("Use {url}?`{key}={value}` in examples."), None);
        }
        check(
            &format!("jdbc:<driver>://<host>:<port>/<database>?user=<user>&`{key}=<password>`"),
            None,
        );
        check(
            &format!("Use `{url}?{key}=s3cr3t!` in a fixture."),
            Some("local-jdbc-password"),
        );
        check(
            &format!("`{url}?{key}=<password>` and `{}=s3cr3t!`", "DB_PASS"),
            Some("local-connection-password"),
        );
    }

    #[test]
    fn documentation_uri_templates_are_narrowly_exempted() {
        let separator = "://";
        for template in [
            format!("scheme{separator}user:password@host"),
            format!("<scheme>{separator}user:password@host"),
            format!("postgres{separator}<user>:<password>@host/db"),
            format!("postgres{separator}user:...@host/db"),
        ] {
            check(
                &format!("The `{template}` template describes URI credentials."),
                None,
            );
        }
        for literal in [
            format!("scheme{separator}user:s3cr3t!@host"),
            format!("scheme{separator}user:password@production.example"),
            format!("postgres{separator}user:password@host"),
            format!("scheme{separator}other:password@host"),
            format!("scheme{separator}user:password@host.example"),
            format!("postgres{separator}user:...s3cr3t!@host/db"),
        ] {
            check(
                &format!("A literal `{literal}` is forbidden."),
                Some("local-uri-credentials"),
            );
        }
        check(
            &format!(
                "`scheme{separator}user:password@host` and `postgres{separator}user:s3cr3t!@host/db`"
            ),
            Some("local-uri-credentials"),
        );
    }

    #[test]
    fn c5_92_01_batch_comparisons_check_the_right_hand_side() {
        let key = ["DB_PASS", "WORD"].concat();
        let value = ["Sup3r", "S3cret!"].concat();
        for command in ["if", "if /i not"] {
            check(
                &format!("{command} \"%{key}%\"==\"{value}\" goto ok"),
                Some("local-connection-password"),
            );
            check(&format!("{command} \"%{key}%\"==\"\" goto ok"), None);
            check(
                &format!("{command} \"%{key}%\"==\"<secret>\" goto ok"),
                None,
            );
            check(&format!("{command} %{key}%==%OTHER% goto ok"), None);
        }
        let suffix = ["hunter", "2x"].concat();
        check(
            &format!("if %{key}%==%{key}%{suffix} echo"),
            Some("local-connection-password"),
        );
    }

    #[test]
    fn c5_92_02_jdbc_values_include_hash() {
        let key = ["pass", "word"].concat();
        let value = ["S3cret", "Value"].concat();
        for prefix in ["#", "<secret>#"] {
            check(
                &format!("jdbc:postgresql://h/db?{key}={prefix}{value}"),
                Some("local-jdbc-password"),
            );
        }
    }

    #[test]
    fn c5_92_04_dotted_and_hyphenated_keys() {
        let value = ["S3cret", "Value"].concat();
        for key in ["spring.datasource.pass", "db-pass", "DB.PASS"] {
            let key = [key, "word"].concat();
            let key = if key.starts_with("DB.") {
                key.to_ascii_uppercase()
            } else {
                key
            };
            check(&format!("{key}={value}"), Some("local-connection-password"));
            check(&format!("{key}=<secret>"), None);
        }
    }

    #[test]
    fn c5_92_05_yaml_block_scalar_authorization() {
        let header = ["Author", "ization"].concat();
        let value = ["s3cr3t", "value"].concat();
        for marker in [">-", "|", ">", "|+", ">2"] {
            check(
                &format!("headers:\n  {header}: {marker}\n    Bearer {value}"),
                Some("local-http-authorization"),
            );
            check(
                &format!("headers:\n  {header}: {marker}\n    Bearer <token>"),
                None,
            );
        }
    }

    /// Every value grammar must stay linear on adversarial input. Add an
    /// entry here for each new grammar or value walk.
    #[test]
    fn c5_92_03_long_inputs_scan_in_linear_time() {
        let key = ["pass", "word"].concat();
        let header = ["Author", "ization"].concat();
        let fill = |unit: String| unit.repeat(200_000_usize.div_ceil(unit.len()));
        let connection_rule = "local-connection-password";
        let authorization_rule = "local-http-authorization";
        let cases = [
            (
                "jdbc",
                fill(format!("jdbc:postgresql://h/db?{key}=<secret>\n")),
                None,
            ),
            ("batch", "%A%==x ".repeat(30_000_usize.div_ceil(7)), None),
            (
                "unclosed brace",
                format!("{key}={{\n").repeat(20_000),
                Some((20_000, connection_rule)),
            ),
            (
                "unclosed quote",
                format!("\"{key}=x\n").repeat(20_000),
                Some((20_000, connection_rule)),
            ),
            (
                "authorization rising indentation",
                (0..400)
                    .map(|i| format!("{}{header}: Bearer x\n", " ".repeat(i)))
                    .collect(),
                Some((399, authorization_rule)),
            ),
            (
                "authorization unclosed quote",
                fill(format!("{header}: \"Bearer x\n  ")),
                Some((7_408, authorization_rule)),
            ),
            (
                "authorization folds",
                fill(format!("{header}:\n   Bearer\n    ")),
                Some((1, authorization_rule)),
            ),
            ("uri userinfo", fill("a://b:".to_owned()) + "@h", None),
            ("bare authority", fill(" b:".to_owned()) + "@h", None),
            (
                "batch comparisons",
                fill("if \"%DB_PASS%\"==\"\" (".to_owned()),
                None,
            ),
            (
                "batch indentation",
                " ".repeat(200_000) + &"if %X%==%Y% ".repeat(5_000),
                None,
            ),
            (
                "netrc",
                fill("machine m login l macdef x\n".to_owned()),
                None,
            ),
            ("pgpass", fill("h:5432:d:u:<secret>\n".to_owned()), None),
            (
                "connection",
                fill(format!("Server=h;{key}=<secret>;")),
                None,
            ),
        ];
        // Compile the lazy regexes outside the timed scans.
        scan(&cases[0].1[..80]);
        // Take the best of three to limit the effect of scheduler stalls.
        let elapsed = |text: &str| {
            (0..3)
                .map(|_| {
                    let started = std::time::Instant::now();
                    let findings = scan(text);
                    (started.elapsed(), findings)
                })
                .min_by_key(|(duration, _)| *duration)
                .expect("three attempts")
        };
        for (name, text, expected) in cases {
            let quarter_text = match name {
                "batch indentation" => " ".repeat(50_000) + &"if %X%==%Y% ".repeat(1_250),
                "uri userinfo" | "bare authority" => {
                    // Preserve the suffix that activates authority scanning.
                    let body = text.strip_suffix("@h").expect("authority suffix");
                    let unit_length = if name == "uri userinfo" { 6 } else { 3 };
                    body[..body.len() / (4 * unit_length) * unit_length].to_owned() + "@h"
                }
                _ => text[..text.len() / 4].to_owned(),
            };
            let (quarter, _) = elapsed(&quarter_text);
            let (best, hits) = elapsed(&text);
            let ratio = best.as_secs_f64() / quarter.as_secs_f64();
            eprintln!("{name}: {ratio:.2}x ({best:?} full, {quarter:?} quarter)");
            let (count, rule) = expected.unwrap_or((0, ""));
            assert_eq!(hits.len(), count, "{name}: finding count");
            assert!(hits.iter().all(|hit| hit.2 == rule), "{name}: finding rule");
            assert!(
                ratio < 8.0,
                "{name}: {ratio:.2}x ({best:?} full, {quarter:?} quarter)"
            );
        }
    }

    #[test]
    fn c5_92_06_code_comparisons_and_computed_values() {
        let key = ["pass", "word"].concat();
        for line in [
            format!("if {key} == confirm_{key}:"),
            "if (db_pass == other) { }".to_owned(),
            format!("x if {key}==\"\" else y"),
            format!("if {key} === other {{ }}"),
            format!("let {key} = read_{key}()?;"),
            format!("let {} = compute();", "pass"),
            format!("const {key} = process.env.DB_PASSWORD;"),
            format!("{key} = os.environ[\"DB_PASSWORD\"]"),
        ] {
            check(&line, None);
        }
        let value = ["S3cret", "Value"].concat();
        check(
            &format!("let {key} = \"{value}\";"),
            Some("local-connection-password"),
        );
        check(
            &format!("{key} = compute()"),
            Some("local-connection-password"),
        );
        check(
            &format!("let {key} = \"compute()\";"),
            Some("local-connection-password"),
        );
    }

    #[test]
    fn c5_92_07_prose_scheme_mentions() {
        let header = ["Author", "ization"].concat();
        check(
            &format!("Send the {header}: Bearer header with each request."),
            None,
        );
        check(&format!("The {header}: Basic scheme is deprecated."), None);
    }

    #[test]
    fn c5_92_08_nested_batch_if_forms() {
        let key = ["DB_PASS", "WORD"].concat();
        let value = ["Sup3r", "S3cret!"].concat();
        for prefix in [") else if", "if exist x if", "for %%f in (*) do if"] {
            check(&format!("{prefix} \"%{key}%\"==\"\" ("), None);
            check(
                &format!("{prefix} \"%{key}%\"==\"{value}\" ("),
                Some("local-connection-password"),
            );
        }
    }

    #[test]
    fn c5r2_03_block_scalar_headers_with_indent_comment_and_tag() {
        let header = ["Author", "ization"].concat();
        let value = ["s3cr3t", "value"].concat();
        for marker in [
            "|2-",
            ">1+",
            ">-  # folded",
            "|  # literal",
            "!!str |",
            "!str >-",
        ] {
            check(
                &format!("headers:\n  {header}: {marker}\n    Bearer {value}"),
                Some("local-http-authorization"),
            );
            check(
                &format!("headers:\n  {header}: {marker}\n    Bearer <token>"),
                None,
            );
        }
    }

    #[test]
    fn c5r2_04_jdbc_values_end_at_whitespace() {
        let key = ["pass", "word"].concat();
        let value = ["S3cret", "Value"].concat();
        check(
            &format!("url=jdbc:postgresql://h/db?user=x&{key}=${{DB_PASSWORD}} # from env"),
            None,
        );
        check(
            &format!("url=jdbc:postgresql://h/db?user=x&{key}={value} # from vault"),
            Some("local-jdbc-password"),
        );
        check(
            &format!("url=\"jdbc:postgresql://h/db?{key}=${{DB_PASSWORD}} {value}\""),
            Some("local-jdbc-password"),
        );
    }

    #[test]
    fn c5r2_05_batch_operand_order_and_operators() {
        let key = ["DB_PASS", "WORD"].concat();
        let value = ["S3cret", "Value"].concat();
        for line in [
            format!("if \"{value}\"==\"%{key}%\" goto ok"),
            format!("if /i \"%{key}%\" EQU \"{value}\" goto ok"),
            format!("if not \"%{key}%\" neq \"{value}\" goto ok"),
            format!("if \"{value}\" EQU \"%{key}%\" goto ok"),
            format!("if \"!{key}!\"==\"{value}\" goto ok"),
            format!("{}if \"%{key}%\"==\"{value}\" goto ok", " ".repeat(300)),
        ] {
            check(&line, Some("local-connection-password"));
        }
        for line in [
            format!("if \"%{key}%\"==\"!EXPECTED!\" goto ok"),
            format!("if \"!EXPECTED!\" EQU \"%{key}%\" goto ok"),
            format!("if /i \"%{key}%\" EQU \"\" goto missing"),
            format!("if \"%{key}%\" NEQ \"<secret>\" goto ok"),
            format!("if \"%USERNAME%\"==\"{value}\" goto ok"),
            format!("{}if \"%{key}%\"==\"\" echo missing", " ".repeat(300)),
            format!("{}if \"%{key}%\"==\"\" echo missing", "\t ".repeat(300)),
        ] {
            check(&line, None);
        }
    }

    #[test]
    fn c5r2_06_dotted_keys_need_a_password_segment() {
        for line in [
            "encoder.two-pass=enabled",
            "test.pass=true",
            "check-pass = ok",
            "app.db_pass=enabled",
        ] {
            check(line, None);
        }
        let value = ["S3cret", "Value"].concat();
        for key in [
            "db_pass",
            "app.pwd",
            "tls.passphrase",
            "db-password",
            &["app.db_", "password"].concat(),
            &["spring.datasource.admin_", "password"].concat(),
            "db.pass",
        ] {
            check(&format!("{key}={value}"), Some("local-connection-password"));
        }
    }

    #[test]
    fn c5r2_07_calls_with_literals_are_not_exempt() {
        let key = ["pass", "word"].concat();
        let value = ["S3cret", "Value"].concat();
        for line in [
            format!("const {key} = Buffer.from(\"{value}\").toString();"),
            format!("let {key} = String::from(\"{value}\");"),
            format!("const {key} = atob(\"UzNjcmV0VmFsdWU=\");"),
            format!("Server=h;{}=abc(def);", ["Pass", "word"].concat()),
            format!("{key} = os.environ.get(\"DB_PASSWORD\", \"{value}\")"),
        ] {
            check(&line, Some("local-connection-password"));
        }
        for line in [
            format!("{key} = getpass.getpass()"),
            format!("{key} = getpass(\"Database: \")"),
            format!("{key} = os.environ.get(\"DB_PASSWORD\")"),
            format!("{key} = os.getenv('DB_PASSWORD')"),
            format!("{key} = ENV.fetch(\"DB_PASSWORD\")"),
            format!("let {key} = std::env::var(\"DB_PASSWORD\")?;"),
            format!("let {key} = read_{key}(&config)?;"),
        ] {
            check(&line, None);
        }
    }

    #[test]
    fn c5r2_09_authorization_prose_boundary() {
        let header = ["Author", "ization"].concat();
        for line in [
            format!("curl -H '{header}: Bearer abcdefghijklmnop' -H more"),
            format!("{header}: Bearer abcdefghijklmnop -H more"),
            format!("{header}: Basic abc12"),
        ] {
            check(&line, Some("local-http-authorization"));
        }
        for line in [
            format!("{header}: Bearer header with each request."),
            format!("{header}: Basic scheme is deprecated."),
            format!("{header}: Bearer tokens rotate daily"),
            format!("{header}: Basic or Digest"),
            format!("{header}: Basic auth"),
            format!("{header}: Bearer xyz"),
        ] {
            check(&line, None);
        }
    }
}
