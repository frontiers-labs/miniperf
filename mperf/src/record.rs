use anyhow::{Context, Result, bail};
use mperf_data::{CpuClockSource, RecordInfo, ScenarioInfo};
use std::{collections::HashSet, fs::File, path::Path, rc::Rc, sync::Arc};

use libprof::{Process, Record, SessionContext, Sink, probe_sampling_group};

use crate::{
    Scenario, counter_selection::get_tma_counter_groups, event_dispatcher::EventDispatcher,
    postprocess::perform_postprocessing, roofline, source::Pass,
};

/// Tells the user when the host's sampling ceiling forced the rate down, before
/// the run rather than after it: a recording made at a fraction of the
/// requested rate is thinner than the caller asked for, and saying so only in
/// the collector status at the end is too late to act on.
fn warn_if_sample_rate_lowered(pass: &crate::source::ResolvedPass) {
    if let Some((effective, requested)) = pass.lowered_sample_rate() {
        eprintln!(
            "Warning: sampling at {effective} Hz, not the requested {requested} Hz: this host's \
             perf_event_max_sample_rate is {} Hz and the scenario's counters need more than one \
             group, which share it. Raise it with `sudo sysctl -w kernel.perf_event_max_sample_rate=<n>` \
             for a denser profile.",
            std::fs::read_to_string("/proc/sys/kernel/perf_event_max_sample_rate")
                .map(|value| value.trim().to_owned())
                .unwrap_or_else(|_| "unknown".to_owned())
        );
    }
}

/// How long the pre-flight group probe samples for, in milliseconds.
///
/// Matches `mperf doctor`, which probes the same groups: short enough to be
/// invisible next to a profiling run, long enough that a working PMU always
/// delivers samples.
const GROUP_PROBE_MILLIS: u64 = 200;

/// Refuses to record a scenario whose sampling group carries no hardware
/// counter.
///
/// Such a run still exits 0 and still writes every parquet file, but the
/// recording has no `pmu_*` columns: no IPC, no topdown, no counter-weighted
/// hotspots. Every question the scenario exists to answer comes back empty from
/// a file that looks complete, which is worse than no recording at all. The
/// group is probed rather than the host capability, because a host can open
/// `cycles` on its own and still refuse the scenario's group.
fn reject_software_only_group(scenario: Scenario) -> Result<()> {
    let counters = crate::source::scenario_counters(scenario);
    let probe = probe_sampling_group(&counters, GROUP_PROBE_MILLIS).with_context(|| {
        format!(
            "could not probe the {} sampling group; run `mperf doctor` for the cause on this host",
            scenario_name(scenario)
        )
    })?;

    if probe.collapsed_to_software() {
        bail!(
            "no hardware counter opened for the {} scenario, so this recording would carry \
             software events only and no pmu_* data.\n\
             Run `mperf doctor` for the cause on this host.",
            scenario_name(scenario)
        );
    }
    Ok(())
}

fn scenario_name(scenario: Scenario) -> String {
    format!("{scenario:?}").to_lowercase()
}

pub struct RecordOptions {
    pub roofline: roofline::Options,
    pub duration: Option<std::time::Duration>,
    pub cadence: Option<libprof::SampleCadence>,
    pub delay_ms: Option<i64>,
    pub control: Option<libprof::ControlSpec>,
    pub stack_size: Option<u32>,
    pub allocations: crate::source::AllocationMode,
    pub disassemble: bool,
    pub code: mperf_code::capture::Options,
}

struct SamplingControls<'a> {
    duration: Option<std::time::Duration>,
    cadence: Option<libprof::SampleCadence>,
    delay_ms: Option<i64>,
    control: Option<&'a libprof::ControlSpec>,
    stack_size: Option<u32>,
    allocations: crate::source::AllocationMode,
}

struct RecordingOutcome {
    info: ScenarioInfo,
    collectors: Vec<mperf_data::SnapshotCollectorStatus>,
    lost_samples: u64,
    effective_sample_freq: Option<u64>,
}

