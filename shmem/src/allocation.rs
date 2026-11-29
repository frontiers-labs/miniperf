//! Versioned allocation lifecycle protocol shared by the collector and source.

use crate::proc_channel::Sendable;
use std::borrow::Cow;

pub const CHANNEL_BYTES: usize = 1 << 24;
pub const MAX_FRAMES: usize = 32;
pub const RECORD_BYTES: usize = 104 + MAX_FRAMES * 8;
const MAGIC: &[u8; 8] = b"MPALLOC1";

/// Application-visible allocator ownership boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Operation {
    Allocated = 1,
    Freed = 2,
    ReallocBegin = 3,
    ReallocEnd = 4,
}

impl Operation {
    /// Decodes a wire `u64` tag without allocating an error value.
    pub const fn from_u64(value: u64) -> Option<Self> {
        match value {
            1 => Some(Self::Allocated),
            2 => Some(Self::Freed),
            3 => Some(Self::ReallocBegin),
            4 => Some(Self::ReallocEnd),
            _ => None,
        }
    }
}

impl TryFrom<u64> for Operation {
    type Error = std::io::Error;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::from_u64(value).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unknown allocation operation",
            )
        })
    }
}

/// A dynamic operation, identified independently of its address or call site.
#[derive(Debug, Clone)]
pub struct Allocation {
    pub pid: u64,
    pub process_epoch: u64,
    pub sequence: u64,
    pub timestamp_ns: u64,
    pub tid: u64,
    pub operation: Operation,
    pub operation_id: u64,
    pub old_address: u64,
    pub address: u64,
    pub requested_bytes: u64,
    /// Successful replacement, or a platform-confirmed zero-size retirement.
    pub retires_old: bool,
    /// 0 not selected, 1 captured, 2 unwind unavailable, 3 depth bound reached, 4 unwind stopped with an error.
    pub stack_status: u64,
    pub frame_count: usize,
    pub frames: [u64; MAX_FRAMES],
}

impl Allocation {
    pub fn encode(&self, bytes: &mut Vec<u8>) {
        let header = [
            self.pid,
            self.process_epoch,
            self.sequence,
            self.timestamp_ns,
            self.tid,
            self.operation as u64,
            self.operation_id,
            self.old_address,
            self.address,
            self.requested_bytes,
            u64::from(self.retires_old),
            self.frame_count as u64,
            self.stack_status,
        ]
        .map(u64::to_le_bytes);
        let frames = self.frames.map(u64::to_le_bytes);
        bytes.reserve(RECORD_BYTES);
        bytes.extend_from_slice(header.as_flattened());
        bytes.extend_from_slice(frames.as_flattened());
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != RECORD_BYTES {
            return None;
        }
        let word = |i: usize| u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
        if word(0) > u32::MAX as u64 || word(4) > u32::MAX as u64 {
            return None;
        }
        let operation = Operation::from_u64(word(5))?;
        let frame_count = usize::try_from(word(11)).ok()?;
        if frame_count > MAX_FRAMES || word(10) > 1 || word(12) > 4 {
            return None;
        }
        let mut frames = [0; MAX_FRAMES];
        for (i, frame) in frames.iter_mut().enumerate() {
            *frame = word(13 + i);
        }
        Some(Self {
            pid: word(0),
            process_epoch: word(1),
            sequence: word(2),
            timestamp_ns: word(3),
            tid: word(4),
            operation,
            operation_id: word(6),
            old_address: word(7),
            address: word(8),
            requested_bytes: word(9),
            retires_old: word(10) == 1,
            stack_status: word(12),
            frame_count,
            frames,
        })
    }
}

/// Writer batch; the footer reports independent producer and transport losses.
#[derive(Debug)]
pub struct Batch {
    pub sequence: u64,
    pub produced: u64,
    pub producer_dropped: u64,
    pub channel_dropped_operations: u64,
    pub paused: u64,
    pub footer: bool,
    pub records: Vec<Allocation>,
}

impl Batch {
    pub fn encode(&self) -> Packet {
        let mut bytes = Vec::with_capacity(64 + self.records.len() * RECORD_BYTES);
        bytes.extend_from_slice(MAGIC);
        for word in [
            self.sequence,
            self.produced,
            self.producer_dropped,
            self.channel_dropped_operations,
            self.paused,
            u64::from(self.footer),
            self.records.len() as u64,
        ] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        for record in &self.records {
            record.encode(&mut bytes);
        }
        Packet(bytes)
    }

    pub fn decode(packet: &Packet) -> Option<Self> {
        let bytes = &packet.0;
        if bytes.len() < 64 || &bytes[..8] != MAGIC {
            return None;
        }
        let word = |i: usize| u64::from_le_bytes(bytes[8 + i * 8..16 + i * 8].try_into().unwrap());
        let count = usize::try_from(word(6)).ok()?;
        if word(5) > 1 || bytes.len() != 64usize.checked_add(count.checked_mul(RECORD_BYTES)?)? {
            return None;
        }
        let records = bytes[64..]
            .as_chunks::<RECORD_BYTES>()
            .0
            .iter()
            .map(|bytes| Allocation::decode(bytes))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            sequence: word(0),
            produced: word(1),
            producer_dropped: word(2),
            channel_dropped_operations: word(3),
            paused: word(4),
            footer: word(5) == 1,
            records,
        })
    }
}

