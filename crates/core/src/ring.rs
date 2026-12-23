//! Lock-free, interrupt-safe SPSC ring buffer for high-frequency input events.
//!
//! This buffer is designed for single-producer/single-consumer handoff (e.g. ISR or
//! hardware reader thread -> compositor/service thread). It stores raw events without
//! heap allocation in the hot path and avoids locks. The canonical [`crate::event::InputEvent`]
//! is richer (heap-allocated strings) and not suitable for ISR/zero-copy ring storage;
//! use [`RawInputEvent`] here.
//!
//! # Safety / invariants
//! - Capacity MUST be a power of two.
//! - Only one producer may push and only one consumer may pop. Safe code gets
//!   this from [`InputRingBuffer::split`] or [`InputRingBuffer::channel`], whose
//!   [`Producer`] and [`Consumer`] handles cannot be cloned; the raw
//!   [`InputRingBuffer::push`] and [`InputRingBuffer::pop`] are `unsafe`.
//! - [`RawInputEvent`] must be [`Copy`] (or trivially movable). Do not rely on destructors
//!   running in the producer on push failure in an ISR.
//! - Indices use wrapping arithmetic with masking; the buffer always leaves one slot empty
//!   to distinguish full from empty (usable capacity = `capacity() - 1`).

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::ops::Deref;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Raw hardware/input sample suitable for lock-free transfer across a ring buffer.
///
/// This is deliberately minimal and `#[repr(C)]` for predictable layout. It does not
/// include device routing or the full SHER input metadata (use [`crate::event::InputEvent`]
/// after normalization).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct RawInputEvent {
    pub event_type: u16, // EV_KEY=1, EV_REL=2, EV_ABS=3
    pub code: u16,
    pub value: i32,
    pub timestamp: u64,
}

/// Error returned when the ring buffer is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError<T> {
    /// The buffer has no free slots; the event is returned unchanged.
    Full(T),
}

impl<T> std::fmt::Display for PushError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PushError::Full(_) => write!(f, "ring buffer full"),
        }
    }
}

impl<T: std::fmt::Debug> std::error::Error for PushError<T> {}

/// Lock-free SPSC ring buffer.
pub struct InputRingBuffer<T, const N: usize> {
    buffer: UnsafeCell<[MaybeUninit<T>; N]>,
    head: AtomicUsize, // written by producer
    tail: AtomicUsize, // written by consumer
}

impl<T, const N: usize> InputRingBuffer<T, N> {
    const MASK: usize = if N == 0 { 0 } else { N - 1 };

    const fn assert_power_of_two() {
        assert!(
            N != 0 && (N & (N - 1)) == 0,
            "ring buffer size must be power of two"
        );
    }

