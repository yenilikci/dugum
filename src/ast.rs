//! A query as it was written. `plan.rs` gives it a meaning.

use crate::store::Direction;
use crate::value::Value;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Statement {
    Query(Query),
    ChangeIndex(IndexChange),
    ShowIndexes,
    /// Shows the steps of a query, and runs it first if the flag is true.
    Explain(Query, bool),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IndexChange {
    /// Creates the index, or drops it.
    pub(crate) create: bool,
    pub(crate) unique: bool,
    /// Whether it is fine if there is nothing to do.
    pub(crate) lenient: bool,
    pub(crate) label: String,
    pub(crate) property: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Query {
    pub(crate) parts: Vec<Vec<Clause>>,
    /// Whether duplicates stay in the union of the parts.
    pub(crate) union_all: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Clause {
    Match {
        optional: bool,
        paths: Vec<Path>,
        filter: Option<Expr>,
    },
    Unwind {
        list: Expr,
        name: String,
    },
    Create(Vec<Path>),
    Merge {
        path: Path,
        on_create: Vec<Change>,
        on_match: Vec<Change>,
    },
    Set(Vec<Change>),
    Remove(Vec<Change>),
    Delete {
        detach: bool,
        targets: Vec<Expr>,
    },
    With(Projection),
    Return(Projection),
    Call(Call),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Projection {
    pub(crate) distinct: bool,
    /// `*`, which stands for every variable.
    pub(crate) everything: bool,
    pub(crate) items: Vec<Item>,
    pub(crate) order: Vec<(Expr, bool)>,
    pub(crate) skip: Option<Expr>,
    pub(crate) limit: Option<Expr>,
    pub(crate) filter: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Item {
    pub(crate) expr: Expr,
    /// The alias, or the text of the expression.
    pub(crate) name: String,
    pub(crate) has_alias: bool,
}

/// One change of `SET` or `REMOVE`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Change {
    Property {
        target: Expr,
        name: String,
        value: Expr,
    },
    /// `n = map`, or `n += map` if `keep` is true.
    Properties {
        target: Expr,
        value: Expr,
        keep: bool,
    },
    AddLabels {
        target: Expr,
        labels: Vec<String>,
    },
    RemoveLabels {
        target: Expr,
        labels: Vec<String>,
    },
}

/// Nodes with a relationship between each two of them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Path {
    pub(crate) name: Option<String>,
    pub(crate) nodes: Vec<Node>,
    pub(crate) relationships: Vec<Relationship>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Node {
    pub(crate) name: Option<String>,
    pub(crate) labels: Vec<String>,
    /// A map or a parameter.
    pub(crate) properties: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Relationship {
    pub(crate) name: Option<String>,
    pub(crate) types: Vec<String>,
    pub(crate) direction: Direction,
    /// The least and the most relationships of a variable-length pattern.
    pub(crate) length: Option<(u64, Option<u64>)>,
    pub(crate) properties: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operator {
    Or,
    Xor,
    And,
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Power,
    In,
    StartsWith,
    EndsWith,
    Contains,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Quantifier {
    All,
    Any,
    None,
    Single,
}

/// Where something is in the text. It does not make two expressions different.
#[derive(Debug, Clone, Copy)]
pub(crate) struct At(pub(crate) usize);

impl PartialEq for At {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Expr {
    Literal(Value),
    Parameter(String),
    Variable(String, At),
    List(Vec<Expr>),
    Map(Vec<(String, Expr)>),
    Property(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Slice(Box<Expr>, Option<Box<Expr>>, Option<Box<Expr>>),
    HasLabels(Box<Expr>, Vec<String>),
    Not(Box<Expr>),
    Negate(Box<Expr>),
    /// `+x`, which only checks that `x` is a number.
    Plus(Box<Expr>),
    IsNull(Box<Expr>),
    Binary(Operator, Box<Expr>, Box<Expr>),
    /// `1 < x <= 3`: each value is compared with the one before it.
    Comparisons(Box<Expr>, Vec<(Operator, Expr)>),
    Case {
        input: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        otherwise: Option<Box<Expr>>,
    },
    Call {
        name: String,
        distinct: bool,
        arguments: Vec<Expr>,
        at: At,
    },
    CountAll,
    /// `[name IN list WHERE test | result]`
    Comprehension {
        name: String,
        list: Box<Expr>,
        test: Option<Box<Expr>>,
        result: Option<Box<Expr>>,
    },
    Quantified {
        quantifier: Quantifier,
        name: String,
        list: Box<Expr>,
        test: Box<Expr>,
    },
    /// A pattern where a boolean is expected.
    Pattern(Box<Path>),
    /// `[(a)-->(b) WHERE test | result]`
    PatternComprehension {
        path: Box<Path>,
        test: Option<Box<Expr>>,
        result: Box<Expr>,
    },
    Exists(Box<Query>),
}

impl Expr {
    /// Calls `visit` on the expressions directly inside this one. Patterns and
    /// subqueries are not opened.
    pub(crate) fn children(&mut self, visit: &mut dyn FnMut(&mut Expr)) {
        match self {
            Self::Literal(_)
            | Self::Parameter(_)
            | Self::Variable(..)
            | Self::CountAll
            | Self::Pattern(_)
            | Self::PatternComprehension { .. }
            | Self::Exists(_) => {}
            Self::List(items)
            | Self::Call {
                arguments: items, ..
            } => {
                items.iter_mut().for_each(visit);
            }
            Self::Map(entries) => entries.iter_mut().for_each(|(_, value)| visit(value)),
            Self::Property(inner, _)
            | Self::HasLabels(inner, _)
            | Self::Not(inner)
            | Self::Negate(inner)
            | Self::Plus(inner)
            | Self::IsNull(inner) => visit(inner),
            Self::Index(a, b) | Self::Binary(_, a, b) => {
                visit(a);
                visit(b);
            }
            Self::Comparisons(first, rest) => {
                visit(first);
                for (_, value) in rest {
                    visit(value);
                }
            }
            Self::Slice(list, from, to) => {
                visit(list);
                from.iter_mut().chain(to).for_each(|e| visit(e));
            }
            Self::Case {
                input,
                whens,
                otherwise,
            } => {
                input.iter_mut().chain(otherwise).for_each(|e| visit(e));
                for (when, then) in whens {
                    visit(when);
                    visit(then);
                }
            }
            Self::Comprehension {
                list, test, result, ..
            } => {
                visit(list);
                test.iter_mut().chain(result).for_each(|e| visit(e));
            }
            Self::Quantified { list, test, .. } => {
                visit(list);
                visit(test);
            }
        }
    }
}

/// `CALL name(arguments) YIELD results WHERE filter`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Call {
    pub(crate) name: String,
    /// `None` takes them from the parameters with the same names.
    pub(crate) arguments: Option<Vec<Expr>>,
    /// Names of results and the variables for them. `None` without a `YIELD`.
    pub(crate) yields: Option<Vec<(String, String)>>,
    /// Whether it is `YIELD *`.
    pub(crate) everything: bool,
    pub(crate) filter: Option<Expr>,
    pub(crate) at: At,
}