/// Opaque bytes. Validation happens once, at the source boundary.
pub struct Packet(pub Vec<u8>);
impl Sendable for Packet {
    fn as_raw_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(&self.0)
    }
    fn from_raw_bytes(bytes: Vec<u8>) -> Option<Self> {
        Some(Self(bytes))
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_allocation_encode_decode_roundtrip() {
        let op_raw: u64 = kani::any();
        kani::assume((1..=4).contains(&op_raw));
        let operation = Operation::from_u64(op_raw).unwrap();
        let pid: u32 = kani::any();
        let tid: u32 = kani::any();
        let frame_count: usize = kani::any();
        kani::assume(frame_count <= MAX_FRAMES);
        let stack_status: u64 = kani::any();
        kani::assume(stack_status <= 4);

        let mut frames = [0_u64; MAX_FRAMES];
        let frame_idx: usize = kani::any();
        kani::assume(frame_idx < MAX_FRAMES);
        let frame_val: u64 = kani::any();
        frames[frame_idx] = frame_val;

        let record = Allocation {
            pid: u64::from(pid),
            process_epoch: kani::any(),
            sequence: kani::any(),
            timestamp_ns: kani::any(),
            tid: u64::from(tid),
            operation,
            operation_id: kani::any(),
            old_address: kani::any(),
            address: kani::any(),
            requested_bytes: kani::any(),
            retires_old: kani::any(),
            stack_status,
            frame_count,
            frames,
        };

        let mut encoded = Vec::with_capacity(RECORD_BYTES);
        record.encode(&mut encoded);
        assert_eq!(encoded.len(), RECORD_BYTES);

        let decoded = Allocation::decode(&encoded).expect("valid encoded Allocation must decode");
        assert_eq!(decoded.pid, record.pid);
        assert_eq!(decoded.process_epoch, record.process_epoch);
        assert_eq!(decoded.sequence, record.sequence);
        assert_eq!(decoded.timestamp_ns, record.timestamp_ns);
        assert_eq!(decoded.tid, record.tid);
        assert_eq!(decoded.operation, record.operation);
        assert_eq!(decoded.operation_id, record.operation_id);
        assert_eq!(decoded.old_address, record.old_address);
        assert_eq!(decoded.address, record.address);
        assert_eq!(decoded.requested_bytes, record.requested_bytes);
        assert_eq!(decoded.retires_old, record.retires_old);
        assert_eq!(decoded.stack_status, record.stack_status);
        assert_eq!(decoded.frame_count, record.frame_count);
        assert_eq!(decoded.frames[frame_idx], frame_val);
    }

    #[kani::proof]
    fn verify_allocation_decode_rejects_invalid_bytes_safely() {
        let bytes: [u8; RECORD_BYTES] = kani::any();
        if let Some(decoded) = Allocation::decode(&bytes) {
            assert!(decoded.pid <= u32::MAX as u64);
            assert!(decoded.tid <= u32::MAX as u64);
            assert!(decoded.frame_count <= MAX_FRAMES);
            assert!(decoded.stack_status <= 4);
        }
    }

    #[kani::proof]
    fn verify_batch_encode_decode_empty_roundtrip() {
        let batch = Batch {
            sequence: kani::any(),
            produced: kani::any(),
            producer_dropped: kani::any(),
            channel_dropped_operations: kani::any(),
            paused: kani::any(),
            footer: kani::any(),
            records: Vec::new(),
        };
        let packet = batch.encode();
        let decoded = Batch::decode(&packet).expect("valid empty Batch must decode");
        assert_eq!(decoded.sequence, batch.sequence);
        assert_eq!(decoded.produced, batch.produced);
        assert_eq!(decoded.producer_dropped, batch.producer_dropped);
        assert_eq!(
            decoded.channel_dropped_operations,
            batch.channel_dropped_operations
        );
        assert_eq!(decoded.paused, batch.paused);
        assert_eq!(decoded.footer, batch.footer);
        assert!(decoded.records.is_empty());
    }

    #[kani::proof]
    fn verify_batch_encode_decode_single_record_roundtrip() {
        let op_raw: u64 = kani::any();
        kani::assume((1..=4).contains(&op_raw));
        let frame_count: usize = kani::any();
        kani::assume(frame_count <= MAX_FRAMES);
        let stack_status: u64 = kani::any();
        kani::assume(stack_status <= 4);

        let batch = Batch {
            sequence: kani::any(),
            produced: kani::any(),
            producer_dropped: kani::any(),
            channel_dropped_operations: kani::any(),
            paused: kani::any(),
            footer: kani::any(),
            records: vec![Allocation {
                pid: u64::from(kani::any::<u32>()),
                process_epoch: kani::any(),
                sequence: kani::any(),
                timestamp_ns: kani::any(),
                tid: u64::from(kani::any::<u32>()),
                operation: Operation::from_u64(op_raw).unwrap(),
                operation_id: kani::any(),
                old_address: kani::any(),
                address: kani::any(),
                requested_bytes: kani::any(),
                retires_old: kani::any(),
                stack_status,
                frame_count,
                frames: [0; MAX_FRAMES],
            }],
        };
        let packet = batch.encode();
        let decoded = Batch::decode(&packet).expect("valid single-record Batch must decode");
        assert_eq!(decoded.sequence, batch.sequence);
        assert_eq!(decoded.footer, batch.footer);
        assert_eq!(decoded.records.len(), 1);
        assert_eq!(decoded.records[0].operation, batch.records[0].operation);
        assert_eq!(decoded.records[0].sequence, batch.records[0].sequence);
    }

    #[kani::proof]
    fn verify_batch_decode_handles_arbitrary_header() {
        let header: [u8; 64] = kani::any();
        let packet = Packet(header.to_vec());
        if let Some(decoded) = Batch::decode(&packet) {
            assert_eq!(decoded.records.len(), 0);
        }
    }
}
