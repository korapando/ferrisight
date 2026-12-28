//! Fixed-capacity ring buffer for time-series history.
//!
//! Glances keeps a short history per metric to render sparklines and compute
//! rates. We use a simple ring buffer: writes wrap around and overwrite the
//! oldest sample once full. Reads are returned oldest-first.
//!
//! This is deliberately generic over `T` and `Clone` so it can hold raw
//! numeric samples (`f32`, `u64`) as well as small structs.

/// A ring buffer with a fixed capacity.
///
/// Stores up to `capacity` samples. Once full, each new [`History::push`]
/// overwrites the oldest entry. [`History::as_slice`] returns the live samples
/// in insertion order (oldest first) as a single contiguous slice.
///
/// # Implementation
/// The backing [`Vec`] is kept such that index `0` is always the oldest live
/// sample while the buffer is filling, and once full the vector is rotated so
/// that the oldest is always at the head. This makes [`History::as_slice`]
/// honest (no wrap-around to hide) at the cost of an O(capacity) rotation per
/// push once full — fine for the short histories (≤ a few hundred samples)
/// glances uses.
#[derive(Debug, Clone)]
pub struct History<T: Clone> {
    buf: Vec<T>,
    capacity: usize,
}

impl<T: Clone> History<T> {
    /// Create a new ring buffer that holds at most `capacity` samples.
    ///
    /// Panics if `capacity` is zero.
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "History capacity must be > 0");
        Self {
            buf: Vec::with_capacity(capacity),
            capacity,
        }
    }

    /// The maximum number of samples this buffer can hold.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The number of samples currently stored.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether the buffer holds no samples.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Whether the buffer is at capacity.
    pub fn is_full(&self) -> bool {
        self.buf.len() == self.capacity
    }

    /// Append a sample, overwriting the oldest entry if full.
    ///
    /// While filling, the sample is pushed to the end (so index 0 remains the
    /// oldest). Once full, the oldest (index 0) is removed and the new sample
    /// is pushed to the end, keeping the live region contiguous and
    /// oldest-first.
    pub fn push(&mut self, value: T) {
        if self.buf.len() < self.capacity {
            self.buf.push(value);
        } else {
            // Drop the oldest and append the newest. `Vec::rotate_left(1)`
            // would also work but `remove` + `push` is clearer and equally
            // correct for small buffers.
            self.buf.remove(0);
            self.buf.push(value);
        }
    }

    /// Clear all samples (capacity is unchanged).
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// View the live samples in insertion order (oldest first) as a
    /// contiguous slice.
    pub fn as_slice(&self) -> &[T] {
        self.buf.as_slice()
    }

    /// Iterate over live samples in insertion order (oldest first).
    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.buf.iter()
    }

    /// Return the live samples as a freshly-allocated `Vec` in insertion order
    /// (oldest first).
    pub fn to_vec(&self) -> Vec<T> {
        self.buf.clone()
    }
}

impl<T: Clone + Default> History<T> {
    /// Pre-fill the buffer with `capacity` default values (all "old").
    pub fn prefilled(capacity: usize) -> Self {
        let mut h = Self::new(capacity);
        for _ in 0..capacity {
            h.push(T::default());
        }
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_buffer() {
        let h: History<i32> = History::new(4);
        assert_eq!(h.capacity(), 4);
        assert_eq!(h.len(), 0);
        assert!(h.is_empty());
        assert!(!h.is_full());
        assert!(h.to_vec().is_empty());
        assert!(h.as_slice().is_empty());
    }

    #[test]
    fn partial_fill_keeps_insertion_order() {
        let mut h = History::new(4);
        h.push(1);
        h.push(2);
        h.push(3);
        assert_eq!(h.len(), 3);
        assert!(!h.is_full());
        assert_eq!(h.to_vec(), vec![1, 2, 3]);
        assert_eq!(h.as_slice(), &[1, 2, 3]);
    }

    #[test]
    fn wrap_around_overwrites_oldest() {
        let mut h = History::new(3);
        h.push(1);
        h.push(2);
        h.push(3);
        assert!(h.is_full());
        h.push(4); // overwrites 1
        h.push(5); // overwrites 2
        assert_eq!(h.len(), 3);
        assert_eq!(h.to_vec(), vec![3, 4, 5]);
        assert_eq!(h.as_slice(), &[3, 4, 5]);
    }

    #[test]
    fn full_wrap_many_cycles() {
        let mut h = History::new(3);
        for v in 1..=9 {
            h.push(v);
        }
        // capacity 3, pushed 9 → oldest-first live should be [7,8,9]
        assert_eq!(h.to_vec(), vec![7, 8, 9]);
        assert_eq!(h.as_slice(), &[7, 8, 9]);
    }

    #[test]
    fn clear_resets() {
        let mut h = History::new(4);
        h.push(1);
        h.push(2);
        h.clear();
        assert_eq!(h.len(), 0);
        assert!(h.is_empty());
        assert_eq!(h.capacity(), 4);
        h.push(99);
        assert_eq!(h.to_vec(), vec![99]);
    }

    #[test]
    fn iter_is_oldest_first() {
        let mut h = History::new(3);
        h.push(1);
        h.push(2);
        h.push(3);
        h.push(4);
        let collected: Vec<_> = h.iter().cloned().collect();
        assert_eq!(collected, vec![2, 3, 4]);
    }

    #[test]
    #[should_panic(expected = "capacity must be > 0")]
    fn zero_capacity_panics() {
        let _ = History::<u64>::new(0);
    }

    #[test]
    fn prefilled_full_of_defaults() {
        let h: History<u64> = History::prefilled(5);
        assert!(h.is_full());
        assert_eq!(h.len(), 5);
        assert_eq!(h.to_vec(), vec![0, 0, 0, 0, 0]);
    }

    #[test]
    fn handles_floats() {
        let mut h = History::new(60);
        for i in 0..70 {
            h.push(i as f32 * 1.5);
        }
        // capacity 60 → last 60 of 0..70 are 10..=69
        let v = h.to_vec();
        assert_eq!(v.len(), 60);
        assert_eq!(v[0], 10.0 * 1.5);
        assert_eq!(v[59], 69.0 * 1.5);
    }
}
