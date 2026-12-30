use std::mem;

use crate::ast::{
    At, Call, Change, Clause, Expr, IndexChange, Item, Node, Operator, Path, Projection,
    Quantifier, Query, Relationship, Statement,
};
use crate::error::{Result, locate, rejected};
use crate::lexer::{Spot, Token, too_large};
use crate::store::Direction;
use crate::value::Value;

// No query may overflow the stack, as that would end the whole program. These limits
// belong to the size of the stack in database.rs.

/// How deep expressions can be nested.
const DEEPEST: usize = 100;
/// How many operators can depend on each other, such as in `a OR b OR c`, counted
/// together with those of nested expressions.
const MOST_OPERATORS: usize = 1000;
/// How many clauses that read and how many paths to match a query can have.
const MOST_READS: usize = 1000;
/// How deep the expressions of all clauses can be nested in total. Each clause can put
/// the values of the one before into new lists. The program that asked shows and copies
/// them on its own stack, where 500 fit into 1 MiB without optimization.
const DEEPEST_VALUE: usize = 250;

/// Reads the tokens that `lexer::tokens` found in `text`.
pub(crate) fn parse(text: &str, spots: Vec<Spot>) -> Result<Statement> {
    let mut parser = Parser {
        text,
        spots,
        at: 0,
        depth: 0,
        operators: 0,
        nested: 0,
        deepest: 0,
        reads: 0,
        value_depth: 0,
    };
    let statement = parser.statement().and_then(|statement| {
        parser.symbol(";");
        match parser.peek() {
            Token::End => Ok(statement),
            _ => Err(parser.unexpected("the end of the query")),
        }
    });
    statement.map_err(|error| {
        let offset = parser.spots[parser.at].start;
        locate(error, text, offset)
    })
}

struct Parser<'a> {
    text: &'a str,
    spots: Vec<Spot>,
    at: usize,
    depth: usize,
    /// The operators of the current expression so far.
    operators: usize,
    /// The most operators that one of its nested expressions has.
    nested: usize,
    /// How deep the expressions of the current clause are nested.
    deepest: usize,
    /// See `MOST_READS` and `DEEPEST_VALUE`.
    reads: usize,
    value_depth: usize,
}

