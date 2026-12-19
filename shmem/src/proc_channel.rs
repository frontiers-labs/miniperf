use libc::EAGAIN;
use std::{
    borrow::Cow,
    cell::Cell,
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    io::{Error, ErrorKind},
    marker::PhantomData,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{platform, utils::blocker};

/// A message represented by explicit bytes in the shared-memory channel.
///
/// Implementations must encode only initialized value bytes (never struct
/// padding) and validate decoded bytes (never transmuting arbitrary bit
/// patterns into enums or `bool`).
pub trait Sendable: Sized {
    /// Returns bytes valid for the lifetime of the returned value.
    /// Borrowed bytes remain tied to this message; owned bytes hold their own storage.
    fn as_raw_bytes(&self) -> Cow<'_, [u8]>;

    /// Decodes a message from an owned buffer read from the channel, returning
    /// `None` if the bytes are malformed.
    fn from_raw_bytes(bytes: Vec<u8>) -> Option<Self>;
}

pub struct Sender<T: Sendable> {
    inner: Inner,
    closed: Cell<bool>,
    phantom: PhantomData<T>,
}

pub struct Receiver<T: Sendable> {
    inner: Inner,
    phantom: PhantomData<T>,
}

/// A snapshot of the channel's backpressure counter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DropEvent {
    /// Total messages dropped since the channel was created.
    pub total: usize,
}

enum Mode {
    Create,
    Attach,
}

struct Inner {
    // Semaphores live inside the shared-memory mapping and must be destroyed
    // before `shmem` unmaps the region (fields drop in declaration order).
    sem: platform::Semaphore,
    finish_sem: platform::Semaphore,
    shmem: platform::Shmem,
    header: *const Header,
    ring: Ring,
}

// The shared layout is two platform semaphores, three atomic words, then data.
#[repr(C)]
struct Header {
    head: AtomicUsize,
    tail: AtomicUsize,
    dropped: AtomicUsize,
}

struct Ring {
    ptr: *mut u8,
    size: usize,
}

/// Total ring bytes consumed by a record with `payload_len` bytes, including
/// the leading `usize` length header and word alignment padding.
pub(crate) fn encoded_record_len(payload_len: usize) -> Option<usize> {
    let word = std::mem::size_of::<usize>();
    let padded_len = payload_len.checked_add(word - 1)? & !(word - 1);
    padded_len.checked_add(word)
}

/// Returns whether a ring of power-of-two capacity `ring_size` with indices
/// `head` and `tail` can accept a record of `record_len` bytes.
pub(crate) fn ring_can_fit(head: usize, tail: usize, ring_size: usize, record_len: usize) -> bool {
    record_len <= ring_size && tail.wrapping_sub(head) <= ring_size - record_len
}

/// Splits a wrapped ring access at `position` of length `len` into two
/// contiguous slices `(first_offset, first_len, second_len)` within `0..ring_size`.
pub(crate) fn split_wrapped(
    position: usize,
    len: usize,
    ring_size: usize,
) -> (usize, usize, usize) {
    debug_assert!(ring_size.is_power_of_two());
    debug_assert!(len <= ring_size);
    let offset = position & (ring_size - 1);
    let first = len.min(ring_size - offset);
    let second = len - first;
    (offset, first, second)
}

/// Validates a decoded `payload_len` against the unread span `head..tail` and
/// returns its total aligned record length.
pub(crate) fn validated_record_len(
    head: usize,
    tail: usize,
    ring_size: usize,
    payload_len: usize,
) -> Option<usize> {
    let record_len = encoded_record_len(payload_len)?;
    if record_len > tail.wrapping_sub(head) || record_len > ring_size {
        return None;
    }
    Some(record_len)
}

impl Inner {
    fn semaphore_name(channel_name: &str, suffix: char) -> String {
        let mut hasher = DefaultHasher::new();
        channel_name.hash(&mut hasher);
        format!("/mp_{:016x}_{suffix}", hasher.finish())
    }