    /// Create a new empty ring buffer.
    #[allow(clippy::declare_interior_mutable_const)]
    pub const fn new() -> Self {
        Self::assert_power_of_two();
        // SAFETY: MaybeUninit is valid to hold uninitialized values.
        let buffer = [const { MaybeUninit::uninit() }; N];
        Self {
            buffer: UnsafeCell::new(buffer),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    /// Total capacity of the buffer (including the one slot reserved to distinguish
    /// full from empty). Usable capacity is `capacity() - 1`.
    #[inline]
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Maximum number of elements that can be stored without blocking/overflow.
    #[inline]
    pub const fn usable_capacity(&self) -> usize {
        if N == 0 {
            0
        } else {
            N - 1
        }
    }

    /// Number of elements currently available to pop.
    #[inline]
    pub fn len(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        head.wrapping_sub(tail)
    }

    /// True if the buffer contains no elements.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// True if the buffer has no free slots.
    #[inline]
    pub fn is_full(&self) -> bool {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        head.wrapping_sub(tail) == self.usable_capacity()
    }

    /// Split the buffer into its producer and consumer handles.
    ///
    /// Each handle can be moved to its own thread but not cloned, and the
    /// buffer stays mutably borrowed while they exist, so safe code can
    /// never have two producers or two consumers.
    ///
    /// ```compile_fail,E0599
    /// let mut ring = sher_input_core::InputRingBuffer::<u32, 8>::new();
    /// let (producer, _consumer) = ring.split();
    /// let second = producer.clone(); // a second producer is refused
    /// ```
    ///
    /// ```compile_fail,E0133
    /// let mut ring = sher_input_core::InputRingBuffer::<u32, 8>::new();
    /// let shared = &ring;
    /// shared.push(1); // the raw method is unsafe
    /// ```
    pub fn split(&mut self) -> (Producer<&Self>, Consumer<&Self>) {
        let ring: &Self = self;
        (Producer { ring }, Consumer { ring })
    }

    /// Create a heap-allocated buffer and return its owned producer and
    /// consumer handles (`'static`, for handing to separate threads).
    pub fn channel() -> (Producer<Arc<Self>>, Consumer<Arc<Self>>) {
        let ring = Arc::new(Self::new());
        (
            Producer {
                ring: Arc::clone(&ring),
            },
            Consumer { ring },
        )
    }

    /// Attempt to push an element. Returns `Err(PushError::Full(value))` if full.
    ///
    /// Prefer [`Producer::push`], which enforces the single-producer rule.
    ///
    /// # Safety
    /// No other thread may call `push` on this buffer while this call runs
    /// (single producer). Two concurrent producers would write the same slot.
    /// This method uses `Ordering::Acquire` when loading `tail` and
    /// `Ordering::Release` when storing `head` to synchronize with the consumer.
    #[inline]
    pub unsafe fn push(&self, value: T) -> Result<(), PushError<T>> {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= self.usable_capacity() {
            return Err(PushError::Full(value));
        }
        let idx = head & Self::MASK;
        // SAFETY: `idx` is < N by masking. We have a slot reserved (one-slot-empty),
        // and only the producer writes to this slot while `head == idx` and before
        // publishing `head+1`. The consumer will not read until it observes the new
        // `head` with Acquire. `MaybeUninit::write` does not drop the old value.
        unsafe {
            (*(*self.buffer.get()).as_mut_ptr().add(idx)).write(value);
        }
        self.head.store(head.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Attempt to pop an element. Returns `None` if empty.
    ///
    /// Prefer [`Consumer::pop`], which enforces the single-consumer rule.
    ///
    /// # Safety
    /// No other thread may call `pop` or `clear` on this buffer while this
    /// call runs (single consumer); two consumers could read one slot twice.
    /// Uses `Ordering::Acquire` when loading `head` and `Ordering::Release`
    /// when storing `tail`.
    #[inline]
    pub unsafe fn pop(&self) -> Option<T> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail == head {
            return None;
        }
        let idx = tail & Self::MASK;
        // SAFETY: Slot contains a value that was written by the producer and made
        // visible by `head` with Release/Acquire synchronization. We will advance
        // `tail` with Release after reading, so the producer can reuse this slot
        // only after observing the new `tail` with Acquire.
        let value = unsafe { (*(*self.buffer.get()).as_mut_ptr().add(idx)).assume_init_read() };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    /// Clear all elements from the consumer side, dropping them.
    ///
    /// # Safety
    /// Same contract as [`pop`](Self::pop): only the single consumer may call it.
    pub unsafe fn clear(&self) {
        // SAFETY: forwarded to the caller.
        while unsafe { self.pop() }.is_some() {}
    }
}

/// The producing end of an [`InputRingBuffer`]: `Send`, not `Clone`.
///
/// `B` is `&InputRingBuffer` (from [`InputRingBuffer::split`]) or
/// `Arc<InputRingBuffer>` (from [`InputRingBuffer::channel`]).
pub struct Producer<B> {
    ring: B,
}

/// The consuming end of an [`InputRingBuffer`]: `Send`, not `Clone`.
pub struct Consumer<B> {
    ring: B,
}

impl<T, const N: usize, B: Deref<Target = InputRingBuffer<T, N>>> Producer<B> {
    /// Attempt to push an element. Returns `Err(PushError::Full(value))` if full.
    #[inline]
    pub fn push(&mut self, value: T) -> Result<(), PushError<T>> {
        // SAFETY: a buffer has at most one Producer (split borrows it
        // mutably, channel creates the only one) and `&mut self` serialises
        // calls through it, so there is a single producer.
        unsafe { self.ring.push(value) }
    }

    /// True if the buffer has no free slots.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.ring.is_full()
    }

    /// Number of elements waiting to be consumed.
    #[inline]
    pub fn len(&self) -> usize {
        self.ring.len()
    }

    /// True if nothing is waiting to be consumed.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }
}

impl<T, const N: usize, B: Deref<Target = InputRingBuffer<T, N>>> Consumer<B> {
    /// Attempt to pop an element. Returns `None` if empty.
    #[inline]
    pub fn pop(&mut self) -> Option<T> {
        // SAFETY: as for Producer::push, there is exactly one Consumer.
        unsafe { self.ring.pop() }
    }

    /// Drop every element currently in the buffer.
    pub fn clear(&mut self) {
        while self.pop().is_some() {}
    }

    /// Number of elements available to pop.
    #[inline]
    pub fn len(&self) -> usize {
        self.ring.len()
    }

    /// True if the buffer contains no elements.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }
}

impl<T, const N: usize> Default for InputRingBuffer<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: `InputRingBuffer` can be shared across threads for SPSC handoff only if
// `T: Send`. The buffer uses atomics for synchronization and `UnsafeCell`-like
// access is properly synchronized via Acquire/Release. Sharing is sound because
// the only safe ways to push and pop are the single Producer and Consumer
// handles; `push`, `pop` and `clear` on a shared reference are `unsafe` and
// carry the single-producer/single-consumer contract.
unsafe impl<T: Send, const N: usize> Send for InputRingBuffer<T, N> {}
unsafe impl<T: Send, const N: usize> Sync for InputRingBuffer<T, N> {}

impl<T, const N: usize> Drop for InputRingBuffer<T, N> {
    fn drop(&mut self) {
        // SAFETY: `&mut self` means no other producer or consumer exists.
        while let Some(v) = unsafe { self.pop() } {
            drop(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn fifo_order() {
        let mut ring = InputRingBuffer::<RawInputEvent, 8>::new();
        let (mut tx, mut rx) = ring.split();
        let e1 = RawInputEvent {
            event_type: 1,
            code: 30,
            value: 1,
            timestamp: 100,
        };
        let e2 = RawInputEvent {
            event_type: 1,
            code: 30,
            value: 0,
            timestamp: 200,
        };
        assert!(tx.push(e1).is_ok());
        assert!(tx.push(e2).is_ok());
        assert_eq!(rx.pop().unwrap(), e1);
        assert_eq!(rx.pop().unwrap(), e2);
        assert!(rx.pop().is_none());
    }

    #[test]
    fn full_detection() {
        let mut ring = InputRingBuffer::<u32, 4>::new(); // usable 3
        assert_eq!(ring.usable_capacity(), 3);
        let (mut tx, mut rx) = ring.split();
        assert!(tx.push(1).is_ok());
        assert!(tx.push(2).is_ok());
        assert!(tx.push(3).is_ok());
        assert!(matches!(tx.push(4), Err(PushError::Full(4))));
        assert_eq!(rx.pop().unwrap(), 1);
        assert!(tx.push(4).is_ok());
    }

    #[test]
    fn wraparound() {
        let mut ring = InputRingBuffer::<u32, 8>::new();
        let (mut tx, mut rx) = ring.split();
        for i in 0..1000 {
            let v = i as u32;
            loop {
                match tx.push(v) {
                    Ok(()) => break,
                    Err(PushError::Full(_)) => {
                        let _ = rx.pop();
                    }
                }
            }
            if i % 3 == 0 {
                let _ = rx.pop();
            }
        }
        // drain remaining
        let mut count = 0;
        while rx.pop().is_some() {
            count += 1;
        }
        assert!(count < 8);
    }

    #[test]
    fn concurrent_spsc() {
        let (mut rb2, mut rb3) = InputRingBuffer::<u64, 256>::channel();
        let producer = thread::spawn(move || {
            for i in 0..10_000u64 {
                loop {
                    match rb2.push(i) {
                        Ok(()) => break,
                        Err(PushError::Full(v)) => {
                            // spin briefly by trying to pop nothing; just retry
                            let _ = v;
                            std::thread::yield_now();
                        }
                    }
                }
            }
        });
        let mut received = Vec::with_capacity(10_000);
        let consumer = thread::spawn(move || {
            let mut missing = 0;
            while received.len() < 10_000 {
                match rb3.pop() {
                    Some(v) => received.push(v),
                    None => {
                        missing += 1;
                        if missing > 10_000_000 {
                            break;
                        }
                        std::thread::yield_now();
                    }
                }
            }
            received
        });
        producer.join().unwrap();
        let received = consumer.join().unwrap();
        assert_eq!(received.len(), 10_000);
        for (i, v) in received.iter().enumerate() {
            assert_eq!(*v as usize, i);
        }
    }

    #[test]
    fn handles_are_send_but_not_clone() {
        fn is_send<X: Send>() {}
        is_send::<Producer<Arc<InputRingBuffer<u64, 8>>>>();
        is_send::<Consumer<Arc<InputRingBuffer<u64, 8>>>>();
        // `Producer: !Clone` is checked by the compile_fail doctest on `split`.
    }

    #[test]
    fn dropping_the_buffer_drops_queued_values() {
        let marker = Arc::new(());
        {
            let mut ring = InputRingBuffer::<Arc<()>, 4>::new();
            let (mut tx, _rx) = ring.split();
            tx.push(Arc::clone(&marker)).unwrap();
            tx.push(Arc::clone(&marker)).unwrap();
            assert_eq!(Arc::strong_count(&marker), 3);
        }
        assert_eq!(Arc::strong_count(&marker), 1);
    }
}
