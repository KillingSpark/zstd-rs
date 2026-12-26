//! Matching algorithm used find repeated parts in the original data
//!
//! The Zstd format relies on finden repeated sequences of data and compressing these sequences as instructions to the decoder.
//! A sequence basically tells the decoder "Go back X bytes and copy Y bytes to the end of your decode buffer".
//!
//! The task here is to efficiently find matches in the already encoded data for the current suffix of the not yet encoded data.

use alloc::vec::Vec;
use core::num::NonZeroUsize;

use super::CompressionLevel;
use super::Matcher;
use super::Sequence;

const MIN_MATCH_LEN: usize = 5;

/// How many bytes shorter than the best hashed match a repeat-offset match may
/// be and still win.
///
/// A repeat offset is a symbol or two in the sequence stream, while a fresh
/// offset costs up to fifteen bits of extra value, so a slightly shorter match
/// through the history is still the better deal. Zero and two give the same
/// bytes on the corpus; zero is kept so the choice is only made when a repeat
/// match is at least as long.
const REP_MATCH_SLACK: usize = 0;

/// This is the default implementation of the `Matcher` trait. It allocates and reuses the buffers when possible.
pub struct MatchGeneratorDriver {
    vec_pool: Vec<Vec<u8>>,
    suffix_pool: Vec<SuffixStore>,
    match_generator: MatchGenerator,
    slice_size: usize,
}

impl MatchGeneratorDriver {
    /// slice_size says how big the slices should be that are allocated to work with
    /// max_slices_in_window says how many slices should at most be used while looking for matches
    pub(crate) fn new(slice_size: usize, max_slices_in_window: usize) -> Self {
        Self {
            vec_pool: Vec::new(),
            suffix_pool: Vec::new(),
            match_generator: MatchGenerator::new(max_slices_in_window * slice_size),
            slice_size,
        }
    }
}

impl Matcher for MatchGeneratorDriver {
    fn reset(&mut self, _level: CompressionLevel) {
        let vec_pool = &mut self.vec_pool;
        let suffix_pool = &mut self.suffix_pool;

        self.match_generator.reset(|mut data, mut suffixes| {
            data.resize(data.capacity(), 0);
            vec_pool.push(data);
            suffixes.reset_slots();
            suffix_pool.push(suffixes);
        });
    }

    fn window_size(&self) -> u64 {
        self.match_generator.max_window_size as u64
    }

    fn get_next_space(&mut self) -> Vec<u8> {
        self.vec_pool.pop().unwrap_or_else(|| {
            let mut space = alloc::vec![0; self.slice_size];
            space.resize(space.capacity(), 0);
            space
        })
    }

    fn get_last_space(&mut self) -> &[u8] {
        self.match_generator.window.last().unwrap().data.as_slice()
    }

    fn commit_space(&mut self, space: Vec<u8>) {
        let vec_pool = &mut self.vec_pool;
        let suffix_pool = &mut self.suffix_pool;
        const SUFFIX_STORE_MIN_CAPACITY: usize = 1024;
        let requested_suffix_store_size =
            usize::max(SUFFIX_STORE_MIN_CAPACITY, space.len().next_power_of_two());
        let requested_size_log = requested_suffix_store_size.ilog2();
        let suffix_store_idx = suffix_pool
            .iter()
            .enumerate()
            .find(|(_, store)| store.len_log >= requested_size_log)
            .map(|(idx, _)| idx);
        let suffixes = suffix_store_idx
            .map(|idx| suffix_pool.remove(idx))
            .unwrap_or_else(|| SuffixStore::with_capacity(requested_suffix_store_size));
        self.match_generator
            .add_data(space, suffixes, |mut data, mut suffixes| {
                data.resize(data.capacity(), 0);
                vec_pool.push(data);
                suffixes.reset_slots();
                suffix_pool.push(suffixes);
            });
    }

    fn start_matching(&mut self, mut handle_sequence: impl for<'a> FnMut(Sequence<'a>)) {
        while self.match_generator.next_sequence(&mut handle_sequence) {}
    }
    fn skip_matching(&mut self) {
        self.match_generator.skip_matching();
    }
}