pub async fn do_record(
    scenario: Scenario,
    output_directory: &Path,
    pid: Option<u32>,
    command: Vec<String>,
    options: RecordOptions,
) -> Result<()> {
    let RecordOptions {
        roofline: roofline_options,
        duration,
        cadence,
        delay_ms,
        control,
        stack_size,
        allocations,
        disassemble,
        code,
    } = options;
    eprintln!("Record profile with {scenario:?} scenario");

    let fidelity = crate::source::resolve_fidelity(scenario);
    eprintln!(
        "Capture fidelity: {} at '{}'{}",
        fidelity.scenario,
        fidelity.rung,
        fidelity
            .rejected
            .first()
            .map(|rejected| format!(" ({})", rejected.reason))
            .unwrap_or_default()
    );

    // Snapshot and TMA exist to report hardware counters. Mem and Roofline keep
    // their primary artifact, the instrumentation trace, without a PMU, so they
    // are not rejected here.
    if matches!(scenario, Scenario::Snapshot | Scenario::TMA) {
        reject_software_only_group(scenario)?;
    }

    let cpu_info = if scenario == Scenario::Mem
        && roofline::uses_native_performance(&roofline_options, &command)?
    {
        eprintln!("Calibrating sustainable host memory bandwidth...");
        let calibration = roofline::calibrate_memory_host()?;
        eprintln!(
            "Host memory ceiling: {:.2} GB/s ({} Rayon threads)",
            calibration.gbytes_per_second, calibration.threads
        );
        mperf_data::CpuInfo {
            memory_calibration: Some(Box::new(calibration)),
            roofline_calibration: None,
        }
    } else if scenario == Scenario::Roofline
        && roofline::uses_native_performance(&roofline_options, &command)?
    {
        eprintln!("Calibrating host Roofline ceilings...");
        let calibration = roofline::calibrate_host()?;
        eprintln!(
            "Host ceilings: {:.2} GFLOP/s FP64, {:.2} GB/s memory ({} Rayon threads)",
            calibration.fp64_gflops, calibration.memory_gbytes_per_second, calibration.threads
        );
        if let Some(single) = &calibration.single_thread {
            eprintln!(
                "Single-thread ceilings: {:.2} GFLOP/s FP64, {:.2} GB/s memory",
                single.fp64_gflops, single.memory_gbytes_per_second
            );
        }
        mperf_data::CpuInfo {
            memory_calibration: Some(Box::new((&calibration).into())),
            roofline_calibration: Some(Box::new(calibration)),
        }
    } else {
        if matches!(scenario, Scenario::Roofline | Scenario::Mem) {
            eprintln!(
                "Skipping host Roofline calibration: the selected method does not measure native performance"
            );
        }
        mperf_data::CpuInfo::default()
    };

    let mut capture = code.start(output_directory)?;
    if let Some(target) = command.first().and_then(|name| which::which(name).ok()) {
        // Match the kernel's spelling for ./program. Path keys ignore interior
        // dot components, but the persisted SQL join compares strings.
        capture.pin(&target.components().collect::<std::path::PathBuf>());
    }
    if cfg!(target_os = "linux")
        && let Some(pid) = pid
        && let Ok(target) = std::fs::read_link(format!("/proc/{pid}/exe"))
    {
        capture.pin(&target);
    }
    let (dispatcher, join_handle) = EventDispatcher::new(output_directory, capture);

    // Held, not propagated: the writer thread owns files under the output
    // directory, so it has to be shut down before anything acts on a failure.
    // Returning straight out of here left it flushing into a directory the
    // caller was already tearing down, and the truncated segment it wrote was
    // indistinguishable from a recording.
    let sampling_controls = SamplingControls {
        duration,
        cadence,
        delay_ms,
        control: control.as_ref(),
        stack_size,
        allocations,
    };
    let recorded = match scenario {
        Scenario::Snapshot => snapshot(
            dispatcher.clone(),
            pid,
            &command,
            output_directory,
            &sampling_controls,
        ),
        Scenario::Mem if pid.is_some() => Err(anyhow::anyhow!(
            "record mem requires a command and does not support --pid"
        )),
        Scenario::Mem => roofline::record_memory(
            &roofline_options,
            dispatcher.clone(),
            &command,
            output_directory,
        )
        .await
        .map(|info| RecordingOutcome {
            info,
            collectors: Vec::new(),
            lost_samples: 0,
            effective_sample_freq: Some(libprof::DEFAULT_SAMPLE_FREQUENCY_HZ),
        }),
        Scenario::Roofline => roofline::record(
            &roofline_options,
            dispatcher.clone(),
            &command,
            output_directory,
        )
        .await
        .map(|info| RecordingOutcome {
            info,
            collectors: Vec::new(),
            lost_samples: 0,
            effective_sample_freq: Some(libprof::DEFAULT_SAMPLE_FREQUENCY_HZ),
        }),
        Scenario::TMA => topdown(
            dispatcher.clone(),
            pid,
            &command,
            output_directory,
            &sampling_controls,
        ),
    };

    drop(dispatcher);

    let capture = join_handle.join().await?;

    let RecordingOutcome {
        info,
        collectors,
        lost_samples,
        effective_sample_freq,
    } = recorded?;

    let json_command = if !command.is_empty() {
        Some(command.clone())
    } else {
        None
    };

    let (cpu_vendor, cpu_model) = libprof::host_cpu_description();

    let cores = libprof::host_core_clusters()
        .into_iter()
        .map(|c| mperf_data::CoreCluster {
            family_id: c.family_id,
            name: c.name,
            cpus: c.cpus,
        })
        .collect();

    let sampling_frequency_hz = match cadence {
        Some(libprof::SampleCadence::Period(_)) => None,
        Some(libprof::SampleCadence::Frequency(hz)) => effective_sample_freq.or(Some(hz)),
        None => effective_sample_freq.or(Some(if scenario == Scenario::Snapshot {
            crate::source::SNAPSHOT_SAMPLE_FREQUENCY_HZ
        } else {
            libprof::DEFAULT_SAMPLE_FREQUENCY_HZ
        })),
    };

    let ri = RecordInfo {
        format_version: mperf_data::CURRENT_FORMAT_VERSION,
        scenario,
        command: json_command,
        cpu_model,
        cpu_vendor,
        sampling_frequency_hz,
        cpu_clock_source: Some(if cfg!(any(target_os = "macos", target_os = "linux")) {
            CpuClockSource::SampledOccupancy
        } else {
            CpuClockSource::CounterDelta
        }),
        logical_cpu_count: host_logical_cpu_count(),
        cores,
        cpu_info,
        capture_fidelity: vec![fidelity],
        collectors,
        lost_samples,
        scenario_info: info,
    };

    {
        let mut info_file = File::create(output_directory.join("info.json"))?;
        serde_json::to_writer(&mut info_file, &ri)?;
    }

    eprintln!("Postprocessing...");
    kdam::term::init(false);
    kdam::term::hide_cursor()?;

    let pb = kdam::tqdm!(total = 100);
    let validity = perform_postprocessing(output_directory, pb, disassemble, capture).await?;

    kdam::term::show_cursor()?;

    if !validity.warnings.is_empty() {
        eprintln!("Recording validity summary:");
        eprintln!(
            "  samples: {} retained / {} total (lost: {}, dropped unmapped PID: {})",
            validity.retained_samples,
            validity.total_samples,
            validity.lost_samples,
            validity.dropped_unmapped_pid_samples
        );
        eprintln!(
            "  stacks:  dwarf {:.1}%, lbr {:.1}%, fp {:.1}%, ip_only {:.1}% (truncated: {:.1}%, unknown leaf: {:.1}%)",
            validity.dwarf_stack_pct,
            validity.lbr_stack_pct,
            validity.fp_stack_pct,
            validity.ip_only_stack_pct,
            validity.truncated_stack_pct,
            validity.unknown_frame_pct
        );
        if let Some(l1_sum) = validity.l1_sum {
            eprintln!(
                "  TMA L1:  sum {:.2}% (residual {:+.2}%, status: {})",
                l1_sum * 100.0,
                validity.l1_residual.unwrap_or(0.0) * 100.0,
                validity.l1_validity.as_deref().unwrap_or("unknown")
            );
        }
        for warning in &validity.warnings {
            eprintln!("  warning: {warning}");
        }
    }

    Ok(())
}

