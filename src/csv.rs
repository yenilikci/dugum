//! Reads and writes tables as CSV, the way RFC 4180 describes it.

use std::io::{self, BufRead, Write};
use std::mem;

use dugum::{Answer, Value};

const QUOTE: u8 = b'"';

/// What is wrong with a CSV file, and the line where it was noticed.
#[derive(Debug, thiserror::Error)]
#[error("line {line}: {problem}")]
pub(crate) struct Mistake {
    pub(crate) line: usize,
    problem: Problem,
}

#[derive(Debug, thiserror::Error)]
enum Problem {
    #[error("could not read it: {0}")]
    Read(#[from] io::Error),
    #[error("it is not UTF-8 text")]
    NotText,
    #[error("there is text after a closing quote")]
    AfterQuote,
    #[error("the quote that opens here is never closed")]
    OpenQuote,
    #[error("there is no line with the names of the columns")]
    NoNames,
    #[error("column {0} has no name")]
    NoName(usize),
    #[error("two columns have the name `{0}`")]
    SameName(String),
    #[error("it has {found} values, but there are {wanted} columns")]
    Length { found: usize, wanted: usize },
}

/// Values with the line where they begin.
type Line<T> = (usize, Vec<T>);

/// The place in a value.
enum At {
    Start,
    Plain,
    Quoted,
    /// After a quote that closes the value, or is the first of two that mean one.
    Closed,
}

/// The rows of a CSV file whose first line has the names of the columns.
pub(crate) struct Rows<R> {
    input: R,
    separator: u8,
    pub(crate) names: Vec<String>,
    /// How many lines were read.
    lines: usize,
}

impl<R: BufRead> Rows<R> {
    pub(crate) fn new(input: R, separator: u8) -> Result<Self, Mistake> {
        let mut rows = Self {
            input,
            separator,
            names: Vec::new(),
            lines: 0,
        };
        let (line, names) = rows.read()?.ok_or(Mistake {
            line: 1,
            problem: Problem::NoNames,
        })?;
        for (at, name) in names.into_iter().enumerate() {
            let problem = match name {
                Some(name) if rows.names.contains(&name) => Problem::SameName(name),
                Some(name) => {
                    rows.names.push(name);
                    continue;
                }
                None => Problem::NoName(at + 1),
            };
            return Err(Mistake { line, problem });
        }
        Ok(rows)
    }

    /// The values of the next line that is not empty. A value without quotes and without
    /// text is `None`.
    fn read(&mut self) -> Result<Option<Line<Option<String>>>, Mistake> {
        let mut values = Vec::new();
        let mut value = Vec::new();
        let mut at = At::Start;
        let mut text = Vec::new();
        let mut first = self.lines + 1;
        let mistake = |line, problem| Mistake { line, problem };
        loop {
            text.clear();
            let read = self.input.read_until(b'\n', &mut text);
            let length = read.map_err(|error| mistake(self.lines + 1, error.into()))?;
            let is_end = length == 0;
            if is_end {
                match at {
                    At::Quoted => return Err(mistake(first, Problem::OpenQuote)),
                    At::Start if values.is_empty() => return Ok(None),
                    // The last line has no line break.
                    _ => text.push(b'\n'),
                }
            } else {
                self.lines += 1;
            }
            let line = self.lines;
            // Some programs begin a file with a mark that it is UTF-8.
            let skipped = if line == 1 && text.starts_with(b"\xef\xbb\xbf") {
                3
            } else {
                0
            };
            let mut bytes = text[skipped..].iter().copied().peekable();
            while let Some(byte) = bytes.next() {
                let ends_line = byte == b'\n' || byte == b'\r' && bytes.peek() == Some(&b'\n');
                match (&at, byte) {
                    (At::Quoted, QUOTE) => at = At::Closed,
                    (At::Quoted, _) => value.push(byte),
                    (At::Closed, QUOTE) => {
                        value.push(QUOTE);
                        at = At::Quoted;
                    }
                    (At::Start, QUOTE) => at = At::Quoted,
                    _ if ends_line || byte == self.separator => {
                        let is_missing = matches!(mem::replace(&mut at, At::Start), At::Start);
                        let text = String::from_utf8(mem::take(&mut value))
                            .map_err(|_| mistake(line, Problem::NotText))?;
                        values.push((!is_missing).then_some(text));
                        if !ends_line {
                            continue;
                        }
                        if matches!(values[..], [None]) {
                            values.clear();
                            first = line + 1;
                            break;
                        }
                        return Ok(Some((first, values)));
                    }
                    (At::Closed, _) => return Err(mistake(line, Problem::AfterQuote)),
                    (At::Start | At::Plain, _) => {
                        value.push(byte);
                        at = At::Plain;
                    }
                }
            }
        }
    }