    fn header(&self) -> &Header {
        // The mapping belongs to self and outlives every reference to its header.
        unsafe { &*self.header }
    }

    fn new(name: &str, data_size: usize, mode: Mode) -> Result<Self, Error> {
        let stride = platform::Semaphore::required_size();
        let size = 2 * stride + std::mem::size_of::<Header>() + data_size;
        let shmem = match mode {
            Mode::Create => platform::Shmem::create(name, size)?,
            Mode::Attach => platform::Shmem::open(name, size)?,
        };
        let semaphore = match mode {
            Mode::Create => platform::Semaphore::create,
            Mode::Attach => platform::Semaphore::open,
        };
        if !data_size.is_power_of_two() || data_size < 2 * std::mem::size_of::<usize>() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "shared-memory ring capacity must be a power of two and hold one record",
            ));
        }
        let base = shmem.as_mut_ptr();
        assert_eq!(stride % std::mem::align_of::<Header>(), 0);
        let sem = semaphore(base, &Self::semaphore_name(name, 'r'))?;
        let finish_sem = semaphore(
            unsafe { base.byte_add(stride) },
            &Self::semaphore_name(name, 'f'),
        )?;
        let header = unsafe { base.byte_add(2 * stride).cast::<Header>() };
        let ring = Ring {
            ptr: unsafe { header.add(1).cast() },
            size: data_size,
        };
        let channel = Self {
            sem,
            finish_sem,
            shmem,
            header,
            ring,
        };
        // Attaching must not reset live channel state.
        if let Mode::Create = mode {
            let header = channel.header();
            header.head.store(0, Ordering::Relaxed);
            header.tail.store(0, Ordering::Relaxed);
            header.dropped.store(0, Ordering::Relaxed);
        }
        Ok(channel)
    }
}

impl Ring {
    unsafe fn write_wrapped(&self, position: usize, bytes: &[u8]) {
        let (offset, first, second) = split_wrapped(position, bytes.len(), self.size);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(offset), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(bytes.as_ptr().add(first), self.ptr, second);
            }
        }
    }

    unsafe fn read_wrapped(&self, position: usize, bytes: &mut [u8]) {
        let (offset, first, second) = split_wrapped(position, bytes.len(), self.size);
        unsafe {
            std::ptr::copy_nonoverlapping(self.ptr.add(offset), bytes.as_mut_ptr(), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(self.ptr, bytes.as_mut_ptr().add(first), second);
            }
        }
    }
}

impl<T: Sendable> Sender<T> {
    pub fn new(name: &str, data_size: usize) -> Result<Self, Error> {
        Ok(Self {
            inner: Inner::new(name, data_size, Mode::Create)?,
            closed: Cell::new(false),
            phantom: PhantomData,
        })
    }

    pub fn attach(name: &str, data_size: usize) -> Result<Self, Error> {
        Ok(Self {
            inner: Inner::new(name, data_size, Mode::Attach)?,
            closed: Cell::new(false),
            phantom: PhantomData,
        })
    }

    pub fn name(&self) -> &str {
        self.inner.shmem.name()
    }

    /// Copies a message into the ring if space is available, returning `Ok(false)`
    /// without counting a drop when the ring is temporarily full.
    pub fn try_send(&self, object: &T) -> Result<bool, Error> {
        if self.closed.get() {
            return Ok(true);
        }
        let header = self.inner.header();
        let ring = &self.inner.ring;
        let data = object.as_raw_bytes();
        let word = std::mem::size_of::<usize>();
        let Some(record_len) = encoded_record_len(data.len()) else {
            return Ok(false);
        };
        let tail = header.tail.load(Ordering::Relaxed);
        let head = header.head.load(Ordering::Acquire);
        if !ring_can_fit(head, tail, ring.size, record_len) {
            return Ok(false);
        }

        unsafe {
            ring.write_wrapped(tail, &data.len().to_ne_bytes());
            ring.write_wrapped(tail.wrapping_add(word), &data);
        }
        // Publish only after the entire record is in shared memory.
        header
            .tail
            .store(tail.wrapping_add(record_len), Ordering::Release);
        self.inner.sem.post()?;
        Ok(true)
    }

