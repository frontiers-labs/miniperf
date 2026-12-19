//! Assembling libprof sources into the passes a scenario runs.
//!
//! Everything here is about *when and what* to measure: which counters a
//! scenario wants, which sources it needs versus merely likes, and what to
//! record about the ones that could not run. How to measure is libprof's.

use std::path::Path;

use anyhow::Result;
use libprof::{Availability, Counter, Feature, PmuSamplingSource, SessionContext, Source};
use mperf_data::{Scenario, SnapshotCollectorStatus};

/// Interrupt rate for the snapshot scenario, in hertz. A snapshot watches a
/// whole process tree for as long as the user leaves it running, so it trades
/// resolution for an overhead the user does not notice.
pub const SNAPSHOT_SAMPLE_FREQUENCY_HZ: u64 = 99;

/// One app execution with its own source set. A scenario is an ordered list
/// of passes; single-pass scenarios are the one-element case. Passes share
/// the session directory: per-process file names make merge concatenation
/// and hash-based identities give cross-pass correlation for free.
pub struct Pass {
    pub name: &'static str,
    /// The required sampling source for this pass.
    pub pmu: PmuSamplingSource,
    pub optional: Vec<Box<dyn Source>>,
}

/// Sources selected for one pass, plus statuses of everything declared but
/// not running.
pub struct ResolvedPass {
    pub name: &'static str,
    pmu: PmuSamplingSource,
    optional: Vec<Box<dyn Source>>,
    pub statuses: Vec<SnapshotCollectorStatus>,
}

impl Pass {
    /// Require the PMU; optional sources degrade to a status entry when unavailable.
    pub fn resolve(self, directory: &Path) -> Result<ResolvedPass> {
        let mut optional = Vec::new();
        let mut statuses = Vec::new();
        if let Availability::Unavailable { reason } = self.pmu.probe(directory) {
            anyhow::bail!(
                "required source '{}' is unavailable: {reason}",
                self.pmu.declare().name
            );
        }
        for source in self.optional {
            match source.probe(directory) {
                Availability::Available => optional.push(source),
                Availability::Unavailable { reason } => statuses.push(SnapshotCollectorStatus {
                    name: source.declare().name.to_string(),
                    status: "unavailable".to_string(),
                    source: "probe".to_string(),
                    quality: "missing".to_string(),
                    message: reason,
                }),
            }
        }
        Ok(ResolvedPass {
            name: self.name,
            pmu: self.pmu,
            optional,
            statuses,
        })
    }
}

impl ResolvedPass {
    pub fn child_environment(&self, directory: &Path) -> Vec<(String, String)> {
        std::iter::once(&self.pmu as &dyn Source)
            .chain(self.optional.iter().map(Box::as_ref))
            .flat_map(|source| source.child_environment(directory))
            .collect()
    }

    pub fn start(&mut self, context: &SessionContext) -> Result<()> {
        for source in std::iter::once(&mut self.pmu as &mut dyn Source)
            .chain(self.optional.iter_mut().map(Box::as_mut))
        {
            source.start(context).map_err(|error| {
                error.context(format!(
                    "failed to start source '{}' in pass '{}'",
                    source.declare().name,
                    self.name
                ))
            })?;
        }
        Ok(())
    }

    pub fn enable(&mut self) -> Result<()> {
        for source in std::iter::once(&mut self.pmu as &mut dyn Source)
            .chain(self.optional.iter_mut().map(Box::as_mut))
        {
            source.enable()?;
        }
        Ok(())
    }

    pub fn disable(&mut self) -> Result<()> {
        for source in std::iter::once(&mut self.pmu as &mut dyn Source)
            .chain(self.optional.iter_mut().map(Box::as_mut))
        {
            source.disable()?;
        }
        Ok(())
    }

    pub fn stop(&mut self, context: &SessionContext) -> Vec<SnapshotCollectorStatus> {
        let mut statuses = std::mem::take(&mut self.statuses);
        for source in std::iter::once(&mut self.pmu as &mut dyn Source)
            .chain(self.optional.iter_mut().map(Box::as_mut))
        {
            statuses.extend(source.stop(context).into_iter().map(collector_status));
        }
        statuses
    }

    /// The sampling frequency actually in use, when frequency sampling was configured.
    pub fn effective_sample_rate(&self) -> Option<u64> {
        self.pmu.effective_sample_rate()
    }

    /// The sampling rate the host ceiling forced the pass down to, and the one
    /// it asked for. `None` when the pass sampled at the rate it wanted.
    pub fn lowered_sample_rate(&self) -> Option<(u64, u64)> {
        self.pmu.lowered_sample_rate()
    }

    /// Number of sampling records reported lost by the kernel during the pass.
    pub fn lost_samples(&self) -> u64 {
        self.pmu.lost_samples()
    }