fn host_logical_cpu_count() -> Option<u32> {
    let configured = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
    (configured > 0)
        .then(|| u32::try_from(configured).ok())
        .flatten()
}

fn snapshot(
    dispatcher: Arc<EventDispatcher>,
    pid: Option<u32>,
    command: &[String],
    output_directory: &Path,
    controls: &SamplingControls<'_>,
) -> Result<RecordingOutcome> {
    if pid.is_none() && command.is_empty() {
        anyhow::bail!("record snapshot requires a command or --pid");
    }

    let start_disabled = controls.delay_ms.is_some_and(|ms| ms != 0);
    let mut control_channel = controls
        .control
        .map(libprof::ControlChannel::open)
        .transpose()
        .context("failed to open --control channel")?;

    let pass = Pass {
        name: "snapshot",
        pmu: crate::source::pmu_sampling_source(
            Scenario::Snapshot,
            controls.stack_size,
            controls.cadence,
            start_disabled,
        ),
        optional: vec![
            Box::new(libprof::InternalEventsSource),
            Box::new(libprof::HostTelemetrySource::default()),
            Box::new(libprof::ProcfsSource::default()),
            Box::new(libprof::BpfSource::default()),
        ],
    };
    let mut pass = pass;
    if let Some(every) = controls.allocations.stack_every() {
        pass.optional
            .push(Box::new(libprof::AllocationSource::new(every)));
    }
    let mut pass = pass.resolve(output_directory)?;
    let child_env = pass.child_environment(output_directory);

    let process = if pid.is_none() {
        Some(Rc::new(Process::new(command, &child_env)?))
    } else {
        None
    };

    let context = SessionContext {
        directory: output_directory.to_owned(),
        sink: dispatcher.clone(),
        process: process.clone(),
        attached_pid: pid,
    };
    let recorded_pid = context.root_pid();
    // A launched macOS child is already exec'd and suspended, so its dyld
    // mappings exist before the first instruction is profiled. Attached
    // processes are live on every platform. Elsewhere the mappings only appear
    // once the child is released, and the polling loop picks them up.
    if pid.is_some() {
        publish_tree_maps(&dispatcher, recorded_pid);
    } else if cfg!(target_os = "macos") {
        publish_process_maps(&dispatcher, recorded_pid);
    }

    pass.start(&context)?;
    let wait_result = wait_for_target(
        &dispatcher,
        &mut pass,
        process.as_deref(),
        recorded_pid,
        controls.duration,
        controls.delay_ms,
        control_channel.as_mut(),
    );
    let statuses = pass.stop(&context);
    let stop_reason = wait_result?;
    let lost_samples = pass.lost_samples();
    let effective_sample_freq = pass.effective_sample_rate();
    warn_if_sample_rate_lowered(&pass);
    let recorded_counters = pass.recorded_counters();
    let collectors: Vec<mperf_data::SnapshotCollectorStatus> = statuses
        .into_iter()
        .filter(|status| status.name != "pmu_sampling" || status.status != "available")
        .collect();

    let warnings = collectors
        .iter()
        .filter(|collector| collector.status != "available")
        .map(|collector| format!("{}: {}", collector.name, collector.message))
        .collect();

    // A host that exposes its process tree measures every descendant; one that
    // does not measures the root, and the scope says which happened.
    let tree = libprof::process_tree(recorded_pid).is_some();
    Ok(RecordingOutcome {
        info: ScenarioInfo::Snapshot(mperf_data::SnapshotInfo {
            pid: recorded_pid as i32,
            counters: recorded_counters,
            scope: match (tree, pid.is_some()) {
                (true, true) => "attached_tree_best_effort",
                (true, false) => "launched_tree_inherited",
                (false, _) => "legacy_root_only",
            }
            .to_string(),
            interval_ms: if tree { 1_000 } else { 0 },
            stop_reason,
            collectors: collectors.clone(),
            warnings,
        }),
        collectors,
        lost_samples,
        effective_sample_freq,
    })
}

