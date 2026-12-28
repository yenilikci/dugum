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
                supported: 1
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
