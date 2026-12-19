#[cfg(target_os = "linux")]
pub(crate) mod perf;

#[cfg(target_os = "macos")]
mod kperf;

#[cfg(target_os = "linux")]
use perf::{PerfCountingDriver, PerfSamplingDriver};

#[cfg(target_os = "macos")]
use kperf::{KPerfCountingDriver, KPerfSamplingDriver};

use smallvec::SmallVec;
use std::sync::Arc;

pub(crate) use crate::sink::Sink;
use crate::{Counter, Error, Process};

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Operating-system backend used to access performance counters.
pub enum DriverKind {
    /// Select the native backend automatically.
    Default,
    /// Linux `perf_event_open` backend.
    Perf,
    /// Apple kperf backend.
    KPerf,
}

/// Strategy used to collect user-space call stacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnwindMode {
    /// Request the kernel's frame-pointer callchain.
    FramePointer,
    #[default]
    /// Capture registers and stack bytes for post-hoc DWARF unwinding.
    Dwarf,
}

#[derive(Debug, Clone)]
/// One counter value and its perf multiplexing scale.
pub struct CounterValue {
    /// Scaled counter value.
    pub value: u64,
    /// Ratio of enabled time to running time.
    pub scaling: f64,
    /// Reliability of the value after multiplexing or estimation.
    pub quality: MeasurementQuality,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Reliability classification for a counter measurement.
pub enum MeasurementQuality {
    /// Directly observed without multiplexing.
    Exact,
    /// Multiplexed and scaled by enabled/running time.
    Scaled,
    /// Estimated from an indirect platform source.
    Estimated,
}

/// Sampling cadence: either a target frequency in hertz or a fixed event period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleCadence {
    /// Target interrupt frequency in hertz (capped safely by host limits).
    Frequency(u64),
    /// Fixed number of events between overflow samples (`sample_period`).
    Period(u64),
}

/// Counting driver is used for simple collection of system's performance counters values. On Linux,
/// counter multiplexing is supported.
pub trait CountingDriver {
    /// Enables configured counters.
    fn start(&mut self) -> Result<(), Error>;
    /// Disables configured counters.
    fn stop(&mut self) -> Result<(), Error>;
    /// Dynamically enables counters (for `--delay` / `--control` gating).
    fn enable(&mut self) -> Result<(), Error> {
        self.start()
    }
    /// Dynamically disables counters without shutting down the driver.
    fn disable(&mut self) -> Result<(), Error> {
        self.stop()
    }
    /// Resets configured counter values to zero.
    fn reset(&mut self) -> Result<(), Error>;
    /// Reads the current counter values.
    fn counters(&mut self) -> Result<CounterResult, std::io::Error>;
}

/// Common interface for streaming PMU samples.
pub trait SamplingDriver {
    /// Counters that were successfully activated after capability fallbacks.
    fn counters(&self) -> Vec<Counter>;

    /// The sampling frequency actually in use and the one asked for, when they
    /// differ. A host ceiling shared between several groups can force the rate
    /// down, which makes a recording sparser than the caller expects, so this
    /// is reported rather than applied silently.
    fn sample_rate(&self) -> Option<(u64, u64)> {
        None
    }

    /// Number of records reported lost by the kernel ring buffer.
    fn lost_samples(&self) -> u64 {
        0
    }

    /// Starts sampling and forwards records to `callback`.
    fn start(&mut self, sink: Arc<dyn Sink>) -> Result<(), Error>;

    /// Dynamically enables sampling counters while the reader thread is running.
    fn enable(&mut self) -> Result<(), Error> {
        Err(Error::InvalidConfiguration(
            "dynamic enable is not supported by this sampling driver".to_owned(),
        ))
    }

    /// Dynamically disables (pauses) sampling counters without stopping the reader thread.
    fn disable(&mut self) -> Result<(), Error> {
        Err(Error::InvalidConfiguration(
            "dynamic disable is not supported by this sampling driver".to_owned(),
        ))
    }

