#[cfg(test)]
mod tests {
    use super::{code_offset, repeat_offsets, INITIAL_REP_OFFSETS};
    use crate::decoding::sequence_execution::do_offset_history;

    /// Deterministic xorshift so that a failure is reproducible without pulling in
    /// a random number generator.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u32 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            (x >> 32) as u32
        }

        fn below(&mut self, bound: u32) -> u32 {
            self.next() % bound
        }
    }

    /// The `of` value we emit has to be decoded back into the offset the matcher
    /// produced, and both sides have to end up with the same history. Driving the
    /// encoder and the real decoder function over the same stream of
    /// (offset, literal length) pairs is what keeps them from drifting apart.
    #[test]
    fn encoded_offsets_decode_back_to_the_same_offsets() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let mut encoder = INITIAL_REP_OFFSETS;
        let mut decoder = INITIAL_REP_OFFSETS;

        for step in 0..20_000 {
            // Bias the pool towards the values currently in the history, so that
            // all three repeat codes and the "history[0] - 1" corner are actually
            // reached instead of drowning in new offsets.
            let offset = match rng.below(10) {
                0..=4 => {
                    let pick = decoder[rng.below(3) as usize];
                    if pick > 1 {
                        pick
                    } else {
                        1 + rng.below(64)
                    }
                }
                5 => decoder[0].saturating_sub(1).max(1),
                6 => 1 + rng.below(3),
                7 => decoder[rng.below(3) as usize] + 1,
                _ => 1 + rng.below(4096),
            };
            let lit_len = if rng.below(4) == 0 {
                0
            } else {
                1 + rng.below(40)
            };

            let repeat = repeat_offsets(encoder, lit_len).contains(&offset);
            let of = code_offset(&mut encoder, offset, lit_len);
            let decoded = do_offset_history(of, lit_len, &mut decoder);

            assert!(of > 0, "of must never be zero");
            assert_eq!(
                of <= 3,
                repeat,
                "step {step}: repeat_offsets says {repeat} but the code for offset={offset} (lit_len={lit_len}) is {of}"
            );
            assert_eq!(
                decoded, offset,
                "step {step}: of={of} decoded to {decoded}, wanted {offset} (lit_len={lit_len})"
            );
            assert_eq!(encoder, decoder, "step {step}: offset history diverged");
        }
    }

    /// Repeat codes have to be preferred over a fresh offset, otherwise the whole
    /// exercise is pointless: this pins the codes down example by example.
    #[test]
    fn repeat_codes_are_used_when_the_offset_is_in_the_history() {
        let mut rep = [100, 200, 300];

        // Non-empty literal run: 1/2/3 address history entries 0/1/2 directly.
        assert_eq!(code_offset(&mut rep, 100, 5), 1); // history untouched
        assert_eq!(code_offset(&mut rep, 300, 5), 3); // shift -> [300, 100, 200]
        assert_eq!(rep, [300, 100, 200]);

        let mut rep = [100, 200, 300];
        assert_eq!(code_offset(&mut rep, 300, 1), 3); // -> [300, 100, 200]

        // Empty literal run shifts the reference by one: 1 and 2 address
        // history entries 1 and 2, and 3 means "history[0] - 1".
        let mut rep = [100, 200, 300];
        assert_eq!(code_offset(&mut rep, 200, 0), 1);
        assert_eq!(rep, [200, 100, 300]);

        let mut rep = [100, 200, 300];
        assert_eq!(code_offset(&mut rep, 300, 0), 2);
        assert_eq!(rep, [300, 100, 200]);

        let mut rep = [100, 200, 300];
        assert_eq!(code_offset(&mut rep, 99, 0), 3);
        assert_eq!(rep, [99, 100, 200]);

        // history[0] itself cannot be addressed with an empty literal run.
        let mut rep = [100, 200, 300];
        assert_eq!(code_offset(&mut rep, 100, 0), 103);
        assert_eq!(rep, [100, 100, 200]);
    }

    /// The set the matcher searches has to be exactly the set that has a short
    /// code: searching one offset too many wastes work, one too few loses the win.
    #[test]
    fn repeat_offsets_are_exactly_what_has_a_short_code() {
        for lit_len in [0u32, 1, 9] {
            for rep in [
                [1, 4, 8],
                [37, 11, 250],
                [3, 5, 7],
                [100, 101, 102],
                [2, 2, 2],
            ] {
                let codable = repeat_offsets(rep, lit_len);
                for offset in 1u32..300 {
                    let mut working = rep;
                    let expected = codable.contains(&offset);
                    let of = code_offset(&mut working, offset, lit_len);
                    assert_eq!(
                        expected,
                        of <= 3,
                        "rep={rep:?} lit_len={lit_len} offset={offset} -> of={of}"
                    );
                }
            }
        }
    }

    /// A freshly created frame must not inherit the history of the previous one.
    #[test]
    fn history_starts_from_the_decoder_initial_state() {
        let scratch = crate::decoding::scratch::DecoderScratch::new(1024 * 128);
        assert_eq!(INITIAL_REP_OFFSETS, scratch.offset_hist);
    }
}
