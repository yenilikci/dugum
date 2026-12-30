use std::fmt;

pub(crate) type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors returned by this crate.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The query is wrong, or its data does not allow it. Nothing was changed, also not by
    /// the queries before it in the same transaction.
    #[error(transparent)]
    Query(#[from] QueryError),
    /// Reading or writing the file failed. The transaction was not applied.
    #[error("storage failed: {0}")]
    Storage(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A query of the transaction failed before, which has undone all of its changes.
    #[error("an earlier query of the transaction failed, so all of its changes were undone")]
    RolledBack,
    /// The database was opened to read only, so nothing can change it.
    #[error("the database is open to read only")]
    ReadOnly,
    /// The file is a database, but not one that dugum made.
    #[error("the file is not a dugum database")]
    NotDugum,
    /// A newer version of dugum wrote the file.
    #[error("the file has format {found}, this version of dugum reads up to {supported}")]
    NewerFormat {
        /// The format of the file.
        found: u64,
        /// The newest format that this version reads.
        supported: u64,
    },
    /// The file contradicts itself, for example because of a failing disk.
    #[error("the database is damaged: {0}")]
    Damaged(String),
}

/// Turns any redb error into ours, so redb stays out of the public interface.
pub(crate) fn storage(error: impl Into<redb::Error>) -> Error {
    Error::Storage(Box::new(error.into()))
}

/// What kind of mistake a query made. The names are those of the openCypher TCK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The text is not a valid query.
    Syntax,
    /// The query is valid text without a possible meaning.
    Semantic,
    /// A value has the wrong type.
    Type,
    /// A value has the right type but is out of range.
    Argument,
    /// The query uses a parameter that was not given.
    ParameterMissing,
    /// The query reads a node or relationship that it deleted.
    EntityNotFound,
    /// The change would leave the graph in an invalid state.
    ConstraintVerificationFailed,
    /// A procedure is missing or has failed.
    Procedure,
    /// The query needs more than its [`Limits`](crate::Limits) allow.
    LimitExceeded,
    /// Somebody stopped the query, see [`Database::run_until`](crate::Database::run_until).
    Stopped,
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Syntax => "SyntaxError",
            Self::Semantic => "SemanticError",
            Self::Type => "TypeError",
            Self::Argument => "ArgumentError",
            Self::ParameterMissing => "ParameterMissing",
            Self::EntityNotFound => "EntityNotFound",
            Self::Procedure => "ProcedureError",
            Self::LimitExceeded => "LimitExceeded",
            Self::Stopped => "Stopped",
            Self::ConstraintVerificationFailed => "ConstraintVerificationFailed",
        })
    }
}

/// A mistake in a query.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct QueryError {
    /// The kind of mistake.
    pub kind: ErrorKind,
    /// A stable name for the exact mistake, such as `UndefinedVariable`.
    pub code: &'static str,
    /// What went wrong, for a person.
    pub message: String,
    /// The line and column where it was noticed, both from 1.
    pub position: Option<(usize, usize)>,
    /// True if the query ran before it failed, false if it was rejected first.
    pub at_runtime: bool,
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}): {}", self.kind, self.code, self.message)?;
        if let Some((line, column)) = self.position {
            write!(f, ", at line {line}, column {column}")?;
        }
        Ok(())
    }
}

impl std::error::Error for QueryError {}

/// An error found while the query runs.
pub(crate) fn failed(kind: ErrorKind, code: &'static str, message: impl Into<String>) -> Error {
    Error::Query(QueryError {
        kind,
        code,
        message: message.into(),
        position: None,
        at_runtime: true,
    })
}

/// An error found before the query runs.
pub(crate) fn rejected(code: &'static str, message: impl Into<String>) -> Error {
    Error::Query(QueryError {
        kind: ErrorKind::Syntax,
        code,
        message: message.into(),
        position: None,
        at_runtime: false,
    })
}

/// Adds the place in `text` to an error that has none yet.
pub(crate) fn locate(mut error: Error, text: &str, offset: usize) -> Error {
    if let Error::Query(QueryError {
        position: position @ None,
        ..
    }) = &mut error
    {
        let before = &text[..offset.min(text.len())];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let line = before.matches('\n').count() + 1;
        *position = Some((line, before[line_start..].chars().count() + 1));
    }
    error
}
