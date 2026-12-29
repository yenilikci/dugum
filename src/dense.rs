//! Data that is looked up by an id again and again, laid out so that it is quick to find.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::OnceLock;

pub(crate) type QuickMap<K, V> = HashMap<K, V, Quick>;
pub(crate) type QuickSet<K> = HashSet<K, Quick>;

/// Makes a hash that is quicker for short keys than the usual one. It starts from a random
/// number, so nobody can choose values that all get the same hash.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Quick(u64);

impl Default for Quick {
    fn default() -> Self {
        static SEED: OnceLock<u64> = OnceLock::new();
        Self(*SEED.get_or_init(|| RandomState::new().hash_one(0)))
    }
}

impl BuildHasher for Quick {
    type Hasher = Self;

    fn build_hasher(&self) -> Self {
        *self
    }
}

impl Hasher for Quick {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks();
        for word in words {
            self.write_u64(u64::from_le_bytes(*word));
        }
        if !rest.is_empty() {
            let mut word = [0; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.write_u64(u64::from_le_bytes(word));
        }
        self.write_u64(bytes.len() as u64);
    }

    fn write_u8(&mut self, number: u8) {
        self.write_u64(number.into());
    }

    fn write_u32(&mut self, number: u32) {
        self.write_u64(number.into());
    }

    fn write_u64(&mut self, number: u64) {
        const FACTOR: u64 = 0x9E37_79B9_7F4A_7C15;
        // Both halves of the product depend on many bits of the number.
        let number = self.0 ^ number;
        let high = (u128::from(number) * u128::from(FACTOR)) >> 64;
        self.0 = number.wrapping_mul(FACTOR) ^ u64::try_from(high).unwrap_or(0);
    }

    fn write_usize(&mut self, number: usize) {
        self.write_u64(number as u64);
    }
}

/// How many ids share a page.
const PAGE: usize = 256;

type Page<T> = Box<[Option<T>]>;

/// A map from ids to values. Ids are counted up from 0, so the place of one is known
/// without a hash, and only the pages with something in them take memory.
pub(crate) struct Dense<T> {
    pages: Vec<Option<Page<T>>>,
}

impl<T> Default for Dense<T> {
    fn default() -> Self {
        Self { pages: Vec::new() }
    }
}

fn place(id: u64) -> (usize, usize) {
    let id = usize::try_from(id).unwrap_or(usize::MAX);
    (id / PAGE, id % PAGE)
}

impl<T> Dense<T> {
    pub(crate) fn get(&self, id: u64) -> Option<&T> {
        let (page, at) = place(id);
        self.pages.get(page)?.as_ref()?.get(at)?.as_ref()
    }

    /// How many bytes [`Self::insert`] adds for this id, without what the value points to.
    pub(crate) fn cost(&self, id: u64) -> usize {
        let (page, _) = place(id);
        match self.pages.get(page) {
            Some(Some(_)) => 0,
            found => {
                let pages = if found.is_some() {
                    0
                } else {
                    page + 1 - self.pages.len()
                };
                pages * size_of::<Option<Page<T>>>() + PAGE * size_of::<Option<T>>()
            }
        }
    }

    pub(crate) fn insert(&mut self, id: u64, value: T) {
        let (page, at) = place(id);
        if self.pages.len() <= page {
            self.pages.resize_with(page + 1, || None);
        }
        let page = self.pages[page].get_or_insert_with(|| (0..PAGE).map(|_| None).collect());
        page[at] = Some(value);
    }

    pub(crate) fn remove(&mut self, id: u64) -> Option<T> {
        let (page, at) = place(id);
        self.pages.get_mut(page)?.as_mut()?.get_mut(at)?.take()
    }
}

/// A relationship seen from one of its nodes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hop {
    pub(crate) relationship: u64,
    pub(crate) start: u64,
    pub(crate) end: u64,
    /// The node that the hop leads to.
    pub(crate) to: u64,
}

/// The hops of many nodes, one list after another, so that a search that goes through
/// them reads little memory.
#[derive(Default)]
pub(crate) struct Nearby {
    lists: Dense<Span>,
    to: Vec<u64>,
    relationships: Vec<u64>,
}

/// Where the list of a node is.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Span {
    first: u32,
    /// Where the relationships begin that lead to the node.
    incoming: u32,
    end: u32,
}

impl Span {
    pub(crate) fn len(self) -> usize {
        (self.end - self.first) as usize
    }
}

impl Nearby {
    pub(crate) fn get(&self, node: u64) -> Option<Span> {
        self.lists.get(node).copied()
    }

    /// How many bytes [`Self::insert`] adds. The two lists can be half empty.
    pub(crate) fn cost(&self, node: u64, hops: usize) -> usize {
        hops * 4 * size_of::<u64>() + self.lists.cost(node)
    }

    /// Adds the hops of a node, first those along relationships that start at it.
    pub(crate) fn insert(&mut self, node: u64, hops: &[Hop]) -> Span {
        let span = self.append(node, hops);
        self.lists.insert(node, span);
        span
    }

    /// Like [`Self::insert`], but [`Self::get`] does not find it.
    pub(crate) fn append(&mut self, node: u64, hops: &[Hop]) -> Span {
        let outgoing = hops.iter().take_while(|hop| hop.start == node).count();
        // There is no room for more hops than this can count.
        let place = |at: usize| u32::try_from(at).unwrap_or(u32::MAX);
        let first = self.to.len();
        self.to.extend(hops.iter().map(|hop| hop.to));
        self.relationships
            .extend(hops.iter().map(|hop| hop.relationship));
        Span {
            first: place(first),
            incoming: place(first + outgoing),
            end: place(first + hops.len()),
        }
    }

    /// Where the hops of a list lead, and their relationships.
    pub(crate) fn list(&self, span: Span) -> (&[u64], &[u64]) {
        let range = span.first as usize..span.end as usize;
        (&self.to[range.clone()], &self.relationships[range])
    }

    pub(crate) fn hop(&self, node: u64, span: Span, at: usize) -> Hop {
        let place = span.first as usize + at;
        let to = self.to[place];
        let (start, end) = if place < span.incoming as usize {
            (node, to)
        } else {
            (to, node)
        };
        Hop {
            relationship: self.relationships[place],
            start,
            end,
            to,
        }
    }
}

/// A set of ids, one bit for each.
pub(crate) fn has_bit(bits: &[u64], id: u64) -> bool {
    let word = usize::try_from(id / 64).unwrap_or(usize::MAX);
    bits.get(word)
        .is_some_and(|bits| bits >> (id % 64) & 1 == 1)
}

/// Adds an id to such a set. Returns false if the set is too short for it.
pub(crate) fn set_bit(bits: &mut [u64], id: u64) -> bool {
    let word = usize::try_from(id / 64).unwrap_or(usize::MAX);
    match bits.get_mut(word) {
        Some(bits) => {
            *bits |= 1 << (id % 64);
            true
        }
        None => false,
    }
}
