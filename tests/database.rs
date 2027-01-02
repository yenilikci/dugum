//! What the TCK does not cover: files, transactions, threads, procedures, the program,
//! the messages of errors and the functions that it never calls.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, fs, process, thread};

use dugum::{Database, Date, DateTime, Duration, Error, ErrorKind, Limits, Parameters, Value};

/// An empty folder that is removed at the end of a test.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let number = COUNT.fetch_add(1, Ordering::Relaxed);
        let folder = env::temp_dir().join(format!("dugum-test-{}-{number}", process::id()));
        fs::create_dir(&folder).unwrap();
        Self(folder)
    }

    fn files(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.0).unwrap();
        entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The only value of the only row.
fn ask(database: &Database, query: &str) -> Value {
    let answer = database
        .run(query)
        .unwrap_or_else(|error| panic!("{query}: {error}"));
    let [row] = &answer.rows[..] else {
        panic!("{query}: {} rows", answer.rows.len())
    };
    row[0].clone()
}

/// The kind and the code of the error that a query ends with.
fn refusal(database: &Database, query: &str) -> (ErrorKind, &'static str) {
    match database.run(query) {
        Err(Error::Query(error)) => (error.kind, error.code),
        other => panic!("{query}: {other:?}"),
    }
}

#[test]
fn everything_is_still_there_after_opening_the_file_again() {
    let folder = Folder::new();
    let path = folder.0.join("graph.db");
    let properties = "{b: true, i: -9223372036854775808, f: 0.1, s: 'ğ\\n', l: [1, 2], e: [], \
        date: date('-0044-03-15'), time: time('12:00:00.000000001+05:30'), \
        local: localtime('23:59'), both: localdatetime('2020-02-29T12:00'), \
        zoned: datetime('2017-10-29T02:30+01:00[Europe/Stockholm]'), took: duration('P1Y-2DT0.5S')}";
    let first = {
        let database = Database::open(&path).unwrap();
        database
            .run(&format!(
                "CREATE (:A:B {properties})-[:R {properties}]->(:C)"
            ))
            .unwrap();
        database.run("MATCH (a:A)-[r]->(c) RETURN a, r, c").unwrap()
    };
    assert_eq!(
        folder.files(),
        ["graph.db"],
        "the file under another name is left"
    );
    let mut database = Database::open(&path).unwrap();
    assert_eq!(
        database.run("MATCH (a:A)-[r]->(c) RETURN a, r, c").unwrap(),
        first
    );
    assert_eq!(database.check().unwrap(), [""; 0]);
}

#[test]
fn only_databases_that_nobody_else_has_open_are_opened() {
    let folder = Folder::new();
    let path = |name: &str| folder.0.join(name);

    let database = Database::open(path("graph.db")).unwrap();
    assert!(matches!(
        Database::open(path("graph.db")),
        Err(Error::Storage(_))
    ));
    drop(database);
    Database::open(path("graph.db")).unwrap();

    // Files of others stay as they are.
    for (name, content) in [
        ("text", &b"Dear diary"[..]),
        ("empty", b""),
        ("zeros", &[0; 9000]),
    ] {
        fs::write(path(name), content).unwrap();
        assert!(
            matches!(Database::open(path(name)), Err(Error::NotDugum)),
            "{name}"
        );
        assert_eq!(fs::read(path(name)).unwrap(), content);
    }
    let table = redb::TableDefinition::<u64, u64>::new("somebody else's");
    let other = redb::Database::create(path("other")).unwrap();
    let transaction = other.begin_write().unwrap();
    transaction.open_table(table).unwrap().insert(1, 2).unwrap();
    transaction.commit().unwrap();
    drop(other);
    assert!(matches!(
        Database::open(path("other")),
        Err(Error::NotDugum)
    ));

    let newer = redb::Database::open(path("graph.db")).unwrap();
    let transaction = newer.begin_write().unwrap();
    let meta = redb::TableDefinition::<&str, u64>::new("meta");
    transaction
        .open_table(meta)
        .unwrap()
        .insert("format", 99)
        .unwrap();
    transaction.commit().unwrap();
    drop(newer);
    let error = Database::open(path("graph.db")).unwrap_err();
    assert!(
        matches!(
            error,
            Error::NewerFormat {
                found: 99,
                supported: 2
            }
        ),
        "{error}"
    );

    assert!(Database::open(Path::new("")).is_err());
    assert!(Database::open(path("no folder").join("graph.db")).is_err());
}

#[test]
fn a_damaged_file_gives_errors_but_never_a_panic() {
    let folder = Folder::new();
    let path = folder.0.join("graph.db");
    let database = Database::open(&path).unwrap();
    database
        .run("UNWIND range(1, 300) AS i CREATE (:A {i: i, s: 'text'})-[:R]->(:B)")
        .unwrap();
    database.run("CREATE INDEX FOR (a:A) ON (a.i)").unwrap();
    drop(database);
    let healthy = fs::read(&path).unwrap();
    let copy = folder.0.join("copy.db");
    let mut panics = Vec::new();
    for start in (0..healthy.len()).step_by(healthy.len() / 60) {
        let mut damaged = healthy.clone();
        let end = (start + 200).min(damaged.len());
        damaged[start..end]
            .iter_mut()
            .for_each(|byte| *byte ^= 0x5a);
        fs::write(&copy, damaged).unwrap();
        let result = std::panic::catch_unwind(|| {
            if let Ok(mut database) = Database::open(&copy) {
                let _ = database.run("MATCH (a)-[r]->(b) RETURN a, r, b");
                let _ = database.run("UNWIND range(1, 300) AS i MATCH (a:A {i: i}) RETURN a");
                let _ = database.check();
            }
        });
        if result.is_err() {
            panics.push(start..end);
        }
    }
    assert!(panics.is_empty(), "{panics:?}");
    fs::write(&copy, &healthy[..healthy.len() / 2]).unwrap();
    assert!(Database::open(&copy).is_err());
}

#[test]
fn a_query_that_fails_changes_nothing() {
    let database = Database::in_memory().unwrap();
    database
        .run("CREATE (:N {i: 1})-[:R]->(:N {i: 0})")
        .unwrap();
    for query in [
        "MATCH (n:N) WITH n ORDER BY n.i DESC SET n.i = 5 / n.i RETURN n",
        "UNWIND [1, 2, 0] AS i CREATE (:N {i: 1 / i})",
        "MATCH (n:N) DELETE n",
        "MATCH (n:N) SET n.map = {a: 1}",
    ] {
        assert!(database.run(query).is_err(), "{query}");
        let found = ask(
            &database,
            "MATCH (n) WITH n.i AS i ORDER BY i RETURN collect(i)",
        );
        assert_eq!(found, Value::List(vec![0.into(), 1.into()]), "{query}");
    }
}

#[test]
fn a_file_from_before_the_indexes_is_opened() {
    let folder = Folder::new();
    let path = folder.0.join("graph.db");
    let database = Database::open(&path).unwrap();
    database.run("CREATE (:N {i: 1})").unwrap();
    drop(database);
    let old = redb::Database::open(&path).unwrap();
    let transaction = old.begin_write().unwrap();
    let indexes = redb::TableDefinition::<(u32, u32), bool>::new("indexes");
    let entries = redb::TableDefinition::<(u32, u32, &[u8], u64), ()>::new("index_entries");
    let meta = redb::TableDefinition::<&str, u64>::new("meta");
    assert!(transaction.delete_table(indexes).unwrap());
    assert!(transaction.delete_table(entries).unwrap());
    transaction
        .open_table(meta)
        .unwrap()
        .insert("format", 1)
        .unwrap();
    transaction.commit().unwrap();
    drop(old);

    let mut database = Database::open(&path).unwrap();
    database.run("CREATE INDEX FOR (n:N) ON (n.i)").unwrap();
    assert_eq!(
        ask(&database, "MATCH (n:N {i: 1}) RETURN count(n)"),
        1.into()
    );
    assert_eq!(database.check().unwrap(), [""; 0]);
}

#[test]
fn indexes_are_created_shown_and_dropped() {
    let database = Database::in_memory().unwrap();
    let on = "FOR (n:N) ON (n.i)";
    let unique = "FOR (n:N) REQUIRE (n.i) IS UNIQUE";
    let run = |query: String| database.run(&query).unwrap();
    let refused = |query: String| refusal(&database, &query);
    let exists = (ErrorKind::Semantic, "IndexAlreadyExists");
    let missing = (ErrorKind::Semantic, "IndexNotFound");

    assert_eq!(refused(format!("DROP INDEX {on}")), missing);
    run(format!("DROP INDEX IF EXISTS {on}"));
    assert_eq!(run("SHOW INDEXES".into()).rows.len(), 0);
    run(format!("CREATE INDEX {on};"));
    run(format!("create index if not exists {on}"));
    assert_eq!(refused(format!("CREATE INDEX {on}")), exists);
    // It would be wrong to say nothing, as the values would not be unique.
    let create = format!("CREATE CONSTRAINT IF NOT EXISTS {unique}");
    assert_eq!(refused(create.clone()), exists);
    let drop = format!("DROP CONSTRAINT IF EXISTS {unique}");
    assert_eq!(refused(drop.clone()), missing);
    run(format!("DROP INDEX {on}"));
    run(create.clone());
    run(create);
    run(format!("CREATE INDEX IF NOT EXISTS {on}"));
    assert_eq!(refused(format!("DROP INDEX {on}")), missing);
    let shown = run("SHOW INDEXES".into());
    assert_eq!(shown.columns, ["label", "property", "unique"]);
    assert_eq!(shown.rows, [["N".into(), "i".into(), Value::from(true)]]);
    run(drop);
    assert_eq!(run("SHOW INDEXES".into()).rows.len(), 0);

    let syntax = (ErrorKind::Syntax, "UnexpectedSyntax");
    for query in [
        "CREATE INDEX name FOR (n:N) ON (n.i)",
        "CREATE INDEX FOR (n:N) ON (m.i)",
        "CREATE INDEX FOR (n) ON (n.i)",
        "CREATE INDEX FOR (n:N) ON (n.i) RETURN 1",
        "CREATE CONSTRAINT FOR (n:N) REQUIRE (n.i)",
        "DROP INDEX",
    ] {
        assert_eq!(refusal(&database, query), syntax, "{query}");
    }
    run("CREATE index = (:N {i: 1}) RETURN index".into());
}

#[test]
fn unique_values_stay_unique() {
    let mut database = Database::in_memory().unwrap();
    let broken = (
        ErrorKind::ConstraintVerificationFailed,
        "ConstraintValidationFailed",
    );
    let constraint = "CREATE CONSTRAINT FOR (n:N) REQUIRE (n.i) IS UNIQUE";
    database.run("CREATE (:N {i: 1}), (:N {i: 1.0})").unwrap();
    assert_eq!(refusal(&database, constraint), broken);
    assert_eq!(database.run("SHOW INDEXES").unwrap().rows.len(), 0);
    database.run("MATCH (n) DELETE n").unwrap();
    database.run(constraint).unwrap();
    database
        .run("UNWIND range(1, 5) AS i CREATE (:N {i: i}), (:M {i: 1})")
        .unwrap();

    for query in [
        "CREATE (:N {i: 3})",
        "CREATE (:N {i: 3.0})",
        "CREATE (:N {i: 9}), (:N {i: 9})",
        "MATCH (n:N {i: 1}) SET n.i = 2",
        "MATCH (n:N {i: 1}) SET n += {i: 2}",
        "MATCH (m:M) SET m:N",
    ] {
        assert_eq!(refusal(&database, query), broken, "{query}");
    }
    for query in [
        // Only the values at the end of the query count.
        "MATCH (n:N) SET n.i = n.i + 1",
        "MATCH (n:N {i: 2}) DELETE n CREATE (:N {i: 2})",
        // Nothing equals these, not even themselves.
        "CREATE (:N), (:N), (:N {i: 0.0 / 0.0}), (:N {i: 0.0 / 0.0})",
        "MATCH (n:N {i: 3}) REMOVE n:N CREATE (:N {i: 3})",
        "UNWIND [2, 2, 7, 7] AS i MERGE (n:N {i: i}) ON MATCH SET n.seen = true",
    ] {
        database
            .run(query)
            .unwrap_or_else(|error| panic!("{query}: {error}"));
    }
    let found = ask(
        &database,
        "MATCH (n:N) WHERE n.i > 0 WITH n.i AS i ORDER BY i RETURN collect(i)",
    );
    assert_eq!(found, Value::List((2..=7).map(Value::from).collect()));
    assert_eq!(database.check().unwrap(), [""; 0]);
}

/// One of each kind, and those that are easy to mix up.
const VALUES: [&str; 18] = [
    "1",
    "1.0",
    "2",
    "-0.0",
    "0",
    "9007199254740993",
    "9007199254740992.0",
    "'1'",
    "''",
    "true",
    "null",
    "0.0 / 0.0",
    "[1, 2]",
    "[1.0, 2]",
    "[]",
    "date('2020-01-01')",
    "datetime('2020-01-01T00:00Z')",
    "datetime('2020-01-01T01:00+01:00')",
];

#[test]
fn an_index_never_changes_an_answer() {
    let [plain, mut indexed] = [(); 2].map(|()| Database::in_memory().unwrap());
    for query in [
        "CREATE INDEX FOR (n:A) ON (n.x)",
        "CREATE INDEX FOR (n:B) ON (n.x)",
        "CREATE INDEX FOR (n:A) ON (n.y)",
    ] {
        indexed.run(query).unwrap();
    }
    let long = format!("'{}'", "long".repeat(40));
    let values: Vec<&str> = VALUES.into_iter().chain([&long[..]]).collect();
    let both = |query: &str| {
        let [a, b] = [&plain, &indexed].map(|database| match database.run(query) {
            Ok(answer) => {
                let mut rows: Vec<String> =
                    answer.rows.iter().map(|row| format!("{row:?}")).collect();
                rows.sort_unstable();
                Ok(rows)
            }
            Err(error) => Err(error.to_string()),
        });
        assert_eq!(a, b, "{query}");
    };
    // More nodes than a scan is worth.
    both("UNWIND range(1, 30) AS i CREATE (:A {x: -i, y: i})-[:R]->(:B {x: -i, a: i})");
    for (i, value) in values.iter().enumerate() {
        let other = values[(i * 7 + 3) % values.len()];
        for query in [
            format!("CREATE (:A {{x: {value}, y: {i}}})-[:R]->(:B {{x: {other}, a: {i}}})"),
            format!("CREATE (:A:B {{x: {other}, y: {i}}})"),
            format!("MERGE (n:A {{y: {i}}}) SET n.x = {value}, n.z = 1"),
            format!("MATCH (n:B {{a: {}}}) SET n:A REMOVE n:B", i / 2),
            format!("MATCH (n:A {{y: {}}}) DETACH DELETE n", i / 3),
        ] {
            both(&query);
        }
        for value in [value, other] {
            for query in [
                format!("MATCH (n:A {{x: {value}}}) RETURN n"),
                format!("MATCH (n) WHERE {value} = n.x AND n:B RETURN n"),
                format!("MATCH (n:A:B) WHERE n.x = {value} OR n.y = 3 RETURN n"),
                format!("MATCH (n:A) WHERE n.x = [{value}][0] AND n.y > 2 RETURN n"),
                format!("MATCH (a:A {{x: {value}}})-[r]->(b:B) RETURN a, r, b"),
                format!("MATCH (a:A)-[r]->(b:B {{x: {value}}}) RETURN a, r, b"),
                format!("UNWIND [{value}, {other}] AS v MATCH (n:A {{x: v}}) RETURN n, v"),
                format!("UNWIND [{value}, 1] AS v OPTIONAL MATCH (n:B {{x: v}}) RETURN n, v"),
                format!("MATCH (n:A) WHERE n.x < {value} RETURN n"),
                format!("MATCH (n:A) WHERE n.x > {value} RETURN count(n), sum(n.y)"),
                format!("MATCH (n:A) WHERE {value} < n.x < n.y RETURN count(n)"),
                format!("MATCH (n:A) WHERE n.x <= {value} RETURN n.z, count(*), min(n.y)"),
                format!("MATCH (n:A) WHERE n.x IN [{value}, null, 1] RETURN count(n.y)"),
                format!("MATCH (n:A) WHERE {other} < n.x < {value} AND n.y > 3 RETURN count(n)"),
                format!("MATCH (n:A) WHERE {value} <= n.x RETURN n"),
                format!("MATCH (n:A) WHERE n.x > {value} AND n.x <= {other} RETURN n"),
                format!("MATCH (n:A) WHERE {value} > n.x >= {other} RETURN n"),
                format!("MATCH (n:A) WHERE n.x IN [{value}, {other}, 1, 1.0] RETURN n"),
                format!("MATCH (a:A)-[r]->(b:B) WHERE b.x >= {value} RETURN a, r, b"),
                format!("MATCH (n:A) WHERE n.x STARTS WITH {value} RETURN n"),
                format!("MATCH (n:A) WHERE {value} STARTS WITH n.x RETURN n"),
                format!("UNWIND [{value}, {other}] AS v MATCH (n:A) WHERE n.x < v RETURN n, v"),
            ] {
                both(&query);
            }
        }
    }
    for query in [
        "MATCH (a:A), (b:B {a: a.y}) RETURN a, b",
        "MATCH (a:A), (b:B {x: a.x}) RETURN a, b",
        "MATCH (a:A {y: 5}), (b:A {y: a.y + 1}) RETURN a, b",
        "MATCH (n:A) WHERE n.x = n.y RETURN n",
        "MATCH (n:A) WHERE n.x = n.x RETURN n",
        "MATCH (a:A {y: 4})-[r:R]->(b) WHERE a.y = b.a RETURN a, b",
        "MATCH (a:A) WHERE EXISTS { MATCH (b:B {x: a.x}) } RETURN a",
        "MATCH (n:A) WHERE n.y = 1 / 0 RETURN n",
        "MATCH (n:A) WHERE n.y < 1 / 0 RETURN n",
        "MATCH (n:A) WHERE n.y > 3 AND n.y < 2 RETURN n",
        "MATCH (n:A) WHERE 2 < n.y < 9 AND n.y <> 4 RETURN n",
        "MATCH (n:A) WHERE n.y IN [] RETURN n",
        "MATCH (n:A) WHERE n.y IN null RETURN n",
        "MATCH (n:A) WHERE n.y IN [null, 3, 3] RETURN n",
        "MATCH (n:A) WHERE n.y IN range(2, 5) RETURN n",
        "MATCH (n:A) WHERE 1 IN n.x RETURN n",
        "MATCH (a:A), (b:B) WHERE a.y < b.a AND b.a IN [a.y + 1, a.y + 2] RETURN a, b",
        "MATCH (n:A) WHERE n.y IN [3, 4] SET n.y = n.y + 1 RETURN n",
        "MATCH (n:A) WHERE n.y = 1 + null RETURN n",
        "MATCH (n:A) WHERE n.x STARTS WITH 'longlong' RETURN count(n)",
        "MATCH (n:A) WHERE n.x STARTS WITH 'l' AND n.x > 'lonf' AND n.y > 3 RETURN n",
        "MATCH (a:A), (b:B) WHERE b.x STARTS WITH a.x RETURN a, b",
        "MATCH (n:A) WHERE n.x STARTS WITH $missing.x RETURN n",
        "MATCH (n:A {y: 7}) SET n.y = 1000 WITH n MATCH (m:A {y: 1000}) RETURN m",
        "MATCH (n:A {y: 8}) DETACH DELETE n WITH 1 AS one MATCH (m:A {y: 8}) RETURN m",
    ] {
        both(query);
    }
    assert_eq!(indexed.check().unwrap(), [""; 0]);
}

