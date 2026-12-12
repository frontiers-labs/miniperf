//! Parquet session-directory writing and recovery for miniperf.

mod clock;
mod columns;
mod hash;
mod interner;
mod recover;
mod tables;
mod writer;

pub use columns::Columns;
pub use hash::{stack_hash, string_hash, xxh3};
pub use interner::StringInterner;
pub use recover::{RecoveryReport, recover_session};
pub use tables::{
    ClockAnchorRow, ClockAnchorRows, ClockSyncRow, ClockSyncRows, DeviceClockRow, DeviceClockRows,
    EventKind, EventMetaRow, EventMetaRows, EventRow, EventRows, MemSampleRawRow, MemSampleRawRows,
    MetricRow, MetricRows, ModuleRow, ModuleRows, PayloadRow, PayloadRows, ProcessRow, ProcessRows,
    ResourceRow, ResourceRows, SampleRawRow, SampleRawRows, SampleRow, SampleRows, StackRow,
    StackRows, StringRow, StringRows, fit_device_clock,
};
pub use writer::{SegmentWriter, write_table};

pub use arrow;
pub use parquet;

/// On-disk results format written by this build. Version 3 is the all-Parquet
/// session directory; the XXH3-64 identity hash is part of this contract.
pub const CURRENT_FORMAT_VERSION: u32 = 3;
