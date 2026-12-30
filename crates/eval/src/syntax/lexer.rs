//! Splits text into tokens. A token is the longest match at an offset, so `a/b` is a path and `a:b` a URL.

use memchr::memmem;

/// A token. Strings and interpolated paths are opened here, and their parts read by [`Lexer::string_part`],
/// [`Lexer::indented_part`] and [`Lexer::path_part`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Token<'s> {
    End,
    Identifier(&'s [u8]),
    Int(i64),
    Float(f64),
    /// A path as it is written, or its part before the first `${`.
    Path(&'s [u8]),
    /// The text between `<` and `>`.
    SearchPath(&'s [u8]),
    Url(&'s [u8]),
    /// `"`
    Quote,
    /// `''`
    Indented,
    Assert,
    Else,
    If,
    In,
    Inherit,
    Let,
    Or,
    Rec,
    Then,
    With,
    /// Punctuation and operators.
    Punctuation(&'static str),
}

/// A part of a string or path.
#[derive(Debug)]
pub(super) enum Part<'s> {
    /// Text as it is written.
    Text(&'s [u8]),
    /// The text of an escape.
    Escaped(Escape<'s>),
    /// `${`
    Interpolation,
    /// The delimiter, or for a path the end of its characters.
    End,
}

#[derive(Debug)]
pub(super) enum Escape<'s> {
    Raw(&'s [u8]),
    Byte(u8),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Lexer<'s> {
    text: &'s [u8],
    pub(super) offset: usize,
}

fn is_identifier(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'\'' | b'-')
}

fn is_path(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+')
}

fn is_url(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"%/?:@&=+$,-_.!~*'".contains(&byte)
}

fn count(text: &[u8], predicate: impl Fn(u8) -> bool) -> usize {
    text.iter().position(|&byte| !predicate(byte)).unwrap_or(text.len())
}

/// The length of the longest prefix of path characters and single slashes, if it contains a slash.
fn path_length(text: &[u8]) -> Option<usize> {
    let mut length = count(text, is_path);
    let mut segments = 0;
    while text.get(length) == Some(&b'/') {
        let segment = count(&text[length + 1..], is_path);
        if segment == 0 {
            // The path goes on after an interpolation, or ends with a slash, which the parser rejects.
            let open = text[length + 1..].starts_with(b"${");
            return (open || segments > 0).then_some(length + 1);
        }
        segments += 1;
        length += 1 + segment;
    }
    (segments > 0).then_some(length)
}

fn url_length(text: &[u8]) -> Option<usize> {
    let scheme =
        count(text, |byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'));
    if !text[0].is_ascii_alphabetic() || text.get(scheme) != Some(&b':') {
        return None;
    }
    let rest = count(&text[scheme + 1..], is_url);
    (rest > 0).then_some(scheme + 1 + rest)
}

/// The length of a float: digits without a leading zero and a point, or a point and digits, then an exponent.
fn float_length(text: &[u8]) -> Option<usize> {
    let digits = |text: &[u8]| count(text, |byte| byte.is_ascii_digit());
    let whole = digits(text);
    if text.get(whole) != Some(&b'.') {
        return None;
    }
    let fraction = digits(&text[whole + 1..]);
    let valid = match &text[..whole] {
        [] | [b'0'] => fraction > 0,
        [first, ..] => *first != b'0',
    };
    let length = whole + 1 + fraction;
    let exponent = match &text[length..] {
        [b'e' | b'E', b'+' | b'-', rest @ ..] if digits(rest) > 0 => 2 + digits(rest),
        [b'e' | b'E', rest @ ..] if digits(rest) > 0 => 1 + digits(rest),
        _ => 0,
    };
    valid.then_some(length + exponent)
}

impl<'s> Lexer<'s> {
    pub(super) fn new(text: &'s [u8]) -> Self {
        Self { text, offset: 0 }
    }

    /// The text from `start` to the offset.
    pub(super) fn since(&self, start: usize) -> &'s [u8] {
        &self.text[start..self.offset]
    }

    fn rest(&self) -> &'s [u8] {
        &self.text[self.offset..]
    }

    fn take(&mut self, length: usize) -> &'s [u8] {
        let taken = &self.rest()[..length];
        self.offset += length;
        taken
    }

    /// Skips white space and comments.
    pub(super) fn skip_trivia(&mut self) -> Result<(), &'static str> {
        loop {
            self.offset += count(self.rest(), |byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'));
            let rest = self.rest();
            if rest.starts_with(b"#") {
                self.offset += memchr::memchr2(b'\n', b'\r', rest).unwrap_or(rest.len());
            } else if rest.starts_with(b"/*") {
                self.offset += 4 + memmem::find(&rest[2..], b"*/").ok_or("unterminated comment")?;
            } else {
                return Ok(());
            }
        }
    }

    /// The token at the offset, which is not white space.
    pub(super) fn token(&mut self) -> Result<Token<'s>, &'static str> {
        let rest = self.rest();
        let Some(&first) = rest.first() else { return Ok(Token::End) };
        if first == b'"' {
            self.offset += 1;
            return Ok(Token::Quote);
        }
        if rest.starts_with(b"''") {
            self.offset += 2;
            let spaces = count(self.rest(), |byte| byte == b' ');
            if self.rest().get(spaces) == Some(&b'\n') {
                self.offset += spaces + 1;
            }
            return Ok(Token::Indented);
        }
        if is_path(first) || matches!(first, b'/' | b'~') {
            let home = usize::from(first == b'~');
            if let Some(length) =
                path_length(&rest[home..]).filter(|_| home == 0 || rest[1] == b'/')
            {
                return Ok(Token::Path(self.take(home + length)));
            }
            if let Some(length) = url_length(rest) {
                return Ok(Token::Url(self.take(length)));
            }
        }
        if first.is_ascii_alphabetic() || first == b'_' {
            return Ok(match self.take(count(rest, is_identifier)) {
                b"assert" => Token::Assert,
                b"else" => Token::Else,
                b"if" => Token::If,
                b"in" => Token::In,
                b"inherit" => Token::Inherit,
                b"let" => Token::Let,
                b"or" => Token::Or,
                b"rec" => Token::Rec,
                b"then" => Token::Then,
                b"with" => Token::With,
                name => Token::Identifier(name),
            });
        }
        if let Some(length) = float_length(rest) {
            let float = str::from_utf8(self.take(length)).ok().and_then(|text| text.parse().ok());
            return float
                .filter(|float: &f64| float.is_finite())
                .map(Token::Float)
                .ok_or("invalid float");
        }
        if first.is_ascii_digit() {
            let digits = self.take(count(rest, |byte| byte.is_ascii_digit()));
            let int = str::from_utf8(digits).ok().and_then(|text| text.parse().ok());
            return int.map(Token::Int).ok_or("integer out of range");
        }
        if first == b'<' {
            let length = count(&rest[1..], |byte| is_path(byte) || byte == b'/');
            let name = &rest[1..=length];
            let valid = rest.get(length + 1) == Some(&b'>')
                && name.split(|&byte| byte == b'/').all(|s| !s.is_empty());
            if valid {
                self.offset += length + 2;
                return Ok(Token::SearchPath(name));
            }
        }
        let operator = match rest {
            [b'.', b'.', b'.', ..] => "...",
            [b'$', b'{', ..] => "${",
            [b'=', b'=', ..] => "==",
            [b'!', b'=', ..] => "!=",
            [b'<', b'=', ..] => "<=",
            [b'>', b'=', ..] => ">=",
            [b'&', b'&', ..] => "&&",
            [b'|', b'|', ..] => "||",
            [b'-', b'>', ..] => "->",
            [b'/', b'/', ..] => "//",
            [b'+', b'+', ..] => "++",
            [b'{', ..] => "{",
            [b'}', ..] => "}",
            [b'[', ..] => "[",
            [b']', ..] => "]",
            [b'(', ..] => "(",
            [b')', ..] => ")",
            [b':', ..] => ":",
            [b';', ..] => ";",
            [b',', ..] => ",",
            [b'.', ..] => ".",
            [b'?', ..] => "?",
            [b'@', ..] => "@",
            [b'=', ..] => "=",
            [b'+', ..] => "+",
            [b'-', ..] => "-",
            [b'*', ..] => "*",
            [b'/', ..] => "/",
            [b'<', ..] => "<",
            [b'>', ..] => ">",
            [b'!', ..] => "!",
            _ => return Err("unexpected character"),
        };
        self.offset += operator.len();
        Ok(Token::Punctuation(operator))
    }

    /// The next part of a string in double quotes.
    pub(super) fn string_part(&mut self) -> Result<Part<'s>, &'static str> {
        let rest = self.rest();
        let end = memchr::memchr3(b'"', b'\\', b'$', rest).ok_or("unterminated string")?;
        if end > 0 {
            return Ok(Part::Text(self.take(end)));
        }
        Ok(match rest {
            [b'"', ..] => {
                self.offset += 1;
                Part::End
            }
            [b'\\', escaped, ..] => {
                self.offset += 2;
                Part::Escaped(unescape(rest, *escaped))
            }
            _ => self.dollar(b"\"\\"),
        })
    }

    /// The next part of an indented string.
    pub(super) fn indented_part(&mut self) -> Result<Part<'s>, &'static str> {
        let rest = self.rest();
        let end = memchr::memchr2(b'\'', b'$', rest).ok_or("unterminated string")?;
        if end > 0 {
            return Ok(Part::Text(self.take(end)));
        }
        Ok(match rest {
            [b'\'', b'\'', b'$', ..] => {
                self.offset += 3;
                Part::Escaped(Escape::Raw(b"$"))
            }
            [b'\'', b'\'', b'\'', ..] => {
                self.offset += 3;
                Part::Escaped(Escape::Raw(b"''"))
            }
            [b'\'', b'\'', b'\\', escaped, ..] => {
                self.offset += 4;
                Part::Escaped(unescape(&rest[2..], *escaped))
            }
            [b'\'', b'\'', ..] => {
                self.offset += 2;
                Part::End
            }
            [b'\'', ..] => Part::Text(self.take(1)),
            _ => self.dollar(b"'"),
        })
    }

    /// `${`, or a `$` as text together with the next byte, unless that is one of `special`.
    fn dollar(&mut self, special: &[u8]) -> Part<'s> {
        match self.rest().get(1) {
            Some(b'{') => {
                self.offset += 2;
                Part::Interpolation
            }
            Some(next) if !special.contains(next) => Part::Text(self.take(2)),
            _ => Part::Text(self.take(1)),
        }
    }

    /// The next part of a path after its first one or an interpolation.
    pub(super) fn path_part(&mut self) -> Part<'s> {
        let rest = self.rest();
        if rest.starts_with(b"${") {
            self.offset += 2;
            return Part::Interpolation;
        }
        match count(rest, |byte| is_path(byte) || byte == b'/') {
            0 => Part::End,
            length => Part::Text(self.take(length)),
        }
    }
}

/// The text of a backslash, which is the first byte of `text`, and the byte after it.
fn unescape(text: &[u8], escaped: u8) -> Escape<'_> {
    match escaped {
        b'n' => Escape::Byte(b'\n'),
        b'r' => Escape::Byte(b'\r'),
        b't' => Escape::Byte(b'\t'),
        _ => Escape::Raw(&text[1..2]),
    }
}
