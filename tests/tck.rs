//! Runs the openCypher Technology Compatibility Kit against dugum.
//!
//! `tests/tck/features` and `tests/tck/graphs` are unchanged copies from
//! <https://github.com/opencypher/openCypher> at commit
//! `677cbafabb8c3c5eed458fd3b1ec0daec8d67d23`, under the Apache License 2.0.
//!
//! `tests/tck/failing.txt` lists the scenarios that do not pass yet. This test fails
//! when that list is out of date in either direction, so progress and setbacks are
//! both visible in a diff. To write the list anew, or to see why scenarios of one
//! feature fail:
//!
//! ```sh
//! DUGUM_TCK=update cargo test --test tck
//! DUGUM_TCK=clauses/match/Match4 cargo test --test tck -- --nocapture
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::{env, fs, thread};

use dugum::{Answer, Database, Error, Parameters, Value};

const FOLDER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tck");

#[test]
fn passes_the_same_scenarios_as_before() {
    let mut files = Vec::new();
    collect(&Path::new(FOLDER).join("features"), &mut files);
    files.sort();
    assert_eq!(files.len(), 220, "some feature files are missing");

    let mode = env::var("DUGUM_TCK").unwrap_or_default();
    let threads = thread::available_parallelism().map_or(4, Into::into);
    let mut outcomes: Vec<Outcome> = thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|worker| {
                let files = files.iter().skip(worker).step_by(threads);
                scope.spawn(move || files.flat_map(|file| run_feature(file)).collect::<Vec<_>>())
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    outcomes.sort_by(|a, b| (&a.feature, a.number).cmp(&(&b.feature, b.number)));

    if !mode.is_empty() && mode != "update" {
        for outcome in outcomes.iter().filter(|o| o.feature.starts_with(&mode)) {
            if let Some(problem) = &outcome.problem {
                println!("{} [{}] {problem}\n", outcome.feature, outcome.number);
            }
        }
    }

    let mut failing: BTreeMap<(&str, u32), u32> = BTreeMap::new();
    for outcome in outcomes.iter().filter(|o| o.problem.is_some()) {
        *failing
            .entry((&outcome.feature, outcome.number))
            .or_default() += 1;
    }
    let total = outcomes.len();
    let passed = total - failing.values().sum::<u32>() as usize;
    let mut list = format!(
        "# Scenarios of the openCypher TCK that dugum does not pass: {} of {total}.\n\
         # The test in tests/tck.rs writes this file; the last number counts the examples.\n",
        total - passed
    );
    for ((feature, number), examples) in &failing {
        writeln!(list, "{feature} [{number}] {examples}").unwrap();
    }
    println!("passed {passed} of {total} scenarios");

    let path = Path::new(FOLDER).join("failing.txt");
    if mode == "update" {
        fs::write(path, list).unwrap();
        return;
    }
    let old = fs::read_to_string(path)
        .unwrap_or_default()
        .replace('\r', "");
    let lines = |text: &str| text.lines().map(str::to_owned).collect::<BTreeSet<_>>();
    let (old_lines, new_lines) = (lines(&old), lines(&list));
    let difference: Vec<_> = old_lines.symmetric_difference(&new_lines).collect();
    assert!(
        difference.is_empty(),
        "the list of failing scenarios changed: {difference:#?}"
    );
}

fn collect(folder: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, files);
        } else {
            files.push(path);
        }
    }
}

struct Outcome {
    feature: String,
    /// The number in the name of the scenario. The examples of an outline share it.
    number: u32,
    problem: Option<String>,
}

fn run_feature(file: &Path) -> Vec<Outcome> {
    let relative = file
        .strip_prefix(Path::new(FOLDER).join("features"))
        .unwrap();
    let feature = relative
        .with_extension("")
        .to_string_lossy()
        .replace('\\', "/");
    let text = fs::read_to_string(file).unwrap().replace('\r', "");
    let run = |scenario: &Scenario| {
        catch_unwind(AssertUnwindSafe(|| scenario.run()))
            .unwrap_or_else(|_| Err("PANIC".to_owned()))
            .err()
    };
    let scenarios = parse_feature(&text);
    scenarios
        .iter()
        .map(|s| Outcome {
            feature: feature.clone(),
            number: s.number,
            problem: run(s),
        })
        .collect()
}

