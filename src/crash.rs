//! Cuts the power at every disk operation and checks what is left.
//!
//! The disk is simulated: a write counts only once a sync has finished. When the
//! power goes, each 512-byte sector written since the last sync is either there or
//! not, in any combination, which covers torn and reordered writes. What a real
//! disk does beyond that, such as lying about a sync, is not covered.
//!
//! The file starts out complete, as `Database::open` never shows a half-made one.

use std::cell::RefCell;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use redb::{BackendError, Builder, StorageBackend};

use crate::codec::{NodeRecord, RelationshipRecord};
use crate::database::Database;
use crate::error::{Result, storage};
use crate::store::{Direction, Graph, Index, Snapshot, prepare};
use crate::value::Value;

const SECTOR: usize = 512;

/// splitmix64: the same numbers on every machine.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % limit as u64).unwrap()
    }
}

#[derive(Debug)]
enum Change {
    Write(usize, Vec<u8>),
    Resize(usize),
}

#[derive(Debug, Default)]
struct State {
    /// What a reader sees now.
    current: Vec<u8>,
    /// What is certain to survive.
    durable: Vec<u8>,
    /// What was done since the last sync.
    pending: Vec<Change>,
    operations: usize,
    dies_at: Option<usize>,
}

#[derive(Debug, Clone, Default)]
struct Disk(Arc<Mutex<State>>);