    /// Stops sampling, drains pending records, and joins the reader thread.
    fn stop(&mut self) -> Result<(), Error>;
}

/// Identifies the core cluster a counter value was measured on, on a
/// heterogeneous (big.LITTLE) system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreId {
    /// Family id, e.g. `"cortex_a720"`.
    pub family_id: String,
    /// Human readable name, e.g. `"ARM Cortex-A720"`.
    pub name: String,
    /// sysfs cpumask for the cluster, e.g. `"0,5-11"`.
    pub cpus: String,
}

/// A single measured counter value, tagged with the core it was measured on.
#[derive(Debug, Clone)]
pub struct CounterEntry {
    /// The core cluster this value came from. `None` on homogeneous systems and
    /// for software counters, which are not PMU-specific.
    pub core: Option<CoreId>,
    /// Co-scheduled perf event group index when counters were read as groups.
    /// Counters with the same `group` share one `time_running` domain.
    pub group: Option<usize>,
    /// Counter that produced this entry.
    pub counter: Counter,
    /// Measured value and scale.
    pub value: CounterValue,
}

#[derive(Debug, Clone, Default)]
/// Values returned by a counting driver.
pub struct CounterResult {
    entries: SmallVec<[CounterEntry; 16]>,
}

/// Builder for a counting driver.
pub struct CountingDriverBuilder {
    counters: Vec<Counter>,
    co_scheduled: Vec<CoScheduled>,
    pid: Option<i32>,
    enable_on_exec: bool,
    start_disabled: bool,
    kind: DriverKind,
    pinned: bool,
}

/// Counters one formula reads from a single sample. They are sampled in one
/// group, so they cover the same interval.
#[derive(Debug, Clone)]
pub struct CoScheduled {
    /// The counters the formula reads.
    pub counters: Vec<Counter>,
    /// The core cluster the formula was written for, as a sysfs cpumask
    /// (`0,5-11`). Other clusters' PMUs do not plan for it. `None` means every
    /// CPU.
    pub cpus: Option<String>,
}

/// Builder for a sampling driver.
pub struct SamplingDriverBuilder {
    counters: Vec<Counter>,
    co_scheduled: Vec<CoScheduled>,
    cadence: SampleCadence,
    pid: Option<i32>,
    enable_on_exec: bool,
    start_disabled: bool,
    prefer_raw_events: bool,
    kind: DriverKind,
    unwind_mode: UnwindMode,
    stack_dump_size: u32,
    precise_ip: bool,
    lbr_callstack: bool,
}

/// Open precise memory sampling (data address, data source and latency per
/// access) for a target process, alongside whatever counter-based sampling is
/// already running: Arm SPE where an `arm_spe_*` PMU exists, Intel PEBS
/// `mem-loads`/`mem-stores` on x86-64, or AMD IBS op where the core PMU has
/// no such events.
///
/// Fails with [`Error::UnsupportedDriver`] on a host with no such facility;
/// callers resolve [`crate::Feature::PreciseMem`] first to find out.
pub fn mem_sampling_driver(
    pid: i32,
    sample_freq: u64,
    stack_dump_size: u32,
    lbr_callstack: bool,
    start_disabled: bool,
) -> Result<Box<dyn SamplingDriver>, Error> {
    let _ = (
        pid,
        sample_freq,
        stack_dump_size,
        lbr_callstack,
        start_disabled,
    );
    #[cfg(target_os = "linux")]
    {
        if perf::spe_pmu_path().is_some() {
            return Ok(Box::new(perf::PerfSpeSamplingDriver::new(
                pid,
                start_disabled,
            )?));
        }
        #[cfg(target_arch = "x86_64")]
        {
            // A zero-byte stack dump has nothing to unwind, and the kernel
            // writes such a sample 8 bytes short, cutting off its data source.
            let dwarf = if stack_dump_size == 0 {
                0
            } else {
                perf::dwarf_register_mask()
            };
            return Ok(Box::new(perf::PerfMemSamplingDriver::new(
                pid,
                sample_freq,
                stack_dump_size,
                dwarf,
                lbr_callstack,
                start_disabled,
            )?));
        }
    }
    #[allow(unreachable_code)]
    Err(Error::UnsupportedDriver {
        driver: "precise memory sampling".to_owned(),
    })
}