    /// Counters the pass's PMU sampling source actually opened.
    pub fn recorded_counters(&self) -> Vec<(mperf_data::EventType, String)> {
        self.pmu
            .recorded_counters()
            .iter()
            .map(|counter| {
                (
                    crate::utils::counter_to_event_ty(counter),
                    counter.name().to_string(),
                )
            })
            .collect()
    }
}

fn collector_status(status: libprof::SourceStatus) -> SnapshotCollectorStatus {
    SnapshotCollectorStatus {
        name: status.name,
        status: status.status,
        source: status.source,
        quality: status.quality,
        message: status.message,
    }
}

/// The hardware capability each scenario's headline analysis needs. Which
/// mechanism provides it is libprof's business, not the scenario's.
pub fn scenario_feature(scenario: Scenario) -> Feature {
    match scenario {
        Scenario::Snapshot => Feature::HwCallstack,
        Scenario::TMA => Feature::Topdown,
        Scenario::Mem => Feature::PreciseMem,
        Scenario::Roofline => Feature::DramBw,
    }
}

/// Whether the Roofline scenario gets measured memory-controller bandwidth on
/// this host, rather than the core-side baseline.
pub fn roofline_uncore_bandwidth() -> bool {
    libprof::resolve(Feature::DramBw, &libprof::capabilities()).is_satisfied()
}

/// Resolve a scenario's headline feature against the probed host.
pub fn resolve_fidelity(scenario: Scenario) -> mperf_data::CaptureFidelity {
    let resolution = libprof::resolve(scenario_feature(scenario), &libprof::capabilities());
    mperf_data::CaptureFidelity {
        scenario: format!("{scenario:?}").to_lowercase(),
        rung: resolution.mechanism().name().to_string(),
        rejected: resolution
            .rejected
            .into_iter()
            .map(|(mechanism, reason)| mperf_data::RejectedRung {
                rung: mechanism.name().to_string(),
                reason,
            })
            .collect(),
    }
}

/// The PMU sampling source a scenario records with.
pub fn pmu_sampling_source(
    scenario: Scenario,
    stack_size: Option<u32>,
    cadence: Option<libprof::SampleCadence>,
    start_disabled: bool,
) -> PmuSamplingSource {
    let source = PmuSamplingSource::new(scenario_counters(scenario));
    let source = match scenario {
        Scenario::Snapshot => source
            .sample_freq(SNAPSHOT_SAMPLE_FREQUENCY_HZ)
            .stack_dump_size(16 * 1024),
        // A formula is evaluated over the samples of one group, so the
        // driver has to know which events each formula reads.
        Scenario::TMA => source.stack_dump_size(32 * 1024).co_scheduled(
            libprof::tma_scenario()
                .iter()
                .flat_map(|scenario| &scenario.groups)
                .map(|group| libprof::CoScheduled {
                    counters: group
                        .events
                        .iter()
                        .map(|e| libprof::tma_counter(e))
                        .collect(),
                    cpus: group.cpus.clone(),
                })
                .collect(),
        ),
        _ => source,
    };
    let source = if let Some(bytes) = stack_size {
        source.stack_dump_size(bytes)
    } else {
        source
    };
    let source = if let Some(cadence) = cadence {
        source.sample_cadence(cadence)
    } else {
        source
    };
    source.start_disabled(start_disabled)
}

pub fn scenario_counters(scenario: Scenario) -> Vec<Counter> {
    match scenario {
        Scenario::Snapshot | Scenario::Mem | Scenario::Roofline => vec![
            Counter::Cycles,
            Counter::Instructions,
            Counter::LLCReferences,
            Counter::LLCMisses,
            Counter::BranchMisses,
            Counter::BranchInstructions,
            Counter::StalledCyclesBackend,
            Counter::StalledCyclesFrontend,
            Counter::CpuClock,
            Counter::CpuMigrations,
            Counter::PageFaults,
            Counter::ContextSwitches,
        ],
        Scenario::TMA => libprof::tma_scenario()
            .expect("TMA counter selection requires a supported host CPU")
            .events
            .iter()
            .map(|event| libprof::tma_counter(event))
            .chain([
                Counter::CpuClock,
                Counter::CpuMigrations,
                Counter::PageFaults,
                Counter::ContextSwitches,
            ])
            .collect(),
    }
}

/// Allocation lifetimes are opt-in; only call stack attribution is sampled.
#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
pub enum AllocationMode {
    #[default]
    Off,
    Metadata,
    Sampled,
    Full,
}
impl AllocationMode {
    pub fn stack_every(self) -> Option<u64> {
        match self {
            Self::Off => None,
            Self::Metadata => Some(0),
            Self::Sampled => Some(16),
            Self::Full => Some(1),
        }
    }
}
