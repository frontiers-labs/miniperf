mod allocations;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};

use mperf_code::capture::Capture;
use mperf_data::{Event, EventType, ProcMapEntry};
use store::{
    ClockAnchorRows, EventKind, EventRow, EventRows, MemSampleRawRow, MemSampleRawRows, MetricRow,
    MetricRows, ModuleRow, ModuleRows, PayloadRow, PayloadRows, ProcessRow, ProcessRows,
    ResourceRow, ResourceRows, SampleRawRow, SampleRawRows, SegmentWriter, StringInterner, xxh3,
};
use thread_local::ThreadLocal;

use crate::utils::counter_to_event_ty;

/// Routes recorded events into the Parquet session directory: PMU/OS samples
/// into `samples_raw`, instrumentation events into `events`/`payloads`, and
/// module mappings into `modules`. Strings are interned with XXH3-64 IDs.
pub struct EventDispatcher {
    interner: Arc<Mutex<StringInterner>>,
    last_unique_id: ThreadLocal<RefCell<u64>>,
    tx: mpsc::SyncSender<Msg>,
}

enum Msg {
    Event(Box<Event>),
    Sample(Box<libprof::Sample>),
    Allocation(libprof::Allocation),
    AllocationCoverage(libprof::AllocationCoverage),
    MemSample(Box<libprof::MemSample>),
    Module(ProcMapEntry),
    Resource(libprof::ResourceSample),
    Process(libprof::ProcessInfo),
    Metric(&'static str, String, f64),
}

pub struct DispatcherJoinHandle {
    worker: std::thread::JoinHandle<anyhow::Result<Capture>>,
}

const BATCH_ROWS: usize = 8192;
/// Cap on the raw sample bytes held before a Parquet write.
///
/// A row's captured user stack dwarfs its scalar columns, so a row count alone
/// says nothing about the size of the write it will produce. 8192 rows of
/// stack dumps encode for tens of milliseconds, and because the sampling
/// driver publishes through a bounded channel, that stall reaches back into the
/// kernel's perf ring, which is far smaller and drops what it cannot hold.
/// Bounding the batch by bytes keeps each write short enough for the ring to
/// ride out.
const BATCH_STACK_BYTES: usize = 1024 * 1024;
/// Resource rows arrive in ~1Hz bursts. Writing one batch per burst is what
/// the collectors did before they wrote through the sink, and it is what keeps
/// a killed recording's telemetry on disk.
const RESOURCE_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// Backstop for a source that produces resource rows far faster than 1Hz.
const RESOURCE_BATCH_ROWS: usize = 4096;

struct Worker {
    allocations: Option<allocations::Writer>,
    interner: Arc<Mutex<StringInterner>>,
    samples: SampleRawRows,
    samples_writer: SegmentWriter,
    mem_samples: MemSampleRawRows,
    mem_samples_writer: SegmentWriter,
    events: EventRows,
    events_writer: SegmentWriter,
    payloads: PayloadRows,
    payload_seen: HashSet<u64>,
    modules: HashSet<ProcMapEntry>,
    clock: ClockAnchorRows,
    resources: ResourceRows,
    resources_writer: SegmentWriter,
    resources_flushed: std::time::Instant,
    /// Captured stack bytes buffered in `samples` and `mem_samples`.
    sample_bytes: usize,
    mem_sample_bytes: usize,
    processes: ProcessRows,
    metrics: BTreeMap<&'static str, MetricRows>,
    directory: std::path::PathBuf,
}

impl Worker {
    fn new(dir: &Path, interner: Arc<Mutex<StringInterner>>) -> Self {
        let mut clock = ClockAnchorRows::default();
        clock.push("start");
        Worker {
            allocations: Some(allocations::Writer::new(dir)),
            interner,
            samples: SampleRawRows::default(),
            samples_writer: SegmentWriter::new(dir, "samples_raw", None, SampleRawRows::schema()),
            mem_samples: MemSampleRawRows::default(),
            mem_samples_writer: SegmentWriter::new(
                dir,
                "mem_samples_raw",
                None,
                MemSampleRawRows::schema(),
            ),
            events: EventRows::default(),
            events_writer: SegmentWriter::new(dir, "events", None, EventRows::schema()),
            payloads: PayloadRows::default(),
            payload_seen: HashSet::new(),
            modules: HashSet::new(),
            clock,
            resources: ResourceRows::default(),
            // Roll small segments so a crash loses at most the open one: a
            // recording that dies still explains what the machine was doing.
            resources_writer: SegmentWriter::new(
                dir,
                "resource_samples",
                None,
                ResourceRows::schema(),
            )
            .with_segment_bytes(256 * 1024),
            resources_flushed: std::time::Instant::now(),
            sample_bytes: 0,
            mem_sample_bytes: 0,
            processes: ProcessRows::default(),
            metrics: BTreeMap::new(),
            directory: dir.to_owned(),
        }
    }