// Gherkin

#[derive(Clone)]
struct Scenario {
    number: u32,
    steps: Vec<Step>,
}

#[derive(Clone, Default)]
struct Step {
    text: String,
    /// The text between `"""`.
    query: String,
    table: Vec<Vec<String>>,
}

fn parse_feature(text: &str) -> Vec<Scenario> {
    let mut scenarios = Vec::new();
    // The steps that every scenario of the feature starts with.
    let mut background = Vec::new();
    let mut lines = text.lines().map(str::trim).peekable();
    while let Some(line) = lines.next() {
        let is_background = line.starts_with("Background");
        if !is_background && !line.starts_with("Scenario") {
            continue;
        }
        let number = line
            .split_once('[')
            .and_then(|(_, rest)| rest.split_once(']'));
        let number = number.map_or(0, |(number, _)| number.parse().unwrap());
        let mut scenario = Scenario {
            number,
            steps: background.clone(),
        };
        let mut examples: Vec<Vec<String>> = Vec::new();
        let mut in_examples = false;
        while let Some(line) = lines.next_if(|line| !line.starts_with("Scenario")) {
            if line == "\"\"\"" {
                let query: Vec<_> = lines
                    .by_ref()
                    .take_while(|line| *line != "\"\"\"")
                    .collect();
                scenario.steps.last_mut().unwrap().query = query.join("\n");
            } else if line.starts_with("Examples") {
                in_examples = true;
            } else if line.starts_with('|') {
                let row = cells(line);
                if in_examples {
                    examples.push(row);
                } else {
                    scenario.steps.last_mut().unwrap().table.push(row);
                }
            } else if let Some((_, step)) = ["Given ", "And ", "When ", "Then ", "But "]
                .iter()
                .find_map(|word| line.strip_prefix(word).map(|step| (word, step)))
            {
                let text = step.trim_end_matches(':').to_owned();
                scenario.steps.push(Step {
                    text,
                    ..Step::default()
                });
            }
        }
        if is_background {
            background = scenario.steps;
            continue;
        }
        if !in_examples {
            scenarios.push(scenario);
            continue;
        }
        let (names, rows) = examples.split_first().unwrap();
        for row in rows {
            let fill = |text: &str| {
                let pairs = names.iter().zip(row);
                pairs.fold(text.to_owned(), |t, (name, v)| {
                    t.replace(&format!("<{name}>"), v)
                })
            };
            let mut scenario = scenario.clone();
            for step in &mut scenario.steps {
                step.text = fill(&step.text);
                step.query = fill(&step.query);
                step.table
                    .iter_mut()
                    .flatten()
                    .for_each(|cell| *cell = fill(cell));
            }
            scenarios.push(scenario);
        }
    }
    scenarios
}

/// The cells of a table row, in which `\|` is a bar and `\\` a backslash.
fn cells(line: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = line.strip_prefix('|').unwrap().chars();
    while let Some(c) = chars.next() {
        match c {
            '|' => cells.push(std::mem::take(&mut cell).trim().to_owned()),
            '\\' => match chars.next() {
                Some('|') => cell.push('|'),
                Some('\\') => cell.push('\\'),
                Some('n') => cell.push('\n'),
                other => {
                    cell.push('\\');
                    cell.extend(other);
                }
            },
            c => cell.push(c),
        }
    }
    cells
}

// Running a scenario

/// The steps of a query have to fit its answer: `PROFILE` ends with as many rows, and
/// neither fails where the query does not.
fn check_steps(
    runs: bool,
    shown: &Result<Answer, Error>,
    result: &Result<Answer, Error>,
) -> Result<(), String> {
    match (shown, result) {
        (Ok(shown), Ok(answer)) if runs && !answer.columns.is_empty() => {
            let last = shown.rows.last().and_then(|row| row.last());
            let wanted = Value::from(i64::try_from(answer.rows.len()).unwrap());
            if last == Some(&wanted) {
                Ok(())
            } else {
                Err(format!("{:?} instead of {wanted} rows", shown.rows))
            }
        }
        (Err(error), Ok(_)) => Err(error.to_string()),
        (Ok(_), Err(error)) if runs => Err(format!("no error instead of {error}")),
        _ => Ok(()),
    }
}

