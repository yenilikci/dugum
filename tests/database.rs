//! What the TCK does not cover: files, transactions, threads, procedures and the
//! functions that it never calls.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, fs, process, thread};

use dugum::{Database, Date, DateTime, Duration, Error, ErrorKind, Parameters, Value};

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
                format!("MATCH (n:A) WHERE {value} <= n.x RETURN n"),
                format!("MATCH (n:A) WHERE n.x > {value} AND n.x <= {other} RETURN n"),
                format!("MATCH (n:A) WHERE {value} > n.x >= {other} RETURN n"),
                format!("MATCH (n:A) WHERE n.x IN [{value}, {other}, 1, 1.0] RETURN n"),
                format!("MATCH (a:A)-[r]->(b:B) WHERE b.x >= {value} RETURN a, r, b"),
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
                    ask(database, &count) != Value::from(*steps)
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