#[test]
fn an_index_does_not_fix_a_random_value() {
    let database = Database::in_memory().unwrap();
    database.run("CREATE INDEX FOR (n:N) ON (n.i)").unwrap();
    database
        .run("UNWIND range(1, 200) AS i CREATE (:N {i: i % 2})")
        .unwrap();
    // Each node gets its own number, so both values are found.
    let query = "MATCH (n:N) WHERE n.i = toInteger(rand() * 2) RETURN count(DISTINCT n.i)";
    assert_eq!(ask(&database, query), 2.into());
}

const TWO: &str = "MATCH (:N)-[:R]->(:N)-[:R]->(end:N)";

/// Each of these changes how often [`TWO`] fits [`small_graph`], which is 3 times.
const CHANGES: [&str; 7] = [
    "MATCH (n:N {i: 1}) REMOVE n:N",
    "MATCH (n:M) SET n:N",
    "MATCH (n:N {i: 1}) DETACH DELETE n",
    "MATCH (:N {i: 1})-[r:R]->(:N) DELETE r",
    "MATCH (a:N {i: 1}), (b:N {i: 3}) CREATE (a)-[:R]->(b)",
    "MATCH (a:N {i: 1}) CREATE (a)-[:R]->(:N)",
    "MATCH (a:N {i: 1}), (b:N {i: 3}) MERGE (a)-[:R]->(b)",
];

fn small_graph() -> Database {
    let database = Database::in_memory().unwrap();
    database
        .run(
            "CREATE (a:N {i: 1})-[:R]->(b:N {i: 2})-[:R]->(c:N {i: 3})-[:R]->(a), \
            (a)-[:R]->(:M)-[:R]->(b)",
        )
        .unwrap();
    database
}

#[test]
fn a_query_sees_its_own_changes_to_what_it_has_read() {
    for change in CHANGES {
        let database = small_graph();
        // The first parts read often enough to keep the labels and the relationships.
        let query = format!(
            "{TWO} WITH count(*) AS x {TWO} WITH x, count(*) AS y {change} \
            WITH DISTINCT y OPTIONAL {TWO} RETURN y, count(end)"
        );
        let answer = database.run(&query).unwrap();
        let after = ask(&database, &format!("{TWO} RETURN count(*)"));
        assert_ne!(after, 3.into(), "{change} changes nothing");
        assert_eq!(answer.rows, [[3.into(), after]], "{change}");
    }
}

#[test]
fn a_query_sees_the_changes_of_the_queries_before_it() {
    let count = format!("{TWO} RETURN count(*)");
    for change in CHANGES {
        let (warm, cold) = (small_graph(), small_graph());
        for _ in 0..3 {
            assert_eq!(ask(&warm, &count), 3.into());
        }
        // A change that fails changes nothing.
        refusal(
            &warm,
            &format!("{change} WITH 1 AS one RETURN toInteger([one])"),
        );
        assert_eq!(ask(&warm, &count), 3.into(), "{change}");
        for database in [&warm, &cold] {
            database.run(change).unwrap();
        }
        assert_ne!(ask(&cold, &count), 3.into(), "{change}");
        assert_eq!(ask(&warm, &count), ask(&cold, &count), "{change}");
    }
}

#[test]
fn a_query_never_reads_an_old_property() {
    let sum = "MATCH (n:N) RETURN sum(n.i)";
    for (change, after) in [
        ("MATCH (n:N {i: 1}) SET n.i = 10", 15),
        ("MATCH (n:N {i: 1}) SET n += {i: 20}", 25),
        ("MATCH (n:N {i: 2}) SET n = {}", 4),
        ("MATCH (n:N {i: 2}) REMOVE n.i", 4),
        ("MATCH (n:N {i: 3}) DETACH DELETE n", 3),
        ("CREATE (:N {i: 4})", 10),
    ] {
        let database = small_graph();
        for _ in 0..2 {
            assert_eq!(ask(&database, sum), 6.into());
        }
        refusal(
            &database,
            &format!("{change} WITH 1 AS one RETURN toInteger([one])"),
        );
        assert_eq!(ask(&database, sum), 6.into(), "{change}");
        // In the query that changes it, and in the next one.
        let query = format!(
            "MATCH (n:N) WITH sum(n.i) AS before {change} \
            WITH DISTINCT before MATCH (n:N) RETURN before, sum(n.i)"
        );
        let answer = database.run(&query).unwrap();
        assert_eq!(answer.rows, [[6.into(), after.into()]], "{change}");
        assert_eq!(ask(&database, sum), after.into(), "{change}");
    }
}

#[test]
fn a_query_that_ran_before_follows_what_changed_since() {
    let mut database = small_graph();
    // With fewer nodes, no index would be used.
    database
        .run("UNWIND range(100, 130) AS i CREATE (:N {i: i})")
        .unwrap();
    let find = "MATCH (n:N {i: $i}) RETURN count(n)";
    let count = |database: &Database, i: i64| {
        let parameters = Parameters::from([("i".to_owned(), Value::from(i))]);
        database.run_with(find, &parameters).unwrap().rows[0][0].clone()
    };
    assert_eq!(
        (count(&database, 1), count(&database, 4)),
        (1.into(), 0.into())
    );
    for change in [
        "CREATE (:N {i: 4})",
        "CREATE INDEX FOR (n:N) ON (n.i)",
        "DROP INDEX FOR (n:N) ON (n.i)",
        "CREATE CONSTRAINT FOR (n:N) REQUIRE (n.i) IS UNIQUE",
    ] {
        database.run(change).unwrap();
        assert_eq!(
            (count(&database, 1), count(&database, 4)),
            (1.into(), 1.into()),
            "{change}"
        );
    }
    assert_eq!(database.check().unwrap(), [""; 0]);
    assert_eq!(count(&database, 4), 1.into());
    // The parameters are checked each time.
    assert_eq!(
        refusal(&database, find),
        (ErrorKind::ParameterMissing, "MissingParameter")
    );

    for answer in [1, 2] {
        database
            .add_procedure("t.f() :: (x :: INTEGER?)", move |_| {
                Ok(vec![vec![Value::from(answer)]])
            })
            .unwrap();
        assert_eq!(ask(&database, "CALL t.f() YIELD x RETURN x"), answer.into());
    }
}

#[test]
fn an_index_that_was_read_before_follows_what_changed_since() {
    let database = Database::in_memory().unwrap();
    database.run("CREATE INDEX FOR (n:N) ON (n.i)").unwrap();
    // One value has more nodes than are kept for a key.
    database
        .run("UNWIND range(1, 200) AS i CREATE (:N {i: CASE WHEN i <= 40 THEN 0 ELSE i END})")
        .unwrap();
    let count = |i: i64| {
        let query = format!("MATCH (n:N {{i: {i}}}) RETURN count(n)");
        ask(&database, &query)
    };
    for _ in 0..2 {
        assert_eq!([0, 50, 60, 500].map(count), [40, 1, 1, 0].map(Value::from));
    }
    let change = "MATCH (n:N {i: 50}) SET n.i = 500 WITH n \
        MATCH (old:N) WHERE old.i IN [50, 500] RETURN count(old)";
    refusal(&database, &format!("{change} / 0"));
    assert_eq!([50, 500].map(count), [1, 0].map(Value::from));
    let query = "MATCH (n:N {i: 50}) SET n.i = 500 WITH n \
        OPTIONAL MATCH (old:N {i: 50}) WITH n, count(old) AS before \
        MATCH (new:N {i: 500}) RETURN before, count(new)";
    let answer = database.run(query).unwrap();
    assert_eq!(answer.rows, [[Value::from(0), 1.into()]]);
    for _ in 0..2 {
        assert_eq!([0, 50, 60, 500].map(count), [40, 0, 1, 1].map(Value::from));
    }
}

#[test]
fn what_a_query_that_adds_relationships_looked_up_follows_later_changes() {
    let mut database = Database::in_memory().unwrap();
    database.run("CREATE INDEX FOR (n:N) ON (n.i)").unwrap();
    // With only a few nodes, a scan is cheaper than the index.
    database
        .run("UNWIND [1] + range(10, 200) AS i CREATE (:N {i: i})")
        .unwrap();
    let link = "MATCH (a:N {i: 1}) OPTIONAL MATCH (b:N {i: 2}) CREATE (a)-[:R]->(a) \
        RETURN count(b)";
    let count = |i: i64| {
        let query = format!("MATCH (n:N {{i: {i}}}) RETURN count(n)");
        ask(&database, &query)
    };
    for (change, counts) in [
        ("CREATE (:N {i: 2})", [1, 1]),
        ("MATCH (n:N {i: 2}) SET n.i = 3", [1, 0]),
        ("MATCH (n:N {i: 3}) SET n.i = 2", [1, 1]),
        ("MATCH (n:N {i: 2}) REMOVE n:N", [1, 0]),
        ("MATCH (n {i: 2}) SET n:N", [1, 1]),
        ("MATCH (n:N {i: 2}) DELETE n", [1, 0]),
    ] {
        let before = count(2);
        assert_eq!(ask(&database, link), before);
        database.run(change).unwrap();
        assert_eq!([1, 2].map(count), counts.map(Value::from), "{change}");
    }
    assert_eq!(database.check().unwrap(), Vec::<String>::new());
}

#[test]
fn a_query_sees_the_relationships_that_it_adds_and_deletes() {
    let mut database = Database::in_memory().unwrap();
    // More than wait in memory at once.
    let query = "CREATE (a:A)-[:R]->(b:B) WITH a, b \
        UNWIND range(1, 70000) AS i CREATE (b)-[r:S {i: i}]->(a) \
        WITH a, b, collect(r) AS all UNWIND all[-10..] AS r DELETE r \
        WITH DISTINCT a, b MATCH (a)<-[s:S]-(b) RETURN count(s)";
    assert_eq!(ask(&database, query), 69_990.into());
    assert_eq!(database.check().unwrap(), Vec::<String>::new());
    // The value of a new property reads what the row before added.
    let query = "MATCH (a:A) UNWIND [1, 2, 3] AS i \
        CREATE (a)-[:T {n: size([(a)-[:T]->() | 1])}]->(:C)";
    database.run(query).unwrap();
    let query = "MATCH (:A)-[t:T]->(:C) WITH t.n AS n ORDER BY n RETURN collect(n)";
    assert_eq!(ask(&database, query).to_string(), "[0, 1, 2]");
}

#[test]
fn a_file_can_be_opened_again_after_a_query_that_reads() {
    let folder = Folder::new();
    let path = folder.0.join("graph");
    for count in 0..3 {
        let database = Database::open(&path).unwrap();
        assert_eq!(ask(&database, "MATCH (n) RETURN count(n)"), count.into());
        database.run("CREATE ()").unwrap();
        assert_eq!(
            ask(&database, "MATCH (n) RETURN count(n)"),
            (count + 1).into()
        );
    }
}

#[test]
fn a_file_gets_smaller_and_keeps_what_is_in_it() {
    let folder = Folder::new();
    let path = folder.0.join("graph");
    let mut database = Database::open(&path).unwrap();
    database.run("CREATE INDEX FOR (n:N) ON (n.i)").unwrap();
    let create = "UNWIND range(1, 5000) AS i CREATE (:N {i: i})-[:R {i: i}]->(:N {i: -i})";
    database.run(create).unwrap();
    let delete = "MATCH (n:N) WHERE n.i > 1000 OR n.i < -1000 DETACH DELETE n";
    database.run(delete).unwrap();
    let query = "MATCH (a:N)-[r:R]->(b:N) RETURN a.i, r.i, b.i ORDER BY r.i";
    let rows = database.run(query).unwrap().rows;
    assert_eq!(rows.len(), 1000);
    let size = fs::metadata(&path).unwrap().len();
    database.compact().unwrap();
    assert!(fs::metadata(&path).unwrap().len() * 3 < size);
    // Before and after it is opened again, and it still takes new data.
    for _ in 0..2 {
        assert_eq!(database.run(query).unwrap().rows, rows);
        database.run("CREATE (:N {i: 7})").unwrap();
        assert_eq!(database.check().unwrap(), Vec::<String>::new());
        drop(database);
        database = Database::open(&path).unwrap();
    }
    let query = "MATCH (n:N {i: 7}) RETURN count(n)";
    assert_eq!(ask(&database, query), 3.into());
}

#[test]
fn a_backup_has_the_graph_of_one_moment_while_others_write() {
    let folder = Folder::new();
    let database = Database::open(folder.0.join("graph.db")).unwrap();
    let index = "CREATE CONSTRAINT FOR (n:N) REQUIRE (n.i) IS UNIQUE";
    database.run(index).unwrap();
    let create = "UNWIND range(1, 5000) AS i CREATE (:N {i: i})-[:R {i: i}]->(:M {i: -i})";
    database.run(create).unwrap();
    // This one never ends before the backup does.
    let mut open = database.begin().unwrap();
    open.run("CREATE (:N {i: 0})").unwrap();
    let to = folder.0.join("backup.db");
    database.back_up(&to).unwrap();
    open.commit().unwrap();
    thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for _ in 0..20 {
                database.run("CREATE (:Pair)-[:R]->(:Pair)").unwrap();
            }
        });
        for i in 0..3 {
            let path = folder.0.join(format!("{i}.db"));
            database.back_up(&path).unwrap();
            let mut copy = Database::open(&path).unwrap();
            assert_eq!(copy.check().unwrap(), Vec::<String>::new());
            let pairs = ask(&copy, "MATCH (p:Pair) RETURN count(p) % 2");
            assert_eq!(pairs, 0.into());
        }
        writer.join().unwrap();
    });

    let mut copy = Database::open(&to).unwrap();
    assert_eq!(copy.check().unwrap(), Vec::<String>::new());
    let query = "MATCH (a:N)-[r:R]->(b) RETURN a.i, r.i, b.i ORDER BY r.i";
    assert_eq!(copy.run(query).unwrap(), database.run(query).unwrap());
    assert_eq!(ask(&copy, "MATCH (n:N) RETURN count(n)"), 5000.into());
    let (kind, _) = refusal(&copy, "CREATE (:N {i: 7})");
    assert_eq!(kind, ErrorKind::ConstraintVerificationFailed);

    // Windows does not let others read the file while it is open.
    drop(copy);
    // It replaces nothing and leaves nothing behind.
    let before = fs::read(&to).unwrap();
    let error = database.back_up(&to).unwrap_err().to_string();
    assert!(error.contains("there is already a file"), "{error}");
    assert_eq!(fs::read(&to).unwrap(), before);
    assert!(database.back_up(folder.0.join("no/backup.db")).is_err());
    assert_eq!(folder.files().len(), 5);
}