impl Scenario {
    fn run(&self) -> Result<(), String> {
        let mut database = Database::in_memory().unwrap();
        let mut parameters = Parameters::new();
        let mut before = Graph::default();
        let mut result: Result<Answer, Error> = Ok(Answer::default());
        let mut query = "";
        for step in &self.steps {
            let text = step.text.as_str();
            let explain = |problem: String| format!("{query}\n  => {problem}");
            match text {
                "an empty graph" | "any graph" => {}
                "having executed" => run_setup(&database, &step.query)?,
                "parameters are" => {
                    for row in &step.table {
                        let value = to_value(&parse_want(&row[1])?);
                        parameters.insert(row[0].clone(), value);
                    }
                }
                "executing query" | "executing control query" => {
                    query = &step.query;
                    before = Graph::of(&database)?;
                    let shown = [("EXPLAIN", false), ("PROFILE", true)].map(|(word, runs)| {
                        // Without a commit, it changes nothing.
                        let mut transaction = database.begin().unwrap();
                        let answer = transaction.run_with(&format!("{word} {query}"), &parameters);
                        (word, runs, answer)
                    });
                    result = database.run_with(query, &parameters);
                    for (word, runs, shown) in shown {
                        check_steps(runs, &shown, &result)
                            .map_err(|problem| format!("{word} {query}\n  => {problem}"))?;
                    }
                }
                "the result should be empty" => {
                    let answer = result.as_ref().map_err(|e| explain(e.to_string()))?;
                    if !answer.rows.is_empty() {
                        return Err(explain(format!(
                            "{} rows instead of none",
                            answer.rows.len()
                        )));
                    }
                }
                "no side effects" => {
                    let changes = before.changes(&Graph::of(&database)?);
                    if !changes.is_empty() {
                        return Err(explain(format!("side effects {changes:?} instead of none")));
                    }
                }
                "the side effects should be" => {
                    let changes = before.changes(&Graph::of(&database)?);
                    let wanted: BTreeMap<_, _> = step
                        .table
                        .iter()
                        .map(|row| (row[0].clone(), row[1].parse::<usize>().unwrap()))
                        .filter(|(_, count)| *count > 0)
                        .collect();
                    if changes != wanted {
                        return Err(explain(format!("side effects {changes:?}, not {wanted:?}")));
                    }
                }
                _ if text.starts_with("the result should be") => {
                    let answer = result.as_ref().map_err(|e| explain(e.to_string()))?;
                    let in_order = text.contains("in order");
                    let any_list_order = text.contains("ignoring element order for lists");
                    compare(answer, &step.table, in_order, any_list_order).map_err(explain)?;
                }
                _ if text.contains(" should be raised at ") => {
                    check_error(&result, text).map_err(explain)?;
                }
                _ if text.starts_with("there exists a procedure ") => {
                    let signature = text.trim_start_matches("there exists a procedure ");
                    add_procedure(&mut database, signature.trim(), &step.table)?;
                }
                _ if text.starts_with("the binary-tree-") => {
                    let name = text.trim_start_matches("the ").trim_end_matches(" graph");
                    let path = Path::new(FOLDER)
                        .join("graphs")
                        .join(format!("{name}.cypher"));
                    run_setup(&database, &fs::read_to_string(path).unwrap())?;
                }
                _ => return Err(format!("step not supported: {text}")),
            }
        }
        Ok(())
    }
}

/// Adds a procedure that returns the rows of a table that have its arguments.
fn add_procedure(
    database: &mut Database,
    signature: &str,
    table: &[Vec<String>],
) -> Result<(), String> {
    let rows = table.iter().skip(1).map(|row| {
        row.iter()
            .map(|cell| parse_want(cell).map(|want| to_value(&want)))
            .collect()
    });
    let rows = rows.collect::<Result<Vec<Vec<Value>>, _>>()?;
    let result = database.add_procedure(signature, move |arguments| {
        let found = rows.iter().filter(|row| row.starts_with(arguments));
        Ok(found.map(|row| row[arguments.len()..].to_vec()).collect())
    });
    result.map_err(|error| error.to_string())
}

