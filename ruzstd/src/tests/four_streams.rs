//! `decode_four_streams` has to give what four runs of `HuffmanDecoder` give, one stream
//! after the other, or nothing at all.

use crate::bit_io::{BitReaderReversed, BitWriter};
use crate::huff0::huff0_encoder;
use crate::huff0::{decode_four_streams, HuffmanDecoder, HuffmanTable};
use alloc::vec;
use alloc::vec::Vec;

/// The four streams one after the other, as the literals section decoder reads them. None
/// where that decoder returns an error, which includes a result that is not `len` long.
fn one_by_one(table: &HuffmanTable, streams: [&[u8]; 4], len: usize) -> Option<Vec<u8>> {
    let mut target = Vec::new();
    for stream in streams {
        let mut decoder = HuffmanDecoder::new(table);
        let mut br = BitReaderReversed::new(stream);
        let mut skipped_bits = 0;
        loop {
            let val = br.get_bits(1);
            skipped_bits += 1;
            if val == 1 || skipped_bits > 8 {
                break;
            }
        }
        if skipped_bits > 8 {
            return None;
        }
        decoder.init_state(&mut br);
        while br.bits_remaining() > -(table.max_num_bits as isize) {
            target.push(decoder.decode_symbol());
            decoder.next_state(&mut br);
        }
        if br.bits_remaining() != -(table.max_num_bits as isize) {
            return None;
        }
    }
    if target.len() != len {
        return None;
    }
    Some(target)
}

/// Splits what `encode4x` wrote after the table at the three sizes of its jump table.
fn split(streams: &[u8], sizes: [usize; 3]) -> Option<[&[u8]; 4]> {
    let [size1, size2, size3] = sizes;
    let stream1 = streams.get(..size1)?;
    let stream2 = streams.get(size1..size1 + size2)?;
    let stream3 = streams.get(size1 + size2..size1 + size2 + size3)?;
    let stream4 = streams.get(size1 + size2 + size3..)?;
    Some([stream1, stream2, stream3, stream4])
}

/// Decodes both ways and compares. Returns whether the fast way took the streams.
fn check(table: &HuffmanTable, streams: [&[u8]; 4], len: usize) -> bool {
    // Bytes around the target show a write outside of it, which safe code cannot do, and
    // what is in the target before shows a symbol that was not written.
    let mut target = vec![0xA5u8; len];
    let fast = decode_four_streams(table, streams, &mut target);
    if fast {
        let expected = one_by_one(table, streams, len);
        assert!(expected.as_deref() == Some(target.as_slice()));
    }
    fast
}

/// Weights of a Huffman table with codes of 1 to 11 bits, the most the format allows.
const LONG_CODES: [usize; 12] = [1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

#[test]
fn four_streams_are_four_times_one_stream() {
    // xorshift, so that the test needs no dependency
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut below = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };

    let rounds = if cfg!(miri) { 12 } else { 400 };
    let (mut taken, mut taken_damaged, mut refused_damaged) = (0, 0, 0);
    let (mut shortest_code, mut longest_code) = (u8::MAX, 0);
    for round in 0..rounds {
        // Data with few or many different symbols, of which some are rare, and sizes of
        // every remainder when divided by four. The encoder makes codes of up to 8 bits for
        // it. Every fourth round has a table made by hand, with codes of 1 to 11 bits.
        let long_codes = round % 4 == 1;
        let symbols = 2 + below(if round % 3 == 0 { 254 } else { 30 });
        let skew = 1 + below(4);
        let len = 4 + below(if cfg!(miri) { 400 } else { 6000 });
        if 3 * len.div_ceil(4) > len {
            // Not a split that the encoder can make
            continue;
        }
        let data: Vec<u8> = (0..len)
            .map(|_| {
                if long_codes {
                    return below(LONG_CODES.len()) as u8;
                }
                let mut symbol = below(symbols);
                for _ in 0..skew {
                    symbol = below(symbol + 1);
                }
                symbol as u8
            })
            .collect();
        if data.iter().all(|x| *x == data[0]) {
            continue;
        }

        let mut writer = BitWriter::new();
        let encoder_table = if long_codes {
            huff0_encoder::HuffmanTable::build_from_weights(&LONG_CODES)
        } else {
            huff0_encoder::HuffmanTable::build_from_data(&data)
        };
        let mut encoder = huff0_encoder::HuffmanEncoder::new(&encoder_table, &mut writer);
        encoder.encode4x(&data, true);
        let encoded = writer.dump();

        let mut table = HuffmanTable::new();
        let table_bytes = table.build_decoder(&encoded).unwrap() as usize;
        let (jumps, streams) = encoded[table_bytes..].split_at(6);
        let size = |i: usize| usize::from(jumps[i]) + (usize::from(jumps[i + 1]) << 8);
        let sizes = [size(0), size(2), size(4)];
        shortest_code = shortest_code.min(table.max_num_bits);
        longest_code = longest_code.max(table.max_num_bits);

        // As the encoder made them
        let good = split(streams, sizes).unwrap();
        assert_eq!(one_by_one(&table, good, len).as_deref(), Some(&data[..]));
        let fast = check(&table, good, len);
        // Only streams of fewer than eight bytes are left to the slow way
        assert_eq!(fast, good.iter().all(|stream| stream.len() >= 8));
        taken += fast as usize;

        // One thing wrong at a time
        for _ in 0..if cfg!(miri) { 6 } else { 60 } {
            let mut streams = streams.to_vec();
            let mut sizes = sizes;
            let mut len = len;
            match below(6) {
                0 => {
                    let at = below(streams.len());
                    streams[at] ^= 1 << below(8);
                }
                1 => {
                    // A stream that ends one byte late, and the next that starts there
                    let which = below(3);
                    sizes[which] += 1;
                    if below(2) == 0 {
                        sizes[(which + 1) % 3] = sizes[(which + 1) % 3].saturating_sub(1);
                    }
                }
                2 => sizes[below(3)] -= 1,
                3 => len = (len + below(9)).saturating_sub(4),
                4 => drop(streams.pop()),
                _ => {
                    // No end mark, or one at another bit
                    let which = below(4);
                    let end = sizes[..which.min(3)].iter().sum::<usize>();
                    let end = if which == 3 { streams.len() } else { end };
                    if end > 0 {
                        streams[end - 1] = [0, 1, 0x80, 0xFF][below(4)];
                    }
                }
            }
            if let Some(damaged) = split(&streams, sizes) {
                if check(&table, damaged, len) {
                    taken_damaged += 1;
                } else {
                    refused_damaged += 1;
                }
            }
        }
    }
    // Both ways out were taken, with tables of the smallest and of the largest size, and
    // some damage is of a kind that leaves streams that still decode.
    assert!(taken > rounds / 2);
    assert!(refused_damaged > rounds);
    assert!(taken_damaged > 0);
    assert!(longest_code == 11);
    // The few rounds under Miri do not always have data of two symbols only
    assert!(shortest_code == 1 || cfg!(miri));
}
