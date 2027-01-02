//! An embedded graph database that keeps a property graph in one file and answers
//! openCypher queries.
//!
//! There is no server: a program opens the file with [`Database::open`] and asks it
//! with [`Database::run`]. Every query is a transaction, and its changes are on the
//! disk when the call returns. [`Database::begin`] puts several queries in one transaction.
//!
//! ```
//! use dugum::{Database, Parameters, Value};
//!
//! # fn main() -> Result<(), dugum::Error> {
//! let database = Database::in_memory()?;
//! database.run("CREATE (:Person {name: 'Ada'})-[:KNOWS {since: date('1833-06-05')}]->(:Person {name: 'Charles'})")?;
//!
//! // Parameters keep values from outside apart from the text of the query.
//! let parameters = Parameters::from([("name".to_owned(), Value::from("Ada"))]);
//! let answer = database.run_with(
//!     "MATCH (:Person {name: $name})-[knows:KNOWS]->(friend) RETURN friend.name, knows.since.year",
//!     &parameters,
//! )?;
//! assert_eq!(answer.columns, ["friend.name", "knows.since.year"]);
//! assert_eq!(answer.rows, [[Value::from("Charles"), Value::from(1833)]]);
//! # Ok(())
//! # }
//! ```

mod aggregate;
mod ast;
mod codec;
mod count;
#[cfg(test)]
mod crash;
mod database;
mod dense;
mod engine;
mod error;
mod eval;
mod explain;
mod functions;
mod lexer;
mod limits;
mod matcher;
mod parser;
mod plan;
mod procedure;
mod row;
mod store;
mod temporal;
mod value;

pub use database::{Answer, Database, Parameters, Transaction};
pub use error::{Error, ErrorKind, QueryError};
pub use limits::Limits;
pub use temporal::{Date, DateTime, Duration, LocalDateTime, LocalTime, Time};
pub use value::{Node, Path, Relationship, Value};
