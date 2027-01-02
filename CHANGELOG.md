# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.1] - 2027-01-02

### Fixed

- With a limit for memory, as in `dugum serve`, a query may sort or keep rows that share a long list. It was refused, as if each row had its own copy.

## [0.4.0] - 2027-01-02

### Added

- `Limits::memory` stops a query whose rows or single values take too many bytes. `dugum serve` allows 512 MiB. Before, a short query that doubles a text again and again could use up all memory.

### Fixed

- Rows no longer have a copy each of a long list: `UNWIND` copied the whole list for each of its items. `x IN $list`, `list[i]`, `list[a..b]`, `$map.key` and functions such as `size(list)` no longer copy the list or map first. Long lists took far too long.

## [0.3.1] - 2026-12-31

### Fixed

- In the graph of `dugum serve`, a double click did not show the neighbors of a node when opening its details moved the graph.
- Long queries were refused with `Not supported` when dugum was built for WebAssembly, which has no threads.

## [0.3.0] - 2026-12-30

### Added

- `EXPLAIN` shows the steps of a query and whether it uses an index, and `PROFILE` also how many rows each step left.
- `Database::open_read_only` and the option `--read-only` refuse every change. Any number of processes can read a file like this at the same time.
- `Database::run_until` stops a query when another thread asks for it. The page of `dugum serve` has a button for that, and closing the page stops its queries too.

### Changed

- `dugum backup` also copies a file that other programs have open to read only.
- How many nodes and relationships there are, all or by label or type, is stored and no longer counted by each query. A file of an older release is counted once when it is opened to write.
- Graphs that are larger than the memory for them: many new relationships in one transaction are stored in longer runs, and counting paths reads the relationships of the last step only once.
- The page of `dugum serve` shows what it knows while a large graph is still being counted.

### Fixed

- The page of `dugum serve` called a large database empty until everything was counted.
- A double click on a node says so if the graph has no room for the neighbors.

## [0.2.0] - 2026-12-30

### Added

- `dugum serve` opens a page in the browser to write queries and to see the results as a graph and a table.
- `dugum backup` and `Database::back_up` copy a database into a new file, also while others read and write it.
- `dugum import` runs a query for each row of a CSV file, and `--csv` shows a result as CSV.
- `Database::run_within` and `Limits` stop a query that takes too long or keeps too many rows.

## [0.1.0] - 2026-12-29

The first release.

### Added

- A property graph in one file, with a transaction for each query or for several together.
- openCypher queries, including dates, times, durations and `CALL`.
- Indexes on the properties of nodes, and constraints that keep values unique.
- The `dugum` program, which runs queries, checks a file for damage and makes it smaller.

[Unreleased]: https://github.com/yenilikci/dugum/compare/v0.4.1...HEAD
[0.4.1]: https://github.com/yenilikci/dugum/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/yenilikci/dugum/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/yenilikci/dugum/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/yenilikci/dugum/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/yenilikci/dugum/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/yenilikci/dugum/releases/tag/v0.1.0