    fn intern(&self, value: &str) -> u64 {
        self.interner.lock().unwrap().intern(value)
    }

    fn consume_sample(&mut self, sample: libprof::Sample) {
        let ty = counter_to_event_ty(&sample.counter);
        let event_id = match &sample.counter {
            libprof::Counter::Custom(name) => self.intern(name),
            _ => self.intern(&ty.to_string()),
        };
        let rows = &mut self.samples;
        let (abi, mask, regs) = match sample.user_regs {
            Some(regs) => (regs.abi, regs.mask, regs.values),
            None => (0, 0, Vec::new()),
        };

        self.sample_bytes += sample.user_stack.len();
        rows.append(SampleRawRow {
            timestamp: sample.time as i64,
            pid: sample.pid,
            tid: sample.tid,
            cpu: sample.cpu,
            group_id: sample.event_id as u64,
            event_id,
            value: sample.value as i64,
            time_enabled: sample.time_enabled,
            time_running: sample.time_running,
            ip: sample.ip,
            callchain: std::iter::once(sample.ip)
                .chain(sample.callstack.into_iter().filter(|ip| *ip != sample.ip))
                .collect(),
            lbr_callchain: sample.lbr_callstack.into_vec(),
            regs_abi: abi,
            regs_mask: mask,
            regs,
            user_stack: sample.user_stack,
        });
        if rows.len() >= BATCH_ROWS || self.sample_bytes >= BATCH_STACK_BYTES {
            self.flush_samples();
        }
    }

    fn consume_mem_sample(&mut self, sample: libprof::MemSample) {
        let rows = &mut self.mem_samples;
        let (abi, mask, regs) = match sample.user_regs {
            Some(regs) => (regs.abi, regs.mask, regs.values),
            None => (0, 0, Vec::new()),
        };

        self.mem_sample_bytes += sample.user_stack.len();
        rows.append(MemSampleRawRow {
            timestamp: sample.time as i64,
            pid: sample.pid,
            tid: sample.tid,
            cpu: sample.cpu,
            ip: sample.ip,
            data_addr: sample.data_addr,
            latency: sample.latency,
            data_src: sample.data_src,
            callchain: std::iter::once(sample.ip)
                .chain(sample.callstack.into_iter().filter(|ip| *ip != sample.ip))
                .collect(),
            lbr_callchain: sample.lbr_callstack.into_vec(),
            regs_abi: abi,
            regs_mask: mask,
            regs,
            user_stack: sample.user_stack,
        });
        if rows.len() >= BATCH_ROWS || self.mem_sample_bytes >= BATCH_STACK_BYTES {
            self.flush_mem_samples();
        }
    }

    fn consume_trace(&mut self, event: Event) {
        let (kind, event_id) = match event.ty {
            EventType::RooflineLoopStart => {
                let payload = event.callstack.first().map(|frame| frame.as_loc());
                (EventKind::Begin, self.payload_id(payload))
            }
            EventType::RooflineLoopEnd => (EventKind::End, 0),
            _ => (EventKind::Counter, self.intern(&event.ty.to_string())),
        };
        let rows = &mut self.events;

        rows.append(EventRow {
            timestamp: event.timestamp as i64,
            event_id,
            instance: event.unique_id,
            parent_id: event.parent_id,
            flow_id: event.correlation_id,
            kind: kind as u8,
            pid: event.process_id,
            tid: event.thread_id,
            value: event.value as i64,
        });
        if rows.len() >= BATCH_ROWS {
            self.flush_events();
        }
    }

    fn payload_id(&mut self, location: Option<mperf_data::Location>) -> u64 {
        let Some(location) = location else {
            return 0;
        };
        let mut bytes = [0u8; 24];
        bytes[..8].copy_from_slice(&location.function_name.to_le_bytes());
        bytes[8..16].copy_from_slice(&location.file_name.to_le_bytes());
        bytes[16..20].copy_from_slice(&location.line.to_le_bytes());
        let id = xxh3(&bytes);
        if self.payload_seen.insert(id) {
            self.payloads.append(PayloadRow {
                event_id: id,
                name_id: location.function_name,
                function_id: location.function_name,
                file_id: location.file_name,
                line: location.line,
                column: 0,
            });
        }
        id
    }