/// A graph with loops, with several relationships between the same nodes, and with nodes
/// that have different labels, no label or no property.
fn tangled_graph(seed: u64) -> Database {
    let database = Database::in_memory().unwrap();
    let mut random = seed;
    let mut next = |limit: u64| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random % limit
    };
    for i in 0..14 {
        let labels = ["", ":A", ":B", ":A:B"][usize::try_from(next(4)).unwrap()];
        let k =
            ["", "k: 1", "k: 1.0", "k: 2", "k: 'x'", "k: 258"][usize::try_from(next(6)).unwrap()];
        let comma = if k.is_empty() { "" } else { ", " };
        database
            .run(&format!("CREATE ({labels} {{i: {i}{comma}{k}}})"))
            .unwrap();
    }
    for _ in 0..90 {
        let (a, b, kind) = (
            next(14),
            next(14),
            ["R", "S"][usize::try_from(next(2)).unwrap()],
        );
        let query = format!("MATCH (a {{i: {a}}}), (b {{i: {b}}}) CREATE (a)-[:{kind}]->(b)");
        database.run(&query).unwrap();
    }
    database
}

#[test]
fn stored_counts_are_the_number_of_rows() {
    let database = tangled_graph(1);
    let changes = [
        "MATCH (a:A)-[r:R]->() WITH a, r LIMIT 5 DELETE r REMOVE a:A",
        "CREATE (:A)-[:NEW]->(:C)",
        "MATCH (n:C) DETACH DELETE n",
    ];
    for change in ["RETURN 1"].iter().chain(&changes) {
        database.run(change).unwrap();
        for pattern in [
            "(n)",
            "(n:A)",
            "(n:NONE)",
            "()-[n]->()",
            "()<-[n:R]-()",
            "()-[n:S|R|S]->()",
            "()-[n:NONE]->()",
        ] {
            let count = |test: &str| {
                let query = format!("MATCH {pattern} {test} RETURN count(n), count(*)");
                database.run(&query).unwrap().rows
            };
            // The test makes it look at each of them.
            assert_eq!(
                count(""),
                count("WHERE id(n) >= 0"),
                "{pattern} after {change}"
            );
        }
        let types = |test: &str| {
            let query = format!("MATCH ()-[r]->() {test} RETURN type(r) AS t, count(*) ORDER BY t");
            database.run(&query).unwrap().rows
        };
        assert_eq!(types(""), types("WHERE id(r) >= 0"), "after {change}");
    }
    // A transaction sees its own changes.
    let database = Database::in_memory().unwrap();
    let mut transaction = database.begin().unwrap();
    transaction.run("CREATE ()-[:R]->()").unwrap();
    let count = "MATCH ()-[r]->() RETURN count(r)";
    assert_eq!(transaction.run(count).unwrap().rows, [[1.into()]]);
}

#[test]
fn counts_are_the_number_of_rows() {
    let patterns = [
        "(a)-->(b)",
        "(a:A)-->(b:B)",
        "(a)--(b:A:B)",
        "(a)-[:R]->(b)<-[:R]-(c)",
        "(a:A)-[:R]->(b)-[:S]-(c:B)",
        "(a)-->(b)-->(a)",
        "(a)--(b)--(a)",
        "(a)-->(b)-->(c)-->(a)",
        "(a:A)-[:R]->(b)-->(c:B)-[:R]->(a)",
        "(a)<--(b)-->(c)<--(a)",
        "(a)--(b)--(c)--(a)",
        "(a)-->(b)-->(c), (a)-->(c)",
        "(a)-->(b), (a)-->(b)-->(b)",
        "(a)-->(a)-->(b)",
        "(a {i: 3})-->(b)-->(c)-->(d)",
        "(a)-->(b {k: 1})-->(c)-->(a)",
        "(a)-[:R*1..2]->(b)-->(c)",
        "(a)-[:R|S]->(b)-->(c)",
        "(a)-[:NONE]->(b)",
        "(a), (b)-->(c:A)",
    ];
    for seed in [1, 2, 3] {
        let database = tangled_graph(seed);
        // The second time, more is kept in memory.
        for pattern in patterns.iter().chain(&patterns) {
            let rows = ask(
                &database,
                &format!("MATCH {pattern} WITH a, b RETURN count(*)"),
            );
            for counted in ["*", "b", "a.i", "a"] {
                let query = format!("MATCH {pattern} RETURN count({counted})");
                assert_eq!(ask(&database, &query), rows, "{query}");
            }
            let grouped = |query: &str| {
                database
                    .run(&format!("MATCH {pattern} {query}"))
                    .unwrap()
                    .rows
            };
            assert_eq!(
                grouped("RETURN a.k AS k, count(b) AS n, count(a.k) AS m ORDER BY k, n"),
                grouped("WITH a.k AS k, b RETURN k, count(b) AS n, count(k) AS m ORDER BY k, n"),
                "{pattern}"
            );
            for (key, results) in [
                ("b.k", "count(*)"),
                (
                    "0",
                    "count(DISTINCT b.k), count(DISTINCT b.i), count(DISTINCT b)",
                ),
                (
                    "a.k",
                    "sum(b.i), avg(b.i), min(b.k), max(b.i), count(b.k), count(*)",
                ),
                ("a.i", "collect(b.i), collect(DISTINCT b.k), sum(a.i)"),
                ("b.i", "count(a.k), sum(b.i), collect(a.i)"),
                ("a.i + b.i", "count(*), percentileDisc(b.i, 0.5)"),
            ] {
                assert_eq!(
                    grouped(&format!("RETURN {key} AS k, {results} ORDER BY k")),
                    grouped(&format!(
                        "WITH a, b RETURN {key} AS k, {results} ORDER BY k"
                    )),
                    "{pattern} {key} {results}"
                );
            }
        }
    }
}

#[test]
fn nodes_are_grouped_like_rows() {
    let database = tangled_graph(5);
    for pattern in [
        "(n)",
        "(n:A)",
        "(n:A:B)",
        "(n:NONE)",
        "(n) WHERE n.i > 4",
        "(n) WHERE false",
    ] {
        for results in [
            "count(*)",
            "count(n)",
            "count(n.k)",
            "sum(n.i)",
            "count(DISTINCT n.k)",
        ] {
            for _ in 0..2 {
                let grouped = |query: String| database.run(&query).unwrap().rows;
                assert_eq!(
                    grouped(format!(
                        "MATCH {pattern} RETURN n.k AS k, {results} AS x ORDER BY k"
                    )),
                    grouped(format!(
                        "MATCH {pattern} WITH n, 0 AS o RETURN n.k AS k, {results} AS x ORDER BY k"
                    )),
                    "{pattern} {results}"
                );
            }
        }
    }
    // Numbers that are far apart are different groups, below zero as well.
    let numbers = "UNWIND [2, 258, -254, 2, 9223372036854775807, -1, 255] AS x CREATE (:X {x: x})";
    database.run(numbers).unwrap();
    let groups = database.run("MATCH (n:X) RETURN n.x AS x, count(*) AS c ORDER BY x");
    let groups: Vec<_> = groups
        .unwrap()
        .rows
        .into_iter()
        .map(|row| (row[0].clone(), row[1].clone()))
        .collect();
    let expected = [
        (-254, 1),
        (-1, 1),
        (2, 2),
        (255, 1),
        (258, 1),
        (i64::MAX, 1),
    ];
    assert_eq!(
        groups,
        expected.map(|(x, c): (i64, i64)| (x.into(), c.into()))
    );
    // A chance is taken once for each row, not once for all rows of a node.
    let random = "MATCH (a)--(b)--(c) WHERE a.i = 0 RETURN rand() < 0.5 AS k, count(c) AS n";
    assert_eq!(database.run(random).unwrap().rows.len(), 2);
}

#[test]
fn equal_numbers_are_one_group() {
    let database = Database::in_memory().unwrap();
    for list in ["[1, 1.0, 2, 1]", "[1.0, 1, 1, 2]"] {
        let query = format!("UNWIND {list} AS x WITH x, count(x) AS c RETURN collect(c)");
        assert_eq!(
            ask(&database, &query),
            Value::List(vec![3.into(), 1.into()]),
            "{list}"
        );
    }
    let distinct = "UNWIND [1, 2, 1.0, 1, 'x', 2, null, 3.5] AS x RETURN count(DISTINCT x)";
    assert_eq!(ask(&database, distinct), 4.into());
}

#[test]
fn threads_see_their_own_changes_at_once() {
    // In a file, a commit takes long enough for others to start while it runs.
    let folder = Folder::new();
    let database = Database::open(folder.0.join("graph")).unwrap();
    database
        .run("UNWIND range(0, 2) AS i CREATE (:Hub {i: i})")
        .unwrap();
    let running = AtomicUsize::new(3);
    thread::scope(|scope| {
        for hub in 0..3 {
            let (database, running) = (&database, &running);
            scope.spawn(move || {
                let find = format!("MATCH (h:Hub {{i: {hub}}})");
                let change = format!("{find} CREATE (h)-[:R]->(:N)-[:R]->(:N)");
                let count = format!("{find}-[:R]->(:N)-[:R]->(:N) RETURN count(*)");
                let wrong = (1..=30).find(|steps| {
                    database.run(&change).unwrap();
                    let right = ask(database, &count) == Value::from(*steps);
                    database.run(&format!("{find} SET h.n = {steps}")).unwrap();
                    !right || ask(database, &format!("{find} RETURN h.n")) != Value::from(*steps)
                });
                running.fetch_sub(1, Ordering::Relaxed);
                assert_eq!(wrong, None);
            });
        }
        scope.spawn(|| {
            while running.load(Ordering::Relaxed) > 0 {
                ask(
                    &database,
                    "MATCH (:Hub)-[:R]->(:N)-[:R]->(:N) RETURN count(*)",
                );
                ask(&database, "MATCH (h:Hub) RETURN sum(h.n)");
            }
        });
    });
}

#[test]
fn threads_can_share_a_database() {
    let database = Database::in_memory().unwrap();
    database.run("CREATE (:Counter {n: 0})").unwrap();
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..25 {
                    // Both numbers change together, so no reader may see only one.
                    database
                        .run("MATCH (c:Counter) SET c.n = c.n + 1 CREATE (:Step)")
                        .unwrap();
                    let query = "MATCH (s:Step) WITH count(s) AS steps \
                        MATCH (c:Counter) RETURN c.n = steps";
                    assert_eq!(ask(&database, query), true.into());
                }
            });
        }
    });
    assert_eq!(ask(&database, "MATCH (c:Counter) RETURN c.n"), 100.into());
}

#[test]
fn parameters_are_values_and_never_part_of_the_query() {
    let database = Database::in_memory().unwrap();
    let text = "'}) DETACH DELETE n //";
    let parameters = Parameters::from([("text".to_owned(), Value::from(text))]);
    database
        .run_with("CREATE (:N {text: $text})", &parameters)
        .unwrap();
    assert_eq!(ask(&database, "MATCH (n:N) RETURN n.text"), text.into());
    assert_eq!(
        refusal(&database, "RETURN $text"),
        (ErrorKind::ParameterMissing, "MissingParameter"),
    );
}

#[test]
fn procedures_get_checked_arguments_and_their_errors_end_the_query() {
    let mut database = Database::in_memory().unwrap();
    for signature in [
        "",
        "a",
        "a()",
        "a() :: ()b",
        "a(x) :: ()",
        "a(x :: WHAT) :: ()",
        "() :: ()",
    ] {
        assert!(
            database
                .add_procedure(signature, |_| Ok(Vec::new()))
                .is_err(),
            "{signature}"
        );
    }
    let half = |arguments: &[Value]| match arguments {
        [Value::Float(number)] if *number < 0.0 => Err("negative".into()),
        [Value::Float(number)] if *number > 100.0 => Ok(vec![vec![]]),
        [Value::Float(number)] => Ok(vec![vec![Value::Float(number / 2.0)]]),
        other => panic!("{other:?}"),
    };
    database
        .add_procedure("bug() :: ()", |_| panic!("a mistake in the program"))
        .unwrap();
    let failed = (ErrorKind::Procedure, "ProcedureFailed");
    assert_eq!(refusal(&database, "CALL bug()"), failed);
    database
        .add_procedure("half(of :: FLOAT) :: (half :: FLOAT)", half)
        .unwrap();
    assert_eq!(ask(&database, "CALL half(3)"), 1.5.into());
    assert_eq!(
        ask(
            &database,
            "WITH 5 AS x CALL half(x) YIELD half AS h RETURN h"
        ),
        2.5.into()
    );
    let wrong = (ErrorKind::Type, "InvalidArgumentType");
    assert_eq!(refusal(&database, "CALL half(-1)"), failed);
    assert_eq!(
        refusal(&database, "CALL half(101)"),
        failed,
        "a row without its value"
    );
    assert_eq!(
        refusal(
            &database,
            "WITH ['x'] AS l CALL half(l[0]) YIELD half RETURN half"
        ),
        wrong
    );
    assert_eq!(
        refusal(
            &database,
            "WITH [null] AS l CALL half(l[0]) YIELD half RETURN half"
        ),
        wrong
    );
    // What a query creates is not kept if a procedure fails later.
    assert!(
        database
            .run("CREATE (:N) WITH 1 AS x CALL half(-x) YIELD half RETURN half")
            .is_err()
    );
    assert_eq!(ask(&database, "MATCH (n) RETURN count(n)"), 0.into());
}

#[test]
fn functions_that_the_tck_never_calls() {
    let database = Database::in_memory().unwrap();
    for (expression, expected) in [
        ("toUpper('aşk') + toLower('ABC')", "'AŞKabc'"),
        (
            "trim('  a b ') + '|' + lTrim('  a ') + '|' + rTrim(' a  ')",
            "'a b|a | a'",
        ),
        ("replace('banana', 'an', 'x')", "'bxxa'"),
        (
            "[left('şiir', 2), right('şiir', 2), left('a', 9), right('a', 9)]",
            "['şi', 'ir', 'a', 'a']",
        ),
        ("substring('şiir', 1, 2)", "'ii'"),
        ("[floor(-1.5), ceil(-1.5), floor(2)]", "[-2.0, -1.0, 2.0]"),
        (
            "[round(0.5), round(1.4), round(-1.5), round(-1.6)]",
            "[1.0, 1.0, -1.0, -2.0]",
        ),
        ("round(0.49999999999999994)", "0.0"),
        (
            "[exp(0), log(1), log10(1000), sqrt(16)]",
            "[1.0, 0.0, 3.0, 4.0]",
        ),
        (
            "[sin(0), cos(0), tan(0), asin(0), acos(1), atan(0)]",
            "[0.0, 1.0, 0.0, 0.0, 0.0, 0.0]",
        ),
        ("round(cot(1) * 1000)", "642.0"),
        (
            "[round(degrees(pi())), round(radians(180) * 100)]",
            "[180.0, 314.0]",
        ),
        ("round(e() * 1000)", "2718.0"),
        (
            "toUpper(null) IS NULL AND round(null) IS NULL AND left(null, 1) IS NULL",
            "true",
        ),
        ("timestamp() > 1700000000000", "true"),
        ("date.truncate('century', date('1984-10-11'))", "1900-01-01"),
        (
            "date.truncate('decade', date('-0005-10-11'))",
            "-0010-01-01",
        ),
    ] {
        assert_eq!(
            ask(&database, &format!("RETURN {expression}")).to_string(),
            expected,
            "{expression}"
        );
    }
    let same = "CREATE (a)-[r:R]->(b) RETURN id(a) <> id(b) AND id(r) >= 0";
    assert_eq!(ask(&database, same), true.into());
    for query in [
        "RETURN left('a', -1)",
        "RETURN abs(-9223372036854775808)",
        "RETURN range(1, 9e9)",
    ] {
        assert!(database.run(query).is_err(), "{query}");
    }
}

