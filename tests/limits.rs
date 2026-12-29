//! No query may overflow the stack, because that ends the whole program.

use std::thread;

use dugum::Database;

/// Runs a query on a small stack, as a host program might, and also shows, copies and
/// compares the result there. Returns whether the query was accepted.
fn survives(query: &str) -> bool {
    thread::scope(|scope| {
        let run = || {
            let database = Database::in_memory().unwrap();
            database.run("CREATE (:N)-[:R]->(:N)").unwrap();
            if database.run(query).is_err() {
                return false;
            }
            // Its plan is ready now, which is another way to choose the stack.
            let answer = database.run(query).unwrap();
            assert_eq!(answer.clone(), answer);
            answer
                .rows
                .iter()
                .flatten()
                .for_each(|value| drop(value.to_string()));
            true
        };
        let small = thread::Builder::new().stack_size(1 << 20);
        small.spawn_scoped(scope, run).unwrap().join().unwrap()
    })
}

/// A query made of `start`, `count` times `open`, `middle`, as often `close`, and `end`.
fn nest(count: usize, [start, open, middle, close, end]: [&str; 5]) -> String {
    [
        start,
        &open.repeat(count),
        middle,
        &close.repeat(count),
        end,
    ]
    .concat()
}

#[test]
fn deeply_nested_queries_are_answered_or_refused() {
    for parts in [
        ["RETURN ", "(", "1", ")", ""],
        ["RETURN ", "[", "", "]", ""],
        ["RETURN ", "{a: ", "1", "}", ""],
        ["RETURN ", "abs(", "1", ")", ""],
        ["RETURN ", "[1][", "0", "]", ""],
        ["RETURN ", "CASE WHEN true THEN ", "1", " END", ""],
        ["RETURN ", "[x IN [1] | ", "1", "]", ""],
        ["RETURN ", "all(x IN [1] WHERE ", "true", ")", ""],
        [
            "MATCH (n) RETURN ",
            "EXISTS { MATCH (n) WHERE ",
            "true",
            " }",
            "",
        ],
        ["MATCH (n) RETURN ", "[(n)--() | ", "1", "]", ""],
        ["MATCH (n) WHERE ", "(NOT ", "(n)--()", ")", " RETURN n"],
        [
            "MATCH (n) WHERE ",
            "(false OR ",
            "(n)--()",
            ")",
            " RETURN n",
        ],
    ] {
        assert!(survives(&nest(45, parts)), "{parts:?} is refused too early");
        // Close to the limit, whichever side of it.
        survives(&nest(95, parts));
        assert!(!survives(&nest(50_000, parts)), "{parts:?}");
    }
    // Without a closing bracket, a query is short for its depth.
    for count in [39, 40, 41, 90, 50_000] {
        assert!(!survives(&format!("RETURN {}", "[".repeat(count))));
    }
}

#[test]
fn long_chains_of_operators_are_answered_or_refused() {
    for parts in [
        ["RETURN 1", " + 1", "", "", ""],
        ["RETURN 'a'", " + 'a'", "", "", ""],
        ["RETURN 2", " ^ 1", "", "", ""],
        ["MATCH (n) WHERE true", " AND true", "", "", " RETURN n"],
        ["RETURN false", " OR false", "", "", ""],
        ["RETURN ", "NOT ", "true", "", ""],
        ["RETURN 1", " IS NULL", "", "", ""],
        ["MATCH (n) RETURN n", ".a", "", "", ""],
        ["RETURN null", "[0]", "", "", ""],
    ] {
        assert!(
            survives(&nest(900, parts)),
            "{parts:?} is refused too early"
        );
        assert!(!survives(&nest(50_000, parts)), "{parts:?}");
    }
    // Each level of nesting has a chain of its own here, which adds up.
    let chain = " + 1".repeat(10);
    assert!(survives(&nest(
        90,
        ["RETURN ", "(", "1", &format!("{chain})"), ""]
    )));
    let chain = " + 1".repeat(900);
    assert!(!survives(&nest(
        90,
        ["RETURN ", "(", "1", &format!("{chain})"), ""]
    )));
    // These do not depend on each other, so there can be any number of them.
    assert!(survives(&nest(
        5000,
        ["RETURN [0", ", 1 + 1 + 1", "]", "", ""]
    )));
}

#[test]
fn queries_with_many_clauses_are_answered_or_refused() {
    for parts in [
        ["", "WITH 1 AS a ", "RETURN a", "", ""],
        ["", "WITH 1 AS a WHERE a = 1 ", "RETURN a", "", ""],
        ["", "UNWIND [1] AS a WITH 1 AS b ", "RETURN b", "", ""],
        ["", "MATCH (:N)-->(n) WITH 1 AS a ", "RETURN a", "", ""],
        ["", "OPTIONAL MATCH (:Q) ", "RETURN 1", "", ""],
        ["MATCH (:N)-->()", ", (:N)-->()", " RETURN 1", "", ""],
        ["MATCH (n)-->() MATCH (n)", ", (n)", " RETURN 1", "", ""],
        ["", "MERGE (:M) WITH 1 AS a ", "RETURN a", "", ""],
        ["RETURN 1 AS a", " UNION RETURN 1 AS a", "", "", ""],
        // Puts the value of the clause before into a list.
        ["WITH 1 AS a ", "WITH [a] AS a ", "RETURN a", "", ""],
    ] {
        assert!(
            survives(&nest(240, parts)),
            "{parts:?} is refused too early"
        );
        assert!(!survives(&nest(20_000, parts)), "{parts:?}");
    }
    let lists = nest(90, ["WITH ", "[", "a", "]", " AS a "]);
    assert!(survives(&nest(
        2,
        ["WITH 1 AS a ", &lists, "RETURN a", "", ""]
    )));
    assert!(!survives(&nest(
        900,
        ["WITH 1 AS a ", &lists, "RETURN a", "", ""]
    )));
    // Queries that add data can be long.
    for parts in [
        ["", "CREATE (:X) ", "RETURN 1", "", ""],
        ["CREATE (:X)", ", (:X)-[:R]->(:X)", "", "", ""],
        ["CREATE (:X)", "-[:R]->()", "", "", ""],
        ["CREATE (a) ", "SET a.x = 1 ", "", "", ""],
    ] {
        assert!(survives(&nest(20_000, parts)), "{parts:?}");
    }
}