    fn flush_samples(&mut self) {
        self.sample_bytes = 0;
        if self.samples.is_empty() {
            return;
        }
        let result = self
            .samples
            .to_batch()
            .and_then(|batch| self.samples_writer.write(&batch));
        if let Err(err) = result {
            eprintln!("failed to write samples: {err:#}");
        }
    }

    fn flush_mem_samples(&mut self) {
        self.mem_sample_bytes = 0;
        if self.mem_samples.is_empty() {
            return;
        }
        let result = self
            .mem_samples
            .to_batch()
            .and_then(|batch| self.mem_samples_writer.write(&batch));
        if let Err(err) = result {
            eprintln!("failed to write mem samples: {err:#}");
        }
    }

    fn consume_resource(&mut self, sample: libprof::ResourceSample) {
        self.resources.append(ResourceRow {
            timestamp_ns: sample.timestamp_ns as i64,
            resource: sample.resource,
            resource_id: sample.resource_id,
            category: sample.category,
            metric: sample.metric,
            value: sample.value,
            unit: sample.unit,
            scope: sample.scope,
            source: sample.source,
            quality: sample.quality,
        });
        if self.resources.len() >= RESOURCE_BATCH_ROWS
            || self.resources_flushed.elapsed() >= RESOURCE_FLUSH_INTERVAL
        {
            self.flush_resources();
        }
    }

    fn flush_resources(&mut self) {
        self.resources_flushed = std::time::Instant::now();
        if self.resources.is_empty() {
            return;
        }
        let result = self
            .resources
            .to_batch()
            .and_then(|batch| self.resources_writer.write(&batch));
        if let Err(err) = result {
            eprintln!("failed to write resource samples: {err:#}");
        }
    }

    fn flush_events(&mut self) {
        if self.events.is_empty() {
            return;
        }
        let result = self
            .events
            .to_batch()
            .and_then(|batch| self.events_writer.write(&batch));
        if let Err(err) = result {
            eprintln!("failed to write events: {err:#}");
        }
    }

    fn finish(mut self) -> anyhow::Result<()> {
        let allocation_result = self
            .allocations
            .take()
            .map(|writer| writer.finish())
            .transpose();
        self.flush_samples();
        self.flush_mem_samples();
        self.flush_events();
        self.flush_resources();
        let processes = self.processes.to_batch();
        let mut modules = ModuleRows::default();
        for entry in std::mem::take(&mut self.modules) {
            modules.append(ModuleRow {
                pid: entry.pid,
                path: entry.filename,
                build_id: String::new(),
                address: entry.address as u64,
                size: entry.size as u64,
                offset: entry.offset as u64,
            });
        }
        self.clock.push("end");
        let write = |table: &str, batch: anyhow::Result<_>| {
            SegmentWriter::write_once(&self.directory, table, None, batch?)
        };
        let steps = [
            ("payloads", write("payloads", self.payloads.to_batch())),
            ("modules", write("modules", modules.to_batch())),
            ("clock", write("clock", self.clock.to_batch())),
            ("samples_raw", self.samples_writer.finish().map(|_| ())),
            (
                "mem_samples_raw",
                self.mem_samples_writer.finish().map(|_| ()),
            ),
            ("events", self.events_writer.finish().map(|_| ())),
            (
                "resource_samples",
                self.resources_writer.finish().map(|_| ()),
            ),
            ("process_samples", write("process_samples", processes)),
            ("strings", self.interner.lock().unwrap().finish()),
        ];
        for (name, result) in steps {
            if let Err(err) = result {
                eprintln!("failed to write {name}: {err:#}");
            }
        }
        for (group, mut rows) in self.metrics {
            let table = format!("{group}_metrics");
            if let Err(err) = write(&table, rows.to_batch()) {
                eprintln!("failed to write {table}: {err:#}");
            }
        }
        allocation_result.map(|_| ())
    }
}

impl EventDispatcher {
    pub fn new(output_directory: &Path, mut capture: Capture) -> (Arc<Self>, DispatcherJoinHandle) {
        let interner = Arc::new(Mutex::new(StringInterner::new(output_directory, None)));
        let (tx, rx) = mpsc::sync_channel::<Msg>(BATCH_ROWS);
        let mut worker = Worker::new(output_directory, interner.clone());
        let worker = std::thread::spawn(move || {
            while let Ok(message) = rx.recv() {
                match message {
                    Msg::Event(event) => worker.consume_trace(*event),
                    Msg::Sample(sample) => worker.consume_sample(*sample),
                    Msg::Allocation(record) => worker.allocations.as_mut().unwrap().push(record),
                    Msg::AllocationCoverage(coverage) => {
                        worker.allocations.as_mut().unwrap().coverage(coverage)
                    }
                    Msg::MemSample(sample) => worker.consume_mem_sample(*sample),
                    Msg::Module(entry) => {
                        capture.pin(Path::new(&entry.filename));
                        worker.modules.insert(entry);
                    }
                    Msg::Resource(sample) => worker.consume_resource(sample),
                    Msg::Process(info) => worker.processes.append(ProcessRow {
                        pid: info.pid as i64,
                        ppid: info.ppid as i64,
                        start_ticks: info.start_ticks as i64,
                        first_seen_ns: info.first_seen_ns as i64,
                        last_seen_ns: info.last_seen_ns as i64,
                        command: info.command,
                        quality: info.quality,
                    }),
                    Msg::Metric(group, name, value) => {
                        worker.metrics.entry(group).or_default().append(MetricRow {
                            metric: name,
                            value,
                        })
                    }
                }
            }
            worker.finish()?;
            Ok(capture)
        });
        (
            Arc::new(EventDispatcher {
                interner,
                last_unique_id: ThreadLocal::new(),
                tx,
            }),
            DispatcherJoinHandle { worker },
        )
    }

