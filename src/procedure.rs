use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::error::{Error, ErrorKind, QueryError, Result, failed};
use crate::functions::number;
use crate::plan::Kind;
use crate::value::Value;

type Run = dyn Fn(&[Value]) -> Result<Vec<Vec<Value>>, Box<dyn std::error::Error + Send + Sync>>
    + Send
    + Sync;

/// Rust code that a query can `CALL`.
pub(crate) struct Procedure {
    pub(crate) name: String,
    pub(crate) inputs: Vec<Field>,
    pub(crate) outputs: Vec<Field>,
    run: Box<Run>,
}

/// An argument or a result, such as `name :: STRING?`.
#[derive(Debug)]
pub(crate) struct Field {
    pub(crate) name: String,
    kind: &'static str,
    optional: bool,
}

/// The types of a signature and what they accept.
const TYPES: [(&str, &[Kind]); 11] = [
    ("ANY", &[]),
    ("BOOLEAN", &[Kind::Boolean]),
    ("INTEGER", &[Kind::Integer]),
    ("FLOAT", &[Kind::Float, Kind::Integer]),
    ("NUMBER", &[Kind::Integer, Kind::Float]),
    ("STRING", &[Kind::Text]),
    ("LIST", &[Kind::List, Kind::Relationships]),
    ("MAP", &[Kind::Map]),
    ("NODE", &[Kind::Node]),
    ("RELATIONSHIP", &[Kind::Relationship]),
    ("PATH", &[Kind::Path]),
];

impl fmt::Debug for Procedure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl Field {
    fn parse(text: &str) -> Option<Self> {
        let (name, kind) = text.split_once("::")?;
        let (name, kind) = (name.trim(), kind.trim());
        let required = kind.strip_suffix('?').unwrap_or(kind);
        let (known, _) = TYPES
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(required))?;
        let optional = required.len() < kind.len();
        (!name.is_empty()).then(|| Self {
            name: name.to_owned(),
            kind: known,
            optional,
        })
    }

    pub(crate) fn accepts(&self, kind: Kind) -> bool {
        let kinds = TYPES
            .iter()
            .find(|(name, _)| *name == self.kind)
            .map_or(&[][..], |t| t.1);
        kinds.is_empty() || kind.can_be(kinds)
    }

    /// The argument as the procedure gets it.
    fn convert(&self, value: Value) -> Result<Value> {
        let fits = if value.is_null() {
            self.optional
        } else {
            self.accepts(Kind::of(&value))
        };
        if !fits {
            let message = format!(
                "`{}` has to be {}, not {}",
                self.name,
                self.kind,
                value.type_name()
            );
            return Err(failed(ErrorKind::Type, "InvalidArgumentType", message));
        }
        match value {
            Value::Integer(_) if self.kind == "FLOAT" => {
                number(&self.name, &value).map(Value::Float)
            }
            value => Ok(value),
        }
    }
}

impl Procedure {
    /// `signature` is like `shop.orders(customer :: STRING) :: (id :: INTEGER)`.
    pub(crate) fn new(signature: &str, run: Box<Run>) -> Result<Self> {
        let parse = || {
            let (name, rest) = signature.split_once('(')?;
            let (inputs, rest) = rest.split_once(')')?;
            let outputs = rest.trim().strip_prefix("::")?.trim();
            let outputs = outputs.strip_prefix('(')?.strip_suffix(')')?;
            let fields = |text: &str| {
                let fields = text.split(',').filter(|_| !text.trim().is_empty());
                fields.map(Field::parse).collect::<Option<Vec<_>>>()
            };
            let name = name.trim().to_owned();
            (!name.is_empty()).then_some((name, fields(inputs)?, fields(outputs)?))
        };
        let (name, inputs, outputs) = parse().ok_or_else(|| {
            Error::Query(QueryError {
                kind: ErrorKind::Procedure,
                code: "InvalidSignature",
                message: format!(
                    "`{}` is not the signature of a procedure",
                    signature.escape_debug()
                ),
                position: None,
                at_runtime: false,
            })
        })?;
        Ok(Self {
            name,
            inputs,
            outputs,
            run,
        })
    }

    pub(crate) fn call(&self, arguments: Vec<Value>) -> Result<Vec<Vec<Value>>> {
        let arguments = self
            .inputs
            .iter()
            .zip(arguments)
            .map(|(field, value)| field.convert(value));
        let wrong = |message: String| {
            let message = format!("`{}` failed: {message}", self.name);
            failed(ErrorKind::Procedure, "ProcedureFailed", message)
        };
        let arguments = arguments.collect::<Result<Vec<_>>>()?;
        let rows = catch_unwind(AssertUnwindSafe(|| (self.run)(&arguments)))
            .map_err(|_| wrong("it panicked".to_owned()))?;
        let rows = rows.map_err(|error| wrong(error.to_string()))?;
        if rows.iter().any(|row| row.len() != self.outputs.len()) {
            return Err(wrong(format!(
                "a row does not have {} values",
                self.outputs.len()
            )));
        }
        Ok(rows)
    }
}
