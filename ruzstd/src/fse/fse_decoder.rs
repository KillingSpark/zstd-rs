use crate::bit_io::{BitReader, BitReaderReversed};
use crate::decoding::errors::{FSEDecoderError, FSETableError};
use alloc::vec::Vec;

pub struct FSEDecoder<'table> {
    /// An FSE state value represents an index in the FSE table.
    pub state: Entry,
    /// A reference to the table used for decoding.
    table: &'table FSETable,
}

impl<'t> FSEDecoder<'t> {
    /// Initialize a new Finite State Entropy decoder.
    pub fn new(table: &'t FSETable) -> FSEDecoder<'t> {
        FSEDecoder {
            state: table.decode.first().copied().unwrap_or(Entry {
                base_line: 0,
                num_bits: 0,
                symbol: 0,
            }),
            table,
        }
    }

    /// Returns the byte associated with the symbol the internal cursor is pointing at.
    pub fn decode_symbol(&self) -> u8 {
        self.state.symbol
    }

    /// Initialize internal state and prepare for decoding. After this, `decode_symbol` can be called
    /// to read the first symbol and `update_state` can be called to prepare to read the next symbol.
    pub fn init_state(&mut self, bits: &mut BitReaderReversed<'_>) -> Result<(), FSEDecoderError> {
        if self.table.accuracy_log == 0 {
            return Err(FSEDecoderError::TableIsUninitialized);
        }
        let new_state = bits.get_bits(self.table.accuracy_log);
        self.state = self.table.decode[new_state as usize];

        Ok(())
    }

    /// Like `update_state`, for a reader that was just refilled.
    #[inline(always)]
    pub(crate) fn update_state_fast(&mut self, bits: &mut BitReaderReversed<'_>) {
        let add = bits.get_bits_unchecked(self.state.num_bits);
        let new_state = self.state.base_line + add as u32;
        self.state = self.table.decode[new_state as usize];
    }

    /// Advance the internal state to decode the next symbol in the bitstream.
    pub fn update_state(&mut self, bits: &mut BitReaderReversed<'_>) {
        let num_bits = self.state.num_bits;
        let add = bits.get_bits(num_bits);
        let base_line = self.state.base_line;
        let new_state = base_line + add as u32;
        self.state = self.table.decode[new_state as usize];

        //println!("Update: {}, {} -> {}", base_line, add,  self.state);
    }

    /// Advance the internal state to decode the next symbol in the bitstream for all three
    /// decoders. Refills once before doing that. The `REFILL_UNCHECKED` parameter chooses between
    /// a checked or unchecked refill.
    /// Making sure the prerequisites for an unchecked refill are met is the callers responsibility.
    pub fn update_state_triple<const REFILL_UNCHECKED: bool>(
        first: &mut Self,
        second: &mut Self,
        third: &mut Self,
        bits: &mut BitReaderReversed<'_>,
    ) {
        if REFILL_UNCHECKED {
            bits.refill_unchecked();
        } else {
            bits.refill();
        }
        let (add1, add2, add3) = bits.get_bits_triple_unchecked(
            first.state.num_bits,
            second.state.num_bits,
            third.state.num_bits,
        );

        let new_state1 = first.state.base_line + add1 as u32;
        first.state = first.table.decode[new_state1 as usize];

        let new_state2 = second.state.base_line + add2 as u32;
        second.state = second.table.decode[new_state2 as usize];

        let new_state3 = third.state.base_line + add3 as u32;
        third.state = third.table.decode[new_state3 as usize];

        //println!("Update: {}, {} -> {}", base_line, add,  self.state);
    }
}

/// FSE decoding involves a decoding table that describes the probabilities of
/// all literals from 0 to the highest present one
///
/// <https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md#fse-table-description>
#[derive(Debug, Clone)]
pub struct FSETable {
    /// The maximum symbol in the table (inclusive). Limits the probabilities length to max_symbol + 1.
    max_symbol: u8,
    /// The actual table containing the decoded symbol and the compression data
    /// connected to that symbol.
    pub decode: Vec<Entry>, //used to decode symbols, and calculate the next state
    /// The size of the table is stored in logarithm base 2 format,
    /// with the **size of the table** being equal to `(1 << accuracy_log)`.
    /// This value is used so that the decoder knows how many bits to read from the bitstream.
    pub accuracy_log: u8,
    /// In this context, probability refers to the likelihood that a symbol occurs in the given data.
    /// Given this info, the encoder can assign shorter codes to symbols that appear more often,
    /// and longer codes that appear less often, then the decoder can use the probability
    /// to determine what code was assigned to what symbol.
    ///
    /// The probability of a single symbol is a value representing the proportion of times the symbol
    /// would fall within the data.
    ///
    /// If a symbol probability is set to `-1`, it means that the probability of a symbol
    /// occurring in the data is less than one.
    pub symbol_probabilities: Vec<i32>, //used while building the decode Vector
    /// The number of times each symbol occurs (The first entry being 0x0, the second being 0x1) and so on
    /// up until the highest possible symbol (255).
    symbol_counter: Vec<u32>,
}

impl FSETable {
    /// Initialize a new empty Finite State Entropy decoding table.
    pub fn new(max_symbol: u8) -> FSETable {
        FSETable {
            max_symbol,
            symbol_probabilities: Vec::with_capacity(256), //will never be more than 256 symbols because u8
            symbol_counter: Vec::with_capacity(256), //will never be more than 256 symbols because u8
            decode: Vec::new(),                      //depending on acc_log.
            accuracy_log: 0,
        }
    }