#[test]
fn dates_and_durations_are_read_and_written() {
    for text in [
        "0000-02-29",
        "9999-12-31",
        "-0001-01-01",
        "+999999999-12-31",
        "-999999999-01-01",
    ] {
        assert_eq!(text.parse::<Date>().unwrap().to_string(), text);
    }
    for text in [
        "2019-02-29",
        "1900-02-29",
        "2020-13-01",
        "2020-00-01",
        "+1000000000-01-01",
        "",
        "é",
    ] {
        assert!(text.parse::<Date>().is_err(), "{text}");
    }
    // Every day of 800 years, by the length of its month.
    let mut day = "1600-01-01".parse::<Date>().unwrap().days_since_epoch();
    for year in 1600..2400 {
        let february = if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
            29
        } else {
            28
        };
        for (month, days) in (1..).zip([31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]) {
            for of_month in [1, days] {
                let date: Date = format!("{year}-{month:02}-{of_month:02}").parse().unwrap();
                assert_eq!(
                    (date.year(), date.month(), date.day()),
                    (year, month, of_month)
                );
                assert_eq!(date.days_since_epoch(), day + of_month - 1);
            }
            day += days;
        }
    }
    for (text, expected) in [
        ("P1Y14M", "P2Y2M"),
        ("PT90M", "PT1H30M"),
        ("PT-0.5S", "PT-0.5S"),
        ("P1W", "P7D"),
        ("PT0S", "PT0S"),
        ("P0.5M", "P15DT5H14M33S"),
    ] {
        assert_eq!(
            text.parse::<Duration>().unwrap().to_string(),
            expected,
            "{text}"
        );
    }
    for text in [
        "",
        "P",
        "PT",
        "P1",
        "1Y",
        "P1H",
        "PT1D",
        "P1DT",
        "P1M1Y",
        "PT1.S.S",
        "P99999999999Y1Y",
    ] {
        assert!(text.parse::<Duration>().is_err(), "{text}");
    }
    // A clock shows this time twice; the offset says which one it is.
    let twice = |offset| format!("2017-10-29T02:30{offset}[Europe/Stockholm]");
    let [first, second] = ["+02:00", "+01:00"].map(|o| twice(o).parse::<DateTime>().unwrap());
    assert!(first < second && first.local() == second.local());
    assert!(twice("+03:00").parse::<DateTime>().is_err());
}

/// Runs each query, which has to end with an error that has this code and these words.
fn refuse_all(database: &Database, queries: &[(&str, &str, &str)]) {
    for (query, code, words) in queries {
        match database.run(query) {
            Err(Error::Query(error)) => {
                assert_eq!(error.code, *code, "{query}");
                let text = error.to_string();
                assert!(text.contains(words), "{query}: {text}");
            }
            other => panic!("{query}: {other:?}"),
        }
    }
}

#[test]
fn a_query_that_cannot_be_read_says_where() {
    let database = Database::in_memory().unwrap();
    let unexpected = "UnexpectedSyntax";
    refuse_all(
        &database,
        &[
            (
                "RETURN 1 /* a",
                unexpected,
                "comment does not end, at line 1, column 10",
            ),
            (
                "RETURN 1 AS `a",
                unexpected,
                "this name has no closing `, at line 1, column 13",
            ),
            (
                "RETURN\n 'a",
                unexpected,
                "this string does not end, at line 2, column 2",
            ),
            ("RETURN $", unexpected, "a parameter needs a name after `$`"),
            ("RETURN '\\q'", unexpected, "unknown escape in a string"),
            (
                "RETURN '\\uD800'",
                "InvalidUnicodeLiteral",
                "invalid unicode escape",
            ),
            (
                "RETURN 99999999999999999999",
                "IntegerOverflow",
                "too large for an integer",
            ),
            (
                "RETURN 1e999",
                "FloatingPointOverflow",
                "too large for a float",
            ),
            ("RETURN #", unexpected, "unexpected character '#'"),
            (
                "FOO",
                unexpected,
                "expected a clause such as MATCH, CREATE or RETURN, found `FOO`",
            ),
            (
                "OPTIONAL RETURN 1",
                unexpected,
                "expected MATCH, found `RETURN`",
            ),
            (
                "MATCH (n) SET 1 = 2",
                unexpected,
                "a variable or a property before `=`",
            ),
            (
                "MATCH (n) REMOVE n",
                unexpected,
                "expected a property or a label",
            ),
            (
                "RETURN [1][]",
                unexpected,
                "expected an expression, found `]`",
            ),
            (
                "RETURN CASE 1 END",
                unexpected,
                "expected WHEN, found `END`",
            ),
            (
                "RETURN CASE WHEN true THEN 1",
                unexpected,
                "expected END, found the end of the query",
            ),
            (
                "RETURN 1 2",
                unexpected,
                "expected the end of the query, found `2`",
            ),
            ("RETURN (n)-->()", unexpected, "a pattern is a condition"),
            ("RETURN abs(DISTINCT 1)", unexpected, "`abs` is not one"),
        ],
    );
}

#[test]
#[allow(clippy::too_many_lines, reason = "most of it is a table of queries")]
fn a_query_without_a_meaning_is_refused_before_it_runs() {
    let database = Database::in_memory().unwrap();
    let composition = "InvalidClauseComposition";
    let arguments = "InvalidNumberOfArguments";
    let conflict = "VariableTypeConflict";
    refuse_all(
        &database,
        &[
            (
                "RETURN 1 RETURN 2",
                composition,
                "RETURN has to be the last clause",
            ),
            (
                "MATCH (n)",
                composition,
                "has to end with RETURN or with a change",
            ),
            (
                "RETURN 1 AS a UNION RETURN 1 AS a UNION ALL RETURN 1 AS a",
                composition,
                "cannot be mixed",
            ),
            (
                "RETURN 1 AS a UNION RETURN 1 AS b",
                "DifferentColumnsInUnion",
                "same column names",
            ),
            (
                "RETURN 1 AS a, 2 AS a",
                "ColumnNameConflict",
                "two columns have the name `a`",
            ),
            ("RETURN *", "NoVariablesInScope", "`*`"),
            ("WITH 1 RETURN 1", "NoExpressionAlias", "`1` needs a name"),
            ("RETURN abs()", arguments, "`abs`"),
            ("RETURN count(1, 2)", arguments, "`count`"),
            (
                "RETURN foo(1)",
                "UnknownFunction",
                "there is no function `foo`",
            ),
            (
                "RETURN count(count(*))",
                "NestedAggregation",
                "cannot contain another",
            ),
            (
                "MATCH (n) WHERE count(*) > 1 RETURN n",
                "InvalidAggregation",
                "only be used in WITH and RETURN",
            ),
            (
                "WITH 1 AS x SET x.a = 1",
                "InvalidArgumentType",
                "only nodes and relationships",
            ),
            (
                "WITH 1 AS x SET x:A",
                "InvalidArgumentType",
                "only nodes and relationships",
            ),
            (
                "MATCH (n) DELETE 1",
                "InvalidArgumentType",
                "can be deleted",
            ),
            (
                "WITH 1 AS x MATCH (x) RETURN x",
                conflict,
                "`x` is already something else",
            ),
            ("WITH [1] AS x MATCH (x) RETURN x", conflict, "`x`"),
            ("WITH {} AS x MATCH (x) RETURN x", conflict, "`x`"),
            ("MATCH p = () MATCH (p) RETURN p", conflict, "`p`"),
            ("MATCH ()-[n]->() MATCH (n) RETURN n", conflict, "`n`"),
            (
                "MATCH (n) CREATE (n)",
                "VariableAlreadyBound",
                "`n` already has a value",
            ),
            (
                "CREATE ()-[]->()",
                "NoSingleRelationshipType",
                "exactly one type",
            ),
            (
                "CREATE ()-[:R]-()",
                "RequiresDirectedRelationship",
                "needs a direction",
            ),
            (
                "CREATE ()-[:R*2]->()",
                "CreatingVarLength",
                "cannot be created",
            ),
            (
                "RETURN 1 LIMIT -1",
                "NegativeIntegerArgument",
                "cannot be negative",
            ),
            (
                "RETURN 1 LIMIT 1.5",
                "InvalidArgumentType",
                "need an integer",
            ),
            (
                "MATCH (n) RETURN 1 SKIP n.x",
                "NonConstantExpression",
                "cannot depend on the rows",
            ),
            (
                "CALL foo()",
                "ProcedureNotFound",
                "there is no procedure `foo`",
            ),
        ],
    );
}

#[test]
fn a_value_of_the_wrong_type_ends_the_query() {
    let database = Database::in_memory().unwrap();
    // From a list with different values, the types are only known when the query runs.
    let kind = "InvalidArgumentType";
    let range = "NumberOutOfRange";
    for (value, result, code, words) in [
        ("'a'", "-v", kind, "expected a number, found a string"),
        ("true", "+v", kind, "expected a number, found a boolean"),
        ("true", "v + 1", kind, "expected a number, found a boolean"),
        ("true", "1 - v", kind, "expected a number, found a boolean"),
        ("'a'", "2 ^ v", kind, "expected a number, found a string"),
        (
            "0",
            "NOT v",
            kind,
            "expected true or false, found an integer",
        ),
        ("0", "v.x", kind, "an integer has no property `x`"),
        ("0", "v:B", kind, "expected a node, found an integer"),
        (
            "0",
            "[x IN v | x]",
            kind,
            "expected a list, found an integer",
        ),
        ("0", "any(x IN v WHERE true)", kind, "expected a list"),
        ("0", "1 IN v", kind, "expected a list, found an integer"),
        ("0", "v[0]", kind, "expected a list or a map"),
        (
            "'a'",
            "[1][v..]",
            kind,
            "expected an integer, found a string",
        ),
        (
            "'a'",
            "[1][v]",
            "ListElementAccessByNonInteger",
            "not a string",
        ),
        (
            "{a: 1}",
            "v[0]",
            "MapElementAccessByNonString",
            "not an integer",
        ),
        ("9223372036854775807", "v + 1", range, "does not fit"),
        ("9223372036854775807", "v * 2", range, "does not fit"),
        ("-9223372036854775808", "v - 1", range, "does not fit"),
        ("-9223372036854775808", "-v", range, "does not fit"),
        ("-9223372036854775808", "v / -1", range, "does not fit"),
        ("-9223372036854775808", "abs(v)", range, "too large"),
        ("0", "1 / v", "DivisionByZero", "division by zero"),
        ("0", "1 % v", "DivisionByZero", "division by zero"),
        ("0", "range(1, 5, v)", range, "cannot be 0"),
        (
            "9223372036854775807",
            "range(1, v)",
            range,
            "at most 10000000 numbers",
        ),
        ("'a'", "range(1, v)", kind, "not a string"),
        ("'a'", "left(v, -1)", range, "negative"),
        (
            "'a'",
            "date(v)",
            "InvalidArgumentValue",
            "`a` is not a date",
        ),
        (
            "0",
            "date(v)",
            kind,
            "expected a date or a time, not an integer",
        ),
        ("0", "duration(v)", kind, "does not take an integer"),
        ("0", "keys(v)", kind, "not an integer"),
        ("0", "properties(v)", kind, "not an integer"),
        ("2", "percentileCont(1, v)", range, "from 0 to 1"),
    ] {
        let query = format!("UNWIND [{value}, null] AS v RETURN {result}");
        refuse_all(&database, &[(&query, code, words)]);
    }
}

#[test]
fn a_function_that_refuses_a_value_names_itself() {
    let database = Database::in_memory().unwrap();
    for call in [
        "id(#)",
        "startNode(#)",
        "endNode(#)",
        "nodes(#)",
        "relationships(#)",
        "length(#)",
        "size(#)",
        "reverse(#)",
        "head(#)",
        "last(#)",
        "tail(#)",
        "labels(#)",
        "type(#)",
        "toUpper(#)",
        "split(#, 'a')",
        "toBoolean(#)",
        "abs(#)",
        "sqrt(#)",
        "atan2(#, 1)",
        "atan2(1, #)",
        "toInteger(#)",
        "toFloat(#)",
        "toString(#)",
        "substring('a', #)",
        "sum(#)",
        "avg(#)",
        "stDev(#)",
        "stDevP(#)",
    ] {
        let name = &call[..call.find('(').unwrap()];
        let query = format!("UNWIND [{{}}, 1] AS v RETURN {}", call.replace('#', "v"));
        let query = if matches!(name, "size" | "reverse" | "toBoolean" | "toUpper" | "split") {
            query.replace("{}", "1.5")
        } else {
            query
        };
        refuse_all(
            &database,
            &[(
                &query,
                "InvalidArgumentValue",
                &format!("`{name}` does not take a"),
            )],
        );
    }
}

#[test]
fn a_change_needs_a_node_or_a_relationship() {
    let database = Database::in_memory().unwrap();
    database.run("CREATE ()").unwrap();
    for change in [
        "SET v.a = 1",
        "REMOVE v.a",
        "SET v:B",
        "REMOVE v:B",
        "DELETE v",
        "CREATE (n) SET n = v",
        "CREATE (n) SET n += v",
        "CREATE (v)-[:R]->()",
        "MATCH (v)-->() RETURN v",
        "MATCH ()-[v]->() RETURN v",
        "MATCH (n) WHERE v RETURN n",
    ] {
        let query = format!("UNWIND [1, null] AS v {change}");
        refuse_all(&database, &[(&query, "InvalidArgumentType", "an integer")]);
    }
    let answer = database
        .run("MATCH (n) RETURN count(n), count(n.a)")
        .unwrap();
    assert_eq!(answer.rows, [[Value::from(1), 0.into()]]);
}

#[test]
fn values_are_written_like_in_a_query() {
    let database = Database::in_memory().unwrap();
    database
        .run(
            "CREATE (a:`x y`:B {`k 1`: 'a\\'\"\\\\\\r\\n', k: 1.0})-[:R {w: 1}]->(b), \
             (b)-[:`s``t`]->(a)",
        )
        .unwrap();
    let node = "(:B:`x y` {k: 1.0, `k 1`: 'a\\'\"\\\\\\r\\n'})";
    for (query, text) in [
        ("MATCH (a:B) RETURN a", node.to_owned()),
        ("MATCH (:B)-->(b) RETURN b", "()".to_owned()),
        ("MATCH (:B)-[r]->() RETURN r", "[:R {w: 1}]".to_owned()),
        ("MATCH (:B)<-[r]-() RETURN r", "[:`s``t`]".to_owned()),
        ("MATCH p = (:B) RETURN p", node.to_owned()),
        (
            "MATCH p = (:B)-->() RETURN p",
            format!("{node}-[:R {{w: 1}}]->()"),
        ),
        (
            "MATCH p = (:B)<--()<--() RETURN p",
            format!("{node}<-[:`s``t`]-()<-[:R {{w: 1}}]-{node}"),
        ),
        (
            "RETURN [{}, [], {a: null}, true, 'x', 1.5]",
            "[{}, [], {a: null}, true, 'x', 1.5]".into(),
        ),
        (
            "RETURN [1.0 / 0, -1.0 / 0, 0.0 / 0]",
            "[inf, -inf, NaN]".to_owned(),
        ),
        (
            "RETURN [date('2020-01-01'), localtime('12:00'), time('12:00Z'), duration('P1D')]",
            "[2020-01-01, 12:00, 12:00Z, P1D]".to_owned(),
        ),
        (
            "RETURN [localdatetime('2020-01-01T00:00'), datetime('2020-01-01T00:00+01:00')]",
            "[2020-01-01T00:00, 2020-01-01T00:00+01:00]".to_owned(),
        ),
        (
            r"RETURN '\r\b\f' = '\u000d\u0008\u000C' AND '\u0041' = 'A' /* ; */",
            "true".to_owned(),
        ),
        (
            "RETURN [0x1F, 0o17, -0x8000000000000000]",
            "[31, 15, -9223372036854775808]".to_owned(),
        ),
        (
            "UNWIND [2] AS v RETURN [+v, - -v, +-v, - 1, -(-(1))]",
            "[2, 2, -2, -1, 1]".to_owned(),
        ),
        (
            "UNWIND ['a'] AS v RETURN [v + 1, 1 + v, v + 1.5]",
            "['a1', '1a', 'a1.5']".to_owned(),
        ),
    ] {
        assert_eq!(ask(&database, query).to_string(), text, "{query}");
    }
}