    /// A session-unique 64-bit instance ID.
    pub fn unique_id(&self) -> u64 {
        let mut counter = self.last_unique_id.get_or(|| RefCell::new(0)).borrow_mut();
        *counter += 1;
        let mut bytes = [0u8; 20];
        bytes[..4].copy_from_slice(&std::process::id().to_le_bytes());
        bytes[4..12].copy_from_slice(&libprof::current_thread_id().to_le_bytes());
        bytes[12..20].copy_from_slice(&counter.to_le_bytes());
        xxh3(&bytes)
    }

    pub fn string_id(&self, string: &str) -> u64 {
        self.interner.lock().unwrap().intern(string)
    }

    pub async fn string_id_async(&self, string: &str) -> u64 {
        self.string_id(string)
    }

    pub fn publish_event_sync(&self, evt: Event) {
        if self.tx.send(Msg::Event(Box::new(evt))).is_err() {
            eprintln!("lost event: writer stopped");
        }
    }

    pub fn publish_proc_map_sync(&self, map: ProcMapEntry) {
        if self.tx.try_send(Msg::Module(map)).is_err() {
            eprintln!("lost proc map entry: channel full or writer stopped");
        }
    }

    pub async fn publish_event(&self, evt: Event) {
        self.publish_event_sync(evt);
    }
}

impl DispatcherJoinHandle {
    pub async fn join(self) -> anyhow::Result<Capture> {
        let worker = self.worker;
        tokio::task::spawn_blocking(move || worker.join())
            .await?
            .map_err(|_| anyhow::anyhow!("recording writer panicked"))?
    }
}

/// The dispatcher is the CLI's adapter for libprof's [`libprof::Sink`]: every
/// source writes through it, and the session's tables are the only place the
/// records land.
impl libprof::Sink for EventDispatcher {
    fn record(&self, record: libprof::Record) {
        match record {
            libprof::Record::Allocation(record) => {
                let _ = self.tx.send(Msg::Allocation(record));
            }
            libprof::Record::AllocationCoverage(coverage) => {
                let _ = self.tx.send(Msg::AllocationCoverage(coverage));
            }
            libprof::Record::Sample(sample) => {
                if self.tx.send(Msg::Sample(Box::new(sample))).is_err() {
                    eprintln!("lost sample: writer stopped");
                }
            }
            libprof::Record::MemSample(sample) => {
                if self.tx.send(Msg::MemSample(Box::new(sample))).is_err() {
                    eprintln!("lost memory sample: writer stopped");
                }
            }
            libprof::Record::ProcAddr(map) => self.publish_proc_map_sync(ProcMapEntry {
                filename: map.filename,
                address: map.addr as usize,
                size: map.len as usize,
                offset: map.pgoff as usize,
                pid: map.pid,
            }),
            libprof::Record::Resource(sample) => {
                if self.tx.send(Msg::Resource(sample)).is_err() {
                    eprintln!("lost resource sample: writer stopped");
                }
            }
            libprof::Record::Process(info) => {
                if self.tx.send(Msg::Process(info)).is_err() {
                    eprintln!("lost process record: writer stopped");
                }
            }
            libprof::Record::Metric { group, name, value } => {
                if self.tx.send(Msg::Metric(group, name, value)).is_err() {
                    eprintln!("lost metric: writer stopped");
                }
            }
        }
    }
}
