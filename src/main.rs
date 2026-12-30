//! Runs openCypher queries on a dugum database file

mod csv;
mod serve;

use std::fs::File;
use std::io::{self, BufRead, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use dugum::{Answer, Database, Parameters, QueryError, Value};

/// Runs openCypher queries on a database in one file
///
/// The rows are shown with tabs between the columns.
#[derive(Parser)]
#[command(
    version,
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true,
    disable_help_subcommand = true
)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is an option of the program"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// The database. A new one is made if there is none.
    #[arg(required = true)]
    file: Option<PathBuf>,
    /// The query. Without one, queries are read from the input, with a `;` after each.
    query: Option<String>,
    /// Look for damage instead of running a query.
    #[arg(long, conflicts_with = "query")]
    check: bool,
    /// Make the file as small as it gets instead of running a query.
    #[arg(long, conflicts_with_all = ["query", "check"])]
    compact: bool,
    /// Refuse queries that change something, and make no new database.
    #[arg(long, conflicts_with_all = ["check", "compact"])]
    read_only: bool,
    /// Show the rows as CSV.
    #[arg(long, conflicts_with_all = ["check", "compact"])]
    csv: bool,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Open a page in the browser to write queries and see the graph
    ///
    /// Only this computer can reach it, but everybody who uses this computer can, and can
    /// change the data. It runs until you stop it with Ctrl-C.
    Serve {
        /// The database. A new one is made if there is none.
        file: PathBuf,
        /// The port, or 0 for any that is free.
        #[arg(long, default_value_t = 7171)]
        port: u16,
        /// After how many seconds a query is stopped.
        #[arg(long, value_name = "SECONDS", default_value_t = 30)]
        timeout: u64,
        /// Refuse queries that change something, and make no new database.
        #[arg(long)]
        read_only: bool,
    },
    /// Copy a database into a new file
    ///
    /// The copy is a database like any other. To go back to it, use it in place of the first
    /// file.
    Backup {
        /// The database.
        file: PathBuf,
        /// The new file. It must not be there yet.
        to: PathBuf,
    },
    /// Run a query for each row of a CSV file
    ///
    /// In the query, `row` has the values by the names in the first line of the file. All of
    /// them are text, or null where there is nothing between the separators. Either all rows
    /// are imported or none.
    #[command(
        after_help = "Example:\n  dugum import people.db people.csv \\\n    'CREATE (:Person {name: row.name, born: toInteger(row.born)})'"
    )]
    Import {
        /// The database. A new one is made if there is none.
        file: PathBuf,
        /// The CSV file, or `-` for the input.
        csv: PathBuf,
        /// The query.
        query: String,
        /// What is between two values: one character, or `tab`.
        #[arg(long, default_value = ",", value_parser = separator)]
        separator: u8,
    },
}

fn separator(text: &str) -> Result<u8, &'static str> {
    match text.as_bytes() {
        b"tab" => Ok(b'\t'),
        [b'"' | b'\n' | b'\r'] => Err("this character has another meaning in CSV"),
        [byte] if byte.is_ascii() => Ok(*byte),
        _ => Err("use one ASCII character, or `tab`"),
    }
}

/// Errors this program reports to the user.
#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Database(#[from] dugum::Error),
    #[error("there is no file {}", .0.display())]
    NoFile(PathBuf),
    #[error("there is already a file {}", .0.display())]
    Exists(PathBuf),
    #[error("could not open {file}: {1}", file = .0.display())]
    Open(PathBuf, io::Error),
    #[error("{file}, {1}", file = .0.display())]
    Csv(PathBuf, csv::Mistake),
    #[error("{file}, line {1}: {2}; nothing was imported", file = .0.display())]
    Row(PathBuf, usize, dugum::Error),
    #[error("the database has {0} problems")]
    Unhealthy(usize),
    #[error("could not read the queries: {0}")]
    Read(io::Error),
    #[error("could not show the result: {0}")]
    Show(io::Error),
    #[error("could not use port {0}: {1}; choose another with --port")]
    Port(u16, io::Error),
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        // Whoever read the output has seen enough, as `head` does.
        Err(Error::Show(error)) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
        Ok(()) => ExitCode::SUCCESS,
    }
}

fn run(cli: Cli) -> Result<(), Error> {
    if let Some(command) = cli.command {
        return match command {
            Command::Serve {
                file,
                port,
                timeout,
                read_only,
            } => serve(&file, port, Duration::from_secs(timeout), read_only),
            Command::Backup { file, to } => back_up(&file, &to),
            Command::Import {
                file,
                csv,
                query,
                separator,
            } => import(&file, &csv, &query, separator),
        };
    }
    let file = cli.file.unwrap_or_default();
    // Both are for a file that is there, so they never make one.
    if (cli.check || cli.compact) && !file.exists() {
        return Err(Error::NoFile(file));
    }
    if cli.check {
        return check(&file);
    }
    if cli.compact {
        return Ok(Database::open(&file)?.compact()?);
    }
    let database = open(&file, cli.read_only)?;
    match cli.query {
        Some(query) => show(&database.run(&query)?, cli.csv),
        None => run_input(&database, cli.csv),
    }
}

fn open(file: &Path, read_only: bool) -> Result<Database, Error> {
    if !read_only {
        return Ok(Database::open(file)?);
    }
    if !file.exists() {
        return Err(Error::NoFile(file.to_owned()));
    }
    Ok(Database::open_read_only(file)?)
}