/// This stores the index of a suffix of a string by hashing the first few bytes of that suffix
/// This means that collisions just overwrite and that you need to check validity after a get
struct SuffixStore {
    // We use NonZeroUsize to enable niche optimization here.
    // On store we do +1 and on get -1
    // This is ok since usize::MAX is never a valid offset
    slots: Vec<Option<NonZeroUsize>>,
    len_log: u32,
}

impl SuffixStore {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            slots: alloc::vec![None; capacity],
            len_log: capacity.ilog2(),
        }
    }

    /// Forget every stored suffix but keep the allocation, so a reused store does
    /// not leak entries from the previous block.
    fn reset_slots(&mut self) {
        self.slots.fill(None);
    }

    #[inline(always)]
    fn insert(&mut self, suffix: &[u8], idx: usize) {
        let key = self.short_key(suffix);
        self.slots[key] = Some(NonZeroUsize::new(idx + 1).unwrap());
    }

    #[inline(always)]
    fn get(&self, suffix: &[u8]) -> Option<usize> {
        let key = self.short_key(suffix);
        self.slots[key].map(|x| <NonZeroUsize as Into<usize>>::into(x) - 1)
    }

    #[inline(always)]
    fn short_key(&self, suffix: &[u8]) -> usize {
        self.raw_key(&suffix[..MIN_MATCH_LEN]) % self.slots.len()
    }

    #[inline(always)]
    fn raw_key(&self, suffix: &[u8]) -> usize {
        let s0 = suffix[0] as u64;
        let s1 = suffix[1] as u64;
        let s2 = suffix[2] as u64;
        let s3 = suffix[3] as u64;
        let s4 = suffix[4] as u64;

        const POLY: u64 = 0xCF3BCCDCABu64;

        let s0 = (s0 << 24).wrapping_mul(POLY);
        let s1 = (s1 << 32).wrapping_mul(POLY);
        let s2 = (s2 << 40).wrapping_mul(POLY);
        let s3 = (s3 << 48).wrapping_mul(POLY);
        let s4 = (s4 << 56).wrapping_mul(POLY);

        let index = s0 ^ s1 ^ s2 ^ s3 ^ s4;
        (index >> (64 - self.len_log)) as usize
    }
}

/// We keep a window of a few of these entries
/// All of these are valid targets for a match to be generated for
struct WindowEntry {
    data: Vec<u8>,
    /// Stores indexes into data
    suffixes: SuffixStore,
    /// Makes offset calculations efficient
    base_offset: usize,
}

pub(crate) struct MatchGenerator {
    max_window_size: usize,
    /// Data window we are operating on to find matches
    /// The data we want to find matches for is in the last slice
    window: Vec<WindowEntry>,
    window_size: usize,
    #[cfg(debug_assertions)]
    concat_window: Vec<u8>,
    /// Index in the last slice that we already processed
    suffix_idx: usize,
    /// Gets updated when a new sequence is returned to point right behind that sequence
    last_idx_in_sequence: usize,
    /// The three most recent match offsets, maintained exactly as the sequence
    /// writer maintains them, so that the matches chosen here can be written as
    /// repeat codes. See [`crate::encoding::offset_history`].
    rep: [u32; 3],
}

impl MatchGenerator {
    /// max_size defines how many bytes will be used at most in the window used for matching
    fn new(max_size: usize) -> Self {
        Self {
            max_window_size: max_size,
            window: Vec::new(),
            window_size: 0,
            #[cfg(debug_assertions)]
            concat_window: Vec::new(),
            suffix_idx: 0,
            last_idx_in_sequence: 0,
            rep: crate::encoding::offset_history::INITIAL_REP_OFFSETS,
        }
    }

    fn reset(&mut self, mut reuse_space: impl FnMut(Vec<u8>, SuffixStore)) {
        self.window_size = 0;
        #[cfg(debug_assertions)]
        self.concat_window.clear();
        self.suffix_idx = 0;
        self.last_idx_in_sequence = 0;
        self.rep = crate::encoding::offset_history::INITIAL_REP_OFFSETS;
        self.window.drain(..).for_each(|entry| {
            reuse_space(entry.data, entry.suffixes);
        });
    }