/// Whether this kernel accepts an inherited sampling group whose samples carry
/// grouped counter reads. `None` where the host has no such concept, `false`
/// where threads created after exec will go unsampled.
pub fn inherited_sampling_supported() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        Some(perf::inherited_sample_read_supported())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Lists counters known to the selected host driver and event table.
pub fn list_supported_counters(driver: DriverKind) -> Vec<Counter> {
    cfg_if::cfg_if! {
        if #[cfg(target_os="linux")] {
            if driver == DriverKind::Default || driver == DriverKind::Perf {
                return perf::list_supported_counters();
            }
        } else if #[cfg(target_os="macos")] {
            if driver == DriverKind::Default || driver == DriverKind::KPerf {
                return kperf::list_supported_counters();
            }
        }
    }

    vec![]
}

impl CountingDriverBuilder {
    /// Creates an empty counting-driver configuration.
    pub fn new() -> Self {
        CountingDriverBuilder {
            counters: vec![],
            co_scheduled: vec![],
            pid: None,
            enable_on_exec: false,
            start_disabled: false,
            kind: DriverKind::Default,
            pinned: true,
        }
    }

    /// Selects counters to collect.
    pub fn counters(mut self, counters: &[Counter]) -> Self {
        self.counters = counters.to_vec();
        self
    }

    /// Names counter sets that formulas read together so each set is opened in
    /// one perf event group sharing a single `time_running` domain.
    pub fn co_scheduled(mut self, sets: &[CoScheduled]) -> Self {
        self.co_scheduled = sets.to_vec();
        self
    }

    /// Selects a child process, or the current thread when `None`.
    pub fn process(mut self, process: Option<&Process>) -> Self {
        self.pid = process.map(|p| p.pid());
        self.enable_on_exec = process.is_some();
        self
    }

    /// Attaches counting to an already-running process.
    pub fn pid(mut self, pid: Option<i32>) -> Self {
        // `process()` supplies a suspended child PID. Callers commonly chain
        // `.pid(optional_pid)` afterwards; an absent optional attachment must
        // not silently replace that child with PID 0 (the profiler itself).
        if pid.is_some() {
            self.pid = pid;
            self.enable_on_exec = false;
        }
        self
    }

    /// Keeps counters disabled across exec and `start()` until `enable()` is
    /// called (for `--delay` and `--control` gating).
    pub fn start_disabled(mut self, disabled: bool) -> Self {
        self.start_disabled = disabled;
        self
    }

    /// Opens the configured counters and returns the native driver.
    pub fn build(self) -> Result<Box<dyn CountingDriver>, Error> {
        cfg_if::cfg_if! {
            if #[cfg(target_os="linux")] {
                if self.kind == DriverKind::Default || self.kind == DriverKind::Perf {
                    let enable_on_exec = self.enable_on_exec && !self.start_disabled;
                    return Ok(Box::new(PerfCountingDriver::new(
                        self.counters,
                        &self.co_scheduled,
                        self.pid,
                        enable_on_exec,
                        self.start_disabled,
                        self.pinned,
                    )?));
                }
            } else if #[cfg(target_os="macos")] {
                if self.kind == DriverKind::Default || self.kind == DriverKind::KPerf {
                    return Ok(Box::new(KPerfCountingDriver::new(self.counters, self.pid)?));
                }
            }
        }

        Err(Error::UnsupportedDriver {
            driver: format!("{:?}", self.kind),
        })
    }
}

