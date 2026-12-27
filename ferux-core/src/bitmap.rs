//! Which numbers of a range are free: one bit for each number.
//!
//! The frame allocator uses it for the numbers of frames, and the range of
//! kernel memory for the numbers of pages. This module only does the
//! bookkeeping. It knows nothing about the memory behind a number, so it needs
//! no `unsafe` code.

#![forbid(unsafe_code)]

use core::ops::Range;

/// The number of bits in one word of a bitmap.
const WORD_BITS: usize = u64::BITS as usize;

/// A bitmap in the words `W`, which are a slice or an array of `u64`. A set bit
/// means that the number is free. So a number that must never be handed out
/// looks the same as one that is in use.
pub(crate) struct Bitmap<W> {
    words: W,
    /// The number of set bits.
    free: usize,
    /// No word before this one has a set bit, so a search can start here.
    search_from: usize,
}

/// Returns the number of words that a bitmap for `count` numbers needs.
pub(crate) const fn words_for(count: usize) -> usize {
    count.div_ceil(WORD_BITS)
}

// Kernel memory uses it, which host builds do not have.
#[cfg(any(target_os = "none", test))]
impl<const N: usize> Bitmap<[u64; N]> {
    /// Creates a bitmap for a static, in which no number is free yet. It holds
    /// only zeros, so the static takes no space in the kernel file.
    pub(crate) const fn empty() -> Self {
        Self {
            words: [0; N],
            free: 0,
            search_from: 0,
        }
    }
}

impl<W: AsRef<[u64]> + AsMut<[u64]>> Bitmap<W> {
    /// Creates a bitmap in `words`, in which no number is free yet.
    pub(crate) fn new(mut words: W) -> Self {
        words.as_mut().fill(0);
        let search_from = words.as_ref().len();
        Self {
            words,
            free: 0,
            search_from,
        }
    }

    /// How many numbers are free.
    pub(crate) fn free(&self) -> usize {
        self.free
    }

    /// Finds `count` free numbers in a row and marks them as used. Returns the
    /// first one, which is a multiple of `align`, or `None` if there is no such
    /// run.
    pub(crate) fn allocate(&mut self, count: usize, align: usize) -> Option<usize> {
        let first = self.find(count, align)?;
        let words = self.words.as_mut();
        for (word, mask) in masks(first..first + count) {
            words[word] &= !mask;
        }
        self.free -= count;
        while words.get(self.search_from) == Some(&0) {
            self.search_from += 1;
        }
        Some(first)
    }

    /// Marks `numbers` as free.
    ///
    /// # Panics
    ///
    /// If one of them is free already, or beyond the end of the bitmap. Then
    /// the same number could be handed out twice.
    pub(crate) fn release(&mut self, numbers: Range<usize>) {
        let words = self.words.as_mut();
        for (word, mask) in masks(numbers.clone()) {
            assert!(
                words[word] & mask == 0,
                "a number in {numbers:?} is free already"
            );
            words[word] |= mask;
        }
        self.free += numbers.len();
        self.search_from = self.search_from.min(numbers.start / WORD_BITS);
    }

    /// Returns the first number of the first run of `count` free numbers that
    /// starts at a multiple of `align`.
    fn find(&self, count: usize, align: usize) -> Option<usize> {
        let mut from = self.search_from * WORD_BITS;
        loop {
            let first = self.next_free(from)?.checked_next_multiple_of(align)?;
            let end = first.checked_add(count)?;
            if end > self.words.as_ref().len() * WORD_BITS {
                return None;
            }
            match self.last_used(first..end) {
                // No run can start at or before a used number.
                Some(used) => from = used + 1,
                None => return Some(first),
            }
        }
    }

    /// Returns the first free number at or after `from`.
    fn next_free(&self, from: usize) -> Option<usize> {
        let words = self.words.as_ref();
        masks(from..words.len() * WORD_BITS).find_map(|(word, mask)| {
            let free = words[word] & mask;
            (free != 0).then(|| word * WORD_BITS + free.trailing_zeros() as usize)
        })
    }

    /// Returns the last number in `numbers` that is used.
    fn last_used(&self, numbers: Range<usize>) -> Option<usize> {
        let words = self.words.as_ref();
        masks(numbers).rev().find_map(|(word, mask)| {
            let used = !words[word] & mask;
            (used != 0).then(|| word * WORD_BITS + used.ilog2() as usize)
        })
    }
}