fn run_setup(database: &Database, query: &str) -> Result<(), String> {
    database
        .run(query)
        .map(|_| ())
        .map_err(|error| format!("{query}\n  => in the setup: {error}"))
}

/// Checks the type of an error, the moment when it was raised, and its exact code.
fn check_error(result: &Result<Answer, Error>, text: &str) -> Result<(), String> {
    let (kind, rest) = text.split_once(" should be raised at ").unwrap();
    let (moment, code) = rest.split_once(": ").unwrap();
    let kind = kind.trim_start_matches("a ").trim_start_matches("an ");
    let wanted = format!("{kind} at {moment}: {code}");
    match result {
        Ok(_) => Err(format!("no error, but expected {wanted}")),
        Err(Error::Query(error)) => {
            let right_moment = match moment {
                "compile time" => !error.at_runtime,
                "runtime" => error.at_runtime,
                _ => true,
            };
            let right_code = code == "*" || code == error.code;
            if error.kind.to_string() == kind && right_moment && right_code {
                Ok(())
            } else {
                Err(format!(
                    "{error} (at runtime: {}), not {wanted}",
                    error.at_runtime
                ))
            }
        }
        Err(error) => Err(format!("{error}, not {wanted}")),
    }
}

fn compare(
    answer: &Answer,
    table: &[Vec<String>],
    in_order: bool,
    any_list_order: bool,
) -> Result<(), String> {
    let (header, wanted) = table.split_first().unwrap();
    let mut places = Vec::new();
    for name in header {
        let place = answer.columns.iter().position(|column| column == name);
        places.push(place.ok_or_else(|| format!("columns {:?}, not {header:?}", answer.columns))?);
    }
    if answer.columns.len() != header.len() {
        return Err(format!("columns {:?}, not {header:?}", answer.columns));
    }
    let show = || {
        let rows = answer.rows.iter().map(|row| {
            let cells: Vec<_> = places.iter().map(|place| row[*place].to_string()).collect();
            format!("\n     {}", cells.join(" | "))
        });
        let wanted: Vec<_> = wanted
            .iter()
            .map(|row| format!("\n     {}", row.join(" | ")))
            .collect();
        format!(
            "got:{}\n  wanted:{}",
            rows.collect::<String>(),
            wanted.concat()
        )
    };
    if answer.rows.len() != wanted.len() {
        return Err(show());
    }
    let mut left: Vec<_> = answer.rows.iter().collect();
    for row in wanted {
        let row = row
            .iter()
            .map(|cell| parse_want(cell))
            .collect::<Result<Vec<_>, _>>()?;
        let fits = |found: &&Vec<Value>| {
            row.iter()
                .zip(&places)
                .all(|(want, place)| want.fits(&found[*place], any_list_order))
        };
        let place = if in_order {
            left.first().filter(|found| fits(found)).map(|_| 0)
        } else {
            left.iter().position(fits)
        };
        left.remove(place.ok_or_else(show)?);
    }
    Ok(())
}

/// Everything in a graph, to find out what a query changed.
#[derive(Default)]
struct Graph {
    nodes: BTreeSet<u64>,
    relationships: BTreeSet<u64>,
    labels: BTreeSet<String>,
    properties: BTreeSet<String>,
}

impl Graph {
    fn of(database: &Database) -> Result<Self, String> {
        let mut graph = Self::default();
        let run = |query| database.run(query).map_err(|error| error.to_string());
        for row in run("MATCH (n) RETURN n")?.rows {
            let Value::Node(node) = &row[0] else {
                return Err("not a node".into());
            };
            graph.nodes.insert(node.id);
            graph.labels.extend(node.labels.iter().cloned());
            let properties = node.properties.iter();
            graph
                .properties
                .extend(properties.map(|(k, v)| format!("node {} {k} {v}", node.id)));
        }
        for row in run("MATCH ()-[r]->() RETURN r")?.rows {
            let Value::Relationship(r) = &row[0] else {
                return Err("not a relationship".into());
            };
            graph.relationships.insert(r.id);
            let properties = r.properties.iter();
            graph
                .properties
                .extend(properties.map(|(k, v)| format!("relationship {} {k} {v}", r.id)));
        }
        Ok(graph)
    }

