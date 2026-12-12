use std::sync::Arc;

use anyhow::Result;
use arrow::array::{
    ArrayRef, BinaryBuilder, Float64Array, Int64Array, ListBuilder, StringArray, UInt8Array,
    UInt32Array, UInt64Array, UInt64Builder,
};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;

/// Trace-event record type stored in the `type` column of `events` tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EventKind {
    Begin = 0,
    End = 1,
    Instant = 2,
    Counter = 3,
    Loss = 4,
}

trait Column: Sized {
    fn data_type() -> DataType;
    fn array(values: Vec<Self>) -> ArrayRef;
}

macro_rules! scalar {
    ($ty:ty, $datatype:ident, $array:ty) => {
        impl Column for $ty {
            fn data_type() -> DataType {
                DataType::$datatype
            }
            fn array(values: Vec<Self>) -> ArrayRef {
                Arc::new(<$array>::from(values))
            }
        }
    };
}

scalar!(u8, UInt8, UInt8Array);
scalar!(u32, UInt32, UInt32Array);
scalar!(u64, UInt64, UInt64Array);
scalar!(i64, Int64, Int64Array);
scalar!(f64, Float64, Float64Array);
scalar!(String, Utf8, StringArray);

fn list_item() -> Arc<Field> {
    Arc::new(Field::new("item", DataType::UInt64, false))
}

impl Column for Vec<u64> {
    fn data_type() -> DataType {
        DataType::List(list_item())
    }

    fn array(values: Vec<Self>) -> ArrayRef {
        let mut lists = ListBuilder::new(UInt64Builder::new()).with_field(list_item());
        for list in values {
            lists.values().append_slice(&list);
            lists.append(true);
        }
        Arc::new(lists.finish())
    }
}

impl Column for Vec<u8> {
    fn data_type() -> DataType {
        DataType::Binary
    }

    fn array(values: Vec<Self>) -> ArrayRef {
        let mut bytes = BinaryBuilder::new();
        for value in values {
            bytes.append_value(value);
        }
        Arc::new(bytes.finish())
    }
}