    /// Processes bytes in the current window until either a match is found or no more matches can be found
    /// * If a match is found handle_sequence is called with the Triple variant
    /// * If no more matches can be found but there are bytes still left handle_sequence is called with the Literals variant
    /// * If no more matches can be found and no more bytes are left this returns false
    fn next_sequence(&mut self, mut handle_sequence: impl for<'a> FnMut(Sequence<'a>)) -> bool {
        loop {
            let last_entry = self.window.last().unwrap();
            let data_slice = &last_entry.data;

            // We already reached the end of the window, check if we need to return a Literals{}
            if self.suffix_idx >= data_slice.len() {
                if self.last_idx_in_sequence != self.suffix_idx {
                    let literals = &data_slice[self.last_idx_in_sequence..];
                    self.last_idx_in_sequence = self.suffix_idx;
                    handle_sequence(Sequence::Literals { literals });
                    return true;
                } else {
                    return false;
                }
            }

            // If the remaining data is smaller than the minimum match length we can stop and return a Literals{}
            let data_slice = &data_slice[self.suffix_idx..];
            if data_slice.len() < MIN_MATCH_LEN {
                let last_idx_in_sequence = self.last_idx_in_sequence;
                self.last_idx_in_sequence = last_entry.data.len();
                self.suffix_idx = last_entry.data.len();
                handle_sequence(Sequence::Literals {
                    literals: &last_entry.data[last_idx_in_sequence..],
                });
                return true;
            }

            let literals_len = self.suffix_idx - self.last_idx_in_sequence;

            // Repeat offsets are consulted before the hash tables: a match through
            // the history is a symbol or two cheaper, so it only loses to a hashed
            // match that is clearly longer.
            let repeat_candidate = self.repeat_candidate(literals_len);
            let hashed_candidate = self.hash_candidate();
            let candidate = match (repeat_candidate, hashed_candidate) {
                (Some(repeat), Some(hashed)) if repeat.1 + REP_MATCH_SLACK >= hashed.1 => {
                    Some(repeat)
                }
                (Some(repeat), None) => Some(repeat),
                (_, hashed) => hashed,
            };

            if let Some((offset, match_len)) = candidate {
                #[cfg(debug_assertions)]
                self.debug_check_match(offset, match_len);
                // For each index in the match we found we do not need to look for another match
                // But we still want them registered in the suffix store
                self.add_suffixes_till(self.suffix_idx + match_len);

                // All literals that were not included between this match and the last are now included here
                let last_entry = self.window.last().unwrap();
                let literals = &last_entry.data[self.last_idx_in_sequence..self.suffix_idx];

                // Update the indexes, all indexes upto and including the current index have been included in a sequence now
                self.suffix_idx += match_len;
                self.last_idx_in_sequence = self.suffix_idx;
                crate::encoding::offset_history::code_offset(
                    &mut self.rep,
                    offset as u32,
                    literals.len() as u32,
                );
                handle_sequence(Sequence::Triple {
                    literals,
                    offset,
                    match_len,
                });

                return true;
            }

            let WindowEntry { data, suffixes, .. } = self.window.last_mut().unwrap();
            // Overwrite unconditionally: the *most recent* occurrence of a key is the
            // one that yields the smallest offset, and a small offset is both cheaper
            // to encode and likely to hit one of the three repeat-offset codes.
            suffixes.insert(&data[self.suffix_idx..], self.suffix_idx);
            self.suffix_idx += 1;
        }
    }

    /// Longest match found through the suffix store.
    fn hash_candidate(&self) -> Option<(usize, usize)> {
        let last_idx = self.window.len() - 1;
        let last = &self.window[last_idx];
        let data_slice = &last.data[self.suffix_idx..];

        let mut candidate: Option<(usize, usize)> = None;
        for (entry_idx, entry) in self.window.iter().enumerate() {
            if let Some(match_index) = entry.suffixes.get(data_slice) {
                if let Some(evaluated) = self.evaluate(entry_idx, match_index) {
                    candidate = Self::better(candidate, evaluated);
                }
            }
        }
        candidate
    }

    /// Best match that can be written as a repeat code.
    ///
    /// `of` 1..=3 address the history directly only when the literal run is not
    /// empty; with an empty run the reference shifts by one, and history[0] ends
    /// up with no code at all. Those are exactly the offsets considered here, so
    /// every match returned can actually be encoded cheaply.
    fn repeat_candidate(&self, literals_len: usize) -> Option<(usize, usize)> {
        let mut candidate: Option<(usize, usize)> = None;
        for offset in crate::encoding::offset_history::repeat_offsets(self.rep, literals_len as u32)
        {
            let offset = offset as usize;
            let match_len = self.count_match_back(offset);
            if match_len >= MIN_MATCH_LEN {
                candidate = Self::better(candidate, (offset, match_len));
            }
        }
        candidate
    }

    /// Keeps the longer match; on a tie the smaller offset wins, because a small
    /// offset needs fewer bits to encode and is likelier to be a repeat code.
    fn better(
        current: Option<(usize, usize)>,
        candidate: (usize, usize),
    ) -> Option<(usize, usize)> {
        match current {
            Some((offset, len))
                if len > candidate.1 || (len == candidate.1 && offset <= candidate.0) =>
            {
                Some((offset, len))
            }
            _ => Some(candidate),
        }
    }

    /// Length of the match at `match_index` of `entry`, and the offset it implies.
    fn evaluate(&self, entry_idx: usize, match_index: usize) -> Option<(usize, usize)> {
        let last_idx = self.window.len() - 1;
        let entry = &self.window[entry_idx];
        let last = &self.window[last_idx];
        let data_slice = &last.data[self.suffix_idx..];

        // Into the current entry the match may not run past the cursor, otherwise
        // it would describe a copy overlapping the data it produces.
        let match_slice = if entry_idx == last_idx {
            &entry.data[match_index..self.suffix_idx]
        } else {
            &entry.data[match_index..]
        };

        let match_len = Self::common_prefix_len(match_slice, data_slice);
        if match_len < MIN_MATCH_LEN {
            return None;
        }
        Some((entry.base_offset + self.suffix_idx - match_index, match_len))
    }

    /// Verify in debug builds that the chosen match really describes the data.
    ///
    /// The offset arithmetic spans several window entries, so a mistake there would
    /// otherwise surface only as a block that decodes into garbage - possibly not
    /// even in our own tests, because the encoder and decoder would be wrong in
    /// matching ways only if they shared the bug.
    #[cfg(debug_assertions)]
    fn debug_check_match(&self, offset: usize, match_len: usize) {
        let last = self.window.last().unwrap();
        let unprocessed = last.data.len() - self.suffix_idx;
        if self.concat_window.len() < unprocessed + offset + match_len {
            // The bytes we matched against are outside the retained window.
            return;
        }
        let start = self.concat_window.len() - unprocessed - offset;
        debug_assert_eq!(
            &self.concat_window[start..start + match_len],
            &last.data[self.suffix_idx..self.suffix_idx + match_len],
            "match at offset {offset} does not describe the data"
        );
    }

    /// Number of bytes that match when starting `offset` bytes before the cursor.
    ///
    /// The result never exceeds `offset`: like the hashed candidates, a match may
    /// not overlap the bytes it will be copied to.
    fn count_match_back(&self, offset: usize) -> usize {
        if offset == 0 {
            return 0;
        }
        let last_idx = self.window.len() - 1;
        let last = &self.window[last_idx];
        let limit = offset.min(last.data.len() - self.suffix_idx);
        if limit < MIN_MATCH_LEN {
            return 0;
        }
        let cursor = &last.data[self.suffix_idx..self.suffix_idx + limit];

        // The window entries are contiguous: an entry holding data at distance
        // `base_offset + suffix_idx` from the cursor. Find the one that starts at
        // the byte we are interested in.
        let start = self
            .window
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, entry)| {
                let index = (entry.base_offset + self.suffix_idx) as isize - offset as isize;
                (index >= 0 && (index as usize) < entry.data.len()).then_some((idx, index as usize))
            });
        let Some((mut entry_idx, mut index)) = start else {
            return 0;
        };

        let mut matched = 0;
        while matched < limit && entry_idx <= last_idx {
            let entry = &self.window[entry_idx];
            let available = (entry.data.len() - index).min(limit - matched);
            let common = Self::common_prefix_len(
                &entry.data[index..index + available],
                &cursor[matched..matched + available],
            );
            matched += common;
            if common < available {
                break;
            }
            entry_idx += 1;
            index = 0;
        }
        matched
    }

    /// Find the common prefix length between two byte slices
    #[inline(always)]
    fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
        Self::mismatch_chunks::<8>(a, b)
    }

    /// Find the common prefix length between two byte slices with a configurable chunk length
    /// This enables vectorization optimizations
    fn mismatch_chunks<const N: usize>(xs: &[u8], ys: &[u8]) -> usize {
        let off = core::iter::zip(xs.chunks_exact(N), ys.chunks_exact(N))
            .take_while(|(x, y)| x == y)
            .count()
            * N;
        off + core::iter::zip(&xs[off..], &ys[off..])
            .take_while(|(x, y)| x == y)
            .count()
    }

    /// Process bytes and add the suffixes to the suffix store up to a specific index
    #[inline(always)]
    fn add_suffixes_till(&mut self, idx: usize) {
        let start = self.suffix_idx;
        let WindowEntry { data, suffixes, .. } = self.window.last_mut().unwrap();
        let mut index = start;
        while index + MIN_MATCH_LEN <= idx {
            suffixes.insert(&data[index..], index);
            index += 1;
        }
    }

    /// Skip matching for the whole current window entry
    fn skip_matching(&mut self) {
        let len = self.window.last().unwrap().data.len();
        self.add_suffixes_till(len);
        self.suffix_idx = len;
        self.last_idx_in_sequence = len;
    }

    /// Add a new window entry. Will panic if the last window entry hasn't been processed properly.
    /// If any resources are released by pushing the new entry they are returned via the callback
    fn add_data(
        &mut self,
        data: Vec<u8>,
        suffixes: SuffixStore,
        reuse_space: impl FnMut(Vec<u8>, SuffixStore),
    ) {
        assert!(
            self.window.is_empty() || self.suffix_idx == self.window.last().unwrap().data.len()
        );
        self.reserve(data.len(), reuse_space);
        #[cfg(debug_assertions)]
        self.concat_window.extend_from_slice(&data);

        if let Some(last_len) = self.window.last().map(|last| last.data.len()) {
            for entry in self.window.iter_mut() {
                entry.base_offset += last_len;
            }
        }

        let len = data.len();
        self.window.push(WindowEntry {
            data,
            suffixes,
            base_offset: 0,
        });
        self.window_size += len;
        self.suffix_idx = 0;
        self.last_idx_in_sequence = 0;
    }

    /// Reserve space for a new window entry
    /// If any resources are released by pushing the new entry they are returned via the callback
    fn reserve(&mut self, amount: usize, mut reuse_space: impl FnMut(Vec<u8>, SuffixStore)) {
        assert!(self.max_window_size >= amount);
        while self.window_size + amount > self.max_window_size {
            let removed = self.window.remove(0);
            self.window_size -= removed.data.len();
            #[cfg(debug_assertions)]
            self.concat_window.drain(0..removed.data.len());

            let WindowEntry {
                suffixes,
                data: leaked_vec,
                base_offset: _,
            } = removed;
            reuse_space(leaked_vec, suffixes);
        }
    }
}

