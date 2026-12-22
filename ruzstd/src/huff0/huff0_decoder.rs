//! Utilities for decoding Huff0 encoded huffman data.

use crate::bit_io::BitReaderReversed;
use crate::decoding::errors::HuffmanTableError;
use crate::fse::{FSEDecoder, FSETable};
use alloc::vec::Vec;
use core::convert::TryInto;

/// The Zstandard specification limits the maximum length of a code to 11 bits.
pub(crate) const MAX_MAX_NUM_BITS: u8 = 11;

pub struct HuffmanDecoder<'table> {
    table: &'table HuffmanTable,
    /// State is used to index into the table.
    pub state: u64,
}

impl<'t> HuffmanDecoder<'t> {
    /// Create a new decoder with the provided table
    pub fn new(table: &'t HuffmanTable) -> HuffmanDecoder<'t> {
        HuffmanDecoder { table, state: 0 }
    }

    /// Decode the symbol the internal state (cursor) is pointed at and return the
    /// decoded literal.
    pub fn decode_symbol(&mut self) -> u8 {
        self.table.decode[self.state as usize].symbol
    }

    /// Initialize internal state and prepare to decode data. Then, `decode_symbol` can be called
    /// to read the byte the internal cursor is pointing at, and `next_state` can be called to advance
    /// the cursor until the max number of bits has been read.
    pub fn init_state(&mut self, br: &mut BitReaderReversed<'_>) -> u8 {
        let num_bits = self.table.max_num_bits;
        let new_bits = br.get_bits(num_bits);
        self.state = new_bits;
        num_bits
    }

    /// Advance the internal cursor to the next symbol. After this, you can call `decode_symbol`
    /// to read from the new position.
    pub fn next_state(&mut self, br: &mut BitReaderReversed<'_>) -> u8 {
        // self.state stores a small section, or a window of the bit stream. The table can be indexed via this state,
        // telling you how many bits identify the current symbol.
        let num_bits = self.table.decode[self.state as usize].num_bits;
        // New bits are read from the stream
        let new_bits = br.get_bits(num_bits);
        // Shift and mask out the bits that identify the current symbol
        self.state <<= num_bits;
        self.state &= self.table.decode.len() as u64 - 1;
        // The new bits are appended at the end of the current state.
        self.state |= new_bits;
        num_bits
    }
}

/// How many symbols of each stream `decode_four_streams` decodes between two refills. A
/// refill leaves at most 7 bits of the 64 consumed, and a symbol has 11 bits at most, so
/// the fifth symbol is looked up with 7 + 4 * 11 bits consumed and 11 more to look at.
const SYMBOLS_PER_REFILL: usize = 5;

/// One Huffman stream as `decode_four_streams` reads it.
struct FastStream<'s> {
    source: &'s [u8],
    /// The index of the eight bytes of the source that the bits were read from.
    index: usize,
    /// How many bits of those eight bytes are consumed.
    consumed: u32,
    /// Those eight bytes with the consumed bits shifted out at the top.
    bits: u64,
}

impl<'s> FastStream<'s> {
    /// None if the stream is too short for the fast loop, or does not end in a mark.
    fn new(source: &'s [u8]) -> Option<Self> {
        let last = *source.last()?;
        if last == 0 || source.len() < 8 {
            return None;
        }
        Some(FastStream {
            source,
            index: source.len() - 8,
            // The padding of zeros and the mark that ends it.
            consumed: last.leading_zeros() + 1,
            bits: 0,
        })
    }

    /// Whether `refill` and `SYMBOLS_PER_REFILL` symbols can follow without reading before
    /// the start of the source.
    #[inline(always)]
    fn can_refill(&self) -> bool {
        self.index >= 8
    }

    #[inline(always)]
    fn refill(&mut self) {
        self.index -= (self.consumed / 8) as usize;
        self.consumed &= 7;
        let bytes: [u8; 8] = (&self.source[self.index..][..8]).try_into().unwrap();
        self.bits = u64::from_le_bytes(bytes) << self.consumed;
    }