impl Parser<'_> {
    fn peek(&self) -> &Token {
        &self.spots[self.at].token
    }

    fn peek_at(&self, ahead: usize) -> &Token {
        &self.spots[(self.at + ahead).min(self.spots.len() - 1)].token
    }

    fn advance(&mut self) {
        // The last token is `End`, which stays.
        self.at = (self.at + 1).min(self.spots.len() - 1);
    }

    fn is_symbol(&self, ahead: usize, symbol: &str) -> bool {
        matches!(self.peek_at(ahead), Token::Symbol(s) if *s == symbol)
    }

    fn is_word(&self, ahead: usize, word: &str) -> bool {
        matches!(self.peek_at(ahead), Token::Word(w) if w.eq_ignore_ascii_case(word))
    }

    /// Takes the symbol if it is next.
    fn symbol(&mut self, symbol: &str) -> bool {
        let found = self.is_symbol(0, symbol);
        if found {
            self.advance();
        }
        found
    }

    /// Takes the keywords if they are next, all of them or none.
    fn words(&mut self, words: &str) -> bool {
        let count = words.split(' ').count();
        let found = words
            .split(' ')
            .enumerate()
            .all(|(i, word)| self.is_word(i, word));
        if found {
            (0..count).for_each(|_| self.advance());
        }
        found
    }

    fn expect(&mut self, symbol: &str) -> Result<()> {
        if self.symbol(symbol) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("`{symbol}`")))
        }
    }

    fn expect_words(&mut self, words: &str) -> Result<()> {
        if self.words(words) {
            Ok(())
        } else {
            Err(self.unexpected(words))
        }
    }

    fn unexpected(&self, wanted: &str) -> crate::Error {
        let spot = &self.spots[self.at];
        let found = match spot.token {
            Token::End => "the end of the query".to_owned(),
            _ => format!("`{}`", &self.text[spot.start..spot.end]),
        };
        rejected(
            "UnexpectedSyntax",
            format!("expected {wanted}, found {found}"),
        )
    }

    fn name(&mut self, what: &str) -> Result<String> {
        match self.peek().clone() {
            Token::Word(name) | Token::Quoted(name) => {
                self.advance();
                Ok(name)
            }
            _ => Err(self.unexpected(what)),
        }
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![item(self)?];
        while self.symbol(",") {
            items.push(item(self)?);
        }
        Ok(items)
    }

    /// The commands for indexes are those of Neo4j without names: openCypher has none.
    fn statement(&mut self) -> Result<Statement> {
        if self.words("SHOW INDEXES") {
            return Ok(Statement::ShowIndexes);
        }
        for (word, runs) in [("EXPLAIN", false), ("PROFILE", true)] {
            if self.words(word) {
                return Ok(Statement::Explain(self.query()?, runs));
            }
        }
        let create = self.is_word(0, "CREATE");
        let unique = self.is_word(1, "CONSTRAINT");
        // `CREATE index = (a)` names a path.
        if !(create || self.is_word(0, "DROP"))
            || !(unique || self.is_word(1, "INDEX"))
            || self.is_symbol(2, "=")
        {
            return self.query().map(Statement::Query);
        }
        self.advance();
        self.advance();
        let lenient = self.words(if create { "IF NOT EXISTS" } else { "IF EXISTS" });
        self.expect_words("FOR")?;
        self.expect("(")?;
        let node = self.name("a variable")?;
        self.expect(":")?;
        let label = self.name("a label")?;
        self.expect(")")?;
        self.expect_words(if unique { "REQUIRE" } else { "ON" })?;
        self.expect("(")?;
        if !matches!(self.peek(), Token::Word(name) | Token::Quoted(name) if *name == node) {
            return Err(self.unexpected(&format!("`{node}`")));
        }
        self.advance();
        self.expect(".")?;
        let property = self.name("a property")?;
        self.expect(")")?;
        if unique {
            self.expect_words("IS UNIQUE")?;
        }
        Ok(Statement::ChangeIndex(IndexChange {
            create,
            unique,
            lenient,
            label,
            property,
        }))
    }

    // Clauses

    fn query(&mut self) -> Result<Query> {
        let mut parts = vec![self.part()?];
        let mut union_all = None;
        while self.words("UNION") {
            let all = self.words("ALL");
            if *union_all.get_or_insert(all) != all {
                let message = "UNION and UNION ALL cannot be mixed";
                return Err(rejected("InvalidClauseComposition", message));
            }
            parts.push(self.part()?);
        }
        Ok(Query {
            parts,
            union_all: union_all.unwrap_or(false),
        })
    }

    fn part(&mut self) -> Result<Vec<Clause>> {
        let mut clauses = Vec::new();
        while let Some(clause) = self.clause()? {
            self.reads += match &clause {
                Clause::Create(_) | Clause::Set(_) | Clause::Remove(_) | Clause::Delete { .. } => 0,
                Clause::Match { paths, .. } => paths.len(),
                _ => 1,
            };
            self.value_depth += mem::take(&mut self.deepest);
            if self.reads > MOST_READS || self.value_depth > DEEPEST_VALUE {
                let message = "the query has too many clauses; split it into several queries";
                return Err(rejected("UnexpectedSyntax", message));
            }
            clauses.push(clause);
        }
        if clauses.is_empty() {
            return Err(self.unexpected("a clause such as MATCH, CREATE or RETURN"));
        }
        Ok(clauses)
    }

    fn clause(&mut self) -> Result<Option<Clause>> {
        let optional = self.words("OPTIONAL");
        Ok(Some(if self.words("MATCH") {
            let paths = self.list(Self::path)?;
            Clause::Match {
                optional,
                paths,
                filter: self.filter()?,
            }
        } else if optional {
            return Err(self.unexpected("MATCH"));
        } else if self.words("UNWIND") {
            let list = self.expr()?;
            self.expect_words("AS")?;
            Clause::Unwind {
                list,
                name: self.name("a variable")?,
            }
        } else if self.words("CREATE") {
            Clause::Create(self.list(Self::path)?)
        } else if self.words("MERGE") {
            let path = self.path()?;
            let (mut on_create, mut on_match) = (Vec::new(), Vec::new());
            loop {
                let list = if self.words("ON CREATE") {
                    &mut on_create
                } else if self.words("ON MATCH") {
                    &mut on_match
                } else {
                    break;
                };
                self.expect_words("SET")?;
                list.extend(self.list(Self::change)?);
            }
            Clause::Merge {
                path,
                on_create,
                on_match,
            }
        } else if self.words("SET") {
            Clause::Set(self.list(Self::change)?)
        } else if self.words("REMOVE") {
            Clause::Remove(self.list(Self::removal)?)
        } else if self.words("DETACH DELETE") {
            Clause::Delete {
                detach: true,
                targets: self.list(Self::expr)?,
            }
        } else if self.words("DELETE") {
            Clause::Delete {
                detach: false,
                targets: self.list(Self::expr)?,
            }
        } else if self.words("WITH") {
            let mut projection = self.projection()?;
            projection.filter = self.filter()?;
            Clause::With(projection)
        } else if self.words("RETURN") {
            Clause::Return(self.projection()?)
        } else if self.words("CALL") {
            Clause::Call(self.call()?)
        } else {
            return Ok(None);
        }))
    }

    fn call(&mut self) -> Result<Call> {
        let at = At(self.spots[self.at].start);
        let mut name = self.name("a procedure")?;
        while self.symbol(".") {
            name = format!("{name}.{}", self.name("a name")?);
        }
        let arguments = if !self.symbol("(") {
            None
        } else if self.symbol(")") {
            Some(Vec::new())
        } else {
            let arguments = self.list(Self::expr)?;
            self.expect(")")?;
            Some(arguments)
        };
        let (mut yields, mut everything, mut filter) = (None, false, None);
        if self.words("YIELD") {
            everything = self.symbol("*");
            if !everything {
                yields = Some(self.list(|parser| {
                    let result = parser.name("a result")?;
                    let renamed = parser.words("AS");
                    let name = if renamed {
                        parser.name("a variable")?
                    } else {
                        result.clone()
                    };
                    Ok((result, name))
                })?);
                filter = self.filter()?;
            }
        }
        Ok(Call {
            name,
            arguments,
            yields,
            everything,
            filter,
            at,
        })
    }

    fn filter(&mut self) -> Result<Option<Expr>> {
        if self.words("WHERE") {
            self.expr().map(Some)
        } else {
            Ok(None)
        }
    }

    fn projection(&mut self) -> Result<Projection> {
        let distinct = self.words("DISTINCT");
        let everything = self.symbol("*");
        let items = if !everything || self.symbol(",") {
            self.list(Self::item)?
        } else {
            Vec::new()
        };
        let mut order = Vec::new();
        if self.words("ORDER BY") {
            order = self.list(|parser| {
                let expr = parser.expr()?;
                let descending = parser.words("DESCENDING") || parser.words("DESC");
                if !descending {
                    let _ = parser.words("ASCENDING") || parser.words("ASC");
                }
                Ok((expr, descending))
            })?;
        }
        let skip = if self.words("SKIP") {
            Some(self.expr()?)
        } else {
            None
        };
        let limit = if self.words("LIMIT") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Projection {
            distinct,
            everything,
            items,
            order,
            skip,
            limit,
            filter: None,
        })
    }

    fn item(&mut self) -> Result<Item> {
        let start = self.spots[self.at].start;
        let expr = self.expr()?;
        let text = self.text[start..self.spots[self.at - 1].end].to_owned();
        let has_alias = self.words("AS");
        let name = if has_alias {
            self.name("a name")?
        } else if let Expr::Variable(name, _) = &expr {
            name.clone()
        } else {
            text
        };
        Ok(Item {
            expr,
            name,
            has_alias,
        })
    }

    fn change(&mut self) -> Result<Change> {
        let target = self.target()?;
        if self.is_symbol(0, ":") {
            return Ok(Change::AddLabels {
                target,
                labels: self.labels()?,
            });
        }
        let keep = self.symbol("+=");
        if !keep {
            self.expect("=")?;
        }
        let value = self.expr()?;
        match target {
            Expr::Property(target, name) if !keep => Ok(Change::Property {
                target: *target,
                name,
                value,
            }),
            Expr::Variable(..) => Ok(Change::Properties {
                target,
                value,
                keep,
            }),
            _ => Err(self.unexpected("a variable or a property before `=`")),
        }
    }

    fn removal(&mut self) -> Result<Change> {
        let target = self.target()?;
        if self.is_symbol(0, ":") {
            return Ok(Change::RemoveLabels {
                target,
                labels: self.labels()?,
            });
        }
        match target {
            Expr::Property(target, name) => Ok(Change::Property {
                target: *target,
                name,
                value: Expr::Literal(Value::Null),
            }),
            _ => Err(self.unexpected("a property or a label")),
        }
    }

    // Patterns

    fn path(&mut self) -> Result<Path> {
        let named = matches!(self.peek(), Token::Word(_) | Token::Quoted(_));
        let name = if named && self.is_symbol(1, "=") {
            let name = self.name("a variable")?;
            self.expect("=")?;
            Some(name)
        } else {
            None
        };
        let mut nodes = vec![self.node()?];
        let mut relationships = Vec::new();
        while self.is_symbol(0, "-") || self.is_symbol(0, "<") {
            relationships.push(self.relationship()?);
            nodes.push(self.node()?);
        }
        Ok(Path {
            name,
            nodes,
            relationships,
        })
    }

    fn variable(&mut self) -> Result<Option<String>> {
        match self.peek() {
            Token::Word(_) | Token::Quoted(_) => self.name("a variable").map(Some),
            _ => Ok(None),
        }
    }

    fn labels(&mut self) -> Result<Vec<String>> {
        let mut labels = Vec::new();
        while self.symbol(":") {
            labels.push(self.name("a label")?);
        }
        Ok(labels)
    }

    fn pattern_properties(&mut self) -> Result<Option<Expr>> {
        match self.peek().clone() {
            Token::Symbol("{") => self.map().map(Some),
            Token::Parameter(name) => {
                self.advance();
                Ok(Some(Expr::Parameter(name)))
            }
            _ => Ok(None),
        }
    }

    fn node(&mut self) -> Result<Node> {
        self.expect("(")?;
        let name = self.variable()?;
        let labels = self.labels()?;
        let properties = self.pattern_properties()?;
        self.expect(")")?;
        Ok(Node {
            name,
            labels,
            properties,
        })
    }

    fn relationship(&mut self) -> Result<Relationship> {
        let to_left = self.symbol("<");
        self.expect("-")?;
        let mut relationship = Relationship {
            name: None,
            types: Vec::new(),
            direction: Direction::Both,
            length: None,
            properties: None,
        };
        if self.symbol("[") {
            relationship.name = self.variable()?;
            if self.symbol(":") {
                relationship.types.push(self.name("a type")?);
                while self.symbol("|") {
                    self.symbol(":");
                    relationship.types.push(self.name("a type")?);
                }
            }
            if self.symbol("*") {
                relationship.length = Some(self.length());
            }
            relationship.properties = self.pattern_properties()?;
            if !self.symbol("]") {
                let message = "expected `]` after the relationship";
                return Err(rejected("InvalidRelationshipPattern", message));
            }
        }
        self.expect("-")?;
        let to_right = self.symbol(">");
        relationship.direction = match (to_left, to_right) {
            (true, false) => Direction::Incoming,
            (false, true) => Direction::Outgoing,
            _ => Direction::Both,
        };
        Ok(relationship)
    }

    fn length(&mut self) -> (u64, Option<u64>) {
        let mut number = || match *self.peek() {
            Token::Integer(number) => {
                self.advance();
                Some(number)
            }
            _ => None,
        };
        let least = number();
        if self.symbol("..") {
            let most = match *self.peek() {
                Token::Integer(number) => {
                    self.advance();
                    Some(number)
                }
                _ => None,
            };
            (least.unwrap_or(1), most)
        } else {
            least.map_or((1, None), |exact| (exact, Some(exact)))
        }
    }

    // Expressions, from the loosest operator to the tightest

    fn expr(&mut self) -> Result<Expr> {
        self.depth += 1;
        if self.depth > DEEPEST {
            let message = format!("expressions can be nested {DEEPEST} deep at most");
            return Err(rejected("UnexpectedSyntax", message));
        }
        self.deepest = self.deepest.max(self.depth - 1);
        let outer = (mem::take(&mut self.operators), mem::take(&mut self.nested));
        let result = self.or()?;
        self.depth -= 1;
        let inner = self.operators + self.nested;
        (self.operators, self.nested) = (outer.0, outer.1.max(inner));
        self.check_operators()?;
        if self.depth == 0 {
            self.nested = 0;
        }
        Ok(result)
    }

    /// Counts an operator that depends on what is before or after it.
    fn count_operator(&mut self) -> Result<()> {
        self.operators += 1;
        self.check_operators()
    }

    fn check_operators(&self) -> Result<()> {
        if self.operators + self.nested <= MOST_OPERATORS {
            return Ok(());
        }
        let message = format!("more than {MOST_OPERATORS} operators in a row; use a list instead");
        Err(rejected("UnexpectedSyntax", message))
    }

    fn chain(
        &mut self,
        operand: fn(&mut Self) -> Result<Expr>,
        operator: fn(&mut Self) -> Option<Operator>,
    ) -> Result<Expr> {
        let mut left = operand(self)?;
        while let Some(operator) = operator(self) {
            self.count_operator()?;
            left = Expr::Binary(operator, Box::new(left), Box::new(operand(self)?));
        }
        Ok(left)
    }

    fn or(&mut self) -> Result<Expr> {
        self.chain(Self::xor, |p| p.words("OR").then_some(Operator::Or))
    }

    fn xor(&mut self) -> Result<Expr> {
        self.chain(Self::and, |p| p.words("XOR").then_some(Operator::Xor))
    }

    fn and(&mut self) -> Result<Expr> {
        self.chain(Self::not, |p| p.words("AND").then_some(Operator::And))
    }

    fn not(&mut self) -> Result<Expr> {
        let mut count = 0;
        while self.words("NOT") {
            count += 1;
            self.count_operator()?;
        }
        let inner = self.comparison()?;
        Ok((0..count).fold(inner, |inner, _| Expr::Not(Box::new(inner))))
    }

    fn comparison(&mut self) -> Result<Expr> {
        let first = self.predicate()?;
        let mut rest = Vec::new();
        loop {
            let operator = match self.peek() {
                Token::Symbol("=") => Operator::Equal,
                Token::Symbol("<>") => Operator::NotEqual,
                Token::Symbol("<") => Operator::Less,
                Token::Symbol("<=") => Operator::LessOrEqual,
                Token::Symbol(">") => Operator::Greater,
                Token::Symbol(">=") => Operator::GreaterOrEqual,
                _ => break,
            };
            self.advance();
            rest.push((operator, self.predicate()?));
        }
        Ok(match rest.pop() {
            None => first,
            Some((operator, second)) if rest.is_empty() => {
                Expr::Binary(operator, Box::new(first), Box::new(second))
            }
            Some(last) => {
                rest.push(last);
                Expr::Comparisons(Box::new(first), rest)
            }
        })
    }

    /// Operators on strings, lists and null.
    fn predicate(&mut self) -> Result<Expr> {
        let mut left = self.sum()?;
        loop {
            let operator = if self.words("IN") {
                Operator::In
            } else if self.words("STARTS WITH") {
                Operator::StartsWith
            } else if self.words("ENDS WITH") {
                Operator::EndsWith
            } else if self.words("CONTAINS") {
                Operator::Contains
            } else if self.words("IS NULL") {
                self.count_operator()?;
                left = Expr::IsNull(Box::new(left));
                continue;
            } else if self.words("IS NOT NULL") {
                self.count_operator()?;
                left = Expr::Not(Box::new(Expr::IsNull(Box::new(left))));
                continue;
            } else {
                return Ok(left);
            };
            self.count_operator()?;
            left = Expr::Binary(operator, Box::new(left), Box::new(self.sum()?));
        }
    }

    fn sum(&mut self) -> Result<Expr> {
        self.chain(Self::product, |p| {
            if p.symbol("+") {
                Some(Operator::Add)
            } else {
                p.symbol("-").then_some(Operator::Subtract)
            }
        })
    }

    fn product(&mut self) -> Result<Expr> {
        self.chain(Self::power, |p| {
            if p.symbol("*") {
                Some(Operator::Multiply)
            } else if p.symbol("/") {
                Some(Operator::Divide)
            } else {
                p.symbol("%").then_some(Operator::Remainder)
            }
        })
    }

    fn power(&mut self) -> Result<Expr> {
        self.chain(Self::signed, |p| p.symbol("^").then_some(Operator::Power))
    }

    fn signed(&mut self) -> Result<Expr> {
        let mut minus = 0;
        let mut plus = false;
        loop {
            if self.symbol("-") {
                minus += 1;
            } else if self.symbol("+") {
                plus = true;
            } else {
                break;
            }
        }
        if minus > 0 {
            // The smallest integer has no positive counterpart.
            if let Token::Integer(number) = *self.peek()
                && number == i64::MIN.unsigned_abs()
            {
                self.advance();
                minus -= 1;
                let number = Expr::Literal(Value::Integer(i64::MIN));
                return Ok(if minus % 2 == 1 {
                    Expr::Negate(Box::new(number))
                } else {
                    number
                });
            }
        }
        let inner = self.postfix(true)?;
        Ok(match minus {
            0 if plus => Expr::Plus(Box::new(inner)),
            0 => inner,
            count if count % 2 == 1 => Expr::Negate(Box::new(inner)),
            _ => Expr::Negate(Box::new(Expr::Negate(Box::new(inner)))),
        })
    }

    /// What `SET` or `REMOVE` changes.
    fn target(&mut self) -> Result<Expr> {
        let target = self.postfix(false)?;
        // The next one does not depend on it.
        self.operators = 0;
        Ok(target)
    }

    /// Properties, indexes and, if `labels` is true, label tests.
    fn postfix(&mut self, labels: bool) -> Result<Expr> {
        let mut expr = self.atom()?;
        loop {
            if self.symbol(".") {
                expr = Expr::Property(Box::new(expr), self.name("a property name")?);
            } else if self.symbol("[") {
                let from = if self.is_symbol(0, "..") {
                    None
                } else {
                    Some(self.expr()?)
                };
                expr = if self.symbol("..") {
                    let to = if self.is_symbol(0, "]") {
                        None
                    } else {
                        Some(self.expr()?)
                    };
                    Expr::Slice(Box::new(expr), from.map(Box::new), to.map(Box::new))
                } else if let Some(index) = from {
                    Expr::Index(Box::new(expr), Box::new(index))
                } else {
                    return Err(self.unexpected("an index"));
                };
                self.expect("]")?;
            } else if labels && self.is_symbol(0, ":") {
                expr = Expr::HasLabels(Box::new(expr), self.labels()?);
            } else {
                return Ok(expr);
            }
            self.count_operator()?;
        }
    }

    fn atom(&mut self) -> Result<Expr> {
        let literal = match self.peek().clone() {
            Token::Text(text) => Value::String(text),
            Token::Float(number) => Value::Float(number),
            Token::Integer(number) => Value::Integer(number.try_into().map_err(|_| too_large())?),
            Token::Parameter(name) => {
                self.advance();
                return Ok(Expr::Parameter(name));
            }
            Token::Symbol("(") => return self.parenthesized(),
            Token::Symbol("[") => return self.brackets(),
            Token::Symbol("{") => return self.map(),
            Token::Word(word) => return self.word(&word),
            Token::Quoted(name) => {
                let at = self.spots[self.at].start;
                self.advance();
                return Ok(Expr::Variable(name, At(at)));
            }
            Token::BadNumber => {
                return Err(rejected(
                    "InvalidNumberLiteral",
                    "there are letters in this number",
                ));
            }
            _ => return Err(self.unexpected("an expression")),
        };
        self.advance();
        Ok(Expr::Literal(literal))
    }

    /// Whether a node with a relationship after it starts here. It looks ahead instead
    /// of trying, as going back at every level would take forever on nested input.
    fn starts_path(&self, ahead: usize) -> bool {
        let named = matches!(self.peek_at(ahead + 1), Token::Word(_) | Token::Quoted(_));
        let after = ahead + 1 + usize::from(named);
        let is_node = self.is_symbol(ahead, "(")
            && (matches!(self.peek_at(after), Token::Symbol(")" | ":" | "{"))
                || matches!(self.peek_at(after), Token::Parameter(_)));
        if !is_node {
            return false;
        }
        let mut open = 0;
        for at in ahead.. {
            match self.peek_at(at) {
                Token::Symbol("(") => open += 1,
                Token::Symbol(")") if open == 1 => {
                    let at = at + 1 + usize::from(self.is_symbol(at + 1, "<"));
                    return self.is_symbol(at, "-")
                        && (self.is_symbol(at + 1, "-") || self.is_symbol(at + 1, "["));
                }
                Token::Symbol(")") => open -= 1,
                Token::End => break,
                _ => {}
            }
        }
        false
    }

    fn parenthesized(&mut self) -> Result<Expr> {
        if self.starts_path(0) {
            return Ok(Expr::Pattern(Box::new(self.path()?)));
        }
        self.expect("(")?;
        let expr = self.expr()?;
        self.expect(")")?;
        Ok(expr)
    }

    fn brackets(&mut self) -> Result<Expr> {
        let named_path = self.is_symbol(2, "=") && self.starts_path(3);
        if self.starts_path(1) || named_path {
            self.expect("[")?;
            let path = Box::new(self.path()?);
            let test = self.filter()?.map(Box::new);
            self.expect("|")?;
            let result = Box::new(self.expr()?);
            self.expect("]")?;
            return Ok(Expr::PatternComprehension { path, test, result });
        }
        self.expect("[")?;
        if matches!(self.peek(), Token::Word(_) | Token::Quoted(_)) && self.is_word(1, "IN") {
            let name = self.name("a variable")?;
            self.expect_words("IN")?;
            let list = Box::new(self.expr()?);
            let test = self.filter()?.map(Box::new);
            let result = if self.symbol("|") {
                Some(Box::new(self.expr()?))
            } else {
                None
            };
            self.expect("]")?;
            return Ok(Expr::Comprehension {
                name,
                list,
                test,
                result,
            });
        }
        let items = if self.is_symbol(0, "]") {
            Vec::new()
        } else {
            self.list(Self::expr)?
        };
        self.expect("]")?;
        Ok(Expr::List(items))
    }

    fn map(&mut self) -> Result<Expr> {
        self.expect("{")?;
        let entry = |parser: &mut Self| {
            let name = parser.name("a name")?;
            parser.expect(":")?;
            Ok((name, parser.expr()?))
        };
        let entries = if self.is_symbol(0, "}") {
            Vec::new()
        } else {
            self.list(entry)?
        };
        self.expect("}")?;
        Ok(Expr::Map(entries))
    }

    /// What starts with a word: a keyword, a function call or a variable.
    fn word(&mut self, word: &str) -> Result<Expr> {
        let at = self.spots[self.at].start;
        let called = self.is_symbol(1, "(");
        let lower = word.to_ascii_lowercase();
        match lower.as_str() {
            "null" | "true" | "false" if !called => {
                self.advance();
                return Ok(Expr::Literal(match lower.as_str() {
                    "null" => Value::Null,
                    truth => Value::Boolean(truth == "true"),
                }));
            }
            "case" if !called || !self.is_symbol(2, ")") => return self.case(),
            "count" if called && self.is_symbol(2, "*") => {
                (0..3).for_each(|_| self.advance());
                self.expect(")")?;
                return Ok(Expr::CountAll);
            }
            "exists" if self.is_symbol(1, "{") => return self.exists(),
            "all" | "any" | "none" | "single" if called => {
                let quantifier = match lower.as_str() {
                    "all" => Quantifier::All,
                    "any" => Quantifier::Any,
                    "none" => Quantifier::None,
                    _ => Quantifier::Single,
                };
                self.advance();
                self.advance();
                let name = self.name("a variable")?;
                self.expect_words("IN")?;
                let list = Box::new(self.expr()?);
                self.expect_words("WHERE")?;
                let test = Box::new(self.expr()?);
                self.expect(")")?;
                return Ok(Expr::Quantified {
                    quantifier,
                    name,
                    list,
                    test,
                });
            }
            _ => {}
        }
        // A name with dots is a function only if a parenthesis follows it.
        let mut parts = 1;
        while self.is_symbol(parts * 2 - 1, ".")
            && matches!(self.peek_at(parts * 2), Token::Word(_) | Token::Quoted(_))
        {
            parts += 1;
        }
        if !self.is_symbol(parts * 2 - 1, "(") {
            self.advance();
            return Ok(Expr::Variable(word.to_owned(), At(at)));
        }
        let mut name = self.name("a function")?;
        while self.symbol(".") {
            name = format!("{name}.{}", self.name("a function")?);
        }
        self.expect("(")?;
        let distinct = self.words("DISTINCT");
        let arguments = if self.is_symbol(0, ")") {
            Vec::new()
        } else {
            self.list(Self::expr)?
        };
        self.expect(")")?;
        Ok(Expr::Call {
            name,
            distinct,
            arguments,
            at: At(at),
        })
    }

    fn case(&mut self) -> Result<Expr> {
        self.advance();
        let input = if self.is_word(0, "WHEN") {
            None
        } else {
            Some(Box::new(self.expr()?))
        };
        let mut whens = Vec::new();
        while self.words("WHEN") {
            let when = self.expr()?;
            self.expect_words("THEN")?;
            whens.push((when, self.expr()?));
        }
        if whens.is_empty() {
            return Err(self.unexpected("WHEN"));
        }
        let otherwise = if self.words("ELSE") {
            Some(Box::new(self.expr()?))
        } else {
            None
        };
        self.expect_words("END")?;
        Ok(Expr::Case {
            input,
            whens,
            otherwise,
        })
    }

    /// `EXISTS { MATCH ... }`, or only the pattern of that match.
    fn exists(&mut self) -> Result<Expr> {
        self.depth += 1;
        if self.depth > DEEPEST {
            return Err(rejected(
                "UnexpectedSyntax",
                "subqueries are nested too deep",
            ));
        }
        self.advance();
        self.expect("{")?;
        let is_pattern = self.is_symbol(0, "(") || self.is_symbol(1, "=");
        let query = if is_pattern {
            let paths = self.list(Self::path)?;
            let clause = Clause::Match {
                optional: false,
                paths,
                filter: self.filter()?,
            };
            Query {
                parts: vec![vec![clause]],
                union_all: false,
            }
        } else {
            self.query()?
        };
        self.expect("}")?;
        self.depth -= 1;
        Ok(Expr::Exists(Box::new(query)))
    }
}