    /// Reset `self` and update `self`'s state to mirror the provided table.
    pub fn reinit_from(&mut self, other: &Self) {
        self.reset();
        self.symbol_counter.extend_from_slice(&other.symbol_counter);
        self.symbol_probabilities
            .extend_from_slice(&other.symbol_probabilities);
        self.decode.extend_from_slice(&other.decode);
        self.accuracy_log = other.accuracy_log;
    }

    /// Empty the table and clear all internal state.
    pub fn reset(&mut self) {
        self.symbol_counter.clear();
        self.symbol_probabilities.clear();
        self.decode.clear();
        self.accuracy_log = 0;
    }

    /// returns how many BYTEs (not bits) were read while building the decoder
    pub fn build_decoder(&mut self, source: &[u8], max_log: u8) -> Result<usize, FSETableError> {
        self.accuracy_log = 0;

        let bytes_read = self.read_probabilities(source, max_log)?;
        self.build_decoding_table()?;

        Ok(bytes_read)
    }

    /// Given the provided accuracy log, build a decoding table from that log.
    pub fn build_from_probabilities(
        &mut self,
        acc_log: u8,
        probs: &[i32],
    ) -> Result<(), FSETableError> {
        if acc_log == 0 {
            return Err(FSETableError::AccLogIsZero);
        }
        self.symbol_probabilities = probs.to_vec();
        self.accuracy_log = acc_log;
        self.build_decoding_table()
    }

    /// Initialize this table directly from a precomputed table of entries.
    pub(crate) fn init_precomputed(&mut self, acc_log: u8, entries: &[Entry]) {
        self.accuracy_log = acc_log;
        self.decode.clear();
        self.decode.extend_from_slice(entries);
    }