// One field list fixes the on-disk order and makes a partial append impossible.
// Keep the buffers columnar so scalar arrays can take ownership without a copy.
macro_rules! table {
    (@name $field:ident) => { stringify!($field) };
    (@name $field:ident $name:literal) => { $name };
    (@len $rows:ident $first:ident $($rest:ident)*) => { $rows.$first.len() };
    ($(#[$doc:meta])* $rows:ident($row:ident) { $($field:ident: $ty:ty $(=> $name:literal)?),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Default)]
        pub struct $rows {
            $($field: Vec<$ty>,)+
        }

        #[doc = concat!("One complete row for [`", stringify!($rows), "`].")]
        pub struct $row {
            $(pub $field: $ty,)+
        }

        impl $rows {
            /// Append all columns of one record.
            pub fn append(&mut self, row: $row) {
                $(self.$field.push(row.$field);)+
            }

            /// Number of buffered records.
            pub fn len(&self) -> usize { table!(@len self $($field)+) }

            /// Whether there are no buffered records.
            pub fn is_empty(&self) -> bool { self.len() == 0 }

            /// Ordered Arrow fields written to Parquet.
            pub fn schema() -> Arc<Schema> {
                Arc::new(Schema::new(vec![$(
                    Field::new(table!(@name $field $($name)?), <$ty>::data_type(), false),
                )+]))
            }

            /// Drain all buffered records into one batch.
            pub fn to_batch(&mut self) -> Result<RecordBatch> {
                let rows = std::mem::take(self);
                Ok(RecordBatch::try_new(Self::schema(), vec![$(
                    <$ty>::array(rows.$field),
                )+])?)
            }
        }
    };
}

table! {
    /// Column builder for `events-<pid>-<seq>.parquet`: one row per trace event.
    EventRows(EventRow) {
        timestamp: i64,
        event_id: u64,
        instance: u64,
        parent_id: u64,
        flow_id: u64,
        kind: u8 => "type",
        pid: u32,
        tid: u32,
        value: i64,
    }
}

table! {
    /// Column builder for `event_meta-<pid>-<seq>.parquet`: sparse typed metadata.
    EventMetaRows(EventMetaRow) {
        event_instance: u64,
        key_id: u64,
        value_type: u8,
        value_int: i64,
        value_double: f64,
        value_string_id: u64,
    }
}

table! {
    /// Column builder for `strings-<pid>.parquet`: interned dictionary.
    StringRows(StringRow) {
        id: u64,
        string: String,
    }
}

table! {
    /// Column builder for `payloads-<pid>.parquet`: trace-point identities.
    PayloadRows(PayloadRow) {
        event_id: u64,
        name_id: u64,
        function_id: u64,
        file_id: u64,
        line: u32,
        column: u32,
    }
}

table! {
    /// Column builder for `samples-<pid>-<seq>.parquet`: one row per PMU sample.
    SampleRows(SampleRow) {
        timestamp: i64,
        pid: u32,
        tid: u32,
        cpu: u32,
        group_id: u64,
        event_id: u64,
        value: i64,
        time_enabled: u64,
        time_running: u64,
        ip: u64,
        stack_id: u64,
    }
}

table! {
    /// Column builder for `stacks.parquet`: deduplicated call stacks, leaf first.
    StackRows(StackRow) {
        stack_id: u64,
        frames: Vec<u64>,
    }
}

table! {
    /// Column builder for `modules.parquet`: executable mappings per process.
    ModuleRows(ModuleRow) {
        pid: u32,
        path: String,
        build_id: String,
        address: u64,
        size: u64,
        offset: u64,
    }
}

table! {
    /// Column builder for `clock-<pid>.parquet`: time anchors and calibration.
    ClockAnchorRows(ClockAnchorRow) {
        anchor: String,
        monotonic_ns: i64,
        realtime_ns: i64,
    }
}

table! {
    /// Column builder for the record-time `samples_raw-<pid>-<seq>.parquet`
    /// intermediate: raw callchains and unwind state, consumed and deleted by
    /// postprocess when it writes the final `samples`/`stacks` tables.
    SampleRawRows(SampleRawRow) {
        timestamp: i64,
        pid: u32,
        tid: u32,
        cpu: u32,
        group_id: u64,
        event_id: u64,
        value: i64,
        time_enabled: u64,
        time_running: u64,
        ip: u64,
        callchain: Vec<u64>,
        lbr_callchain: Vec<u64>,
        regs_abi: u64,
        regs_mask: u64,
        regs: Vec<u64>,
        user_stack: Vec<u8>,
    }
}

table! {
    /// Column builder for the record-time `mem_samples_raw-<seq>.parquet`
    /// intermediate: precise memory samples (PEBS/IBS/SPE) with their raw
    /// callchains and unwind state, consumed and deleted by postprocess when it
    /// writes the final `mem_samples` table.
    MemSampleRawRows(MemSampleRawRow) {
        timestamp: i64,
        pid: u32,
        tid: u32,
        cpu: u32,
        ip: u64,
        data_addr: u64,
        latency: u64,
        data_src: u64,
        callchain: Vec<u64>,
        lbr_callchain: Vec<u64>,
        regs_abi: u64,
        regs_mask: u64,
        regs: Vec<u64>,
        user_stack: Vec<u8>,
    }
}

table! {
    /// Column builder for `clock_sync-<pid>.parquet`: cross-node offset exchange
    /// results (e.g. the MPI ping-pong at Init/Finalize).
    ClockSyncRows(ClockSyncRow) {
        peer: u32,
        phase: String,
        local_ns: i64,
        peer_ns: i64,
        uncertainty_ns: i64,
    }
}

table! {
    /// Column builder for `device_clock-<pid>.parquet`: bracketed calibration
    /// pairs for a device timeline; post-mortem a linear fit (offset + drift)
    /// maps device timestamps into CLOCK_MONOTONIC.
    DeviceClockRows(DeviceClockRow) {
        device: String,
        host_before_ns: i64,
        device_ns: i64,
        host_after_ns: i64,
    }
}

table! {
    /// Resource measurements during recording.
    ResourceRows(ResourceRow) {
        timestamp_ns: i64,
        resource: String,
        resource_id: String,
        category: String,
        metric: String,
        value: f64,
        unit: String,
        scope: String,
        source: String,
        quality: String,
    }
}

table! {
    /// Observed process lifetimes.
    ProcessRows(ProcessRow) {
        pid: i64,
        ppid: i64,
        start_ticks: i64,
        first_seen_ns: i64,
        last_seen_ns: i64,
        command: String,
        quality: String,
    }
}

table! {
    /// Scalar summary metrics within a single group.
    MetricRows(MetricRow) {
        metric: String,
        value: f64,
    }
}

impl ClockAnchorRows {
    /// Capture both clocks at a recording boundary.
    pub fn push(&mut self, anchor: &str) {
        self.append(ClockAnchorRow {
            anchor: anchor.to_owned(),
            monotonic_ns: crate::clock::monotonic_ns(),
            realtime_ns: crate::clock::realtime_ns(),
        });
    }
}

/// Least-squares linear fit mapping device time to host CLOCK_MONOTONIC from
/// bracketed calibration pairs (midpoint pairing). Returns `(offset_ns,
/// drift)` such that `host = offset_ns + drift * device`; None with fewer
/// than two pairs.
pub fn fit_device_clock(pairs: &DeviceClockRows) -> Option<(f64, f64)> {
    let n = pairs.device_ns.len();
    if n < 2 {
        return None;
    }
    let host: Vec<f64> = pairs
        .host_before_ns
        .iter()
        .zip(&pairs.host_after_ns)
        .map(|(before, after)| (*before as f64 + *after as f64) / 2.0)
        .collect();
    let device: Vec<f64> = pairs.device_ns.iter().map(|value| *value as f64).collect();
    let mean_x = device.iter().sum::<f64>() / n as f64;
    let mean_y = host.iter().sum::<f64>() / n as f64;
    let mut covariance = 0.0;
    let mut variance = 0.0;
    for (x, y) in device.iter().zip(&host) {
        covariance += (x - mean_x) * (y - mean_y);
        variance += (x - mean_x) * (x - mean_x);
    }
    if variance == 0.0 {
        return None;
    }
    let drift = covariance / variance;
    Some((mean_y - drift * mean_x, drift))
}