    /// The next row with the line where it begins.
    pub(crate) fn next(&mut self) -> Result<Option<Line<Value>>, Mistake> {
        let Some((line, values)) = self.read()? else {
            return Ok(None);
        };
        let (found, wanted) = (values.len(), self.names.len());
        if found != wanted {
            let problem = Problem::Length { found, wanted };
            return Err(Mistake { line, problem });
        }
        Ok(Some((line, values.into_iter().map(Value::from).collect())))
    }
}

/// Writes null as nothing and an empty text as two quotes, which [`Rows`] reads the same way.
pub(crate) fn write(out: &mut impl Write, answer: &Answer, separator: u8) -> io::Result<()> {
    let mut line = Vec::new();
    let add = |line: &mut Vec<u8>, text: &str, is_missing: bool| {
        let bytes = text.as_bytes();
        let is_plain = |b: &u8| ![QUOTE, separator, b'\n', b'\r'].contains(b);
        if is_missing || !bytes.is_empty() && bytes.iter().all(is_plain) {
            line.extend(bytes);
        } else {
            line.push(QUOTE);
            line.extend(text.replace('"', "\"\"").as_bytes());
            line.push(QUOTE);
        }
        line.push(separator);
    };
    let mut end = |line: &mut Vec<u8>| {
        // The separator after the last value.
        line.pop();
        line.push(b'\n');
        out.write_all(line)?;
        line.clear();
        io::Result::Ok(())
    };
    for name in &answer.columns {
        add(&mut line, name, false);
    }
    end(&mut line)?;
    for row in &answer.rows {
        for value in row {
            match value {
                Value::Null => add(&mut line, "", true),
                Value::String(text) => add(&mut line, text, false),
                other => add(&mut line, &other.to_string(), false),
            }
        }
        end(&mut line)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &[u8]) -> Result<Vec<Line<Value>>, String> {
        let mut rows = Rows::new(text, b',').map_err(|e| e.to_string())?;
        let mut all = Vec::new();
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            all.push(row);
        }
        Ok(all)
    }

    #[test]
    fn values_can_have_quotes_separators_and_line_breaks() {
        let text = b"\xef\xbb\xbfa,\"b\"\r\n1,\"x,\"\"y\"\"\r\nz\"\r\n\r\n,\"\"\n5\" pipe,\xc3\xbc";
        let [x, u] = ["x,\"y\"\r\nz", "ü"].map(Value::from);
        assert_eq!(
            read(text).unwrap(),
            [
                (2, vec!["1".into(), x]),
                (5, vec![Value::Null, "".into()]),
                (6, vec!["5\" pipe".into(), u]),
            ]
        );
        assert_eq!(read(b"a\n").unwrap(), []);
        assert_eq!(
            read(b"a,b\n1,").unwrap(),
            [(2, vec!["1".into(), Value::Null])]
        );
    }

    #[test]
    fn mistakes_name_their_line() {
        for (text, problem) in [
            (&b""[..], "line 1: there is no line with the names"),
            (b"a,,b", "line 1: column 2 has no name"),
            (b"a,b,a", "line 1: two columns have the name `a`"),
            (b"a,b\n1,2\n3", "line 3: it has 1 values, but there are 2"),
            (b"a\n\"1\"2", "line 2: there is text after a closing quote"),
            (b"a\n1\n\"2\n3\n", "line 3: the quote that opens here"),
            (b"a\n\xff", "line 2: it is not UTF-8 text"),
        ] {
            let error = read(text).unwrap_err();
            assert!(error.starts_with(problem), "{error}");
        }
    }

    #[test]
    fn what_is_written_is_read_again() {
        let mut answer = Answer::default();
        answer.columns = vec!["a, b".into(), "c".into()];
        answer.rows = vec![
            vec!["".into(), Value::Null],
            vec!["say \"hi\"\r\n".into(), "\r".into()],
            vec!["'".into(), 1.5.into()],
        ];
        let mut out = Vec::new();
        write(&mut out, &answer, b',').unwrap();
        answer.rows[2][1] = "1.5".into();
        let rows: Vec<_> = read(&out)
            .unwrap()
            .into_iter()
            .map(|(_, row)| row)
            .collect();
        assert_eq!(rows, answer.rows);

        answer.columns.pop();
        answer.rows = vec![vec![Value::Null]];
        out.clear();
        write(&mut out, &answer, b',').unwrap();
        assert_eq!(out, b"\"a, b\"\n\n");
    }
}