    /// Build the actual decoding table after probabilities have been read into the table.
    /// After this function is called, the decoding process can begin.
    fn build_decoding_table(&mut self) -> Result<(), FSETableError> {
        if self.symbol_probabilities.len() > self.max_symbol as usize + 1 {
            return Err(FSETableError::TooManySymbols {
                got: self.symbol_probabilities.len(),
            });
        }

        let table_size = 1usize << self.accuracy_log;
        let table_mask = table_size - 1;
        let step = (table_size >> 1) + (table_size >> 3) + 3;
        self.decode.resize(
            table_size,
            Entry {
                base_line: 0,
                num_bits: 0,
                symbol: 0,
            },
        );
        let decode = &mut self.decode[..table_size];

        let mut negative_idx = table_size; //will point to the highest index which is already occupied by a negative-probability-symbol
        self.symbol_counter.clear();
        self.symbol_counter
            .resize(self.symbol_probabilities.len(), 0);

        //first scan for all -1 probabilities and place them at the top of the table,
        //and record each positive symbol's starting next-state value
        for (symbol, &prob) in self.symbol_probabilities.iter().enumerate() {
            if prob == -1 {
                negative_idx -= 1;
                decode[negative_idx] = Entry {
                    symbol: symbol as u8,
                    base_line: 0,
                    num_bits: self.accuracy_log,
                };
            } else if prob > 0 {
                self.symbol_counter[symbol] = prob as u32;
            }
        }

        //then place in a semi-random order all of the other symbols
        let mut position = 0;
        for (idx, &prob) in self.symbol_probabilities.iter().enumerate() {
            if prob <= 0 {
                continue;
            }
            let symbol = idx as u8;

            //for each probability point the symbol gets one slot
            for _ in 0..prob {
                decode[position].symbol = symbol;

                position = (position + step) & table_mask;
                while position >= negative_idx {
                    position = (position + step) & table_mask;
                    //everything above negative_idx is already taken
                }
            }
        }

        // baselines and num_bits can only be calculated when all symbols have been spread
        let acc_log = u32::from(self.accuracy_log);
        let table_size_u32 = table_size as u32;
        for entry in &mut decode[..negative_idx] {
            let sym_idx = entry.symbol as usize;
            let next_state = self.symbol_counter[sym_idx];
            if next_state == 0 {
                entry.base_line = 0;
                entry.num_bits = 0;
                continue;
            }
            self.symbol_counter[sym_idx] = next_state + 1;

            // `next_state >= 1`, so `next_state | 1` has the exact same leading zeros while
            // letting LLVM emit a single `bsr` instead of a zero-check + cmov on baseline x86_64.
            let high_bit = 31 - (next_state | 1).leading_zeros();
            let nb = acc_log - high_bit;
            debug_assert!(nb <= acc_log);

            entry.base_line = (next_state << nb) - table_size_u32;
            entry.num_bits = nb as u8;
        }
        Ok(())
    }