    /// Copies a message into the ring, or drops it and increments the counter if full.
    /// The copy and publication finish before return; the channel retains no borrow.
    pub fn send_sync(&self, object: &T) -> Result<(), Error> {
        if self.closed.get() {
            return Ok(());
        }
        let header = self.inner.header();
        let ring = &self.inner.ring;
        let data = object.as_raw_bytes();
        let word = std::mem::size_of::<usize>();
        let Some(record_len) = encoded_record_len(data.len()) else {
            header.dropped.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        };
        let tail = header.tail.load(Ordering::Relaxed);
        let head = header.head.load(Ordering::Acquire);
        if !ring_can_fit(head, tail, ring.size, record_len) {
            header.dropped.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }

        unsafe {
            ring.write_wrapped(tail, &data.len().to_ne_bytes());
            ring.write_wrapped(tail.wrapping_add(word), &data);
        }
        // Publish only after the entire record is in shared memory.
        header
            .tail
            .store(tail.wrapping_add(record_len), Ordering::Release);
        self.inner.sem.post()
    }

    pub fn close(&self) -> Result<(), Error> {
        if self.closed.replace(true) {
            return Ok(());
        }
        self.inner.finish_sem.post()?;
        // Wake a receiver which is blocked with an empty queue.
        self.inner.sem.post()
    }

    pub fn dropped_count(&self) -> usize {
        self.inner.header().dropped.load(Ordering::Relaxed)
    }

    pub fn drop_event(&self) -> DropEvent {
        DropEvent {
            total: self.dropped_count(),
        }
    }
}

impl<T: Sendable> Drop for Sender<T> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl<T: Sendable> Receiver<T> {
    pub fn attach(name: &str, data_size: usize) -> Result<Self, Error> {
        Ok(Self {
            inner: Inner::new(name, data_size, Mode::Attach)?,
            phantom: PhantomData,
        })
    }

    pub fn new(name: &str, data_size: usize) -> Result<Self, Error> {
        Ok(Self {
            inner: Inner::new(name, data_size, Mode::Create)?,
            phantom: PhantomData,
        })
    }

    /// Read a queued packet without waiting. Requires `&mut self` to enforce
    /// single-consumer access at compile time.
    pub fn try_recv(&mut self) -> Option<T> {
        let msg = self.read_one()?;
        // Opportunistically consume one wake token to stay aligned with
        // `send_sync`'s `sem.post()`. Even if this races ahead of `sem.post()`,
        // blocking receives loop on `read_one()` and re-check `finish_sem`
        // before returning `None`, preventing spurious EOF and keeping excess
        // tokens bounded to at most one in-flight producer post.
        let _ = self.inner.sem.try_wait();
        Some(msg)
    }