#[test]
fn a_known_relationship_leads_to_its_ends() {
    let database = Database::in_memory().unwrap();
    database
        .run(
            "CREATE (a:A {i: 1})-[:R {w: 1}]->(b:B {i: 2})-[:S {w: 2}]->(a), \
             (b)-[:R {w: 3}]->(b)",
        )
        .unwrap();
    for (pattern, rows) in [
        ("(a)-[r]->(b)", &[[1, 1, 2], [2, 2, 1], [3, 2, 2]][..]),
        ("(a)<-[r]-(b)", &[[1, 2, 1], [2, 1, 2], [3, 2, 2]]),
        // The loop is one way only.
        (
            "(a)-[r]-(b)",
            &[[1, 1, 2], [1, 2, 1], [2, 1, 2], [2, 2, 1], [3, 2, 2]],
        ),
        ("(a)-[r:S]->(b)", &[[2, 2, 1]]),
        ("(a:A)-[r]-(b)", &[[1, 1, 2], [2, 1, 2]]),
        ("(a)-[r]->(b)-->(:B)", &[[1, 1, 2], [2, 2, 1]]),
        // A pattern uses each relationship once.
        ("(a)-[r]->(b)-[r]->()", &[]),
        ("(a)-[r]->(b), ()-[r]->()", &[]),
    ] {
        let query = format!(
            "MATCH ()-[r]->() WITH r MATCH {pattern} RETURN r.w, a.i, b.i ORDER BY r.w, a.i"
        );
        let found = database.run(&query).unwrap().rows;
        let rows: Vec<Vec<Value>> = rows.iter().map(|r| r.map(Value::from).to_vec()).collect();
        assert_eq!(found, rows, "{pattern}");
    }
    let of = |query: &str| ask(&database, query);
    assert_eq!(
        of("MATCH ()-[r]->() WITH r MATCH (a)-[r]->(a) RETURN r.w"),
        3.into()
    );
    let first = "MATCH ()-[r]->() WITH r MATCH (a)-[r]-(b) WITH a LIMIT 1 RETURN count(a)";
    assert_eq!(of(first), 1.into());
    let nothing = "WITH null AS r OPTIONAL MATCH (a)-[r]->(b) RETURN [r, a, b]";
    assert_eq!(of(nothing), Value::List(vec![Value::Null; 3]));
    assert_eq!(
        of("WITH null AS r MATCH (a)-[r]->(b) RETURN count(*)"),
        0.into()
    );
    // Walks of different lengths, which also can have none.
    assert_eq!(of("MATCH (a)-[*0..1]->(b) RETURN count(*)"), 5.into());
    assert_eq!(of("MATCH (a)-[*0..0]->(b) RETURN count(*)"), 2.into());
    assert_eq!(of("MATCH (:A)-[*2..3]-() RETURN count(*)"), 6.into());
    let first = "MATCH (a)-[*0..1]->(b) WITH b LIMIT 1 RETURN count(*)";
    assert_eq!(of(first), 1.into());
}

#[test]
#[allow(clippy::too_many_lines, reason = "most of it is a table of queries")]
fn a_part_of_a_date_that_does_not_fit_is_refused() {
    let database = Database::in_memory().unwrap();
    let (range, value, kind) = (
        "NumberOutOfRange",
        "InvalidArgumentValue",
        "InvalidArgumentType",
    );
    for (result, code, words) in [
        (
            "date({year: 1000000000})",
            range,
            "`year` has to be from -999999999 to 999999999",
        ),
        (
            "date({year: 2020, month: 13})",
            range,
            "`month` has to be from 1 to 12",
        ),
        (
            "date({year: 2021, week: 53})",
            range,
            "`week` has to be from 1 to 52",
        ),
        (
            "date({year: 2020, quarter: 2, dayOfQuarter: 92})",
            range,
            "from 1 to 91",
        ),
        (
            "date({year: 2021, ordinalDay: 366})",
            range,
            "from 1 to 365",
        ),
        ("date('2020-02-30')", range, "`day` has to be from 1 to 29"),
        ("localtime('24:00')", range, "`hour` has to be from 0 to 23"),
        (
            "localtime({hour: 1, minute: 2, second: 3, millisecond: 1000})",
            range,
            "0 to 999",
        ),
        (
            "localtime({hour: 1, minute: 2, second: 3, nanosecond: 1000000000})",
            range,
            "0 to 999999999",
        ),
        ("date({month: 2})", value, "a date needs a `year`"),
        (
            "date({year: 2020, day: 3})",
            value,
            "`day` needs `month` too",
        ),
        ("localtime({minute: 1})", value, "`minute` needs `hour` too"),
        (
            "localtime({hour: 1, second: 1})",
            value,
            "`second` needs `minute` too",
        ),
        (
            "date({year: 2020, foo: 1})",
            value,
            "`foo` is no part of a date",
        ),
        (
            "date({year: 2020, month: 1, week: 1})",
            value,
            "given by months, weeks, quarters",
        ),
        (
            "date({year: 'a'})",
            kind,
            "`year` has to be an integer, not a string",
        ),
        (
            "localtime('12:00:00.1234567891')",
            value,
            "is not a local time",
        ),
        ("time('12:00+19:00')", value, "is not a time"),
        (
            "time({hour: 1, timezone: 'Mars/Base'})",
            value,
            "no time zone `Mars/Base`",
        ),
        (
            "datetime({year: 2020, timezone: 1})",
            kind,
            "a time zone is a string",
        ),
        (
            "datetime('2017-10-29T02:30+05:00[Europe/Stockholm]')",
            value,
            "the time zone does not have the offset",
        ),
        (
            "date.truncate('foo', date('2020-01-01'))",
            value,
            "cannot be cut at a `foo`",
        ),
        (
            "date.truncate('hour', date('2020-01-01'))",
            value,
            "cannot be cut at a `hour`",
        ),
        (
            "date.truncate('year', date('2020-05-05'), {month: 13})",
            range,
            "`month`",
        ),
        (
            "duration({days: 'a'})",
            kind,
            "`days` has to be a number, not a string",
        ),
        (
            "duration({foo: 1})",
            value,
            "`foo` is no part of a duration",
        ),
        ("duration('P1H')", value, "`P1H` is not a duration"),
        ("duration('PT')", value, "`PT` is not a duration"),
        ("duration({years: 9223372036854775807})", range, "too large"),
        (
            "duration({days: 9223372036854775807}) + duration('P1D')",
            range,
            "too large",
        ),
        ("duration('P3D') / 0", "DivisionByZero", "division by zero"),
        (
            "date('+999999999-12-31') + duration('P1D')",
            range,
            "the year has to be from",
        ),
        (
            "date('+999999999-12-31') + duration('P1Y')",
            range,
            "the year has to be from",
        ),
        (
            "date('2020-01-01') + 1",
            kind,
            "expected a number, found a date",
        ),
        ("date('2020-02-29').foo", value, "a date has no `foo`"),
        ("duration('P1Y').foo", value, "a duration has no `foo`"),
        ("date(localtime('12:00'))", value, "there is no date"),
        ("localtime(date('2020-01-01'))", value, "there is no time"),
        (
            "datetime({date: 1})",
            kind,
            "expected a date or a time, not an integer",
        ),
    ] {
        refuse_all(&database, &[(&format!("RETURN {result}"), code, words)]);
    }
}

#[test]
fn dates_and_times_are_right_at_their_limits() {
    let database = Database::in_memory().unwrap();
    for (result, text) in [
        ("date({year: 2020, week: 53, dayOfWeek: 7})", "2021-01-03"),
        (
            "date({year: 2020, quarter: 2, dayOfQuarter: 91})",
            "2020-06-30",
        ),
        ("date({year: 2020, quarter: 2})", "2020-04-01"),
        ("date({year: 2020, ordinalDay: 366})", "2020-12-31"),
        (
            "[x IN ['2020', '202002', '2020034', '2020W07', '2020-Q2-05'] | date(x)]",
            "[2020-01-01, 2020-02-01, 2020-02-03, 2020-02-10, 2020-04-05]",
        ),
        (
            "[localtime('12'), localtime('1200'), localtime('120001.5')]",
            "[12:00, 12:00, 12:00:01.500]",
        ),
        (
            "[time('12:00+0530'), time('12:00-05')]",
            "[12:00+05:30, 12:00-05:00]",
        ),
        // The clock jumps from 02:00 to 03:00.
        (
            "datetime('2017-03-26T02:30[Europe/Stockholm]')",
            "2017-03-26T03:30+02:00[Europe/Stockholm]",
        ),
        // 02:30 is there twice, and the offset says which one.
        (
            "datetime('2017-10-29T02:30[Europe/Stockholm]')",
            "2017-10-29T02:30+02:00[Europe/Stockholm]",
        ),
        (
            "datetime('2017-10-29T02:30+01:00[Europe/Stockholm]')",
            "2017-10-29T02:30+01:00[Europe/Stockholm]",
        ),
        // Later than any year in the table of the time zone.
        (
            "datetime('2500-07-01T00:00[Europe/Stockholm]')",
            "2500-07-01T00:00+02:00[Europe/Stockholm]",
        ),
        (
            "datetime('2500-01-01T00:00[Europe/Stockholm]')",
            "2500-01-01T00:00+01:00[Europe/Stockholm]",
        ),
        ("datetime.fromepochmillis(-1)", "1969-12-31T23:59:59.999Z"),
        (
            "date.truncate('weekYear', date('2020-05-05'))",
            "2019-12-30",
        ),
        (
            "date.truncate('millennium', date('2020-05-05'))",
            "2000-01-01",
        ),
        ("localtime.truncate('day', localtime('12:34'))", "00:00"),
        // Half of a month is 15 days, 5 hours, 14 minutes and 33 seconds.
        ("duration({months: 1, days: 1}) / 2", "P15DT17H14M33S"),
        ("date('2020-01-31') + duration('P1M')", "2020-02-29"),
        ("date('2020-03-31') - duration('P1M')", "2020-02-29"),
        ("localtime('23:00') + duration('PT2H')", "01:00"),
        ("time('23:00Z') - duration('P1DT25H')", "22:00Z"),
        (
            "duration.inMonths(date('2020-03-31'), date('2020-02-29'))",
            "P-1M",
        ),
        (
            "duration.between(date('2020-01-01'), localtime('12:00'))",
            "PT12H",
        ),
        ("duration.between(null, date('2020-01-01'))", "null"),
        (
            "[duration('P1M') < duration('P30D'), duration('P1D') = duration('PT24H')]",
            "[null, false]",
        ),
        (
            "[date('2021-01-01').weekYear, date('2020-02-29').dayOfQuarter]",
            "[2020, 60]",
        ),
        (
            "[time('12:00+01:00').offsetMinutes, time('12:00:00.789012345Z').microsecond]",
            "[60, 789012]",
        ),
        (
            "datetime({datetime: datetime('2020-01-01T12:00+02:00'), timezone: '+05:00'})",
            "2020-01-01T15:00+05:00",
        ),
        ("time('12:00Z') < time('12:00+01:00')", "false"),
    ] {
        assert_eq!(
            ask(&database, &format!("RETURN {result}")).to_string(),
            text,
            "{result}"
        );
    }
}

#[test]
fn a_group_refuses_the_property_of_a_node_that_was_deleted() {
    let database = Database::in_memory().unwrap();
    refuse_all(
        &database,
        &[(
            "CREATE (y:Y)-[:R]->(x:X) DELETE x WITH y MATCH (y)-->(z) RETURN z.i, count(*)",
            "DeletedEntityAccess",
            "was deleted earlier",
        )],
    );
}

#[test]
fn lists_nulls_and_conditions_give_the_right_answers() {
    let database = Database::in_memory().unwrap();
    database
        .run("CREATE (:A {i: 1})-[:R]->(:B {i: 1})-[:R]->(:B {i: 2})")
        .unwrap();
    let null = "WITH null AS v RETURN";
    let list = "WITH [1, 2, 3] AS v RETURN";
    for (query, text) in [
        (
            format!("{list} [v[-1], v[-4], v[-2..], v[..-1], v[5..], v[2..1]]"),
            "[3, null, [2, 3], [1, 2], [], []]",
        ),
        (
            format!("{null} [[1][v], [1][v..], [1][..v], -v, NOT v, v[0], 1 IN v]"),
            "[null, null, null, null, null, null, null]",
        ),
        (
            format!("{null} [[x IN v | x], any(x IN v WHERE true), v.x, v:A, v + 1]"),
            "[null, null, null, null, null]",
        ),
        (
            "RETURN 0 < count(*) < 3 AND NOT 1 < count(*) < 3".into(),
            "true",
        ),
        (
            "MATCH (n:A) RETURN [exists(n.i), exists(n.x)]".into(),
            "[true, false]",
        ),
        (
            "MATCH (n:A) RETURN [(n)-->(m {i: n.i}) | m.i]".into(),
            "[1]",
        ),
        (
            "MATCH (n:A) RETURN [(n)-->()-->(m) WHERE m.i > n.i | m.i]".into(),
            "[2]",
        ),
        (
            "MATCH (n) WHERE (n.i) = 1 AND (n)-->() RETURN count(n)".into(),
            "2",
        ),
        (
            "MATCH (n) WHERE ((n)-->()) OR false RETURN count(n)".into(),
            "2",
        ),
        ("MATCH (`the n`:A) RETURN `the n`.i".into(), "1"),
        ("UNWIND 5 AS v RETURN v".into(), "5"),
        (
            "RETURN [(1)-(2), (1) - -(2), ((2) + 3) * 2]".into(),
            "[-1, 3, 10]",
        ),
        (
            "RETURN date.realtime('Europe/Istanbul') >= date.statement('Europe/Istanbul')".into(),
            "true",
        ),
    ] {
        assert_eq!(ask(&database, &query).to_string(), text, "{query}");
    }
    refuse_all(
        &database,
        &[
            (
                "WITH 1 AS x RETURN x:A",
                "InvalidArgumentType",
                "have labels",
            ),
            (
                "MATCH (n:A) DETACH DELETE n CREATE (n)-[:R]->(:X)",
                "DeletedEntityAccess",
                "was deleted earlier",
            ),
            (
                "UNWIND [9223372036854775807, 1] AS v RETURN sum(v)",
                "NumberOutOfRange",
                "does not fit",
            ),
        ],
    );
    assert_eq!(ask(&database, "MATCH (n) RETURN count(n)"), 3.into());

    let with = |query: &str, value: Value| {
        let parameters = Parameters::from([("p".to_owned(), value)]);
        database.run_with(query, &parameters)
    };
    let find = "MATCH (n:B) WHERE n.i IN $p RETURN count(n)";
    database.run("CREATE INDEX FOR (n:B) ON (n.i)").unwrap();
    for (value, count) in [
        (Value::from(vec![Value::from(2), 7.into()]), 1),
        (Value::Null, 0),
    ] {
        assert_eq!(with(find, value).unwrap().rows, [[Value::from(count)]]);
    }
    for (query, words) in [(find, "a list"), ("CREATE (n $p)", "a map")] {
        let error = with(query, 1.into()).unwrap_err().to_string();
        assert!(error.contains(words), "{query}: {error}");
    }
    with("CREATE (n:C $p)", Value::Null).unwrap();
    assert_eq!(
        ask(&database, "MATCH (n:C) RETURN keys(n)"),
        Value::List(vec![])
    );
}

#[test]
fn a_procedure_takes_and_gives_values_of_its_types() {
    let mut database = Database::in_memory().unwrap();
    database.run("CREATE (:A {i: 1})-[:R]->(:B)").unwrap();
    let values = [
        ("LIST", "[1, 'a']"),
        ("MAP", "{a: 1}"),
        ("NODE", "a"),
        ("RELATIONSHIP", "r"),
        ("PATH", "p"),
    ];
    for (name, _) in values {
        database
            .add_procedure(
                &format!("same.{name}(x :: {name}) :: (y :: {name})"),
                |arguments| Ok(vec![arguments.to_vec()]),
            )
            .unwrap();
        for (other, value) in values {
            // From a list with different values, the type is only known when the query runs.
            let query = format!(
                "MATCH p = (a:A)-[r]->() UNWIND [{value}, 1] AS v WITH v LIMIT 1 \
                 CALL same.{name}(v) YIELD y WHERE y = v RETURN count(y)"
            );
            if name == other {
                assert_eq!(ask(&database, &query), 1.into(), "{query}");
            } else {
                refuse_all(&database, &[(&query, "InvalidArgumentType", "x")]);
            }
        }
    }
    let unknown = "CALL same.MAP({}) YIELD z RETURN z";
    refuse_all(
        &database,
        &[(unknown, "UndefinedVariable", "`z` is not defined")],
    );
}

#[test]
fn many_different_queries_are_answered() {
    // More than the plans and the routes that are kept.
    let database = small_graph();
    for _ in 0..2 {
        for i in 0..1100 {
            let query = format!("MATCH (n:N {{i: 2}}) RETURN n.i + {i}");
            assert_eq!(ask(&database, &query), (i + 2).into());
        }
    }
}

#[test]
fn deviations_and_percentiles_are_right() {
    let database = Database::in_memory().unwrap();
    let results = "[stDev(v), stDevP(v), percentileCont(v, 0.25), percentileDisc(v, 0.25)]";
    for (values, expected) in [
        // The squares of the differences from 5 add up to 32.
        (
            "[2, 4, 4, 4, 5, 5, 7, 9]",
            "[2.138089935299395, 2.0, 4.0, 4]",
        ),
        ("[7]", "[0.0, 0.0, 7.0, 7]"),
        ("[null]", "[0.0, 0.0, null, null]"),
    ] {
        let query = format!("UNWIND {values} AS v RETURN {results}");
        assert_eq!(ask(&database, &query).to_string(), expected, "{values}");
    }
    let refused = "UNWIND ['a'] AS v RETURN stDevP(v)";
    refuse_all(
        &database,
        &[(
            refused,
            "InvalidArgumentValue",
            "`stDevP` does not take a string",
        )],
    );
}