impl Default for CountingDriverBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl SamplingDriverBuilder {
    /// Creates a sampling configuration with a 1 kHz rate and DWARF stacks.
    pub fn new() -> Self {
        SamplingDriverBuilder {
            counters: vec![],
            co_scheduled: vec![],
            cadence: SampleCadence::Frequency(crate::DEFAULT_SAMPLE_FREQUENCY_HZ),
            pid: None,
            enable_on_exec: false,
            start_disabled: false,
            prefer_raw_events: true,
            kind: DriverKind::Default,
            unwind_mode: UnwindMode::Dwarf,
            stack_dump_size: 32 * 1024,
            precise_ip: false,
            lbr_callstack: false,
        }
    }

    /// Selects counters included in each sample. The driver splits them into
    /// as many groups as the PMU needs.
    pub fn counters(mut self, counters: &[Counter]) -> Self {
        self.counters.clear();
        for counter in counters {
            if !self.counters.contains(counter) {
                self.counters.push(counter.clone());
            }
        }
        self
    }

    /// Names the counter sets formulas read together. Each is kept in one
    /// group on the PMUs it applies to.
    pub fn co_scheduled(mut self, sets: &[CoScheduled]) -> Self {
        self.co_scheduled = sets.to_vec();
        self
    }

    /// Attaches sampling to a suspended child process.
    pub fn process(mut self, process: &Process) -> Self {
        self.pid = Some(process.pid());
        self.enable_on_exec = true;
        self
    }

    /// Attaches sampling to an already-running process.
    pub fn pid(mut self, pid: i32) -> Self {
        self.pid = Some(pid);
        self.enable_on_exec = false;
        self
    }

    /// Sets the target interrupt frequency in hertz.
    pub fn sample_freq(mut self, sample_freq: u64) -> Self {
        self.cadence = SampleCadence::Frequency(sample_freq);
        self
    }

    /// Sets a fixed event period between overflow samples (`-c`).
    pub fn sample_period(mut self, period: u64) -> Self {
        self.cadence = SampleCadence::Period(period);
        self
    }

    /// Sets the sampling cadence (frequency or fixed period).
    pub fn sample_cadence(mut self, cadence: SampleCadence) -> Self {
        self.cadence = cadence;
        self
    }

    /// Keeps sampling counters disabled across exec and `start()` until
    /// `enable()` is called (for `--delay` and `--control` gating).
    pub fn start_disabled(mut self, disabled: bool) -> Self {
        self.start_disabled = disabled;
        self
    }

    /// Selects the user call-stack collection strategy.
    pub fn unwind_mode(mut self, unwind_mode: UnwindMode) -> Self {
        self.unwind_mode = unwind_mode;
        self
    }

    /// Requests hardware branch records (Intel LBR call-stack mode, AMD BRS /
    /// LbrV2 history replay) as an extra stack source alongside the selected
    /// unwind mode. Silently ignored where the hardware or kernel rejects it.
    pub fn lbr_callstack(mut self, enabled: bool) -> Self {
        self.lbr_callstack = enabled;
        self
    }

    /// Maximum number of user stack bytes captured for each DWARF sample.
    pub fn stack_dump_size(mut self, bytes: u32) -> Self {
        self.stack_dump_size = bytes;
        self
    }

    /// Requests PEBS/SPE-quality instruction pointers for supported events.
    /// Opening the event remains the kernel's authoritative capability check.
    pub fn precise_ip(mut self) -> Self {
        self.precise_ip = true;
        self
    }

    /// Prefers raw CPU-family event encodings over generic perf aliases.
    pub fn prefer_raw_events(mut self) -> Self {
        self.prefer_raw_events = true;
        self
    }