    /// Decodes the symbol at the top of the bits and consumes its code.
    #[inline(always)]
    fn symbol(&mut self, decode: &[Entry], shift: u32) -> u8 {
        let entry = decode[(self.bits >> shift) as usize & (decode.len() - 1)];
        self.bits <<= entry.num_bits;
        self.consumed += u32::from(entry.num_bits);
        entry.symbol
    }

    /// Decodes the rest of the stream as `HuffmanDecoder` does, into `target`. False unless
    /// the stream ends exactly where `target` is full.
    fn finish(&self, table: &HuffmanTable, target: &mut [u8]) -> bool {
        let end = -(table.max_num_bits as isize);
        let mut br = BitReaderReversed::new(self.source);
        br.set_position(self.index, self.consumed as u8);
        let mut decoder = HuffmanDecoder::new(table);
        decoder.init_state(&mut br);
        for symbol in target {
            if br.bits_remaining() <= end {
                return false;
            }
            *symbol = decoder.decode_symbol();
            decoder.next_state(&mut br);
        }
        br.bits_remaining() == end
    }
}

/// Decodes the four Huffman streams of a literals section into `target`, when the streams
/// are split as the format says: the first three hold a quarter of the symbols each,
/// rounded up, and the last holds the rest.
///
/// This gives what four runs of `HuffmanDecoder`, one stream after the other, give, and is
/// faster: the four streams take turns, so the processor works on four symbols at once,
/// and the bits are checked once for every five symbols of a stream.
///
/// Returns false when the streams are not split that way, are very short, or do not end
/// where they should. `target` holds no result then, and the caller has to decode with
/// `HuffmanDecoder`, which finds out whether and how the section is wrong.
pub fn decode_four_streams(table: &HuffmanTable, streams: [&[u8]; 4], target: &mut [u8]) -> bool {
    let decode = table.decode.as_slice();
    let max_num_bits = u32::from(table.max_num_bits);
    if max_num_bits == 0
        || max_num_bits > u32::from(MAX_MAX_NUM_BITS)
        || decode.len() != 1 << max_num_bits
    {
        return false;
    }

    let quarter = target.len().div_ceil(4);
    if 3 * quarter > target.len() {
        return false;
    }

    let shift = 64 - max_num_bits;
    let (target1, rest) = target.split_at_mut(quarter);
    let (target2, rest) = rest.split_at_mut(quarter);
    let (target3, target4) = rest.split_at_mut(quarter);

    let [Some(mut stream1), Some(mut stream2), Some(mut stream3), Some(mut stream4)] =
        streams.map(FastStream::new)
    else {
        return false;
    };

    let mut done = 0;
    let chunks = target1
        .chunks_exact_mut(SYMBOLS_PER_REFILL)
        .zip(target2.chunks_exact_mut(SYMBOLS_PER_REFILL))
        .zip(target3.chunks_exact_mut(SYMBOLS_PER_REFILL))
        .zip(target4.chunks_exact_mut(SYMBOLS_PER_REFILL));
    for (((chunk1, chunk2), chunk3), chunk4) in chunks {
        if !(stream1.can_refill()
            && stream2.can_refill()
            && stream3.can_refill()
            && stream4.can_refill())
        {
            break;
        }
        stream1.refill();
        stream2.refill();
        stream3.refill();
        stream4.refill();
        let symbols = chunk1
            .iter_mut()
            .zip(chunk2.iter_mut())
            .zip(chunk3.iter_mut())
            .zip(chunk4.iter_mut());
        for (((symbol1, symbol2), symbol3), symbol4) in symbols {
            *symbol1 = stream1.symbol(decode, shift);
            *symbol2 = stream2.symbol(decode, shift);
            *symbol3 = stream3.symbol(decode, shift);
            *symbol4 = stream4.symbol(decode, shift);
        }
        done += SYMBOLS_PER_REFILL;
    }

    // The last symbols of each stream, with every check of the bit reader. The loop above
    // ends with the shortest target, so `done` is in range for all four.
    stream1.finish(table, &mut target1[done..])
        && stream2.finish(table, &mut target2[done..])
        && stream3.finish(table, &mut target3[done..])
        && stream4.finish(table, &mut target4[done..])
}