    pub fn recv_sync(&mut self) -> Option<T> {
        loop {
            if let Some(msg) = self.try_recv() {
                return Some(msg);
            }
            if self.is_closed() {
                // Re-check after observing `finish_sem` so any message
                // published before `close()` is drained before returning None.
                return self.try_recv();
            }
            match self.inner.sem.wait() {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    }

    pub async fn recv(&mut self) -> Option<T> {
        loop {
            if let Some(msg) = self.try_recv() {
                return Some(msg);
            }
            if self.is_closed() {
                return self.try_recv();
            }
            blocker(|| match self.inner.sem.try_wait() {
                Ok(()) => Ok(true),
                Err(err) if err.raw_os_error() == Some(EAGAIN) => {
                    Ok(!self.empty() || self.is_closed())
                }
                Err(err) => Err(err),
            })
            .await
            .ok()?;
        }
    }

    fn is_closed(&self) -> bool {
        let closed = self
            .inner
            .finish_sem
            .counter()
            .map(|count| count > 0)
            .unwrap_or(true);
        if closed {
            // Pair with the producer's `tail.store(..., Release)` -> `finish_sem.post()`
            // on weakly ordered architectures where `sem_getvalue` uses a relaxed load.
            std::sync::atomic::fence(Ordering::Acquire);
        }
        closed
    }

    pub fn empty(&self) -> bool {
        let header = self.inner.header();
        header.head.load(Ordering::Relaxed) == header.tail.load(Ordering::Acquire)
    }

    pub fn dropped_count(&self) -> usize {
        self.inner.header().dropped.load(Ordering::Relaxed)
    }

    pub fn drop_event(&self) -> DropEvent {
        DropEvent {
            total: self.dropped_count(),
        }
    }

    fn read_one(&mut self) -> Option<T> {
        let header = self.inner.header();
        let ring = &self.inner.ring;
        let head = header.head.load(Ordering::Relaxed);
        let tail = header.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }

        let word = std::mem::size_of::<usize>();
        let mut size_bytes = [0_u8; std::mem::size_of::<usize>()];
        unsafe { ring.read_wrapped(head, &mut size_bytes) };
        let size = usize::from_ne_bytes(size_bytes);
        let record_len = validated_record_len(head, tail, ring.size, size)?;

        let mut data = vec![0_u8; size];
        unsafe { ring.read_wrapped(head.wrapping_add(word), &mut data) };
        header
            .head
            .store(head.wrapping_add(record_len), Ordering::Release);
        T::from_raw_bytes(data)
    }
}

macro_rules! impl_sendable_int {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl Sendable for $ty {
                fn as_raw_bytes(&self) -> Cow<'_, [u8]> {
                    Cow::Owned(self.to_le_bytes().to_vec())
                }

                fn from_raw_bytes(bytes: Vec<u8>) -> Option<Self> {
                    let array: [u8; std::mem::size_of::<Self>()] = bytes.try_into().ok()?;
                    Some(Self::from_le_bytes(array))
                }
            }
        )+
    };
}

impl_sendable_int!(u8, u16, u32, u64, usize, i8, i16, i32, i64, isize);

impl<const N: usize> Sendable for [u8; N] {
    fn as_raw_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(self)
    }

    fn from_raw_bytes(bytes: Vec<u8>) -> Option<Self> {
        bytes.try_into().ok()
    }
}

impl Sendable for Vec<u8> {
    fn as_raw_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(self)
    }

    fn from_raw_bytes(bytes: Vec<u8>) -> Option<Self> {
        Some(bytes)
    }
}

// The protocol requires one producer and one consumer. Moving either endpoint
// to another thread is safe; neither is `Sync`, so concurrent shared access is
// rejected at compile time.
unsafe impl<T: Sendable> Send for Receiver<T> {}
unsafe impl<T: Sendable> Send for Sender<T> {}