/// Runs the program and gives it this input.
#[cfg(feature = "cli")]
fn program(arguments: &[&std::ffi::OsStr], input: &str) -> (bool, String, String) {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let mut child = Command::new(env!("CARGO_BIN_EXE_dugum"))
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // It may end before it has read everything.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let output = child.wait_with_output().unwrap();
    let [shown, errors] = [output.stdout, output.stderr].map(|b| String::from_utf8(b).unwrap());
    (output.status.success(), shown, errors)
}

#[cfg(feature = "cli")]
#[test]
fn the_program_runs_queries_and_checks_files() {
    let folder = Folder::new();
    let path = folder.0.join("graph.db");
    let file = path.as_os_str();
    let ok = |shown: &str| (true, shown.to_owned(), String::new());
    let failed = |words: &str, (good, shown, errors): (bool, String, String)| {
        assert!(!good && shown.is_empty(), "{shown}");
        assert!(errors.contains(words), "{errors}");
    };

    for option in ["--check", "--compact"] {
        failed("there is no file", program(&[file, option.as_ref()], ""));
        assert!(!path.exists(), "{option} never makes a file");
    }
    let create = "CREATE (:A {t: 'a\tb'}), (:A {t: 'ş'})";
    assert_eq!(program(&[file, create.as_ref()], ""), ok(""));
    let query = "MATCH (a:A) RETURN a.t AS t,\n1 +\n1 ORDER BY t";
    // Rows stay lines and columns stay columns.
    let table = "t\t1 + 1\n'a\\tb'\t2\n'ş'\t2\n";
    assert_eq!(program(&[file, query.as_ref()], ""), ok(table));
    let input = "CREATE (:B {t: ';'}); // ;\nMATCH (b:B)\nRETURN b.t; RETURN 1;\n\nRETURN 2";
    assert_eq!(program(&[file], input), ok("b.t\n';'\n1\n1\n2\n2\n"));
    assert_eq!(program(&[file], "RETURN 1;\n\n"), ok("1\n1\n"));

    // An error in the input ends the program, but what ran before it stays.
    let (good, shown, errors) = program(&[file], "CREATE (:C); RETURN x; CREATE (:C);");
    assert!(!good && shown.is_empty());
    assert!(
        errors.starts_with("error: SyntaxError (UndefinedVariable)"),
        "{errors}"
    );
    let count = "MATCH (c:C) RETURN count(c)";
    assert_eq!(program(&[file, count.as_ref()], ""), ok("count(c)\n1\n"));
    let size = fs::metadata(&path).unwrap().len();
    assert_eq!(program(&[file, "--compact".as_ref()], ""), ok(""));
    assert!(fs::metadata(&path).unwrap().len() < size);
    assert_eq!(program(&[file, count.as_ref()], ""), ok("count(c)\n1\n"));
    assert_eq!(program(&[file, "--check".as_ref()], ""), ok(""));

    let text = folder.0.join("text");
    fs::write(&text, "not a database").unwrap();
    failed(
        "error: ",
        program(&[text.as_os_str(), "RETURN 1".as_ref()], ""),
    );
    assert_eq!(fs::read(&text).unwrap(), b"not a database");
}

#[cfg(feature = "cli")]
#[test]
fn the_program_ends_quietly_when_nobody_reads_on() {
    let folder = Folder::new();
    let mut child = process::Command::new(env!("CARGO_BIN_EXE_dugum"))
        .arg(folder.0.join("graph.db"))
        .arg("UNWIND range(1, 200000) AS i RETURN i")
        .stdout(process::Stdio::piped())
        .stderr(process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "");
}

const COUNT_NODES: &str = "MATCH (n) RETURN count(n)";

#[test]
fn a_transaction_is_there_after_its_commit_or_not_at_all() {
    let folder = Folder::new();
    let path = folder.0.join("graph");
    {
        let database = Database::open(&path).unwrap();
        let mut transaction = database.begin().unwrap();
        for i in 0..3 {
            let parameters = Parameters::from([("i".to_owned(), Value::from(i))]);
            transaction
                .run_with("CREATE (:N {i: $i})", &parameters)
                .unwrap();
        }
        let inside = transaction.run(COUNT_NODES).unwrap();
        assert_eq!(inside.rows, [[Value::from(3)]]);
        assert_eq!(
            ask(&database, COUNT_NODES),
            Value::from(0),
            "nobody else sees them before the commit"
        );
        transaction.commit().unwrap();
        assert_eq!(ask(&database, COUNT_NODES), Value::from(3));

        let mut transaction = database.begin().unwrap();
        transaction.run("MATCH (n) SET n.i = 7").unwrap();
        transaction.run("CREATE (:N)").unwrap();
        drop(transaction);
        assert_eq!(ask(&database, COUNT_NODES), Value::from(3));
        database.begin().unwrap().commit().unwrap();
    }
    let mut database = Database::open(&path).unwrap();
    let values = "MATCH (n:N) WITH n.i AS i ORDER BY i RETURN collect(i)";
    let expected: Vec<Value> = (0..3).map(Value::from).collect();
    assert_eq!(ask(&database, values), Value::List(expected));
    assert_eq!(database.check().unwrap(), [""; 0]);
}

#[test]
fn a_query_that_fails_undoes_its_whole_transaction() {
    let mut database = Database::in_memory().unwrap();
    database
        .add_procedure("test.panic() :: ()", |_| panic!("on purpose"))
        .unwrap();
    database
        .run("CREATE CONSTRAINT FOR (n:N) REQUIRE (n.i) IS UNIQUE")
        .unwrap();
    for wrong in [
        "RETURN",
        "RETURN $missing",
        "RETURN 1 / 0",
        "UNWIND [1, 2, 0] AS i CREATE (:N {j: 1 / i})",
        "CREATE (:N {i: 1})",
        "MATCH (n:N) DELETE n",
        "CREATE CONSTRAINT FOR (n:N) REQUIRE (n.i) IS UNIQUE",
        "DROP INDEX FOR (n:N) ON (n.j)",
        "CALL test.panic()",
    ] {
        let mut transaction = database.begin().unwrap();
        transaction.run("CREATE (:N {i: 1})-[:R]->(:M)").unwrap();
        transaction.run(wrong).expect_err(wrong);
        // It has ended, so this does not wait for it.
        assert_eq!(ask(&database, COUNT_NODES), Value::from(0), "{wrong}");
        database.run("CREATE (n:M) DELETE n").unwrap();
        let after = transaction.run("CREATE (:N)");
        assert!(matches!(after, Err(Error::RolledBack)), "{wrong}");
        let commit = transaction.commit();
        assert!(matches!(commit, Err(Error::RolledBack)), "{wrong}");
    }
    assert_eq!(ask(&database, COUNT_NODES), Value::from(0));
    assert_eq!(database.check().unwrap(), [""; 0]);
}

/// What is kept in memory between the queries has to follow each change.
#[test]
fn queries_answer_the_same_in_one_transaction() {
    let queries = [
        "MATCH (a:A)-[:R]->(b) RETURN count(*)",
        "UNWIND range(0, 99) AS i CREATE (:A {i: i, k: i % 7})",
        "MATCH (a:A {i: 5}) RETURN a.k",
        "CREATE INDEX FOR (a:A) ON (a.i)",
        "CREATE INDEX IF NOT EXISTS FOR (a:A) ON (a.i)",
        "SHOW INDEXES",
        "MATCH (a:A {i: 5}) RETURN a.k",
        "MATCH (a:A) MATCH (b:A {i: a.i + 1}) CREATE (a)-[:R {k: a.k}]->(b)",
        "MATCH (a:A)-[:R]->(b) RETURN count(*)",
        "MATCH (a:A {i: 5})-[:R]->(b)-[:R]->(c) RETURN b.i, c.i",
        "MATCH (a:A {i: 5}) SET a.i = 500, a.k = 'new'",
        "MATCH (a:A {i: 5}) RETURN a.k",
        "MATCH (a:A {i: 500})-[:R]->(b) RETURN a.k, b.i",
        "MATCH (a:A) RETURN a.k AS k, count(*) AS n ORDER BY k",
        "MATCH (a:A)-[r:R]->() WHERE a.i < 10 SET r.k = 'x'",
        "MATCH ()-[r:R]->() RETURN r.k AS k, count(*) AS n ORDER BY k",
        "MATCH (a:A) WHERE a.i > 90 SET a:B REMOVE a:A",
        "MATCH (b:B) RETURN count(b), min(b.i)",
        "MATCH (a:A) RETURN count(a), max(a.i)",
        "MATCH (a:A {i: 7})-[r:R]->() DELETE r",
        "MATCH (a:A {i: 7})-[:R]->(b) RETURN b",
        "MATCH (a:A {i: 8}) DETACH DELETE a",
        "MATCH (a:A)-[:R]->(b) RETURN count(*)",
        "MERGE (a:A {i: 8}) ON CREATE SET a.made = true RETURN a.made",
        "MERGE (a:A {i: 8}) ON MATCH SET a.made = false RETURN a.made",
        "DROP INDEX FOR (a:A) ON (a.i)",
        "MATCH (a:A) WHERE a.i IN [8, 9, 10] RETURN a.i AS i, a.made ORDER BY i",
        // Long enough to run on a thread of its own.
        "RETURN 1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1",
    ];
    let mut alone = Database::in_memory().unwrap();
    let mut together = Database::in_memory().unwrap();
    for _ in 0..2 {
        let mut transaction = together.begin().unwrap();
        for query in queries {
            let expected = alone.run(query).unwrap();
            assert_eq!(transaction.run(query).unwrap(), expected, "{query}");
        }
        transaction.commit().unwrap();
        for database in [&mut alone, &mut together] {
            assert_eq!(database.check().unwrap(), [""; 0]);
        }
        let all = "MATCH (n) OPTIONAL MATCH (n)-[r]->(m) RETURN n, r, m ORDER BY id(n), id(r)";
        assert_eq!(together.run(all).unwrap(), alone.run(all).unwrap());
    }
}

#[test]
fn a_transaction_has_one_time_and_each_of_its_queries_another() {
    let database = Database::in_memory().unwrap();
    let mut transaction = database.begin().unwrap();
    let query = "RETURN datetime.transaction(), datetime.statement(), datetime()";
    let mut times = [(); 2].map(|()| {
        thread::sleep(std::time::Duration::from_millis(2));
        transaction.run(query).unwrap().rows.remove(0)
    });
    assert_eq!(times[0][0], times[1][0]);
    assert_ne!(times[0][1], times[1][1]);
    for time in &mut times {
        assert_eq!(time[1], time[2]);
        assert_ne!(time[0], time[1]);
    }
    let alone = "RETURN datetime.transaction() = datetime.statement()";
    assert_eq!(ask(&database, alone), Value::from(true));
}

#[test]
fn other_threads_wait_with_their_changes_for_a_transaction() {
    let database = Database::in_memory().unwrap();
    database.run("CREATE (:N {i: 0})").unwrap();
    let add = "MATCH (n:N) SET n.i = n.i + 1";
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..25 {
                    let mut transaction = database.begin().unwrap();
                    transaction.run(add).unwrap();
                    let odd = ask(&database, "MATCH (n:N) RETURN n.i % 3");
                    assert_eq!(odd, Value::from(0), "half of a transaction is there");
                    transaction.run(add).unwrap();
                    transaction.run(add).unwrap();
                    transaction.commit().unwrap();
                }
            });
        }
        scope.spawn(|| {
            for _ in 0..25 {
                database.run("MATCH (n:N) SET n.i = n.i + 3").unwrap();
            }
        });
    });
    assert_eq!(ask(&database, "MATCH (n:N) RETURN n.i"), Value::from(375));
}

/// Queries that ask for the first rows in the order of a property.
fn sorted(direction: &str, limit: &str) -> Vec<String> {
    let end = format!("{direction} {limit}");
    vec![
        // Only the sorted value, as equal ones can come in any order.
        format!("MATCH (b:B) RETURN b.all ORDER BY b.all {end}"),
        format!("MATCH (a:A) RETURN a.y AS y ORDER BY y {end}"),
        format!("MATCH (b:B) RETURN b ORDER BY b.all {direction}, b.id {limit}"),
        format!("MATCH (b:B) RETURN b.id AS i, b.all AS v ORDER BY v {direction}, i {limit}"),
        format!("MATCH (a:A) RETURN a.id, a.x ORDER BY a.x {direction}, a.id {limit}"),
        format!("MATCH (a:A:C) RETURN a.id ORDER BY a.x {direction}, a.id {limit}"),
        format!("MATCH (a:A) WITH a ORDER BY a.x {direction}, a.id {limit} RETURN collect(a.id)"),
        format!("MATCH (a:A) WHERE a.y = 2 RETURN a.id ORDER BY a.x {direction}, a.id {limit}"),
        format!("MATCH (b:B) WHERE b.all > 9 RETURN b.id ORDER BY b.all {direction}, b.id {limit}"),
        format!(
            "MATCH (b:B) WHERE 9 < b.all <= 20 RETURN b.id ORDER BY b.all {direction}, b.id {limit}"
        ),
        format!(
            "MATCH (b:B) WHERE b.all IN [30, 'text', 3, 5] RETURN b.id ORDER BY b.all {direction}, b.id {limit}"
        ),
        format!(
            "MATCH (a:A) WHERE a.x STARTS WITH 'l' RETURN a.id ORDER BY a.x {direction}, a.id {limit}"
        ),
        format!(
            "MATCH (a:A)-[:R]->(b:B) RETURN a.id, b.id ORDER BY b.all {direction}, b.id {limit}"
        ),
        format!(
            "MATCH (a:A)-[:R]->(b) WHERE b.id > 50 RETURN b.id ORDER BY a.x {direction}, a.id {limit}"
        ),
        format!(
            "MATCH (a:A), (b:B {{id: a.id + 1}}) RETURN a.id, b.id ORDER BY a.x {direction}, a.id {limit}"
        ),
        format!(
            "WITH 9 AS least MATCH (b:B) WHERE b.all > least RETURN b.id ORDER BY b.all {direction}, b.id {limit}"
        ),
        format!(
            "UNWIND [3, 9] AS least MATCH (b:B) WHERE b.all > least RETURN b.id ORDER BY b.all {direction}, b.id, least {limit}"
        ),
        format!(
            "MATCH (b:B) OPTIONAL MATCH (b)<-[:R]-(a:A) RETURN b.id, a.id ORDER BY b.all {direction}, b.id {limit}"
        ),
        format!("MATCH (b:B) RETURN DISTINCT b.all ORDER BY b.all {end}"),
        format!("MATCH (b:B) RETURN b.all % 3 AS m, count(*) ORDER BY m {end}"),
        format!("MATCH (b:B) RETURN b.id, b.all + 0 AS v ORDER BY v {direction}, b.id {limit}"),
        format!("MATCH (a:V) RETURN a.x AS x, a.y AS y ORDER BY y {direction}, a.id {limit}"),
        format!(
            "OPTIONAL MATCH (n:Nope) RETURN EXISTS {{ MATCH (n), (b:B) RETURN b.id ORDER BY b.all {end} }}"
        ),
        format!(
            "MATCH (b:B) OPTIONAL MATCH (b)<-[:R]-(a:C) RETURN b.id AS i, a.id ORDER BY b.all {direction}, i {limit}"
        ),
        format!(
            "MATCH (b:B) MATCH (b)<-[:R]-(a) MATCH (c:C {{id: a.id}}) RETURN a.id, b.all AS v ORDER BY v {direction}, a.id {limit}"
        ),
        format!(
            "MATCH (c:C) MATCH (c)-[:R]->(b:B) RETURN c.id ORDER BY b.all {direction}, b.id {limit}"
        ),
        format!(
            "MATCH (:A {{id: 9}})-[r]->() WITH r, count(*) AS c MATCH (a:A)-[r]->(), (b:B) RETURN b.id, a.id ORDER BY b.all {direction}, b.id {limit}"
        ),
        format!("MATCH (a:Nope) RETURN a.all ORDER BY a.all {end}"),
        format!("MATCH (b:B) RETURN b.id ORDER BY b.nope {direction}, b.id {limit}"),
    ]
}

