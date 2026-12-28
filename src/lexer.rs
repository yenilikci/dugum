use crate::error::{Result, locate, rejected};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Token {
    /// A name or a keyword; the parser knows which.
    Word(String),
    /// A name in backquotes, which is never a keyword.
    Quoted(String),
    Text(String),
    /// Without its sign, so `-9223372036854775808` is still a valid integer.
    Integer(u64),
    Float(f64),
    Parameter(String),
    Symbol(&'static str),
    /// Digits with letters in them.
    BadNumber,
    End,
}

#[derive(Debug, Clone)]
pub(crate) struct Spot {
    pub(crate) token: Token,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// Longer symbols come before those that they start with.
const SYMBOLS: [&str; 28] = [
    "<=", ">=", "<>", "=~", "+=", "..", "(", ")", "[", "]", "{", "}", ",", ":", ";", ".", "|", "=",
    "<", ">", "+", "-", "*", "/", "%", "^", "$", "&",
];

pub(crate) fn tokens(text: &str) -> Result<Vec<Spot>> {
    let mut lexer = Lexer { text, at: 0 };
    let mut spots = Vec::new();
    loop {
        lexer.skip_blanks()?;
        let start = lexer.at;
        let token = lexer.token().map_err(|error| locate(error, text, start))?;
        let done = token == Token::End;
        spots.push(Spot {
            token,
            start,
            end: lexer.at,
        });
        if done {
            return Ok(spots);
        }
    }
}

struct Lexer<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Lexer<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += c.len_utf8();
        Some(c)
    }

    fn take_while(&mut self, keep: impl Fn(char) -> bool) -> &'a str {
        let rest = self.rest();
        let end = rest.find(|c| !keep(c)).unwrap_or(rest.len());
        self.at += end;
        &rest[..end]
    }

    fn skip_blanks(&mut self) -> Result<()> {
        loop {
            self.take_while(char::is_whitespace);
            if self.rest().starts_with("//") {
                self.take_while(|c| c != '\n');
            } else if self.rest().starts_with("/*") {
                let Some(end) = self.rest().find("*/") else {
                    let error = rejected("UnexpectedSyntax", "this comment does not end");
                    return Err(locate(error, self.text, self.at));
                };
                self.at += end + 2;
            } else {
                return Ok(());
            }
        }
    }

    fn token(&mut self) -> Result<Token> {
        let Some(c) = self.peek() else {
            return Ok(Token::End);
        };
        let dot_number = c == '.'
            && self.rest()[1..].starts_with(|c: char| c.is_ascii_digit())
            && !self.text[..self.at].ends_with('.');
        if c.is_ascii_digit() || dot_number {
            return self.number();
        }
        if is_word_start(c) {
            return Ok(Token::Word(self.take_while(is_word).to_owned()));
        }
        match c {
            '`' => return self.quoted_name().map(Token::Quoted),
            '\'' | '"' => return self.string(c),
            '$' => {
                self.at += 1;
                return match self.peek() {
                    Some('`') => self.quoted_name().map(Token::Parameter),
                    Some(c) if is_word(c) => {
                        Ok(Token::Parameter(self.take_while(is_word).to_owned()))
                    }
                    _ => Err(rejected(
                        "UnexpectedSyntax",
                        "a parameter needs a name after `$`",
                    )),
                };
            }
            _ => {}
        }
        let symbol = SYMBOLS
            .iter()
            .find(|s| self.rest().starts_with(**s))
            .ok_or_else(|| {
                let code = if c.is_ascii() {
                    "UnexpectedSyntax"
                } else {
                    "InvalidUnicodeCharacter"
                };
                rejected(code, format!("unexpected character {c:?}"))
            })?;
        self.at += symbol.len();
        Ok(Token::Symbol(symbol))
    }

    fn quoted_name(&mut self) -> Result<String> {
        let mut name = String::new();
        self.at += 1;
        loop {
            match self.next() {
                Some('`') if self.peek() == Some('`') => {
                    self.at += 1;
                    name.push('`');
                }
                Some('`') => return Ok(name),
                Some(c) => name.push(c),
                None => return Err(rejected("UnexpectedSyntax", "this name has no closing `")),
            }
        }
    }

    fn string(&mut self, quote: char) -> Result<Token> {
        let mut text = String::new();
        self.at += 1;
        loop {
            match self.next() {
                Some('\\') => text.push(self.escape()?),
                Some(c) if c == quote => return Ok(Token::Text(text)),
                Some(c) => text.push(c),
                None => return Err(rejected("UnexpectedSyntax", "this string does not end")),
            }
        }
    }

    fn escape(&mut self) -> Result<char> {
        let digits = match self.next() {
            Some('n') => return Ok('\n'),
            Some('t') => return Ok('\t'),
            Some('r') => return Ok('\r'),
            Some('b') => return Ok('\u{8}'),
            Some('f') => return Ok('\u{c}'),
            Some(c @ ('\\' | '\'' | '"' | '`')) => return Ok(c),
            Some('u') => 4,
            Some('U') => 8,
            _ => return Err(rejected("UnexpectedSyntax", "unknown escape in a string")),
        };
        self.rest()
            .get(..digits)
            .filter(|hex| hex.chars().all(|c| c.is_ascii_hexdigit()))
            .and_then(|hex| char::from_u32(u32::from_str_radix(hex, 16).ok()?))
            .inspect(|_| self.at += digits)
            .ok_or_else(|| {
                rejected(
                    "InvalidUnicodeLiteral",
                    "invalid unicode escape in a string",
                )
            })
    }

    fn number(&mut self) -> Result<Token> {
        let rest = self.rest();
        for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8)] {
            if let Some(digits) = rest.strip_prefix(prefix) {
                let digits = &digits[..digits.find(|c| !is_word(c)).unwrap_or(digits.len())];
                self.at += prefix.len() + digits.len();
                return whole(digits, radix);
            }
        }
        let digits = |text: &str| {
            text.find(|c: char| !c.is_ascii_digit())
                .unwrap_or(text.len())
        };
        let mut end = digits(rest);
        let mut is_float = false;
        // `1..3` is a range, not the number `1.` and a dot.
        if rest[end..].starts_with('.') && digits(&rest[end + 1..]) > 0 {
            is_float = true;
            end += 1 + digits(&rest[end + 1..]);
        }
        if rest[end..].starts_with(['e', 'E']) {
            let sign = usize::from(rest[end + 1..].starts_with(['+', '-']));
            let exponent = digits(&rest[end + 1 + sign..]);
            if exponent > 0 {
                is_float = true;
                end += 1 + sign + exponent;
            }
        }
        self.at += end;
        if self.peek().is_some_and(is_word) {
            self.take_while(is_word);
            return Ok(Token::BadNumber);
        }
        if !is_float {
            return whole(&rest[..end], 10);
        }
        match rest[..end].parse::<f64>() {
            Ok(number) if number.is_finite() => Ok(Token::Float(number)),
            _ => Err(rejected(
                "FloatingPointOverflow",
                "this number is too large for a float",
            )),
        }
    }
}

fn whole(digits: &str, radix: u32) -> Result<Token> {
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return Err(rejected(
            "InvalidNumberLiteral",
            "this is not a valid number",
        ));
    }
    u64::from_str_radix(digits, radix)
        .map(Token::Integer)
        .map_err(|_| too_large())
}

pub(crate) fn too_large() -> crate::Error {
    rejected("IntegerOverflow", "this number is too large for an integer")
}

fn is_word_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}