    fn changes(&self, after: &Self) -> BTreeMap<String, usize> {
        fn count<T: Ord>(
            changes: &mut BTreeMap<String, usize>,
            name: &str,
            before: &BTreeSet<T>,
            after: &BTreeSet<T>,
        ) {
            changes.insert(format!("+{name}"), after.difference(before).count());
            changes.insert(format!("-{name}"), before.difference(after).count());
        }
        let mut changes = BTreeMap::new();
        count(&mut changes, "nodes", &self.nodes, &after.nodes);
        count(
            &mut changes,
            "relationships",
            &self.relationships,
            &after.relationships,
        );
        count(&mut changes, "labels", &self.labels, &after.labels);
        count(
            &mut changes,
            "properties",
            &self.properties,
            &after.properties,
        );
        changes.retain(|_, count| *count > 0);
        changes
    }
}

// Expected values

/// A value as the TCK writes it. Nodes and relationships have no ids there.
#[derive(Debug)]
enum Want {
    Simple(Value),
    List(Vec<Want>),
    Map(BTreeMap<String, Want>),
    Node(BTreeSet<String>, BTreeMap<String, Want>),
    Relationship(String, BTreeMap<String, Want>),
    /// The flag is true for a relationship that points to the right.
    Path(Vec<Want>, Vec<(Want, bool)>),
}

impl Want {
    fn fits(&self, value: &Value, any_list_order: bool) -> bool {
        let map_fits = |want: &BTreeMap<String, Want>, map: &BTreeMap<String, Value>| {
            want.len() == map.len()
                && want
                    .iter()
                    .all(|(k, w)| map.get(k).is_some_and(|v| w.fits(v, any_list_order)))
        };
        let node_fits = |want: &Want, node: &dugum::Node| match want {
            Want::Node(labels, properties) => {
                *labels == node.labels.iter().cloned().collect()
                    && map_fits(properties, &node.properties)
            }
            _ => false,
        };
        let relationship_fits = |want: &Want, relationship: &dugum::Relationship| match want {
            Want::Relationship(kind, properties) => {
                *kind == relationship.kind && map_fits(properties, &relationship.properties)
            }
            _ => false,
        };
        match (self, value) {
            (Want::Simple(Value::Float(a)), Value::Float(b)) => {
                a.total_cmp(b).is_eq()
                    || (a.is_nan() && b.is_nan())
                    || (a - b).abs() <= 1e-12 * a.abs()
            }
            // The TCK writes dates, times and durations as strings.
            (
                Want::Simple(Value::String(want)),
                Value::Date(_)
                | Value::LocalTime(_)
                | Value::Time(_)
                | Value::LocalDateTime(_)
                | Value::DateTime(_)
                | Value::Duration(_),
            ) => *want == value.to_string(),
            (Want::Simple(want), value) => want == value,
            (Want::List(want), Value::List(items)) => {
                if want.len() != items.len() {
                    return false;
                }
                if !any_list_order {
                    return want.iter().zip(items).all(|(w, v)| w.fits(v, false));
                }
                let mut left: Vec<_> = items.iter().collect();
                want.iter().all(|want| {
                    let place = left.iter().position(|item| want.fits(item, true));
                    place.map(|place| left.remove(place)).is_some()
                })
            }
            (Want::Map(want), Value::Map(map)) => map_fits(want, map),
            (Want::Node(..), Value::Node(node)) => node_fits(self, node),
            (Want::Relationship(..), Value::Relationship(r)) => relationship_fits(self, r),
            (Want::Path(nodes, relationships), Value::Path(path)) => {
                nodes.len() == path.nodes.len()
                    && nodes
                        .iter()
                        .zip(&path.nodes)
                        .all(|(want, node)| node_fits(want, node))
                    && relationships
                        .iter()
                        .zip(path.relationships.iter().zip(&path.nodes))
                        .all(|((want, right), (relationship, from))| {
                            // A loop points both ways.
                            let loops = relationship.start == relationship.end;
                            relationship_fits(want, relationship)
                                && (loops || *right == (relationship.start == from.id))
                        })
            }
            _ => false,
        }
    }
}