/// The first rows of a sorted search, with and without an index to find them.
#[test]
fn an_index_never_changes_the_first_rows() {
    let [plain, indexed] = [(); 2].map(|()| Database::in_memory().unwrap());
    let both = |query: &str| {
        let [a, b] = [&plain, &indexed].map(|database| {
            let answer = database.run(query).map_err(|error| error.to_string());
            answer.map(|answer| format!("{:?}", answer.rows))
        });
        assert_eq!(a, b, "{query}");
    };
    for index in [
        "(n:A) ON (n.x)",
        "(n:A) ON (n.y)",
        "(n:B) ON (n.all)",
        "(n:V) ON (n.x)",
        "(n:V) ON (n.y)",
    ] {
        indexed.run(&format!("CREATE INDEX FOR {index}")).unwrap();
    }
    let long = "long".repeat(16);
    let mut values: Vec<String> = VALUES.map(String::from).into();
    values.extend(["b", "a", ""].map(|end| format!("'{long}{end}'")));
    values.extend(["duration('P1M')", "duration('P30D')", "duration('P31D')"].map(String::from));
    values.extend(["localtime('10:00')", "time('10:00Z')", "false", "['a']"].map(String::from));
    for round in 0..3 {
        for (i, value) in values.iter().enumerate() {
            let id = round * 100 + i;
            both(&format!(
                "CREATE (a:A {{id: {id}, x: {value}, y: {}}})-[:R]->(:B {{id: {id}, all: {}}})",
                i % 5,
                id * 7 % 31
            ));
        }
    }
    both("MATCH (a:A {y: 3}) SET a:C");
    // Every value once where it is the last one that is needed.
    both("MATCH (a:A) WHERE a.x = a.x SET a:V");
    let Value::Integer(count) = ask(&plain, "MATCH (a:V) RETURN count(a)") else {
        panic!("a count is an integer")
    };
    for skip in 0..count {
        for direction in ["", "DESC"] {
            both(&format!(
                "MATCH (a:V) RETURN a.id, a.x ORDER BY a.x {direction}, a.id SKIP {skip} LIMIT 1"
            ));
        }
    }
    // Those without a value are last, but only until every node has one.
    for change in [
        "RETURN 1",
        "MATCH (b:B) WHERE b.id < 5 REMOVE b.all",
        "MATCH (b:B) WHERE b.all IS NULL SET b.all = 'text'",
        "MATCH (b:B {id: 7}) DETACH DELETE b",
        "CREATE (:B {id: 1000})",
        "MATCH (b:B {id: 1000}) SET b.all = -1",
        "MATCH (b:B) WHERE b.id > 200 REMOVE b:B",
    ] {
        both(change);
        for direction in ["", "DESC"] {
            for limit in [
                "LIMIT 1",
                "LIMIT 4",
                "SKIP 3 LIMIT 5",
                "LIMIT 0",
                "LIMIT 1000",
            ] {
                for query in sorted(direction, limit) {
                    both(&query);
                }
            }
        }
    }
    // Too few have a value for the limit, but the index does not know the others.
    indexed.run("CREATE INDEX FOR (n:A) ON (n.rare)").unwrap();
    both("MATCH (a:A) WHERE a.id < 3 SET a.rare = -a.id");
    both("MATCH (a:A) RETURN a.id ORDER BY a.rare, a.id LIMIT 8");
    // What changes while there is no index is counted by the next one.
    let greatest = "MATCH (b:B) RETURN b.all ORDER BY b.all DESC LIMIT 2";
    both(greatest);
    indexed.run("DROP INDEX FOR (n:B) ON (n.all)").unwrap();
    both("MATCH (b:B {id: 9}) REMOVE b.all");
    indexed.run("CREATE INDEX FOR (n:B) ON (n.all)").unwrap();
    both(greatest);
    both("MATCH (b:B) WHERE b.all IS NULL DETACH DELETE b");

    let mut transaction = indexed.begin().unwrap();
    for (change, expected) in [
        ("CREATE (:B {all: 1000})", Value::from(1000)),
        (
            "MATCH (b:B {all: 1000}) SET b.all = 2000",
            Value::from(2000),
        ),
        ("CREATE (:B)", Value::Null),
        (
            "MATCH (b:B) WHERE b.all IS NULL DELETE b",
            Value::from(2000),
        ),
    ] {
        transaction.run(change).unwrap();
        let answer = transaction.run("MATCH (b:B) RETURN b.all ORDER BY b.all DESC LIMIT 1");
        assert_eq!(answer.unwrap().rows, [[expected]], "{change}");
    }
}

/// The code of the error for a query that needs more than the limits allow.
fn stopped(database: &Database, time: Option<u64>, rows: Option<usize>, query: &str) -> String {
    let mut limits = Limits::default();
    limits.time = time.map(std::time::Duration::from_millis);
    limits.rows = rows;
    match database.run_within(limits, query, &Parameters::new()) {
        Err(Error::Query(error)) if error.kind == ErrorKind::LimitExceeded => error.code.to_owned(),
        other => panic!("{query}: {other:?}"),
    }
}

#[test]
fn a_query_stops_when_its_time_is_over() {
    let database = Database::in_memory().unwrap();
    database
        .run("UNWIND range(1, 400) AS i CREATE (:N {i: i})")
        .unwrap();
    database
        .run("MATCH (a:N), (b:N) WHERE a.i <> b.i AND (a.i + b.i) % 9 = 0 CREATE (a)-[:R]->(b)")
        .unwrap();
    // Each spends its time in another loop, and would take minutes or years.
    for query in [
        "MATCH (a), (b), (c), (d), (e) WHERE a.i + b.i + c.i + d.i + e.i = 0 RETURN a",
        "MATCH (a)-->(b)-->(c)-->(d)-->(e)-->(f) RETURN count(*)",
        "MATCH (a)-->(b)-->(c)-->(d)-->(a) RETURN a.i % 2, count(b)",
        "MATCH (a)-[*]->(b) RETURN count(b)",
        "MATCH (a)-[*30..]->(b) RETURN count(b)",
        "MATCH (a), (b), (c) MATCH (d) RETURN d.i, count(*)",
        "UNWIND range(1, 1000000) AS a UNWIND range(1, 1000000) AS b RETURN count(*)",
        "RETURN size([a IN range(1, 1000000) WHERE any(b IN range(1, 1000) WHERE a = -b)])",
        "UNWIND range(1, 1000000) AS a MATCH (n) SET n.i = a",
        "UNWIND range(1, 10000000) AS a CREATE (:New)",
        "UNWIND range(1, 1000000) AS a MERGE (n:N {i: -a})",
    ] {
        let start = std::time::Instant::now();
        assert_eq!(
            stopped(&database, Some(50), None, query),
            "TimeLimit",
            "{query}"
        );
        assert!(start.elapsed().as_secs() < 20, "{query}");
    }
    // Nothing of what the stopped queries changed is left.
    let left = ask(
        &database,
        "MATCH (n) RETURN [count(n), max(n.i), count(n:New)]",
    );
    assert_eq!(left.to_string(), "[400, 400, 400]");
}

#[test]
fn a_query_stops_when_it_keeps_too_many_rows() {
    let database = Database::in_memory().unwrap();
    database
        .run("UNWIND range(1, 100) AS i CREATE (:N {i: i, half: i / 2})")
        .unwrap();
    for query in [
        "MATCH (n) RETURN n",
        "MATCH (n) RETURN n.i ORDER BY n.half LIMIT 1",
        "MATCH (n) RETURN DISTINCT n.i",
        "MATCH (n) RETURN n.i, count(*)",
        "MATCH (n) RETURN n.i, n.half, count(*)",
        "MATCH (n) RETURN collect(n.i)",
        "MATCH (n) WITH n.i AS i, 1 AS one RETURN one, collect(i)",
        "MATCH (n) RETURN count(DISTINCT n.i)",
        "MATCH (n) WHERE n.i <= 50 RETURN n.i UNION ALL MATCH (n) WHERE n.i > 50 RETURN n.i",
        "UNWIND range(1, 100) AS i MERGE (n:New {i: i})",
    ] {
        assert_eq!(
            stopped(&database, None, Some(99), query),
            "RowLimit",
            "{query}"
        );
        let mut limits = Limits::default();
        // A group with 100 values counts as 101.
        limits.rows = Some(101);
        let answer = database.run_within(limits, query, &Parameters::new());
        answer.unwrap_or_else(|error| panic!("{query}: {error}"));
    }
    // What is only counted is not kept.
    let mut limits = Limits::default();
    limits.rows = Some(1);
    let answer = database.run_within(limits, "MATCH (n:N) RETURN sum(n.i)", &Parameters::new());
    assert_eq!(answer.unwrap().rows, [[Value::from(5050)]]);
}

/// The steps that `EXPLAIN` or `PROFILE` show, each with its numbers: `-1` for none.
fn steps(database: &Database, query: &str) -> Vec<(String, Vec<i64>)> {
    let answer = database
        .run(query)
        .unwrap_or_else(|error| panic!("{query}: {error}"));
    let columns = ["step", "estimate", "rows"];
    let runs = query.starts_with("PROFILE");
    assert_eq!(answer.columns, columns[..if runs { 3 } else { 2 }]);
    let number = |value: &Value| match value {
        Value::Integer(number) => *number,
        _ => -1,
    };
    let rows = answer.rows.iter().map(|row| match &row[0] {
        Value::String(text) => (text.clone(), row[1..].iter().map(number).collect()),
        other => panic!("{other}"),
    });
    rows.collect()
}

/// 100 people in a ring, where each also knows the next but one.
fn ring() -> Database {
    let database = Database::in_memory().unwrap();
    for query in [
        "UNWIND range(0, 99) AS i CREATE (:Person {id: i, age: i % 10})",
        "MATCH (a:Person), (b:Person) WHERE (b.id - a.id + 100) % 100 IN [1, 2]
         CREATE (a)-[:KNOWS]->(b)",
    ] {
        database.run(query).unwrap();
    }
    database
}

#[test]
fn explain_shows_whether_an_index_is_used() {
    let database = ring();
    let query = "MATCH (p:Person {id: 7})-[k:KNOWS]->(f) RETURN f.id";
    let first = |query: &str| steps(&database, &format!("EXPLAIN {query}")).remove(0);
    let is = |text: &str, estimate| (text.to_owned(), vec![estimate]);
    let scan = is("Read every (p:Person), test 1 condition", 100);
    assert_eq!(first(query), scan);
    let expected = [
        scan,
        is("Follow (p)-[k:KNOWS]->(f)", -1),
        is("Compute 1 value", -1),
    ];
    assert_eq!(steps(&database, &format!("explain {query};")), expected);

    for index in [
        "CREATE CONSTRAINT FOR (p:Person) REQUIRE (p.id) IS UNIQUE",
        "CREATE INDEX FOR (p:Person) ON (p.age)",
    ] {
        database.run(index).unwrap();
    }
    for (query, text, estimate) in [
        (query, "Look up (p:Person) by id in its index", 1),
        (
            "MATCH (p:Person) WHERE p.id IN [1, 2, 3] RETURN p",
            "Look up (p:Person) by a list of id in its index",
            3,
        ),
        (
            "MATCH (p:Person) WHERE 2 < p.age <= 4 AND p.id <> 3 RETURN p",
            "Look up (p:Person) by a range of age in its index, test 1 condition",
            33,
        ),
        (
            "MATCH (p:Person) RETURN p.id ORDER BY p.age DESC LIMIT 3",
            "Read (p:Person) in the order of the index on age, backwards",
            -1,
        ),
        // Without a limit it has to read all of them anyway.
        (
            "MATCH (p:Person) RETURN p.id ORDER BY p.age",
            "Read every (p:Person)",
            100,
        ),
        (
            "MATCH (p:Nobody) RETURN p",
            "Find nothing, as no node has one of the labels",
            0,
        ),
        // It starts at the end that has fewer nodes.
        (
            "MATCH (a)<-[:KNOWS]-({x: 1})<-[:KNOWS*2..]-(c:Person {id: 3}) RETURN a",
            "Look up (c:Person) by id in its index",
            1,
        ),
    ] {
        assert_eq!(first(query), is(text, estimate), "{query}");
    }
}

#[test]
fn explain_changes_nothing_and_profile_does() {
    let database = ring();
    let count = || ask(&database, "MATCH (n) RETURN count(n)");
    let merge = "UNWIND [99, 100, 101] AS i MERGE (p:Person {id: i})";
    let texts = |query: &str| -> Vec<String> {
        let steps = steps(&database, query).into_iter();
        steps.map(|(text, _)| text).collect()
    };
    let expected = [
        "Make a row for each item of a list",
        "Read every (p:Person), test 1 condition",
        "Create (p:Person) if nothing was found",
    ];
    assert_eq!(texts(&format!("EXPLAIN {merge}")), expected);
    assert_eq!(count(), 100.into());
    let is = |text: &str, rows| (text.to_owned(), rows);
    assert_eq!(
        steps(&database, &format!("PROFILE {merge}")),
        [
            is(expected[0], vec![-1, 3]),
            is(expected[1], vec![100, 1]),
            is(expected[2], vec![-1, 3]),
        ]
    );
    assert_eq!(count(), 102.into());

    // In a transaction, it sees what was changed before.
    let mut transaction = database.begin().unwrap();
    transaction.run("CREATE (:New)").unwrap();
    let answer = transaction.run("PROFILE MATCH (n:New) DELETE n").unwrap();
    assert_eq!(answer.rows[0][2], 1.into());
    drop(transaction);
    assert_eq!(count(), 102.into());

    // The mistakes are those of the query.
    let code = |query: &str| refusal(&database, query).1;
    assert_eq!(code("EXPLAIN MATCH (n) RETURN x"), "UndefinedVariable");
    assert_eq!(code("EXPLAIN RETURN $x"), "MissingParameter");
    assert_eq!(code("PROFILE RETURN 1 / 0"), "DivisionByZero");
    assert_eq!(code("EXPLAIN SHOW INDEXES"), "UnexpectedSyntax");
}

#[test]
fn profile_counts_the_rows_after_each_step() {
    let database = ring();
    let rows = |query: &str| -> Vec<i64> {
        let steps = steps(&database, &format!("PROFILE {query}")).into_iter();
        steps.map(|(_, numbers)| numbers[1]).collect()
    };
    for (query, expected) in [
        // 10 people of age 3, 2 friends each, of whom one has the age 4.
        (
            "MATCH (a:Person {age: 3})-[:KNOWS]->(b)-[:KNOWS]->(c) WHERE b.age = 4 RETURN c",
            &[10, 10, 20, 20][..],
        ),
        // What is only counted has no rows on the way.
        (
            "MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) RETURN count(*)",
            &[100, -1, 400, 1, 1],
        ),
        ("MATCH (a:Person) RETURN count(a)", &[100, 1, 1]),
        (
            "MATCH (a:Person)-[:KNOWS]->(b) RETURN b.age, count(*)",
            &[100, 200, 10, 10],
        ),
        (
            "MATCH (a:Person) WHERE a.id < 5 OPTIONAL MATCH (a)-[:KNOWS]->(b {id: 3}) RETURN b",
            &[5, 2, 5, 5],
        ),
        (
            "UNWIND [1, 1, 2, 3] AS i WITH DISTINCT i WHERE i > 1 RETURN i SKIP 1 LIMIT 5",
            &[4, 4, 3, 2, 2, 1, 1],
        ),
        (
            "MATCH p = ({id: 1})-[:KNOWS*1..2]->() WHERE length(p) = 2 RETURN p",
            &[1, 6, 4, 4],
        ),
        ("RETURN 1 AS x UNION ALL RETURN 1 AS x", &[1, -1, 1, 2]),
        ("RETURN 1 AS x UNION RETURN 1 AS x", &[1, -1, 1, 1]),
        // The second search never starts.
        (
            "MATCH (a:Person {id: -1}) MATCH (b:Person) RETURN b",
            &[0, 0, 0],
        ),
    ] {
        assert_eq!(rows(query), expected, "{query}");
    }

    // With an index it stops early, or finds out that it is of no use.
    let index = "CREATE INDEX FOR (p:Person) ON (p.id)";
    database.run(index).unwrap();
    let query = "MATCH (p:Person) RETURN p.id ORDER BY p.id LIMIT 3";
    assert_eq!(rows(query), [3, 3, 3, 3]);
    let query = "MATCH (p:Person) WHERE p.age = 9 RETURN p.id ORDER BY p.id LIMIT 3";
    assert_eq!(rows(query), [10, 10, 10, 3]);
}

#[test]
fn a_database_that_is_read_only_never_changes() {
    let folder = Folder::new();
    let path = folder.0.join("graph.db");
    let is_missing = Database::open_read_only(&path);
    assert!(matches!(is_missing, Err(Error::Storage(_))));
    assert_eq!(folder.files(), Vec::<String>::new());

    let writer = Database::open(&path).unwrap();
    writer.run("CREATE INDEX FOR (a:A) ON (a.i)").unwrap();
    writer.run("CREATE (:A {i: 1})-[:R]->(:B)").unwrap();
    assert!(Database::open_read_only(&path).is_err());
    drop(writer);

    let before = fs::read(&path).unwrap();
    let mut database = Database::open_read_only(&path).unwrap();
    let other = Database::open_read_only(&path).unwrap();
    assert!(Database::open(&path).is_err());
    let count = "MATCH (a:A {i: 1})-->(b) RETURN count(b)";
    for query in [
        "CREATE (:A)",
        "MATCH (a:A) SET a.i = 2",
        "MERGE (:A {i: 1})",
        "PROFILE MATCH (n) DETACH DELETE n",
        "CREATE INDEX FOR (b:B) ON (b.i)",
        "DROP INDEX IF EXISTS FOR (b:B) ON (b.i)",
    ] {
        let answer = database.run(query);
        assert!(matches!(answer, Err(Error::ReadOnly)), "{query}");
        assert_eq!(ask(&database, count), 1.into(), "{query}");
    }
    assert!(matches!(database.begin(), Err(Error::ReadOnly)));
    assert!(matches!(database.check(), Err(Error::ReadOnly)));
    assert!(matches!(database.compact(), Err(Error::ReadOnly)));
    for query in ["EXPLAIN CREATE (:A)", "SHOW INDEXES"] {
        assert_eq!(database.run(query).unwrap().rows.len(), 1, "{query}");
    }
    let copy = folder.0.join("copy.db");
    other.back_up(&copy).unwrap();
    assert_eq!(ask(&Database::open(&copy).unwrap(), count), 1.into());
    drop((database, other));
    assert!(fs::read(&path).unwrap() == before);

    fs::write(&path, "text").unwrap();
    let is_other = Database::open_read_only(&path);
    assert!(matches!(is_other, Err(Error::NotDugum)));
}

