# dugum

[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

**Ties that hold.**

An embedded graph database: a property graph in one file, asked with openCypher queries. It needs no server. Use it as a Rust library or from the command line.

[Try it in your browser](https://yenilikci.github.io/dugum/): the page runs dugum itself.

- **One file.** Every query is a transaction. Its changes are on the disk when the call returns, and after an error none of them are. Several queries can share one transaction.
- **openCypher.** dugum passes all 3897 scenarios of the [openCypher TCK](https://github.com/opencypher/openCypher/tree/main/tck), counted with every example. The test suite runs them each time.
- **Tested against power cuts.** A test cuts the power of a simulated disk at every disk operation, also in the middle of a write, and checks that no confirmed transaction is lost.

## Install

```sh
cargo install --locked dugum
```

As a library, without the command-line program:

```sh
cargo add dugum --no-default-features
```

## Command line

```sh
dugum people.db "CREATE (:Person {name: 'Ada'})-[:KNOWS]->(:Person {name: 'Charles'})"
dugum people.db "MATCH (a:Person)-[:KNOWS]->(b) RETURN a.name, b.name"
# a.name  b.name
# 'Ada'   'Charles'

dugum people.db < queries.cypher   # queries with a `;` after each
dugum people.db --check            # looks for damage
dugum people.db --compact          # makes the file smaller
dugum people.db --read-only        # refuses queries that change something
dugum backup people.db copy.db     # copies the database into a new file
```

The columns have tabs between them. A file with queries stops at the first error; the queries before it stay done.

A copy is a database like any other. To go back to it, use it in place of the first file. The program cannot copy a file that another process has open to write, such as `dugum serve` without `--read-only`; a program that uses the library can copy its own database at any time with `Database::back_up`.

### CSV

```sh
dugum import people.db people.csv 'CREATE (:Person {name: row.name, born: toInteger(row.born)})'
dugum import people.db knows.csv 'MATCH (a:Person {name: row.from}), (b:Person {name: row.to}) CREATE (a)-[:KNOWS]->(b)'
dugum people.db "MATCH (p:Person) RETURN p.name AS name, p.born AS born" --csv > people.csv
```

The first line of the file names the columns. The query runs once for each other line, and `row` has its values: always text, or null where there is nothing between the separators. Either all rows are imported or none. `--separator` takes another character, or `tab`, and `-` reads from the input. Before you import relationships, make an index for what the query looks up.

## In the browser

```sh
dugum serve people.db
# people.db is at http://127.0.0.1:7171
```

The page has an editor with suggestions from your data, and shows each result as a graph, a table or both. Select something in one and it is marked in the other. A double click on a node shows its neighbors. Results can be saved as CSV, JSON or PNG. It works with the keyboard alone, on a phone-sized screen, and in light and dark. The settings hold the theme, the sizes of texts and graphs, and whether queries are kept.

- Only this computer can reach it, and other web pages cannot. There is no login: whoever uses this computer can read and change the data while it runs. With `--read-only`, nobody can change it.
- A query stops after 30 seconds, or after `--timeout`, and when it keeps more than 2,000,000 rows. A button stops it earlier, and so does closing the page.
- The table shows the first 5,000 rows and the graph the first 1,500 nodes, or fewer if the settings say so. The page says so when there are more.
- `--port` chooses another port. For a database with the name `serve`, `backup` or `import`, write `./serve`.

The page is part of the program. The library does not contain it.

## Library

```rust
use dugum::{Database, Parameters, Value};

let database = Database::open("people.db")?;
let parameters = Parameters::from([("name".to_owned(), Value::from("Ada"))]);
let answer = database.run_with(
    "MATCH (:Person {name: $name})-[:KNOWS]->(friend) RETURN friend.name",
    &parameters,
)?;
for row in &answer.rows {
    println!("{}", row[0]);
}
```

Queries that belong together go into one transaction. Without the `commit`, or after an error, none of their changes stay:

```rust
let mut transaction = database.begin()?;
transaction.run("MATCH (p:Person {name: 'Ada'}) SET p.points = p.points - 5")?;
transaction.run("MATCH (p:Person {name: 'Charles'}) SET p.points = p.points + 5")?;
transaction.commit()?;
```

This is also the fast way to make many small changes, as only the commit waits for the disk. For millions of relationships, put millions into each transaction: once a graph is larger than the memory, each one touches most of the file.

Pass values from outside as parameters, never as part of the text. `Database::run_within` stops a query that takes too long, keeps too many rows or needs too much memory, and `Database::run_until` also when another thread asks for it. `Database::open_read_only` opens a file that nothing may change. `Database::add_procedure` lets queries `CALL` your own Rust code.

## Indexes

Without an index, `MATCH (p:Person {id: 7})` reads every `Person`. With one, it goes straight to the right nodes:

```cypher
CREATE INDEX FOR (p:Person) ON (p.name);
CREATE CONSTRAINT IF NOT EXISTS FOR (p:Person) REQUIRE (p.id) IS UNIQUE;
SHOW INDEXES;
DROP INDEX IF EXISTS FOR (p:Person) ON (p.name);
```

A constraint is an index that also refuses a second node with the same value. It is checked at the end of each query. openCypher has no commands for indexes; these are the ones of Neo4j, without names.

## Why is a query slow?

`EXPLAIN` before a query shows its steps without running it, and so whether it uses an index:

```cypher
EXPLAIN MATCH (p:Person {id: 7})-[:KNOWS]->(f) RETURN f.name;
// step                                       estimate
// 'Read every (p:Person), test 1 condition'  1000
// 'Follow (p)-[:KNOWS]->(f)'                 null
// 'Compute 1 value'                          null
```

With an index on `id`, the first step is `Look up (p:Person) by id in its index`. `estimate` is about how many nodes a search starts from.

`PROFILE` runs the query, **also its changes**, and shows the steps instead of the result. The column `rows` has how many rows were left after each step. It is null where dugum only counted relationships and made no rows.

- Both need the parameters of the query, as the best way can depend on them.
- `EXPLAIN` shows the way for the graph as it is now. A query that changes the graph can go on in another way. With `ORDER BY` and `LIMIT`, a query can also find out on its way that an index is of no use; `PROFILE` shows what it did.
- Patterns inside of expressions, such as `EXISTS { ... }`, are not shown, and neither is the time of each step.

## Limits

- An index helps with `=`, `{id: 7}`, `<`, `<=`, `>`, `>=`, `IN` and `STARTS WITH`. `ENDS WITH` and `CONTAINS` read every node with the label.
- An index also finds the first rows of `ORDER BY p.name LIMIT 10`, if `p` is from the first `MATCH` of a query that starts with it. With `DESC`, nodes without a value come first, so every `Person` needs a name, or the query a condition such as `p.name < 'M'`. Without a limit, all rows are sorted.
- Relationships have no property index.
- One process can have the file open at a time, or any number of them if all only read. In a process, any number of threads can read while one writes.
- The file grows in large steps and keeps the space of what was deleted. `--compact` or `Database::compact` gives it back.
- The result of a query is kept in memory as a whole.
- An open database keeps some of what it has read in memory: up to about 32 MB of relationships, as much of nodes, 64 MB of labels and numbers of relationships, and up to 65,536 values that were looked up in an index. Queries that run at the same time do not share it. A query that creates or deletes something, or changes labels, empties it; one that sets a property takes out only that node and what was looked up in an index.
- `reduce` and regular expressions (`=~`) are missing; the TCK does not cover them.
- Very long queries are refused: at most 1000 clauses that read, and expressions nested 100 deep, or 250 deep in all clauses together. Clauses that only add or change data have no limit.
- The power cuts are simulated. A disk that says it has saved data when it has not can still lose it.
- There is no network protocol yet: `dugum serve` is only for its own page.
- Neither a time limit nor a stop can end your own procedures, the making of an index, or the commit at the end of a query.

## Development

Requires [rustup](https://rustup.rs). The toolchain version comes from `rust-toolchain.toml`.

```sh
cargo fmt --all
scripts/check.sh   # every check; it says what to install if a tool is missing
```

On Windows, run the script from Git Bash. See [CONTRIBUTING.md](CONTRIBUTING.md) for the workflow.

## Security

Please report vulnerabilities privately, as described in [SECURITY.md](SECURITY.md).

## License

The files in `tests/tck` come from the openCypher project, under the Apache License 2.0. See [their notice](tests/tck/NOTICE).

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