/// For parameters, which are never nodes, relationships or paths.
fn to_value(want: &Want) -> Value {
    match want {
        Want::Simple(value) => value.clone(),
        Want::List(items) => Value::List(items.iter().map(to_value).collect()),
        Want::Map(map) => Value::Map(map.iter().map(|(k, v)| (k.clone(), to_value(v))).collect()),
        _ => Value::Null,
    }
}

fn parse_want(text: &str) -> Result<Want, String> {
    let mut parser = WantParser { rest: text };
    let want = parser
        .value()
        .ok_or_else(|| format!("cannot read the expected value {text}"))?;
    if parser.rest.trim().is_empty() {
        Ok(want)
    } else {
        Err(format!("cannot read all of the expected value {text}"))
    }
}

struct WantParser<'a> {
    rest: &'a str,
}

impl WantParser<'_> {
    fn eat(&mut self, symbol: &str) -> bool {
        let rest = self.rest.trim_start();
        let found = rest.strip_prefix(symbol);
        self.rest = found.unwrap_or(rest);
        found.is_some()
    }

    fn word(&mut self, keep: fn(char) -> bool) -> String {
        let rest = self.rest.trim_start();
        let end = rest.find(|c| !keep(c)).unwrap_or(rest.len());
        self.rest = &rest[end..];
        rest[..end].to_owned()
    }

    fn name(&mut self) -> String {
        self.word(|c| c.is_alphanumeric() || c == '_')
    }

    fn value(&mut self) -> Option<Want> {
        if self.eat("'") {
            return self.string().map(|text| Want::Simple(Value::String(text)));
        }
        if self.eat("<") {
            return self.path();
        }
        let rest = self.rest.trim_start();
        if rest.starts_with('(') {
            return self.node();
        }
        if rest.starts_with("[:") {
            return self.relationship();
        }
        if rest.starts_with('{') {
            return self.map().map(Want::Map);
        }
        if self.eat("[") {
            let mut items = Vec::new();
            while !self.eat("]") {
                items.push(self.value()?);
                self.eat(",");
            }
            return Some(Want::List(items));
        }
        let word = self.word(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '+'));
        Some(Want::Simple(match word.as_str() {
            "null" => Value::Null,
            "true" => Value::Boolean(true),
            "false" => Value::Boolean(false),
            "NaN" => Value::Float(f64::NAN),
            "Inf" => Value::Float(f64::INFINITY),
            "-Inf" => Value::Float(f64::NEG_INFINITY),
            number => match number.parse() {
                Ok(integer) => Value::Integer(integer),
                Err(_) => Value::Float(number.parse().ok()?),
            },
        }))
    }

    fn string(&mut self) -> Option<String> {
        let mut text = String::new();
        let mut chars = self.rest.char_indices();
        while let Some((at, c)) = chars.next() {
            match c {
                '\'' => {
                    self.rest = &self.rest[at + 1..];
                    return Some(text);
                }
                '\\' => text.push(chars.next()?.1),
                c => text.push(c),
            }
        }
        None
    }

    fn map(&mut self) -> Option<BTreeMap<String, Want>> {
        let mut map = BTreeMap::new();
        if self.eat("{") {
            while !self.eat("}") {
                let name = self.name();
                if !self.eat(":") {
                    return None;
                }
                map.insert(name, self.value()?);
                self.eat(",");
            }
        }
        Some(map)
    }

    fn node(&mut self) -> Option<Want> {
        self.eat("(");
        let mut labels = BTreeSet::new();
        while self.eat(":") {
            labels.insert(self.name());
        }
        let map = self.map()?;
        self.eat(")").then_some(Want::Node(labels, map))
    }

    fn relationship(&mut self) -> Option<Want> {
        self.eat("[:");
        let kind = self.name();
        let map = self.map()?;
        self.eat("]").then_some(Want::Relationship(kind, map))
    }

    fn path(&mut self) -> Option<Want> {
        let mut nodes = vec![self.node()?];
        let mut relationships = Vec::new();
        while !self.eat(">") {
            let left = self.eat("<-");
            if !left && !self.eat("-") {
                return None;
            }
            let relationship = self.relationship()?;
            let right = self.eat("->");
            if !right && !self.eat("-") {
                return None;
            }
            relationships.push((relationship, right && !left));
            nodes.push(self.node()?);
        }
        Some(Want::Path(nodes, relationships))
    }
}