/// Wait for the measured workload to finish, publishing module maps for every
/// process that joins it, applying `--delay`/`--control` gating, and reporting
/// why the recording stopped.
fn wait_for_target(
    dispatcher: &Arc<EventDispatcher>,
    pass: &mut crate::source::ResolvedPass,
    process: Option<&Process>,
    root_pid: u32,
    duration: Option<std::time::Duration>,
    delay_ms: Option<i64>,
    mut control: Option<&mut libprof::ControlChannel>,
) -> Result<String> {
    let interrupt = libprof::InterruptGuard::install();
    let started = std::time::Instant::now();
    let mut known_pids = HashSet::new();
    let mut root_waited = false;
    let mut delay_pending = delay_ms
        .filter(|&ms| ms > 0)
        .map(|ms| std::time::Duration::from_millis(ms as u64));
    if let Some(process) = process {
        process.cont().context("failed to execute target command")?;
        publish_process_maps(dispatcher, root_pid);
    }
    loop {
        if let Some(delay) = delay_pending
            && started.elapsed() >= delay
        {
            pass.enable()?;
            delay_pending = None;
        }
        let tree = libprof::process_tree(root_pid);
        for member in tree.iter().flatten() {
            if known_pids.insert((member.pid, member.start_ticks)) {
                publish_process_maps(dispatcher, member.pid);
            }
        }
        // Collect a launched root's exit status once it is gone. It stays a
        // zombie on purpose, so its final resource accounting is still
        // queryable; the session reaps it on drop.
        if !root_waited && !root_alive(&tree, process, root_pid)? {
            if let Some(process) = process {
                process.wait()?;
            }
            root_waited = true;
        }
        let live = match &tree {
            Some(tree) => tree.iter().any(|member| member.state != b'Z'),
            None => !root_waited,
        };
        if root_waited && !live {
            return Ok(if tree.is_some() {
                "tree_exit"
            } else {
                "root_exit"
            }
            .to_string());
        }
        if interrupt.is_interrupted() {
            if let Some(process) = process {
                terminate(process, root_pid);
                if !root_waited {
                    let _ = process.wait();
                }
            }
            return Ok("signal".to_string());
        }
        if duration.is_some_and(|limit| started.elapsed() >= limit) {
            if let Some(process) = process {
                // A launched command belongs to this recording. Terminate every
                // member still observed so a bounded snapshot cannot leave an
                // unexpected orphan workload behind.
                terminate(process, root_pid);
                if !root_waited {
                    process.wait()?;
                }
            }
            return Ok("duration".to_string());
        }
        if let Some(channel) = control.as_deref_mut() {
            let mut wait = std::time::Duration::from_millis(20);
            if let Some(delay) = delay_pending {
                wait = wait.min(delay.saturating_sub(started.elapsed()));
            }
            while let Some(cmd) = channel.poll_command(wait)? {
                wait = std::time::Duration::ZERO;
                match cmd {
                    libprof::ControlCommand::Enable => {
                        delay_pending = None;
                        pass.enable()?;
                        channel.ack()?;
                    }
                    libprof::ControlCommand::Disable => {
                        delay_pending = None;
                        pass.disable()?;
                        channel.ack()?;
                    }
                    libprof::ControlCommand::Stop => {
                        let _ = pass.disable();
                        let _ = channel.ack();
                        if let Some(process) = process {
                            terminate(process, root_pid);
                            if !root_waited {
                                let _ = process.wait();
                            }
                        }
                        return Ok("control_stop".to_string());
                    }
                    libprof::ControlCommand::Ping => {
                        channel.ack()?;
                    }
                    libprof::ControlCommand::Unknown(other) => {
                        eprintln!("Warning: ignoring unknown control command '{other}'");
                    }
                }
            }
        } else {
            let mut sleep_for = std::time::Duration::from_millis(50);
            if let Some(delay) = delay_pending {
                sleep_for = sleep_for.min(delay.saturating_sub(started.elapsed()));
            }
            if !sleep_for.is_zero() {
                std::thread::sleep(sleep_for);
            }
        }
    }
}