#[cfg(test)]
mod tests {
    use super::{Receiver, Sender};
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Instant,
    };

    static NEXT_NAME: AtomicUsize = AtomicUsize::new(0);

    fn name(label: &str) -> String {
        format!(
            "/miniperf_{label}_{}_{}",
            std::process::id(),
            NEXT_NAME.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn rejects_non_power_of_two_capacity() {
        let err = match Sender::<u64>::new(&name("bad_capacity"), 1000) {
            Ok(_) => panic!("non-power-of-two capacity was accepted"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn attach_preserves_queued_data() {
        let name = name("attach");
        let sender = Sender::<u64>::new(&name, 64).unwrap();
        sender.send_sync(&42).unwrap();
        let mut receiver = Receiver::<u64>::attach(&name, 64).unwrap();
        assert_eq!(receiver.recv_sync(), Some(42));
    }

    #[test]
    fn wraps_header_and_payload() {
        let name = name("wrap");
        let sender = Sender::<[u8; 9]>::new(&name, 64).unwrap();
        let mut receiver = Receiver::<[u8; 9]>::attach(&name, 64).unwrap();
        for value in 0..20_u8 {
            sender.send_sync(&[value; 9]).unwrap();
            assert_eq!(receiver.recv_sync(), Some([value; 9]));
        }
        assert_eq!(sender.dropped_count(), 0);
    }

    #[test]
    fn full_ring_drops_and_reports_counter() {
        let name = name("drops");
        let sender = Sender::<u64>::new(&name, 32).unwrap();
        let mut receiver = Receiver::<u64>::attach(&name, 32).unwrap();
        sender.send_sync(&1).unwrap();
        sender.send_sync(&2).unwrap();
        sender.send_sync(&3).unwrap();
        assert_eq!(sender.drop_event().total, 1);
        assert_eq!(receiver.dropped_count(), 1);
        assert_eq!(receiver.recv_sync(), Some(1));
        assert_eq!(receiver.recv_sync(), Some(2));
    }

    #[test]
    fn try_send_reports_full_without_dropping() {
        let name = name("try_send");
        let sender = Sender::<u64>::new(&name, 32).unwrap();
        let mut receiver = Receiver::<u64>::attach(&name, 32).unwrap();
        assert!(sender.try_send(&1).unwrap());
        assert!(sender.try_send(&2).unwrap());
        assert!(!sender.try_send(&3).unwrap());
        assert_eq!(sender.dropped_count(), 0);
        assert_eq!(receiver.recv_sync(), Some(1));
        assert!(sender.try_send(&3).unwrap());
        assert_eq!(sender.dropped_count(), 0);
        assert_eq!(receiver.recv_sync(), Some(2));
        assert_eq!(receiver.recv_sync(), Some(3));
    }

    #[test]
    fn concurrent_spsc_stress_preserves_order() {
        const COUNT: usize = 100_000;
        let name = name("stress");
        let mut receiver = Receiver::<usize>::new(&name, 1 << 16).unwrap();
        let sender = Sender::<usize>::attach(&name, 1 << 16).unwrap();

        let producer = std::thread::spawn(move || {
            let mut sent = 0;
            while sent < COUNT {
                let before = sender.dropped_count();
                sender.send_sync(&sent).unwrap();
                if sender.dropped_count() == before {
                    sent += 1;
                } else {
                    std::thread::yield_now();
                }
            }
        });
        for expected in 0..COUNT {
            assert_eq!(receiver.recv_sync(), Some(expected));
        }
        producer.join().unwrap();
    }

    /// Run explicitly when evaluating the Phase 1 throughput acceptance gate.
    #[test]
    #[ignore = "throughput benchmark; run with --release --ignored"]
    fn throughput_single_pair_exceeds_one_million_events_per_second() {
        const COUNT: usize = 1_000_000;
        let name = name("throughput");
        let mut receiver = Receiver::<usize>::new(&name, 1 << 20).unwrap();
        let sender = Sender::<usize>::attach(&name, 1 << 20).unwrap();
        let start = Instant::now();
        let producer = std::thread::spawn(move || {
            let mut sent = 0;
            while sent < COUNT {
                let before = sender.dropped_count();
                sender.send_sync(&sent).unwrap();
                sent += usize::from(sender.dropped_count() == before);
            }
        });
        for expected in 0..COUNT {
            assert_eq!(receiver.recv_sync(), Some(expected));
        }
        producer.join().unwrap();
        let rate = COUNT as f64 / start.elapsed().as_secs_f64();
        assert!(rate > 1_000_000.0, "throughput was {rate:.0} events/s");
    }

    #[test]
    fn try_recv_then_recv_sync_drains_cleanly_on_close() {
        let name = name("try_recv_close");
        let sender = Sender::<u64>::new(&name, 64).unwrap();
        let mut receiver = Receiver::<u64>::attach(&name, 64).unwrap();
        sender.send_sync(&10).unwrap();
        sender.send_sync(&20).unwrap();
        assert_eq!(receiver.try_recv(), Some(10));
        assert_eq!(receiver.try_recv(), Some(20));
        assert_eq!(receiver.try_recv(), None);
        sender.send_sync(&30).unwrap();
        sender.close().unwrap();
        assert_eq!(receiver.recv_sync(), Some(30));
        assert_eq!(receiver.recv_sync(), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn arbitrary_capacity() -> usize {
        let shift: u32 = kani::any();
        kani::assume((4..=crate::allocation::CHANNEL_BYTES.ilog2()).contains(&shift));
        1usize << shift
    }

    #[kani::proof]
    fn wrapped_copy_preserves_payload_and_unwritten_bytes() {
        const N: usize = 16;
        let mut storage: [u8; N] = kani::any();
        let original = storage;
        let ring = Ring {
            ptr: storage.as_mut_ptr(),
            size: N,
        };
        let input: [u8; N] = kani::any();
        let mut output = [0u8; N];
        let position: usize = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= N);
        unsafe {
            ring.write_wrapped(position, &input[..len]);
            ring.read_wrapped(position, &mut output[..len]);
        }
        // An arbitrary byte checks both sides of the wrap without unrolling a loop.
        let i: usize = kani::any();
        kani::assume(i < N);
        let slot = position.wrapping_add(i) % N;
        if i < len {
            assert_eq!(storage[slot], input[i]);
            assert_eq!(output[i], input[i]);
        } else {
            assert_eq!(storage[slot], original[slot]);
            assert_eq!(output[i], 0);
        }
    }

    #[kani::proof]
    fn verify_ring_wrap_and_bounds_arithmetic() {
        let ring_size = arbitrary_capacity();

        let head: usize = kani::any();
        let used: usize = kani::any();
        kani::assume(used <= ring_size);
        let tail = head.wrapping_add(used);

        let payload_len: usize = kani::any();
        if let Some(record_len) = encoded_record_len(payload_len) {
            let word = std::mem::size_of::<usize>();
            assert!(record_len >= word);
            assert!(record_len % word == 0);
            assert!(record_len >= payload_len + word);

            if ring_can_fit(head, tail, ring_size, record_len) {
                assert!(record_len <= ring_size);
                assert!(used + record_len <= ring_size);

                // Header write at `tail`
                let (h_off, h_first, h_second) = split_wrapped(tail, word, ring_size);
                assert!(h_off < ring_size);
                assert!(h_first + h_second == word);
                assert!(h_off + h_first <= ring_size);
                assert!(h_second <= h_off);

                // Payload write at `tail + word`
                let (p_off, p_first, p_second) =
                    split_wrapped(tail.wrapping_add(word), payload_len, ring_size);
                assert!(p_off < ring_size);
                assert!(p_first + p_second == payload_len);
                assert!(p_off + p_first <= ring_size);
                assert!(p_second <= p_off);

                // After advancing tail, the new unread span validates this record.
                let new_tail = tail.wrapping_add(record_len);
                let new_used = new_tail.wrapping_sub(head);
                assert!(new_used == used + record_len);
                assert!(new_used <= ring_size);
                assert_eq!(
                    validated_record_len(head, new_tail, ring_size, payload_len),
                    Some(record_len)
                );
            }
        }
    }

    #[kani::proof]
    fn verify_validated_record_len_rejects_oversized_or_overflowing_lengths() {
        let ring_size = arbitrary_capacity();

        let head: usize = kani::any();
        let used: usize = kani::any();
        kani::assume(used <= ring_size);
        let tail = head.wrapping_add(used);
        let payload_len: usize = kani::any();

        if let Some(record_len) = validated_record_len(head, tail, ring_size, payload_len) {
            assert!(record_len <= used);
            assert!(record_len <= ring_size);
            assert!(payload_len <= record_len - std::mem::size_of::<usize>());
        }
    }
}
