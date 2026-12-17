//! Which frames are free: one bit for each frame.
//!
//! This module only does the bookkeeping, with frame numbers. It never
//! touches the frames themselves, so it needs no `unsafe` code.

#![forbid(unsafe_code)]

use core::ops::Range;

/// The number of frames that one word of the bitmap covers.
const WORD_BITS: usize = u64::BITS as usize;

/// A bitmap of frames. A set bit means that the frame is free, so frames that
/// are not memory at all look the same as frames that are in use.
pub(super) struct Bitmap<'a> {
    words: &'a mut [u64],
    /// The number of free frames, which is the number of set bits.
    free: usize,
    /// No word before this one has a set bit, so a search can start here.
    search_from: usize,
}

impl<'a> Bitmap<'a> {
    /// Returns the number of words that a bitmap for `frames` frames needs.
    pub(super) const fn words_for(frames: usize) -> usize {
        frames.div_ceil(WORD_BITS)
    }

    /// Creates a bitmap in `words`, in which no frame is free yet.
    pub(super) fn new(words: &'a mut [u64]) -> Self {
        words.fill(0);
        let search_from = words.len();
        Self {
            words,
            free: 0,
            search_from,
        }
    }

    /// The number of free frames.
    pub(super) fn free(&self) -> usize {
        self.free
    }

    /// Finds `count` free frames in a row and marks them as used. Returns the
    /// number of the first one, which is a multiple of `align`, or `None` if
    /// there is no such run.
    pub(super) fn allocate(&mut self, count: usize, align: usize) -> Option<usize> {
        let first = self.find(count, align)?;
        for (word, mask) in masks(first..first + count) {
            self.words[word] &= !mask;
        }
        self.free -= count;
        while self.words.get(self.search_from) == Some(&0) {
            self.search_from += 1;
        }
        Some(first)
    }

    /// Marks `frames` as free.
    ///
    /// # Panics
    ///
    /// If one of them is free already, or beyond the end of the bitmap. Then
    /// the same memory could be handed out twice.
    pub(super) fn release(&mut self, frames: Range<usize>) {
        for (word, mask) in masks(frames.clone()) {
            assert!(
                self.words[word] & mask == 0,
                "a frame in {frames:?} is free already"
            );
            self.words[word] |= mask;
        }
        self.free += frames.len();
        self.search_from = self.search_from.min(frames.start / WORD_BITS);
    }

    /// Returns the first frame of the first run of `count` free frames that
    /// starts at a multiple of `align`.
    fn find(&self, count: usize, align: usize) -> Option<usize> {
        let mut from = self.search_from * WORD_BITS;
        loop {
            let first = self.next_free(from)?.checked_next_multiple_of(align)?;
            let end = first.checked_add(count)?;
            if end > self.words.len() * WORD_BITS {
                return None;
            }
            match self.last_used(first..end) {
                // No run can start at or before a used frame.
                Some(used) => from = used + 1,
                None => return Some(first),
            }
        }
    }

    /// Returns the first free frame at or after `from`.
    fn next_free(&self, from: usize) -> Option<usize> {
        masks(from..self.words.len() * WORD_BITS).find_map(|(word, mask)| {
            let free = self.words[word] & mask;
            (free != 0).then(|| word * WORD_BITS + free.trailing_zeros() as usize)
        })
    }

    /// Returns the last frame in `frames` that is used.
    fn last_used(&self, frames: Range<usize>) -> Option<usize> {
        masks(frames).rev().find_map(|(word, mask)| {
            let used = !self.words[word] & mask;
            (used != 0).then(|| word * WORD_BITS + used.ilog2() as usize)
        })
    }
}

/// Splits `frames` into words of the bitmap: returns the index of each word,
/// and a mask with the bits of the frames in it.
fn masks(frames: Range<usize>) -> impl DoubleEndedIterator<Item = (usize, u64)> {
    let Range { start, end } = frames;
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

    /// Runs `test` on a bitmap for 256 frames. Each pair in `free` is the start
    /// and the end of a range of free frames.
    fn with_bitmap(free: &[(usize, usize)], test: impl FnOnce(&mut Bitmap)) {
        // Old contents must not matter.
        let mut words = [u64::MAX; 4];
        let mut bitmap = Bitmap::new(&mut words);
        for &(start, end) in free {
            bitmap.release(start..end);
        }
        test(&mut bitmap);
    }

    #[test]
    fn masks_split_at_words() {
        let all = |frames| masks(frames).collect::<Vec<_>>();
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
        assert_eq!(Bitmap::words_for(1), 1);
        assert_eq!(Bitmap::words_for(64), 1);
        assert_eq!(Bitmap::words_for(65), 2);
    }

    #[test]
    fn a_new_bitmap_has_no_free_frames() {
        with_bitmap(&[], |bitmap| {
            assert_eq!(bitmap.free(), 0);
            assert_eq!(bitmap.allocate(1, 1), None);
        });
    }

    #[test]
    fn single_frames_come_in_order_until_none_is_left() {
        with_bitmap(&[(2, 4), (130, 132)], |bitmap| {
            assert_eq!(bitmap.free(), 4);
            let frames: Vec<_> = std::iter::from_fn(|| bitmap.allocate(1, 1)).collect();
            assert_eq!(frames, [2, 3, 130, 131]);
            assert_eq!(bitmap.free(), 0);
        });
    }

    #[test]
    fn a_released_frame_is_found_again() {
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
    fn requests_larger_than_any_memory_find_nothing() {
        with_bitmap(&[(1, 256)], |bitmap| {
            assert_eq!(bitmap.allocate(usize::MAX, 1), None);
            assert_eq!(bitmap.allocate(1, usize::MAX), None);
            assert_eq!(bitmap.allocate(256, 1), None);
            assert_eq!(bitmap.free(), 255);
        });
    }

    #[test]
    #[should_panic(expected = "is free already")]
    fn releasing_a_free_frame_panics() {
        with_bitmap(&[(0, 8)], |bitmap| bitmap.release(7..9));
    }

    /// Compares the bitmap with a plain list of flags, over many requests in
    /// an order that looks random but is the same in every run.
    #[test]
    fn many_requests_match_a_simple_model() {
        const ROUNDS: usize = if cfg!(miri) { 500 } else { 20_000 };
        let usable = |frame: usize| !(60..70).contains(&frame) && frame != 133;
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
                    let frames = held.swap_remove(random(held.len()));
                    bitmap.release(frames.clone());
                    model[frames].fill(true);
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