/// A Huffman decoding table contains a list of Huffman prefix codes and their associated values
pub struct HuffmanTable {
    decode: Vec<Entry>,
    /// The weight of a symbol is the number of occurences in a table.
    /// This value is used in constructing a binary tree referred to as
    /// a Huffman tree. Once this tree is constructed, it can be used to build the
    /// lookup table
    weights: Vec<u8>,
    /// The maximum size in bits a prefix code in the encoded data can be.
    /// This value is used so that the decoder knows how many bits
    /// to read from the bitstream before checking the table. This
    /// value must be 11 or lower.
    pub max_num_bits: u8,
    /// In some cases, the list of weights is compressed using FSE compression.
    fse_table: FSETable,
}

impl HuffmanTable {
    /// Create a new, empty table.
    pub fn new() -> HuffmanTable {
        HuffmanTable {
            decode: Vec::new(),

            weights: Vec::with_capacity(256),
            max_num_bits: 0,
            fse_table: FSETable::new(255),
        }
    }

    /// Completely empty the table then repopulate as a replica
    /// of `other`.
    pub fn reinit_from(&mut self, other: &Self) {
        self.reset();
        self.decode.extend_from_slice(&other.decode);
        self.weights.extend_from_slice(&other.weights);
        self.max_num_bits = other.max_num_bits;
        self.fse_table.reinit_from(&other.fse_table);
    }

    /// Completely empty the table of all data.
    pub fn reset(&mut self) {
        self.decode.clear();
        self.weights.clear();
        self.max_num_bits = 0;
        self.fse_table.reset();
    }

    /// Read from `source` and decode the input, populating the huffman decoding table.
    ///
    /// Returns the number of bytes read.
    pub fn build_decoder(&mut self, source: &[u8]) -> Result<u32, HuffmanTableError> {
        let bytes_used = self.read_weights(source)?;
        self.build_table_from_weights()?;
        Ok(bytes_used)
    }