/// Whether the root process is still running. A launched child is asked
/// directly, because a zombie of ours still answers `kill(pid, 0)`.
fn root_alive(
    tree: &Option<Vec<libprof::ProcessStat>>,
    process: Option<&Process>,
    root_pid: u32,
) -> Result<bool> {
    if let Some(tree) = tree {
        return Ok(tree
            .iter()
            .any(|member| member.pid == root_pid && member.state != b'Z'));
    }
    match process {
        Some(process) => Ok(!process.try_wait()?),
        None => Ok(libprof::process_alive(root_pid)),
    }
}

/// Ask the tree to exit, then insist. Members that ignore SIGTERM would
/// otherwise outlive the recording that started them.
fn terminate(process: &Process, root_pid: u32) {
    let signal = |signal: i32| {
        for member in libprof::process_tree(root_pid)
            .unwrap_or_else(|| {
                vec![libprof::ProcessStat {
                    pid: root_pid,
                    ..Default::default()
                }]
            })
            .iter()
            .filter(|member| member.state != b'Z')
        {
            unsafe { libc::kill(member.pid as i32, signal) };
        }
    };
    signal(libc::SIGTERM);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        // Without a process tree the root is the only thing to wait on, and
        // asking it directly is what keeps a well-behaved child from costing
        // the full grace period.
        let gone = match libprof::process_tree(root_pid) {
            Some(tree) => tree
                .iter()
                .find(|member| member.pid == root_pid)
                .is_none_or(|member| member.state == b'Z'),
            None => process.try_wait().unwrap_or(true),
        };
        if gone {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    signal(libc::SIGKILL);
}

/// Publish a live process's executable mappings so its samples can be
/// symbolized even when perf never reported them.
fn publish_process_maps(dispatcher: &Arc<EventDispatcher>, pid: u32) {
    for module in libprof::process_modules(pid) {
        dispatcher.record(Record::ProcAddr(module));
    }
}

/// Publish executable mappings for a live root process and every existing
/// descendant in its process tree before attaching sampling drivers.
fn publish_tree_maps(dispatcher: &Arc<EventDispatcher>, root_pid: u32) {
    let mut published = HashSet::new();
    if let Some(tree) = libprof::process_tree(root_pid) {
        for member in tree {
            if published.insert(member.pid) {
                publish_process_maps(dispatcher, member.pid);
            }
        }
    }
    if published.insert(root_pid) {
        publish_process_maps(dispatcher, root_pid);
    }
}

fn topdown(
    dispatcher: Arc<EventDispatcher>,
    pid: Option<u32>,
    command: &[String],
    output_directory: &Path,
    controls: &SamplingControls<'_>,
) -> Result<RecordingOutcome> {
    if pid.is_none() && command.is_empty() {
        anyhow::bail!("record tma requires a command or --pid");
    }
    let scenario = libprof::tma_scenario().context("TMA is not supported on this CPU")?;
    // Validate the formula groups, but do not turn each one into an independent
    // sampling leader. Multiple cycle leaders multiply the interrupt rate and
    // severely perturb the workload (especially while capturing DWARF stacks).
    // The original TMA collector sampled the deduplicated event set once.
    get_tma_counter_groups(&scenario)?;

    let start_disabled = controls.delay_ms.is_some_and(|ms| ms != 0);
    let mut control_channel = controls
        .control
        .map(libprof::ControlChannel::open)
        .transpose()
        .context("failed to open --control channel")?;

    // TMA uses the same sampling engine and attribution mode as Snapshot.
    // Only the counter set differs.
    // Precise memory samples (PEBS/IBS/SPE) run in their own event slots and do
    // not compete with the topdown counter group, so a TMA recording gets
    // instruction-level memory attribution for free where the host has it.
    let pass = Pass {
        name: "tma",
        pmu: crate::source::pmu_sampling_source(
            Scenario::TMA,
            controls.stack_size,
            controls.cadence,
            start_disabled,
        ),
        optional: vec![
            Box::new(libprof::InternalEventsSource),
            Box::new(libprof::PreciseMemorySource::default().start_disabled(start_disabled)),
            Box::new(libprof::HostTelemetrySource::default()),
        ],
    };
    let mut pass = pass;
    if let Some(every) = controls.allocations.stack_every() {
        pass.optional
            .push(Box::new(libprof::AllocationSource::new(every)));
    }
    let mut pass = pass.resolve(output_directory)?;
    let child_env = pass.child_environment(output_directory);
    let process = if pid.is_none() {
        Some(Rc::new(Process::new(command, &child_env)?))
    } else {
        None
    };
    let context = SessionContext {
        directory: output_directory.to_owned(),
        sink: dispatcher.clone(),
        process: process.clone(),
        attached_pid: pid,
    };
    let recorded_pid = context.root_pid();
    if pid.is_some() {
        publish_tree_maps(&dispatcher, recorded_pid);
    } else if cfg!(target_os = "macos") {
        publish_process_maps(&dispatcher, recorded_pid);
    }

    pass.start(&context)?;
    warn_if_sample_rate_lowered(&pass);
    let recorded_counters = pass.recorded_counters();
    let missing = scenario
        .events
        .iter()
        .filter(|event| !recorded_counters.iter().any(|(_, name)| name == *event))
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        pass.stop(&context);
        anyhow::bail!(
            "TMA needs hardware counters this host cannot open ({}); run `mperf doctor`, or use `record -s snapshot`",
            missing.join(", ")
        );
    }

    let wait_result = wait_for_target(
        &dispatcher,
        &mut pass,
        process.as_deref(),
        recorded_pid,
        controls.duration,
        controls.delay_ms,
        control_channel.as_mut(),
    );
    let statuses = pass.stop(&context);
    wait_result?;
    let lost_samples = pass.lost_samples();
    let effective_sample_freq = pass.effective_sample_rate();
    for status in statuses
        .iter()
        .filter(|status| status.status != "available")
    {
        eprintln!("Warning: {}: {}", status.name, status.message);
    }

    Ok(RecordingOutcome {
        info: ScenarioInfo::TMA(mperf_data::TMAInfo {
            pid: recorded_pid as i32,
            counters: recorded_counters,
            groups: scenario.groups,
            precise_attribution: scenario.precise_attribution,
            metrics: scenario.metrics,
            constants: scenario.constants,
            ui: scenario.ui,
        }),
        collectors: statuses,
        lost_samples,
        effective_sample_freq,
    })
}