#[test]
fn a_query_can_be_stopped() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let database = Database::in_memory().unwrap();
    let run = |stop: &AtomicBool, query: &str| match database.run_until(
        stop,
        Limits::default(),
        query,
        &Parameters::new(),
    ) {
        Err(Error::Query(error)) => Err((error.kind, error.code)),
        answer => Ok(answer.unwrap().rows.len()),
    };
    let stop = AtomicBool::new(false);
    assert_eq!(
        run(&stop, "UNWIND range(1, 500) AS i CREATE (:N) RETURN i"),
        Ok(500)
    );
    let stopped = Err((ErrorKind::Stopped, "Stopped"));
    for query in [
        "UNWIND range(1, 1000000) AS i UNWIND range(1, 1000000) AS j RETURN count(j)",
        "MATCH (a:N), (b:N), (c:N), (d:N) RETURN count(a.i + b.i + c.i + d.i)",
        "UNWIND range(1, 1000000) AS i UNWIND range(1, 1000000) AS j CREATE (:M)",
    ] {
        stop.store(false, Ordering::Relaxed);
        let answer = std::thread::scope(|scope| {
            let running = scope.spawn(|| run(&stop, query));
            std::thread::sleep(std::time::Duration::from_millis(30));
            assert!(!running.is_finished(), "{query}");
            stop.store(true, Ordering::Relaxed);
            running.join().unwrap()
        });
        assert_eq!(answer, stopped, "{query}");
    }
    // Also a short one, if it has not begun.
    assert_eq!(run(&stop, "CREATE (:M)"), stopped);
    assert_eq!(ask(&database, "MATCH (n) RETURN count(n)"), 500.into());
}

#[cfg(feature = "cli")]
#[test]
fn the_program_can_read_only() {
    let folder = Folder::new();
    let path = folder.0.join("graph.db");
    let run = |query: &str, more: &[&str]| {
        let mut arguments = vec![path.as_os_str(), query.as_ref()];
        arguments.extend(more.iter().map(std::ffi::OsStr::new));
        program(&arguments, "")
    };
    let (good, _, errors) = run("RETURN 1", &["--read-only"]);
    assert!(!good && errors.contains("there is no file"), "{errors}");
    assert_eq!(folder.files(), Vec::<String>::new());
    let ok = |shown: &str| (true, shown.to_owned(), String::new());
    assert_eq!(run("CREATE (:A)", &[]), ok(""));
    let (good, _, errors) = run("CREATE (:A)", &["--read-only"]);
    assert!(!good && errors.contains("read only"), "{errors}");
    let count = "MATCH (a:A) RETURN count(a) AS n";
    assert_eq!(run(count, &["--read-only"]), ok("n\n1\n"));
}

#[cfg(feature = "cli")]
#[test]
fn the_program_makes_backups() {
    let folder = Folder::new();
    let [path, to] = ["graph.db", "backup.db"].map(|name| folder.0.join(name));
    let [file, copy] = [&path, &to].map(|path| path.as_os_str());
    let backup = || program(&["backup".as_ref(), file, copy], "");
    let (good, _, errors) = backup();
    assert!(!good && errors.contains("there is no file"), "{errors}");
    assert_eq!(folder.files(), Vec::<String>::new());

    let ok = |shown: &str| (true, shown.to_owned(), String::new());
    assert_eq!(program(&[file, "CREATE (:A)".as_ref()], ""), ok(""));
    assert_eq!(backup(), ok(""));
    let count = "MATCH (a:A) RETURN count(a) AS n";
    assert_eq!(program(&[copy, count.as_ref()], ""), ok("n\n1\n"));
    let (good, _, errors) = backup();
    assert!(!good && errors.contains("already a file"), "{errors}");
}

#[cfg(feature = "cli")]
#[test]
fn the_program_reads_and_writes_csv() {
    let folder = Folder::new();
    let [path, people] = ["graph.db", "people.csv"].map(|name| folder.0.join(name));
    let [file, csv] = [&path, &people].map(|path| path.as_os_str());
    let import = |csv, query: &str, more: &[&str], input: &str| {
        let mut arguments = vec!["import".as_ref(), file, csv, query.as_ref()];
        arguments.extend(more.iter().map(std::ffi::OsStr::new));
        program(&arguments, input)
    };
    let failed = |words: &str, (good, shown, errors): (bool, String, String)| {
        assert!(!good && shown.is_empty(), "{shown}");
        assert!(errors.contains(words), "{errors}");
    };
    let ok = |shown: &str| (true, shown.to_owned(), String::new());
    let create = "CREATE (:Person {name: row.name, born: toInteger(row.born)})";
    failed("could not open", import(csv, create, &[], ""));
    assert!(!path.exists());

    let text = "name,born\n\"Ada \"\"A\"\", L\",1815\nCharles,\n";
    fs::write(&people, text).unwrap();
    assert_eq!(import(csv, create, &[], ""), ok("Imported 2 rows\n"));
    let query = "MATCH (p:Person) RETURN p.name AS name, p.born AS born ORDER BY name";
    let export = || program(&[file, query.as_ref(), "--csv".as_ref()], "");
    assert_eq!(export(), ok(text));

    // From the input, with another separator.
    let set = "MATCH (p:Person {name: row.who}) SET p.born = toInteger(row.year)";
    let input = "who\tyear\nCharles\t1791\n";
    let answer = import("-".as_ref(), set, &["--separator", "tab"], input);
    assert_eq!(answer, ok("Imported 1 rows\n"));
    let all = text.replace("Charles,", "Charles,1791");
    assert_eq!(export(), ok(&all));

    // Either all rows or none.
    let input = "name,born\nGrace,1906\nAlan,1912\n";
    let wrong =
        "CREATE (:Person {name: row.name})\nWITH row RETURN 1 / (toInteger(row.born) - 1912)";
    let answer = import("-".as_ref(), wrong, &[], input);
    failed("-, line 3: ", answer);
    let input = "name,born\nGrace,1906\nAlan\n";
    failed(
        "-, line 3: it has 1 values",
        import("-".as_ref(), create, &[], input),
    );
    // The place of a mistake is the one in the query of the user.
    let answer = import("-".as_ref(), "RETURN 1,\n  x", &[], input);
    failed("at line 2, column 3", answer);
    assert_eq!(export(), ok(&all));
    for separator in ["\"", "ab", "ş"] {
        let answer = import(csv, create, &["--separator", separator], "");
        failed("--separator", answer);
    }
}

#[test]
fn a_long_list_is_not_copied_for_each_row() {
    let database = Database::in_memory().unwrap();
    let list = Value::List((0..40_000).map(|i| format!("item {i}").into()).collect());
    let short = ("short".to_owned(), Value::from(1));
    let map = Value::Map([("list".to_owned(), list.clone()), short].into());
    let parameters = Parameters::from([("list".to_owned(), list), ("map".to_owned(), map)]);
    let mut limits = Limits::default();
    // With copies, each takes minutes.
    limits.time = Some(std::time::Duration::from_secs(15));
    for query in [
        "WITH $list AS list UNWIND list AS x RETURN count(x)",
        "WITH $list AS list UNWIND list AS x WITH x WHERE x <> '' RETURN count(x)",
        "WITH $list AS list UNWIND list AS x WITH x ORDER BY x RETURN count(x)",
        // Here something reads the list later.
        "WITH $list AS list UNWIND list AS x WITH x, size(list) AS n RETURN count(x)",
        "WITH $list AS list UNWIND list AS x WITH x, list WHERE list[0] <> x OR true RETURN count(x)",
        "WITH $list AS list UNWIND list AS x WITH x, list ORDER BY x RETURN count(head(list))",
        "WITH $list AS list UNWIND list AS x WITH DISTINCT x, list RETURN count(list)",
        "WITH $list AS list UNWIND list AS x WITH list, count(x) AS n RETURN n",
        "WITH $list AS list UNWIND list AS x WITH list, 1 AS one, count(x) AS n RETURN n",
        "WITH $list AS list UNWIND list AS x RETURN count(list[1..3])",
        "WITH $list AS list UNWIND list AS x WITH x, list
         WHERE NOT EXISTS { MATCH (n) WHERE n.t = list[0] } RETURN count(x)",
        "UNWIND range(1, 40000) AS i WITH i WHERE 'item 0' IN $list RETURN count(i)",
        "UNWIND range(1, 40000) AS i WITH i WHERE $list[0] = 'item 0' RETURN count(i)",
        "UNWIND range(1, 40000) AS i WITH i WHERE $map.short = 1 RETURN count(i)",
    ] {
        let answer = database.run_within(limits, query, &parameters);
        let answer = answer.unwrap_or_else(|error| panic!("{query}: {error}"));
        assert_eq!(answer.rows, [[Value::from(40_000)]], "{query}");
    }
}

#[test]
fn a_list_can_be_read_after_it_was_unwound() {
    let database = Database::in_memory().unwrap();
    database.run("CREATE (:N {i: 2})").unwrap();
    for (query, expected) in [
        ("UNWIND l AS x RETURN collect(x + size(l))", "[3, 4]"),
        (
            "UNWIND l AS x RETURN collect([x, l])",
            "[[1, [1, 2]], [2, [1, 2]]]",
        ),
        ("UNWIND l AS x WITH * RETURN collect(l)", "[[1, 2], [1, 2]]"),
        (
            "UNWIND l AS x UNWIND l AS y RETURN collect(x + y)",
            "[2, 3, 3, 4]",
        ),
        (
            "UNWIND l AS x WITH x ORDER BY l[2 - x] RETURN collect(x)",
            "[2, 1]",
        ),
        (
            "UNWIND l AS x WITH x AS y WHERE size(l) = 2 RETURN collect(y)",
            "[1, 2]",
        ),
        (
            "UNWIND l AS x WITH max(x) AS m, l RETURN [m, l]",
            "[2, [1, 2]]",
        ),
        (
            "UNWIND l AS x MATCH (n {i: l[1]}) RETURN collect(n.i)",
            "[2, 2]",
        ),
        (
            "UNWIND l AS x WITH x WHERE EXISTS { MATCH (n) WHERE n.i IN l } RETURN collect(x)",
            "[1, 2]",
        ),
        (
            "UNWIND l AS x WITH x WHERE EXISTS { WITH 1 AS a RETURN a } RETURN collect(x)",
            "[1, 2]",
        ),
        ("UNWIND l AS x RETURN collect([l IN [x] | l])", "[[1], [2]]"),
        (
            "UNWIND l AS x WITH x AS l UNWIND l AS x RETURN collect([x, l])",
            "[[1, 1], [2, 2]]",
        ),
        (
            "UNWIND l AS x MERGE (m:M {i: x}) SET m.l = l RETURN collect(m.l)",
            "[[1, 2], [1, 2]]",
        ),
    ] {
        let query = format!("WITH [1, 2] AS l {query}");
        assert_eq!(ask(&database, &query).to_string(), expected, "{query}");
    }
}

#[test]
fn a_query_stops_when_it_needs_too_much_memory() {
    let database = Database::in_memory().unwrap();
    database
        .run("CREATE (hub:Hub) WITH hub UNWIND range(1, 300) AS i CREATE (hub)-[:R]->(:N {i: i})")
        .unwrap();
    let text = Value::from("a".repeat(1000));
    let parameters = Parameters::from([("t".to_owned(), text.clone())]);
    database
        .run_with("CREATE (:Big {t: $t})", &parameters)
        .unwrap();
    let doubled = |start: &str, step: &str| {
        let steps = format!(" WITH {step} AS x").repeat(40);
        format!("WITH {start} AS x{steps} RETURN 1")
    };
    // Values that are in memory at once, each of them small enough.
    let names: Vec<_> = (0..28).map(|i| format!("UNWIND [x] AS a{i}")).collect();
    let unwound = format!(
        "WITH replace($t, 'a', 'aaaaaaaaaa') AS x {} RETURN 1",
        names.join(" ")
    );
    let nested = ["[replace($t, 'a', 'aaaaaa'), "; 45].concat() + "1" + &"]".repeat(45);
    let nested = format!("RETURN size({nested})");
    let limits = |memory| {
        let mut limits = Limits::default();
        limits.memory = Some(memory);
        limits
    };
    for query in [
        // A value that grows.
        &doubled("'a'", "x + x"),
        &doubled("[1]", "x + x"),
        &doubled("$t", "[x, x]"),
        &doubled("$t", "{a: x, b: x}"),
        &doubled("$t", "[i IN [1, 2] | x]"),
        "RETURN size(replace($t, 'a', $t))",
        "RETURN size(replace($t, '', $t))",
        "RETURN size(split(replace($t, 'a', 'aaaaaaaaaaaaaaaaaaaa'), ''))",
        "RETURN size(range(1, 9000000))",
        "RETURN size([i IN range(1, 1000) | $t])",
        "MATCH (h:Hub) RETURN size([(h)-->(n) | $t])",
        // Rows that it keeps.
        "UNWIND range(1, 300) AS i RETURN $t",
        "UNWIND range(1, 300) AS i RETURN DISTINCT $t + i",
        "UNWIND range(1, 300) AS i WITH i ORDER BY $t + i RETURN count(i)",
        "UNWIND range(1, 300) AS i WITH $t + i AS key, count(*) AS n RETURN count(key)",
        "UNWIND range(1, 300) AS i RETURN size(collect($t))",
        "UNWIND range(1, 300) AS i RETURN count(DISTINCT $t + i)",
        "UNWIND range(1, 300) AS i WITH i, max($t) AS most RETURN count(most)",
        "UNWIND range(1, 300) AS i WITH i, min($t) AS least RETURN count(least)",
        "UNWIND range(1, 300) AS i WITH i, $t AS t MERGE (n:Hub) RETURN count(t)",
        &unwound,
        &vec!["RETURN $t + $t + $t AS x"; 90].join(" UNION ALL "),
        &nested,
        "RETURN size([i IN range(1, 500) | {a: i}])",
        // Only the answer has the properties of a node.
        "MATCH (n:Big) UNWIND range(1, 300) AS i RETURN n",
        "MATCH (n:Big) RETURN [i IN range(1, 300) | n] AS l",
        // Rows share a long list, and the answer has it for each of them.
        "WITH range(1, 300) AS l UNWIND l AS i RETURN i, l ORDER BY -i",
    ] {
        match database.run_within(limits(200_000), query, &parameters) {
            Err(Error::Query(error)) => assert_eq!(error.code, "MemoryLimit", "{query}"),
            other => panic!("{query}: {other:?}"),
        }
    }
    // What is gone does not count any more.
    for query in [
        "UNWIND range(1, 300) AS i WITH i, $t AS t RETURN count(t)",
        "WITH range(1, 100) AS l UNWIND l AS i WITH i, l ORDER BY -i RETURN max(size(l)) + 200",
        "UNWIND range(1, 300) AS i WITH i WHERE EXISTS { UNWIND [$t] AS t RETURN t } RETURN count(i)",
        "UNWIND range(1, 300) AS i WITH i ORDER BY i WITH i ORDER BY -i WITH i ORDER BY i \
         WITH i ORDER BY -i WITH i ORDER BY i WITH i ORDER BY -i RETURN count(i)",
        "UNWIND range(1, 300) AS i MERGE (n:N {i: i}) MERGE (m:N {i: i}) RETURN count(n)",
        "UNWIND range(1, 300) AS i WITH i, $t + toString(i + 100) AS t RETURN toInteger(right(max(t), 3)) - 100",
        "UNWIND range(1, 300) AS i WITH i, $t + toString(401 - i) AS t RETURN toInteger(right(min(t), 3)) + 199",
    ] {
        let answer = database.run_within(limits(120_000), query, &parameters);
        let answer = answer.unwrap_or_else(|error| panic!("{query}: {error}"));
        assert_eq!(answer.rows, [[Value::from(300)]], "{query}");
    }
}