    /// Read weights from the provided source.
    ///
    /// The huffman table is represented in the input data as a list of weights.
    /// After the header, weights are read, then a Huffman decoding table
    /// can be constructed using that list of weights.
    ///
    /// Returns the number of bytes read.
    fn read_weights(&mut self, source: &[u8]) -> Result<u32, HuffmanTableError> {
        use HuffmanTableError as err;

        if source.is_empty() {
            return Err(err::SourceIsEmpty);
        }
        let header = source[0];
        let mut bits_read = 8;

        match header {
            // If the header byte is less than 128, the series of weights
            // is compressed using two interleaved FSE streams that share
            // a distribution table.
            0..=127 => {
                let fse_stream = &source[1..];
                if header as usize > fse_stream.len() {
                    return Err(err::NotEnoughBytesForWeights {
                        got_bytes: fse_stream.len(),
                        expected_bytes: header,
                    });
                }
                //fse decompress weights
                let bytes_used_by_fse_header = self.fse_table.build_decoder(fse_stream, 6)?;

                if bytes_used_by_fse_header > header as usize {
                    return Err(err::FSETableUsedTooManyBytes {
                        used: bytes_used_by_fse_header,
                        available_bytes: header,
                    });
                }

                vprintln!(
                    "Building fse table for huffman weights used: {}",
                    bytes_used_by_fse_header
                );
                // Huffman headers are compressed using two interleaved
                // FSE bitstreams, where the first state (decoder) handles
                // even symbols, and the second handles odd symbols.
                let mut dec1 = FSEDecoder::new(&self.fse_table);
                let mut dec2 = FSEDecoder::new(&self.fse_table);

                let compressed_start = bytes_used_by_fse_header;
                let compressed_length = header as usize - bytes_used_by_fse_header;

                let compressed_weights = &fse_stream[compressed_start..];
                if compressed_weights.len() < compressed_length {
                    return Err(err::NotEnoughBytesToDecompressWeights {
                        have: compressed_weights.len(),
                        need: compressed_length,
                    });
                }
                let compressed_weights = &compressed_weights[..compressed_length];
                let mut br = BitReaderReversed::new(compressed_weights);

                bits_read += (bytes_used_by_fse_header + compressed_length) * 8;

                //skip the 0 padding at the end of the last byte of the bit stream and throw away the first 1 found
                let mut skipped_bits = 0;
                loop {
                    let val = br.get_bits(1);
                    skipped_bits += 1;
                    if val == 1 || skipped_bits > 8 {
                        break;
                    }
                }
                if skipped_bits > 8 {
                    //if more than 7 bits are 0, this is not the correct end of the bitstream. Either a bug or corrupted data
                    return Err(err::ExtraPadding { skipped_bits });
                }

                dec1.init_state(&mut br)?;
                dec2.init_state(&mut br)?;

                self.weights.clear();

                // Fast loop: each weight FSE update consumes at most 6 bits (max_log = 6), so
                // four updates consume at most 24 bits and cannot reach the end when >= 64 bits
                // remain.
                while br.bits_remaining() >= 64 && self.weights.len() <= 250 {
                    br.refill_unchecked();
                    self.weights.push(dec1.decode_symbol());
                    dec1.update_state_fast(&mut br);
                    self.weights.push(dec2.decode_symbol());
                    dec2.update_state_fast(&mut br);
                    self.weights.push(dec1.decode_symbol());
                    dec1.update_state_fast(&mut br);
                    self.weights.push(dec2.decode_symbol());
                    dec2.update_state_fast(&mut br);
                }

                // The two decoders take turns decoding a single symbol and updating their state.
                loop {
                    let w = dec1.decode_symbol();
                    self.weights.push(w);
                    dec1.update_state(&mut br);

                    if br.bits_remaining() <= -1 {
                        //collect final states
                        self.weights.push(dec2.decode_symbol());
                        break;
                    }

                    let w = dec2.decode_symbol();
                    self.weights.push(w);
                    dec2.update_state(&mut br);

                    if br.bits_remaining() <= -1 {
                        //collect final states
                        self.weights.push(dec1.decode_symbol());
                        break;
                    }
                    //maximum number of weights is 255 because we use u8 symbols and the last weight is inferred from the sum of all others
                    if self.weights.len() > 255 {
                        return Err(err::TooManyWeights {
                            got: self.weights.len(),
                        });
                    }
                }
            }
            // If the header byte is greater than or equal to 128,
            // weights are directly represented, where each weight is
            // encoded directly as a 4 bit field. The weights will
            // always be encoded with full bytes, meaning if there's
            // an odd number of weights, the last weight will still
            // occupy a full byte.
            _ => {
                // weights are directly encoded
                let weights_raw = &source[1..];
                let num_weights = header - 127;
                self.weights.resize(num_weights as usize, 0);

                let bytes_needed = if num_weights.is_multiple_of(2) {
                    num_weights as usize / 2
                } else {
                    (num_weights as usize / 2) + 1
                };

                if weights_raw.len() < bytes_needed {
                    return Err(err::NotEnoughBytesInSource {
                        got: weights_raw.len(),
                        need: bytes_needed,
                    });
                }

                for idx in 0..num_weights {
                    if idx % 2 == 0 {
                        self.weights[idx as usize] = weights_raw[idx as usize / 2] >> 4;
                    } else {
                        self.weights[idx as usize] = weights_raw[idx as usize / 2] & 0xF;
                    }
                    bits_read += 4;
                }
            }
        }

        let bytes_read = if bits_read % 8 == 0 {
            bits_read / 8
        } else {
            (bits_read / 8) + 1
        };
        Ok(bytes_read as u32)
    }