fn serve(file: &Path, port: u16, time: Duration, read_only: bool) -> Result<(), Error> {
    let (listener, address) = serve::listen(port).map_err(|error| Error::Port(port, error))?;
    let database = open(file, read_only)?;
    println!("{} is at http://{address}", file.display());
    println!("Press Ctrl-C to stop.");
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let page = serve::page(&name, read_only);
    serve::serve(&database, &listener, address.port(), &page, time);
    Ok(())
}

fn back_up(file: &Path, to: &Path) -> Result<(), Error> {
    // This also works while other programs read the file.
    let database = open(file, true)?;
    if to.exists() {
        return Err(Error::Exists(to.to_owned()));
    }
    Ok(database.back_up(to)?)
}

fn import(file: &Path, csv: &Path, query: &str, separator: u8) -> Result<(), Error> {
    // Before the database, as a mistake in the name should not make a new one.
    let input: Box<dyn BufRead> = if csv == Path::new("-") {
        Box::new(io::stdin().lock())
    } else {
        let input = File::open(csv).map_err(|error| Error::Open(csv.to_owned(), error))?;
        Box::new(io::BufReader::new(input))
    };
    let mistake = |mistake| Error::Csv(csv.to_owned(), mistake);
    let mut rows = csv::Rows::new(input, separator).map_err(mistake)?;
    let database = Database::open(file)?;
    let mut transaction = database.begin()?;
    let query = format!("WITH $row AS row\n{query}");
    let mut parameters = Parameters::new();
    let mut count = 0_usize;
    while let Some((line, values)) = rows.next().map_err(mistake)? {
        let row = rows.names.iter().cloned().zip(values).collect();
        parameters.insert("row".to_owned(), Value::Map(row));
        if let Err(mut error) = transaction.run_with(&query, &parameters) {
            // The first line of the query is not from the user.
            if let dugum::Error::Query(QueryError {
                position: Some((line, _)),
                ..
            }) = &mut error
            {
                *line -= 1;
            }
            return Err(Error::Row(csv.to_owned(), line, error));
        }
        count += 1;
    }
    transaction.commit()?;
    println!("Imported {count} rows");
    Ok(())
}

fn check(file: &Path) -> Result<(), Error> {
    let problems = Database::open(file)?.check()?;
    for problem in &problems {
        eprintln!("{problem}");
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(Error::Unhealthy(problems.len()))
    }
}

/// Runs each query as soon as its `;` is read. An error ends the program, unless
/// somebody is typing.
fn run_input(database: &Database, as_csv: bool) -> Result<(), Error> {
    let typing = io::stdin().is_terminal();
    let mut waiting = String::new();
    for line in io::stdin().lock().lines() {
        waiting.push_str(&line.map_err(Error::Read)?);
        waiting.push('\n');
        while let Some(end) = end_of_query(&waiting) {
            let query: String = waiting.drain(..end).collect();
            match database.run(&query) {
                Err(error) if typing => eprintln!("error: {error}"),
                answer => show(&answer?, as_csv)?,
            }
        }
    }
    if waiting.trim().is_empty() {
        Ok(())
    } else {
        show(&database.run(&waiting)?, as_csv)
    }
}

/// The place after the first `;` that is not in a string, a name or a comment.
fn end_of_query(text: &str) -> Option<usize> {
    let mut rest = text;
    loop {
        let start = rest.find([';', '\'', '"', '`', '/'])?;
        let (mark, inside) = rest[start..].split_at(1);
        rest = match mark {
            ";" => return Some(text.len() - inside.len()),
            "/" if inside.starts_with('/') => inside.split_once('\n')?.1,
            "/" if inside.starts_with('*') => inside[1..].split_once("*/")?.1,
            "/" => inside,
            // A backslash has no meaning in a name.
            "`" => inside.split_once('`')?.1,
            quote => {
                let mut escaped = false;
                let end = inside.find(|c: char| {
                    let ends = !escaped && quote.starts_with(c);
                    escaped = !escaped && c == '\\';
                    ends
                })?;
                &inside[end + 1..]
            }
        };
    }
}

fn show(answer: &Answer, as_csv: bool) -> Result<(), Error> {
    if answer.columns.is_empty() {
        return Ok(());
    }
    if as_csv {
        let mut out = io::BufWriter::new(io::stdout().lock());
        return csv::write(&mut out, answer, b',')
            .and_then(|()| out.flush())
            .map_err(Error::Show);
    }
    // A column is named after its text in the query, which can have line breaks.
    let names: Vec<_> = answer
        .columns
        .iter()
        .map(|n| n.replace(char::is_control, " "))
        .collect();
    let mut out = io::BufWriter::new(io::stdout().lock());
    let mut write = || {
        writeln!(out, "{}", names.join("\t"))?;
        for row in &answer.rows {
            let values: Vec<_> = row.iter().map(ToString::to_string).collect();
            writeln!(out, "{}", values.join("\t"))?;
        }
        out.flush()
    };
    write().map_err(Error::Show)
}

#[cfg(test)]
mod tests {
    use super::end_of_query;

    #[test]
    fn a_query_ends_at_a_semicolon_outside_of_strings_names_and_comments() {
        for query in [
            "RETURN 1;",
            r"RETURN 'a;\';b';",
            r#"RETURN "\\";"#,
            "RETURN 1 AS `a;\\`;",
            "RETURN 4 / 2 // half; of it\n;",
            "RETURN /* ; ' */ 1;",
        ] {
            assert_eq!(
                end_of_query(&format!("{query} RETURN 2;")),
                Some(query.len()),
                "{query}"
            );
        }
        for unfinished in ["RETURN 1", "RETURN ';", "RETURN 1 /* ;", "RETURN 1 // ;"] {
            assert_eq!(end_of_query(unfinished), None, "{unfinished}");
        }
    }
}
