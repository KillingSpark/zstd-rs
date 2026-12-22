//! This module contains the decompress_literals function, used to take a
//! parsed literals header and a source and decompress it.

use super::super::blocks::literals_section::{LiteralsSection, LiteralsSectionType};
use super::scratch::HuffmanScratch;
use crate::bit_io::BitReaderReversed;
use crate::decoding::errors::DecompressLiteralsError;
use crate::huff0::{decode_four_streams, HuffmanDecoder};
use alloc::vec::Vec;

/// Decode and decompress the provided literals section into the start of `target`,
/// reusing `target`'s initialized high-water storage to avoid zero-filling every block.
/// Returns the number of compressed bytes read; the decoded literals occupy
/// `target[..section.regenerated_size as usize]`.
pub fn decode_literals(
    section: &LiteralsSection,
    scratch: &mut HuffmanScratch,
    source: &[u8],
    target: &mut Vec<u8>,
) -> Result<u32, DecompressLiteralsError> {
    let regen = section.regenerated_size as usize;
    match section.ls_type {
        LiteralsSectionType::Raw => {
            if target.len() < regen {
                target.resize(regen, 0);
            }
            target[..regen].copy_from_slice(&source[..regen]);
            Ok(section.regenerated_size)
        }
        LiteralsSectionType::RLE => {
            if target.len() < regen {
                target.resize(regen, 0);
            }
            target[..regen].fill(source[0]);
            Ok(1)
        }
        LiteralsSectionType::Compressed | LiteralsSectionType::Treeless => {
            let bytes_read = decompress_literals(section, scratch, source, target)?;

            //return sum of used bytes
            Ok(bytes_read)
        }
    }
}

/// Decompress the provided literals section and source into the provided `target`.
/// This function is used when the literals section is `Compressed` or `Treeless`
///
/// Returns the number of bytes read.
fn decompress_literals(
    section: &LiteralsSection,
    scratch: &mut HuffmanScratch,
    source: &[u8],
    target: &mut Vec<u8>,
) -> Result<u32, DecompressLiteralsError> {
    use DecompressLiteralsError as err;

    let compressed_size = section.compressed_size.ok_or(err::MissingCompressedSize)? as usize;
    let num_streams = section.num_streams.ok_or(err::MissingNumStreams)?;
    let regen = section.regenerated_size as usize;

    if target.capacity() < regen {
        target.reserve(regen - target.len());
    }
    let source = &source[0..compressed_size];
    let mut bytes_read = 0;

    match section.ls_type {
        LiteralsSectionType::Compressed => {
            //read Huffman tree description
            bytes_read += scratch.table.build_decoder(source)?;
            vprintln!("Built huffman table using {} bytes", bytes_read);
        }
        LiteralsSectionType::Treeless if scratch.table.max_num_bits == 0 => {
            return Err(err::UninitializedHuffmanTable);
        }

        _ => { /* nothing to do, huffman tree has been provided by previous block */ }
    }

    let source = &source[bytes_read as usize..];

    if num_streams == 4 {
        //build jumptable
        if source.len() < 6 {
            return Err(err::MissingBytesForJumpHeader { got: source.len() });
        }
        let jump1 = source[0] as usize + ((source[1] as usize) << 8);
        let jump2 = jump1 + source[2] as usize + ((source[3] as usize) << 8);
        let jump3 = jump2 + source[4] as usize + ((source[5] as usize) << 8);
        bytes_read += 6;
        let source = &source[6..];

        if source.len() < jump3 {
            return Err(err::MissingBytesForLiterals {
                got: source.len(),
                needed: jump3,
            });
        }

        //decode 4 streams
        let stream1 = &source[..jump1];
        let stream2 = &source[jump1..jump2];
        let stream3 = &source[jump2..jump3];
        let stream4 = &source[jump3..];

        // The four streams side by side, if they are as the format says. If not, one after
        // the other, which also finds out what is wrong with them.
        let streams = [stream1, stream2, stream3, stream4];
        if target.len() < regen {
            target.resize(regen, 0);
        }
        let decoded = decode_four_streams(&scratch.table, streams, &mut target[..regen]);
        if !decoded {
            target.clear();
            for stream in streams {
                let mut decoder = HuffmanDecoder::new(&scratch.table);
                let mut br = BitReaderReversed::new(stream);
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
                    return Err(DecompressLiteralsError::ExtraPadding { skipped_bits });
                }
                decoder.init_state(&mut br);

                while br.bits_remaining() > -(scratch.table.max_num_bits as isize) {
                    target.push(decoder.decode_symbol());
                    decoder.next_state(&mut br);
                }
                if br.bits_remaining() != -(scratch.table.max_num_bits as isize) {
                    return Err(DecompressLiteralsError::BitstreamReadMismatch {
                        read_til: br.bits_remaining(),
                        expected: -(scratch.table.max_num_bits as isize),
                    });
                }
            }
            if target.len() != regen {
                return Err(DecompressLiteralsError::DecodedLiteralCountMismatch {
                    decoded: target.len(),
                    expected: regen,
                });
            }
        }

        bytes_read += source.len() as u32;
    } else {
        //just decode the one stream
        assert!(num_streams == 1);
        target.clear();
        let mut decoder = HuffmanDecoder::new(&scratch.table);
        let mut br = BitReaderReversed::new(source);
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
            return Err(DecompressLiteralsError::ExtraPadding { skipped_bits });
        }
        decoder.init_state(&mut br);
        while br.bits_remaining() > -(scratch.table.max_num_bits as isize) {
            target.push(decoder.decode_symbol());
            decoder.next_state(&mut br);
        }
        bytes_read += source.len() as u32;
        if target.len() != regen {
            return Err(DecompressLiteralsError::DecodedLiteralCountMismatch {
                decoded: target.len(),
                expected: regen,
            });
        }
    }

    Ok(bytes_read)
}