/// Splits `numbers` into words of the bitmap: returns the index of each word,
/// and a mask with the bits of the numbers in it.
fn masks(numbers: Range<usize>) -> impl DoubleEndedIterator<Item = (usize, u64)> {
    let Range { start, end } = numbers;
    let words = if start < end {
        start / WORD_BITS..end.div_ceil(WORD_BITS)
    } else {
        0..0
    };
    words.map(move |word| {
        let base = word * WORD_BITS;
        let low = start.saturating_sub(base);
        let high = (end - base).min(WORD_BITS);
        (word, (u64::MAX >> (WORD_BITS - (high - low))) << low)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `test` on a bitmap for 256 numbers. Each pair in `free` is the start
    /// and the end of a range of free numbers.
    fn with_bitmap(free: &[(usize, usize)], test: impl FnOnce(&mut Bitmap<[u64; 4]>)) {
        // Old contents must not matter.
        let mut bitmap = Bitmap::new([u64::MAX; 4]);
        for &(start, end) in free {
            bitmap.release(start..end);
        }
        test(&mut bitmap);
    }

    #[test]
    fn masks_split_at_words() {
        let all = |numbers| masks(numbers).collect::<Vec<_>>();
        assert_eq!(all(0..0), []);
        assert_eq!(all(70..70), []);
        assert_eq!(all(3..5), [(0, 0b11000)]);
        assert_eq!(all(0..64), [(0, u64::MAX)]);
        assert_eq!(all(63..65), [(0, 1 << 63), (1, 1)]);
        assert_eq!(
            all(60..130),
            [(0, 0xf000_0000_0000_0000), (1, u64::MAX), (2, 0b11)]
        );
    }

    #[test]
    fn words_for_rounds_up() {
        assert_eq!(words_for(1), 1);
        assert_eq!(words_for(64), 1);
        assert_eq!(words_for(65), 2);
    }

    #[test]
    fn a_new_bitmap_has_no_free_numbers() {
        with_bitmap(&[], |bitmap| {
            assert_eq!(bitmap.free(), 0);
            assert_eq!(bitmap.allocate(1, 1), None);
        });
    }

    #[test]
    fn an_empty_bitmap_for_a_static_works_like_a_new_one() {
        let mut bitmap = Bitmap::<[u64; 4]>::empty();
        assert_eq!(bitmap.free(), 0);
        assert_eq!(bitmap.allocate(1, 1), None);
        bitmap.release(0..256);
        assert_eq!(bitmap.free(), 256);
        assert_eq!(bitmap.allocate(256, 1), Some(0));
        assert_eq!(bitmap.allocate(1, 1), None);
    }

    #[test]
    fn single_numbers_come_in_order_until_none_is_left() {
        with_bitmap(&[(2, 4), (130, 132)], |bitmap| {
            assert_eq!(bitmap.free(), 4);
            let numbers: Vec<_> = std::iter::from_fn(|| bitmap.allocate(1, 1)).collect();
            assert_eq!(numbers, [2, 3, 130, 131]);
            assert_eq!(bitmap.free(), 0);
        });
    }

    #[test]
    fn a_released_number_is_found_again() {
        with_bitmap(&[(0, 256)], |bitmap| {
            assert_eq!(bitmap.allocate(256, 1), Some(0));
            bitmap.release(200..201);
            bitmap.release(5..6);
            assert_eq!(bitmap.free(), 2);
            assert_eq!(bitmap.allocate(1, 1), Some(5));
            assert_eq!(bitmap.allocate(1, 1), Some(200));
            assert_eq!(bitmap.allocate(1, 1), None);
        });
    }

    #[test]
    fn runs_skip_gaps_and_cross_words() {
        with_bitmap(&[(0, 10), (11, 60), (62, 200)], |bitmap| {
            assert_eq!(bitmap.allocate(138, 1), Some(62));
            assert_eq!(bitmap.allocate(49, 1), Some(11));
            assert_eq!(bitmap.allocate(11, 1), None, "only 0..10 is left");
            assert_eq!(bitmap.allocate(10, 1), Some(0));
        });
    }

    #[test]
    fn runs_start_at_a_multiple_of_the_alignment() {
        with_bitmap(&[(1, 256)], |bitmap| {
            assert_eq!(bitmap.allocate(1, 64), Some(64));
            assert_eq!(bitmap.allocate(64, 64), Some(128));
            assert_eq!(bitmap.allocate(64, 64), Some(192));
            assert_eq!(bitmap.allocate(2, 64), None);
            assert_eq!(bitmap.allocate(2, 1), Some(1), "the gaps stay usable");
        });
    }

    #[test]
    fn requests_larger_than_the_bitmap_find_nothing() {
        with_bitmap(&[(1, 256)], |bitmap| {
            assert_eq!(bitmap.allocate(usize::MAX, 1), None);
            assert_eq!(bitmap.allocate(1, usize::MAX), None);
            assert_eq!(bitmap.allocate(256, 1), None);
            assert_eq!(bitmap.free(), 255);
        });
    }

    #[test]
    #[should_panic(expected = "is free already")]
    fn releasing_a_free_number_panics() {
        with_bitmap(&[(0, 8)], |bitmap| bitmap.release(7..9));
    }

    /// Compares the bitmap with a plain list of flags, over many requests in
    /// an order that looks random but is the same in every run.
    #[test]
    fn many_requests_match_a_simple_model() {
        const ROUNDS: usize = if cfg!(miri) { 500 } else { 20_000 };
        let usable = |number: usize| !(60..70).contains(&number) && number != 133;
        let mut model: Vec<bool> = (0..256).map(usable).collect();
        with_bitmap(&[(0, 60), (70, 133), (134, 256)], |bitmap| {
            let mut held: Vec<Range<usize>> = Vec::new();
            let mut seed = 1u64;
            // A linear congruential generator, with the constants of MMIX.
            let mut random = |limit: usize| {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (seed >> 33) as usize % limit
            };
            for _ in 0..ROUNDS {
                if random(2) == 0 && !held.is_empty() {
                    let numbers = held.swap_remove(random(held.len()));
                    bitmap.release(numbers.clone());
                    model[numbers].fill(true);
                } else {
                    let (count, align) = (1 + random(20), 1 << random(6));
                    let expected = (0..=256 - count)
                        .step_by(align)
                        .find(|&first| model[first..first + count].iter().all(|&free| free));
                    assert_eq!(bitmap.allocate(count, align), expected);
                    if let Some(first) = expected {
                        model[first..first + count].fill(false);
                        held.push(first..first + count);
                    }
                }
                assert_eq!(bitmap.free(), model.iter().filter(|&&free| free).count());
            }
        });
    }
}