    /// Opens events and creates the native sampling driver.
    pub fn build(self) -> Result<Box<dyn SamplingDriver>, Error> {
        cfg_if::cfg_if! {
            if #[cfg(target_os="linux")] {
                if self.kind == DriverKind::Default || self.kind == DriverKind::Perf {
                    let enable_on_exec = self.enable_on_exec && !self.start_disabled;
                    let options = perf::SampleOptions {
                        cadence: self.cadence,
                        unwind_mode: self.unwind_mode,
                        stack_dump_size: self.stack_dump_size,
                        precise_ip: self.precise_ip,
                        branch_mode: None,
                    };
                    let driver = sampling_with_fallback(
                        self.counters,
                        self.lbr_callstack,
                        |counters, branch_mode| PerfSamplingDriver::new(
                            counters,
                            &self.co_scheduled,
                            &perf::SampleOptions {
                                branch_mode,
                                ..options
                            },
                            self.pid,
                            enable_on_exec,
                            self.start_disabled,
                            self.prefer_raw_events,
                        ),
                    )?;
                    return Ok(Box::new(driver));
                }
            } else if #[cfg(target_os="macos")] {
                if self.kind == DriverKind::Default || self.kind == DriverKind::KPerf {
                    let freq = match self.cadence {
                        SampleCadence::Frequency(hz) => hz,
                        SampleCadence::Period(_) => crate::DEFAULT_SAMPLE_FREQUENCY_HZ,
                    };
                    return Ok(Box::new(KPerfSamplingDriver::new(
                        &self.counters,
                        freq,
                        self.pid,
                    )?));
                }
            }
        }

        Err(Error::UnsupportedDriver {
            driver: format!("{:?}", self.kind),
        })
    }
}

#[cfg(target_os = "linux")]
fn sampling_with_fallback<T, F>(
    mut counters: Vec<Counter>,
    branch_records: bool,
    mut open: F,
) -> Result<T, Error>
where
    F: FnMut(&[Counter], Option<perf::branch::BranchMode>) -> Result<T, Error>,
{
    let mut modes = if branch_records {
        perf::branch::BranchMode::LADDER.iter()
    } else {
        [].iter()
    };
    let mut branch_mode = modes.next().copied();

    loop {
        match open(&counters, branch_mode) {
            Ok(driver) => return Ok(driver),
            // An event this PMU simply does not implement says nothing about
            // branch records: drop the event, not the fidelity rung.
            Err(error)
                if error.is_event_unsupported()
                    && error.counter_name() != Some(Counter::Cycles.name()) =>
            {
                let unsupported = error.counter_name().unwrap_or_default();
                let Some(index) = counters
                    .iter()
                    .position(|counter| counter.name() == unsupported)
                else {
                    return Err(error);
                };
                counters.remove(index);
            }
            // The kernel took the group but the PMU never runs it: too many
            // hardware events for its counters, or one it does not implement.
            // Shed hardware events from the end until the group fits; when
            // not even cycles alone runs, sample on the cpu-clock timer.
            Err(Error::SamplingGroupNeverScheduled { groups }) => {
                let leader =
                    crate::cpu_family::find_cpu_family(crate::cpu_family::get_host_cpu_family())
                        .and_then(|family| family.leader_event.clone());
                let essential = |counter: &Counter| match counter {
                    Counter::Cycles | Counter::Instructions => true,
                    Counter::Custom(name) => leader.as_deref() == Some(name.as_str()),
                    _ => false,
                };
                match counters
                    .iter()
                    .rposition(|counter| !counter.is_software() && !essential(counter))
                {
                    Some(index) => {
                        counters.remove(index);
                    }
                    None if counters.contains(&Counter::Cycles) => {
                        counters.retain(Counter::is_software);
                        if !counters.contains(&Counter::CpuClock) {
                            counters.insert(0, Counter::CpuClock);
                        }
                    }
                    None => return Err(Error::SamplingGroupNeverScheduled { groups }),
                }
            }
            // Opening the event is the authoritative support probe for a
            // branch recorder: Intel LBR takes call-stack mode, AMD LbrV2 only
            // call filtering, AMD BRS only a plain history, and a VM none at
            // all. Step down the modes before touching the counters.
            Err(_) if branch_mode.is_some() => branch_mode = modes.next().copied(),
            Err(error) if error.counter_name() == Some(Counter::Cycles.name()) => {
                counters.retain(Counter::is_software);
                if !counters.contains(&Counter::CpuClock) {
                    counters.insert(0, Counter::CpuClock);
                }
            }
            Err(error) => return Err(error),
        }

        if counters.is_empty() {
            return Err(Error::InvalidConfiguration(
                "no sampling counters are available".to_owned(),
            ));
        }
    }
}

