//! Runs openCypher queries on a dugum database file

mod serve;

use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use dugum::{Answer, Database};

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
    },
}

/// Errors this program reports to the user.
#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Database(#[from] dugum::Error),
    #[error("there is no file {}", .0.display())]
    NoFile(PathBuf),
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
    let file = match (cli.command, cli.file) {
        (
            Some(Command::Serve {
                file,
                port,
                timeout,
            }),
            _,
        ) => {
            return serve(&file, port, Duration::from_secs(timeout));
        }
        (None, file) => file.unwrap_or_default(),
    };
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
    let database = Database::open(&file)?;
    match cli.query {
        Some(query) => show(&database.run(&query)?),
        None => run_input(&database),
    }
}

fn serve(file: &Path, port: u16, time: Duration) -> Result<(), Error> {
    let (listener, address) = serve::listen(port).map_err(|error| Error::Port(port, error))?;
    let database = Database::open(file)?;
    println!("{} is at http://{address}", file.display());
    println!("Press Ctrl-C to stop.");
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    serve::serve(&database, &listener, address.port(), &name, time);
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
fn run_input(database: &Database) -> Result<(), Error> {
    let typing = io::stdin().is_terminal();
    let mut waiting = String::new();
    for line in io::stdin().lock().lines() {
        waiting.push_str(&line.map_err(Error::Read)?);
        waiting.push('\n');
        while let Some(end) = end_of_query(&waiting) {
            let query: String = waiting.drain(..end).collect();
            match database.run(&query) {
                Err(error) if typing => eprintln!("error: {error}"),
                answer => show(&answer?)?,
            }
        }
    }
    if waiting.trim().is_empty() {
        Ok(())
    } else {
        show(&database.run(&waiting)?)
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

fn show(answer: &Answer) -> Result<(), Error> {
    if answer.columns.is_empty() {
        return Ok(());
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