#[test]
fn matches() {
    let mut matcher = MatchGenerator::new(1000);
    let mut original_data = Vec::new();
    let mut reconstructed = Vec::new();

    let assert_seq_equal = |seq1: Sequence<'_>, seq2: Sequence<'_>, reconstructed: &mut Vec<u8>| {
        assert_eq!(seq1, seq2);
        match seq2 {
            Sequence::Literals { literals } => reconstructed.extend_from_slice(literals),
            Sequence::Triple {
                literals,
                offset,
                match_len,
            } => {
                reconstructed.extend_from_slice(literals);
                let start = reconstructed.len() - offset;
                let end = start + match_len;
                reconstructed.extend_from_within(start..end);
            }
        }
    };

    matcher.add_data(
        alloc::vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        SuffixStore::with_capacity(100),
        |_, _| {},
    );
    original_data.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);

    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            // The most recent occurrence of a key wins, and a match may not
            // overlap the current position. Here every key is the same, so the
            // stored position is always the one just behind the cursor, which
            // leaves fewer than MIN_MATCH_LEN bytes: no sequence at all. That is
            // the price of preferring recent offsets, and it is cheaper than the
            // old split (5 literals + offset-5 match) once Huffman-coded.
            Sequence::Literals {
                literals: &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            },
            &mut reconstructed,
        )
    });

    assert!(!matcher.next_sequence(|_| {}));

    matcher.add_data(
        alloc::vec![1, 2, 3, 4, 5, 6, 1, 2, 3, 4, 5, 6, 1, 2, 3, 4, 5, 6, 0, 0, 0, 0, 0,],
        SuffixStore::with_capacity(100),
        |_, _| {},
    );
    original_data.extend_from_slice(&[
        1, 2, 3, 4, 5, 6, 1, 2, 3, 4, 5, 6, 1, 2, 3, 4, 5, 6, 0, 0, 0, 0, 0,
    ]);

    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            Sequence::Triple {
                literals: &[1, 2, 3, 4, 5, 6],
                offset: 6,
                match_len: 6,
            },
            &mut reconstructed,
        )
    });
    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            Sequence::Triple {
                literals: &[],
                offset: 6,
                match_len: 6,
            },
            &mut reconstructed,
        )
    });
    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            Sequence::Triple {
                literals: &[],
                offset: 23,
                match_len: 5,
            },
            &mut reconstructed,
        )
    });
    assert!(!matcher.next_sequence(|_| {}));

    matcher.add_data(
        alloc::vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 0, 0, 0, 0, 0],
        SuffixStore::with_capacity(100),
        |_, _| {},
    );
    original_data.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 0, 0, 0, 0, 0]);

    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            Sequence::Triple {
                literals: &[],
                offset: 11,
                match_len: 6,
            },
            &mut reconstructed,
        )
    });
    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            Sequence::Triple {
                literals: &[7, 8, 9, 10, 11],
                offset: 16,
                match_len: 5,
            },
            &mut reconstructed,
        )
    });
    assert!(!matcher.next_sequence(|_| {}));

    matcher.add_data(
        alloc::vec![0, 0, 0, 0, 0],
        SuffixStore::with_capacity(100),
        |_, _| {},
    );
    original_data.extend_from_slice(&[0, 0, 0, 0, 0]);

    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            Sequence::Triple {
                literals: &[],
                offset: 5,
                match_len: 5,
            },
            &mut reconstructed,
        )
    });
    assert!(!matcher.next_sequence(|_| {}));

    matcher.add_data(
        alloc::vec![7, 8, 9, 10, 11],
        SuffixStore::with_capacity(100),
        |_, _| {},
    );
    original_data.extend_from_slice(&[7, 8, 9, 10, 11]);

    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            Sequence::Triple {
                literals: &[],
                offset: 15,
                match_len: 5,
            },
            &mut reconstructed,
        )
    });
    assert!(!matcher.next_sequence(|_| {}));

    matcher.add_data(
        alloc::vec![1, 3, 5, 7, 9],
        SuffixStore::with_capacity(100),
        |_, _| {},
    );
    matcher.skip_matching();
    original_data.extend_from_slice(&[1, 3, 5, 7, 9]);
    reconstructed.extend_from_slice(&[1, 3, 5, 7, 9]);
    assert!(!matcher.next_sequence(|_| {}));

    matcher.add_data(
        alloc::vec![1, 3, 5, 7, 9],
        SuffixStore::with_capacity(100),
        |_, _| {},
    );
    original_data.extend_from_slice(&[1, 3, 5, 7, 9]);

    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            Sequence::Triple {
                literals: &[],
                offset: 5,
                match_len: 5,
            },
            &mut reconstructed,
        )
    });
    assert!(!matcher.next_sequence(|_| {}));

    matcher.add_data(
        alloc::vec![0, 0, 11, 13, 15, 17, 20, 11, 13, 15, 17, 20, 21, 23],
        SuffixStore::with_capacity(100),
        |_, _| {},
    );
    original_data.extend_from_slice(&[0, 0, 11, 13, 15, 17, 20, 11, 13, 15, 17, 20, 21, 23]);

    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            Sequence::Triple {
                literals: &[0, 0, 11, 13, 15, 17, 20],
                offset: 5,
                match_len: 5,
            },
            &mut reconstructed,
        )
    });
    matcher.next_sequence(|seq| {
        assert_seq_equal(
            seq,
            Sequence::Literals {
                literals: &[21, 23],
            },
            &mut reconstructed,
        )
    });
    assert!(!matcher.next_sequence(|_| {}));

    assert_eq!(reconstructed, original_data);
}