    /// Read the accuracy log and the probability table from the source and return the number of bytes
    /// read. If the size of the table is larger than the provided `max_log`, return an error.
    fn read_probabilities(&mut self, source: &[u8], max_log: u8) -> Result<usize, FSETableError> {
        self.symbol_probabilities.clear(); //just clear, we will fill a probability for each entry anyways. No need to force new allocs here

        let mut total_bits: usize;
        let mut probability_counter: u32 = 0;

        if source.len() >= 8 {
            let mut bit_buf =
                u64::from_le_bytes(core::convert::TryInto::try_into(&source[..8]).unwrap());
            self.accuracy_log = ACC_LOG_OFFSET + ((bit_buf & 0xF) as u8);
            bit_buf >>= 4;
            let mut avail: u32 = 60;
            total_bits = 4;

            if self.accuracy_log > max_log {
                return Err(FSETableError::AccLogTooBig {
                    got: self.accuracy_log,
                    max: max_log,
                });
            }
            if self.accuracy_log == 0 {
                return Err(FSETableError::AccLogIsZero);
            }

            let probability_sum = 1u32 << self.accuracy_log;
            let mut fell_back = false;

            while probability_counter < probability_sum {
                // `accuracy_log <= 5 + 15 = 20`, so `bits_to_read <= 21 < 24`.
                if avail < 24 {
                    let byte_idx = total_bits >> 3;
                    if let Some(bytes) = source.get(byte_idx..byte_idx + 8) {
                        let bit_off = (total_bits & 7) as u32;
                        bit_buf =
                            u64::from_le_bytes(core::convert::TryInto::try_into(bytes).unwrap())
                                >> bit_off;
                        avail = 64 - bit_off;
                    } else {
                        fell_back = true;
                        break;
                    }
                }

                let max_remaining_value = probability_sum - probability_counter + 1;
                let bits_to_read = highest_bit_set(max_remaining_value);

                let unchecked_value = (bit_buf as u32) & ((1u32 << bits_to_read) - 1);
                let low_threshold = ((1u32 << bits_to_read) - 1) - max_remaining_value;
                let mask = (1u32 << (bits_to_read - 1)) - 1;
                let small_value = unchecked_value & mask;

                let value = if small_value < low_threshold {
                    let consumed = bits_to_read - 1;
                    bit_buf >>= consumed;
                    avail -= consumed;
                    total_bits += consumed as usize;
                    small_value
                } else {
                    bit_buf >>= bits_to_read;
                    avail -= bits_to_read;
                    total_bits += bits_to_read as usize;
                    if unchecked_value > mask {
                        unchecked_value - low_threshold
                    } else {
                        unchecked_value
                    }
                };

                let prob = (value as i32) - 1;
                self.symbol_probabilities.push(prob);
                if prob != 0 {
                    if prob > 0 {
                        probability_counter += prob as u32;
                    } else {
                        assert!(prob == -1);
                        probability_counter += 1;
                    }
                } else {
                    //fast skip further zero probabilities
                    loop {
                        if avail < 2 {
                            let byte_idx = total_bits >> 3;
                            if let Some(bytes) = source.get(byte_idx..byte_idx + 8) {
                                let bit_off = (total_bits & 7) as u32;
                                bit_buf = u64::from_le_bytes(
                                    core::convert::TryInto::try_into(bytes).unwrap(),
                                ) >> bit_off;
                                avail = 64 - bit_off;
                            } else {
                                let mut br = BitReader::from_bit_offset(source, total_bits);
                                loop {
                                    let skip_amount = br.get_bits(2)? as usize;
                                    self.symbol_probabilities
                                        .resize(self.symbol_probabilities.len() + skip_amount, 0);
                                    if skip_amount != 3 {
                                        break;
                                    }
                                }
                                total_bits = br.bits_read();
                                fell_back = true;
                                break;
                            }
                        }
                        let skip_amount = (bit_buf & 3) as usize;
                        bit_buf >>= 2;
                        avail -= 2;
                        total_bits += 2;
                        for _ in 0..skip_amount {
                            self.symbol_probabilities.push(0);
                        }
                        if skip_amount != 3 {
                            break;
                        }
                    }
                    if fell_back {
                        break;
                    }
                }
            }

            if fell_back && probability_counter < probability_sum {
                let mut br = BitReader::from_bit_offset(source, total_bits);
                while probability_counter < probability_sum {
                    let max_remaining_value = probability_sum - probability_counter + 1;
                    let bits_to_read = highest_bit_set(max_remaining_value);

                    let unchecked_value = br.get_bits(bits_to_read as usize)? as u32;

                    let low_threshold = ((1 << bits_to_read) - 1) - (max_remaining_value);
                    let mask = (1 << (bits_to_read - 1)) - 1;
                    let small_value = unchecked_value & mask;

                    let value = if small_value < low_threshold {
                        br.return_bits(1);
                        small_value
                    } else if unchecked_value > mask {
                        unchecked_value - low_threshold
                    } else {
                        unchecked_value
                    };

                    let prob = (value as i32) - 1;

                    self.symbol_probabilities.push(prob);
                    if prob != 0 {
                        if prob > 0 {
                            probability_counter += prob as u32;
                        } else {
                            assert!(prob == -1);
                            probability_counter += 1;
                        }
                    } else {
                        loop {
                            let skip_amount = br.get_bits(2)? as usize;

                            self.symbol_probabilities
                                .resize(self.symbol_probabilities.len() + skip_amount, 0);
                            if skip_amount != 3 {
                                break;
                            }
                        }
                    }
                }
                total_bits = br.bits_read();
            }

            if probability_counter != probability_sum {
                return Err(FSETableError::ProbabilityCounterMismatch {
                    got: probability_counter,
                    expected_sum: probability_sum,
                    symbol_probabilities: self.symbol_probabilities.clone(),
                });
            }
            if self.symbol_probabilities.len() > self.max_symbol as usize + 1 {
                return Err(FSETableError::TooManySymbols {
                    got: self.symbol_probabilities.len(),
                });
            }

            return Ok(total_bits.div_ceil(8));
        }

        let mut br = BitReader::new(source);
        self.accuracy_log = ACC_LOG_OFFSET + (br.get_bits(4)? as u8);
        if self.accuracy_log > max_log {
            return Err(FSETableError::AccLogTooBig {
                got: self.accuracy_log,
                max: max_log,
            });
        }
        if self.accuracy_log == 0 {
            return Err(FSETableError::AccLogIsZero);
        }

        let probability_sum = 1 << self.accuracy_log;

        while probability_counter < probability_sum {
            let max_remaining_value = probability_sum - probability_counter + 1;
            let bits_to_read = highest_bit_set(max_remaining_value);

            let unchecked_value = br.get_bits(bits_to_read as usize)? as u32;

            let low_threshold = ((1 << bits_to_read) - 1) - (max_remaining_value);
            let mask = (1 << (bits_to_read - 1)) - 1;
            let small_value = unchecked_value & mask;

            let value = if small_value < low_threshold {
                br.return_bits(1);
                small_value
            } else if unchecked_value > mask {
                unchecked_value - low_threshold
            } else {
                unchecked_value
            };
            //println!("{}, {}, {}", self.symbol_probablilities.len(), unchecked_value, value);

            let prob = (value as i32) - 1;

            self.symbol_probabilities.push(prob);
            if prob != 0 {
                if prob > 0 {
                    probability_counter += prob as u32;
                } else {
                    // probability -1 counts as 1
                    assert!(prob == -1);
                    probability_counter += 1;
                }
            } else {
                //fast skip further zero probabilities
                loop {
                    let skip_amount = br.get_bits(2)? as usize;

                    self.symbol_probabilities
                        .resize(self.symbol_probabilities.len() + skip_amount, 0);
                    if skip_amount != 3 {
                        break;
                    }
                }
            }
        }

        if probability_counter != probability_sum {
            return Err(FSETableError::ProbabilityCounterMismatch {
                got: probability_counter,
                expected_sum: probability_sum,
                symbol_probabilities: self.symbol_probabilities.clone(),
            });
        }
        if self.symbol_probabilities.len() > self.max_symbol as usize + 1 {
            return Err(FSETableError::TooManySymbols {
                got: self.symbol_probabilities.len(),
            });
        }

        let bytes_read = if br.bits_read().is_multiple_of(8) {
            br.bits_read() / 8
        } else {
            (br.bits_read() / 8) + 1
        };

        Ok(bytes_read)
    }
}

/// A single entry in an FSE table.
#[derive(Copy, Clone, Debug)]
pub struct Entry {
    /// This value is used as an offset value, and it is added
    /// to a value read from the stream to determine the next state value.
    pub base_line: u32,
    /// How many bits should be read from the stream when decoding this entry.
    pub num_bits: u8,
    /// The byte that should be put in the decode output when encountering this state.
    pub symbol: u8,
}

/// This value is added to the first 4 bits of the stream to determine the
/// `Accuracy_Log`
const ACC_LOG_OFFSET: u8 = 5;

fn highest_bit_set(x: u32) -> u32 {
    assert!(x > 0);
    u32::BITS - x.leading_zeros()
}

/// Builds a fixed-size FSE decoding table at compile time from a predefined distribution.
pub(crate) const fn build_predefined_fse_table<const N: usize>(
    acc_log: u8,
    probs: &[i32],
) -> [Entry; N] {
    let mut decode = [Entry {
        base_line: 0,
        num_bits: 0,
        symbol: 0,
    }; N];
    let table_size = 1usize << acc_log;
    assert!(table_size == N);
    let table_mask = table_size - 1;
    let step = (table_size >> 1) + (table_size >> 3) + 3;

    let mut negative_idx = table_size;
    let mut symbol_next = [0u32; 256];

    let mut s = 0;
    while s < probs.len() {
        let prob = probs[s];
        if prob == -1 {
            negative_idx -= 1;
            decode[negative_idx] = Entry {
                symbol: s as u8,
                base_line: 0,
                num_bits: acc_log,
            };
        } else if prob > 0 {
            symbol_next[s] = prob as u32;
        }
        s += 1;
    }

    let mut position = 0;
    let mut idx = 0;
    while idx < probs.len() {
        let prob = probs[idx];
        if prob > 0 {
            let mut k = 0;
            while k < prob {
                decode[position].symbol = idx as u8;
                position = (position + step) & table_mask;
                while position >= negative_idx {
                    position = (position + step) & table_mask;
                }
                k += 1;
            }
        }
        idx += 1;
    }

    let mut u = 0;
    while u < negative_idx {
        let sym = decode[u].symbol as usize;
        let next_state = symbol_next[sym];
        symbol_next[sym] = next_state + 1;
        let high_bit = 31 - next_state.leading_zeros();
        let nb = (acc_log as u32) - high_bit;
        decode[u].base_line = (next_state << nb) - (table_size as u32);
        decode[u].num_bits = nb as u8;
        u += 1;
    }

    decode
}