    /// Once the weights have been read from the data, you can decode the weights
    /// into a table, and use that table to decode the actual compressed data.
    ///
    /// This function populates the rest of the table from the series of weights.
    fn build_table_from_weights(&mut self) -> Result<(), HuffmanTableError> {
        use HuffmanTableError as err;

        let mut weight_ranks = [0u32; 16];
        let mut weight_sum: u32 = 0;
        for &w in &self.weights {
            if w > MAX_MAX_NUM_BITS {
                return Err(err::WeightBiggerThanMaxNumBits { got: w });
            }
            weight_sum += (1u32 << w) >> 1;
            weight_ranks[usize::from(w)] += 1;
        }

        if weight_sum == 0 {
            return Err(err::MissingWeights);
        }

        let max_bits = highest_bit_set(weight_sum) as u8;
        let left_over = (1 << max_bits) - weight_sum;

        //left_over must be power of two
        if !left_over.is_power_of_two() {
            return Err(err::LeftoverIsNotAPowerOf2 { got: left_over });
        }

        let last_weight = highest_bit_set(left_over) as u8;
        self.max_num_bits = max_bits;

        if max_bits > MAX_MAX_NUM_BITS {
            return Err(err::MaxBitsTooHigh { got: max_bits });
        }

        weight_ranks[usize::from(last_weight)] += 1;

        let table_size = 1usize << max_bits;
        // Ensure decode has exact length `1 << max_num_bits`. Every entry is
        // overwritten below (guaranteed by `rank_indexes[max_bits + 1] == table_size`).
        self.decode.resize(
            table_size,
            Entry {
                symbol: 0,
                num_bits: 0,
            },
        );
        let decode = &mut self.decode[..table_size];

        // Starting index in `decode` for each weight `w` (`1..=max_bits`, where
        // `bits = max_bits + 1 - w` and span `len = 1 << (w - 1)`).
        let mut rank_indexes = [0usize; 16];
        let mut idx = 0usize;
        for w in 1..=usize::from(max_bits) {
            rank_indexes[w] = idx;
            idx += (weight_ranks[w] as usize) << (w - 1);
        }

        assert!(
            idx == decode.len(),
            "rank_idx[0]: {} should be: {}",
            idx,
            decode.len()
        );

        let max_bits_plus_1 = max_bits + 1;
        for (symbol, &w) in self.weights.iter().enumerate() {
            if w != 0 {
                let w_idx = usize::from(w);
                let base_idx = rank_indexes[w_idx];
                let len = 1usize << (w_idx - 1);
                rank_indexes[w_idx] = base_idx + len;
                decode[base_idx..base_idx + len].fill(Entry {
                    symbol: symbol as u8,
                    num_bits: max_bits_plus_1 - w,
                });
            }
        }

        // Last inferred symbol
        let w_idx = usize::from(last_weight);
        let base_idx = rank_indexes[w_idx];
        let len = 1usize << (w_idx - 1);
        decode[base_idx..base_idx + len].fill(Entry {
            symbol: self.weights.len() as u8,
            num_bits: max_bits_plus_1 - last_weight,
        });

        Ok(())
    }
}

impl Default for HuffmanTable {
    fn default() -> Self {
        Self::new()
    }
}

/// A single entry in the table contains the decoded symbol/literal and the
/// size of the prefix code.
#[derive(Copy, Clone, Debug)]
pub struct Entry {
    /// The byte that the prefix code replaces during encoding.
    symbol: u8,
    /// The number of bits the prefix code occupies.
    num_bits: u8,
}

/// Assert that the provided value is greater than zero, and returns the
/// 32 - the number of leading zeros
fn highest_bit_set(x: u32) -> u32 {
    assert!(x > 0);
    u32::BITS - x.leading_zeros()
}