impl Default for SamplingDriverBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl CounterResult {
    /// Constructs a result from individual counter entries.
    pub fn from_entries(entries: SmallVec<[CounterEntry; 16]>) -> Self {
        CounterResult { entries }
    }

    /// Faithful total for a counter, summed across every core it was measured
    /// on. On a homogeneous system this is simply the single value. When the
    /// same counter was repeated across multiple co-scheduled groups on the
    /// same core, the group with the lowest multiplexing scale (most running
    /// time) is selected rather than double-counting it.
    pub fn get(&self, kind: Counter) -> Option<CounterValue> {
        let matching: SmallVec<[&CounterEntry; 8]> =
            self.entries.iter().filter(|e| e.counter == kind).collect();

        if matching.is_empty() {
            return None;
        }

        let mut per_core: SmallVec<[&CounterEntry; 8]> = SmallVec::new();
        for entry in matching {
            if let Some(existing) = per_core.iter_mut().find(|other| other.core == entry.core) {
                if entry.value.scaling < existing.value.scaling {
                    *existing = entry;
                }
            } else {
                per_core.push(entry);
            }
        }

        let value = per_core.iter().map(|e| e.value.value).sum();
        let scaling = per_core.iter().map(|e| e.value.scaling).sum::<f64>() / per_core.len() as f64;
        let quality = if per_core
            .iter()
            .any(|e| e.value.quality == MeasurementQuality::Estimated)
        {
            MeasurementQuality::Estimated
        } else if per_core
            .iter()
            .any(|e| e.value.quality == MeasurementQuality::Scaled)
        {
            MeasurementQuality::Scaled
        } else {
            MeasurementQuality::Exact
        };

        Some(CounterValue {
            value,
            scaling,
            quality,
        })
    }

    /// Distinct co-scheduled group indices present in this result, in order.
    pub fn group_ids(&self) -> Vec<usize> {
        let mut groups = Vec::new();
        for entry in &self.entries {
            if let Some(group) = entry.group {
                if !groups.contains(&group) {
                    groups.push(group);
                }
            }
        }
        groups
    }

    /// Entries measured together inside one co-scheduled perf event group.
    pub fn group_entries(&self, group: usize) -> Vec<&CounterEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.group == Some(group))
            .collect()
    }

    /// Value of a counter on one specific core.
    pub fn get_for(&self, core: &Option<CoreId>, kind: Counter) -> Option<CounterValue> {
        self.entries
            .iter()
            .find(|e| e.core == *core && e.counter == kind)
            .map(|e| e.value.clone())
    }

    /// The distinct cores present, in first-seen order. Empty on homogeneous
    /// systems (all entries are untagged).
    pub fn cores(&self) -> Vec<CoreId> {
        let mut cores: Vec<CoreId> = Vec::new();
        for entry in &self.entries {
            if let Some(core) = &entry.core {
                if !cores.contains(core) {
                    cores.push(core.clone());
                }
            }
        }
        cores
    }

    /// Returns all counter entries in collection order.
    pub fn entries(&self) -> &[CounterEntry] {
        &self.entries
    }
}

impl IntoIterator for CounterResult {
    type Item = CounterEntry;

    type IntoIter = <SmallVec<[CounterEntry; 16]> as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}