impl Disk {
    fn new(image: Vec<u8>, dies_at: Option<usize>) -> Self {
        let state = State {
            current: image.clone(),
            durable: image,
            dies_at,
            ..State::default()
        };
        Self(Arc::new(Mutex::new(state)))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts a changing operation. False once the power is gone.
    fn powered(state: &mut State) -> bool {
        state.operations += 1;
        state.dies_at.is_none_or(|at| state.operations <= at)
    }

    /// What is on the disk after the power cut. `keep` is the share of the unsynced
    /// sectors that made it, in percent.
    fn after_power_cut(&self, random: &mut Random, keep: usize) -> Vec<u8> {
        let state = self.state();
        let mut image = state.durable.clone();
        for change in &state.pending {
            match change {
                Change::Resize(len) => {
                    if random.below(100) < keep {
                        image.resize(*len, 0);
                    }
                }
                Change::Write(offset, data) => {
                    let mut at = 0;
                    while at < data.len() {
                        let end = data.len().min(at + SECTOR - (offset + at) % SECTOR);
                        if random.below(100) < keep {
                            if image.len() < offset + end {
                                image.resize(offset + end, 0);
                            }
                            image[offset + at..offset + end].copy_from_slice(&data[at..end]);
                        }
                        at = end;
                    }
                }
            }
        }
        image
    }
}

fn no_power() -> BackendError {
    BackendError::Io(io::Error::other("the power is gone"))
}

impl StorageBackend for Disk {
    fn len(&self) -> Result<u64, BackendError> {
        Ok(self.state().current.len() as u64)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        let start = usize::try_from(offset).unwrap();
        let state = self.state();
        let bytes = state
            .current
            .get(start..start + out.len())
            .ok_or_else(no_power)?;
        out.copy_from_slice(bytes);
        Ok(())
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        let mut state = self.state();
        let len = usize::try_from(len).unwrap();
        if state.dies_at.is_none_or(|at| state.operations <= at) {
            state.pending.push(Change::Resize(len));
        }
        if !Self::powered(&mut state) {
            return Err(no_power());
        }
        state.current.resize(len, 0);
        Ok(())
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        let mut state = self.state();
        if !Self::powered(&mut state) {
            return Err(no_power());
        }
        state.durable = state.current.clone();
        state.pending.clear();
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        let mut state = self.state();
        let start = usize::try_from(offset).unwrap();
        // The write that the power cut interrupts can reach the disk in part.
        if state.dies_at.is_none_or(|at| state.operations <= at) {
            state.pending.push(Change::Write(start, data.to_vec()));
        }
        if !Self::powered(&mut state) {
            return Err(no_power());
        }
        state.current[start..start + data.len()].copy_from_slice(data);
        Ok(())
    }
}

fn open(disk: &Disk) -> Result<redb::Database> {
    let mut builder = Builder::new();
    builder.set_cache_size(1 << 20);
    let database = builder.create_with_backend(disk.clone()).map_err(storage)?;
    prepare(&database)?;
    Ok(database)
}

/// Everything in the graph, to compare two graphs.
type Contents = (
    Vec<(u64, NodeRecord)>,
    Vec<(u64, RelationshipRecord)>,
    Vec<Index>,
);

fn contents(database: &redb::Database) -> Contents {
    let kept = RefCell::default();
    let graph = Graph::read(Arc::new(Snapshot::new(database).unwrap()), &kept);
    assert_eq!(graph.contradictions().unwrap(), [""; 0]);
    let ids: Vec<u64> = graph.scan(None).unwrap().map(Result::unwrap).collect();
    let mut nodes = Vec::new();
    let mut relationships = Vec::new();
    for id in ids {
        nodes.push((id, graph.node(id).unwrap().unwrap()));
        for hop in graph.hops(id, Direction::Outgoing, None).unwrap() {
            let record = graph.relationship(hop.relationship).unwrap().unwrap();
            relationships.push((hop.relationship, record));
        }
    }
    (nodes, relationships, graph.indexes)
}

/// One transaction that creates, changes and deletes. The seed decides everything.
fn change(database: &redb::Database, seed: u64) -> Result<()> {
    let mut random = Random(seed);
    let transaction = database.begin_write().map_err(storage)?;
    let kept = RefCell::default();
    let mut graph = Graph::write(&transaction, &kept)?;
    let labels = [graph.make_name("Person")?, graph.make_name("City")?];
    let kind = graph.make_name(["KNOWS", "LIVES_IN"][random.below(2)])?;
    let name = graph.make_name("name")?;
    if seed == 1 {
        graph.create_index(Index {
            label: labels[0],
            property: name,
            unique: false,
        })?;
    }
    let mut nodes: Vec<u64> = graph.scan(None)?.collect::<Result<_>>()?;
    for _ in 0..=random.below(4) {
        let text = "x".repeat(random.below(900));
        let label = labels[random.below(2)];
        nodes.push(graph.create_node(vec![label], vec![(name, Value::String(text))])?);
    }
    for _ in 0..random.below(5) {
        let [start, end] = [(); 2].map(|()| nodes[random.below(nodes.len())]);
        let record = RelationshipRecord {
            kind,
            start,
            end,
            properties: vec![],
        };
        graph.create_relationship(&record)?;
    }
    let changed = nodes[random.below(nodes.len())];
    if let Some(mut record) = graph.node(changed)? {
        let old = std::mem::replace(&mut record.labels, vec![labels[random.below(2)]]);
        graph.put_node(changed, &record, &old)?;
    }
    if nodes.len() > 6 {
        let gone = nodes[random.below(nodes.len())];
        for hop in graph.hops(gone, Direction::Both, None)? {
            graph.delete_relationship(hop.relationship)?;
        }
        graph.delete_node(gone)?;
    }
    graph.finish()?;
    transaction.commit().map_err(storage)
}

const COMMITS: u64 = 6;

/// Commits until the power goes. Returns how many commits were confirmed.
fn work(disk: &Disk) -> usize {
    let Ok(database) = open(disk) else { return 0 };
    (0..COMMITS)
        .take_while(|seed| change(&database, *seed).is_ok())
        .count()
}

#[test]
fn a_power_cut_loses_no_confirmed_commit() {
    let disk = Disk::default();
    drop(open(&disk).unwrap());
    let new_file = disk.state().current.clone();

    // The graph after each commit, when nothing goes wrong.
    let disk = Disk::new(new_file.clone(), None);
    let database = open(&disk).unwrap();
    let mut expected = vec![contents(&database)];
    for seed in 0..COMMITS {
        change(&database, seed).unwrap();
        expected.push(contents(&database));
    }
    drop(database);

    let whole = Disk::new(new_file.clone(), None);
    assert_eq!(work(&whole), expected.len() - 1);
    let operations = whole.state().operations;

    let mut cuts = 0;
    for dies_at in 0..operations {
        let disk = Disk::new(new_file.clone(), Some(dies_at));
        let confirmed = work(&disk);
        for (round, keep) in [0, 100, 50, 50, 90, 10].into_iter().enumerate() {
            let mut random = Random((dies_at * 10 + round) as u64);
            let mut image = disk.after_power_cut(&mut random, keep);
            // Every other time the power goes again while the file is being repaired.
            if round % 2 == 1 {
                let again = Disk::new(image, Some(random.below(12)));
                drop(open(&again));
                image = again.after_power_cut(&mut random, 50);
                cuts += 1;
            }
            let after = format!("cut at {dies_at} of {operations}, round {round}");
            let database = open(&Disk::new(image, None))
                .unwrap_or_else(|error| panic!("{after}: cannot open: {error}"));
            let found = contents(&database);
            // The commit that was cut off is there completely or not at all.
            let next = expected.get(confirmed + 1).unwrap_or(&expected[confirmed]);
            assert!(
                found == expected[confirmed] || found == *next,
                "{after}: {confirmed} commits were confirmed, but the graph is another one"
            );
            // The file still takes changes.
            change(&database, 99).unwrap();
            contents(&database);
            cuts += 1;
        }
    }
    println!("{cuts} power cuts at {operations} disk operations");
    assert!(
        cuts > 500,
        "only {cuts} cuts: the test no longer covers the commits"
    );
}

#[test]
fn a_commit_that_fails_leaves_nothing_in_memory() {
    let disk = Disk::new(Vec::new(), None);
    let database = Database::new(open(&disk).unwrap());
    database.run("CREATE INDEX FOR (n:N) ON (n.i)").unwrap();
    let create = "UNWIND range(1, 200) AS i CREATE (:N {i: i})";
    database.run(create).unwrap();
    let operations = disk.state().operations;
    disk.state().dies_at = Some(operations);
    // The query looks up what it changed.
    let change = "MATCH (n:N {i: 1}) SET n.i = 0 WITH n MATCH (m:N {i: 0}) CREATE (m)-[:R]->(m)";
    database.run(change).unwrap_err();
    let count = "MATCH (n:N {i: 0}) RETURN count(n)";
    assert_eq!(database.run(count).unwrap().rows, [[Value::from(0)]]);
}
