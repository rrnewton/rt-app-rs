//! rt-app-rs: A pure Rust port of the rt-app real-time workload simulator.
//!
//! This is the main entry point that orchestrates the full pipeline:
//! 1. Parse CLI arguments
//! 2. Read and parse JSON or YAML configuration
//! 3. Convert config types to runtime types
//! 4. Run CPU calibration (unless ns_per_loop is given directly)
//! 5. Build the engine state
//! 6. Install signal handlers for graceful shutdown
//! 7. Spawn worker threads
//! 8. Wait for duration timeout or threads to finish
//! 9. Graceful shutdown

use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use clap::Parser;
use log::{debug, error, info, warn};
use nix::time::{clock_gettime, ClockId};

use rt_app_rs::args::{Cli, ConfigSource};
use rt_app_rs::config::{
    parse_config, parse_config_stdin, parse_config_str, ConfigError, RtAppConfig,
};
use rt_app_rs::conversions::{
    build_resource_handles, log_capacity_from_config, task_config_to_thread_data, BarrierCounter,
};
use rt_app_rs::engine::calibration::{calibrate_cpu_cycles, NsPerLoop};
use rt_app_rs::engine::{create_thread, shutdown, EngineState, ThreadHandle};
use rt_app_rs::taskgroups::{TaskgroupController, TaskgroupError, TaskgroupName};
use rt_app_rs::types::{AppOptions, ThreadIndex};
use rt_app_rs::utils::timespec_to_nsec;

// ---------------------------------------------------------------------------
// Exit codes
// ---------------------------------------------------------------------------

const EXIT_SUCCESS: u8 = 0;
const EXIT_FAILURE: u8 = 1;
const EXIT_INVALID_CONFIG: u8 = 2;

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

fn main() -> ExitCode {
    // Initialize logging
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let cli = Cli::parse();

    // Handle --print-template early exit
    if cli.print_template.is_some() {
        cli.print_template_and_exit();
        return ExitCode::from(EXIT_SUCCESS);
    }

    match run(&cli) {
        Ok(()) => ExitCode::from(EXIT_SUCCESS),
        Err(e) => {
            error!("{e}");
            match e {
                AppError::Config(_) => ExitCode::from(EXIT_INVALID_CONFIG),
                _ => ExitCode::from(EXIT_FAILURE),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Application error type
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
enum AppError {
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("taskgroup error: {0}")]
    Taskgroup(#[from] TaskgroupError),

    #[error("calibration failed: could not determine ns_per_loop")]
    CalibrationFailed,

    #[error("no tasks defined in configuration")]
    NoTasks,
}

// ---------------------------------------------------------------------------
// Main run function
// ---------------------------------------------------------------------------

fn run(cli: &Cli) -> Result<(), AppError> {
    // Step 1: Parse configuration
    let config = if cli.irq_only {
        info!("generating IRQ-stress-only configuration");
        build_irq_only_config(cli)?
    } else {
        match cli.config_source() {
            Some(ConfigSource::File(path)) => {
                info!("loading configuration from {}", path.display());
                parse_config(Path::new(&path))?
            }
            Some(ConfigSource::Stdin) => {
                info!("loading configuration from stdin");
                parse_config_stdin()?
            }
            None => {
                return Err(AppError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "no configuration file specified",
                )));
            }
        }
    };

    // Step 2: Validate configuration
    if config.tasks.is_empty() {
        return Err(AppError::NoTasks);
    }

    // Count active tasks (those with instance > 0)
    let active_tasks: Vec<_> = config
        .tasks
        .iter()
        .filter(|t| t.num_instances > 0)
        .collect();

    if active_tasks.is_empty() {
        warn!("no active tasks (all have instance=0)");
    }

    let total_threads: u32 = active_tasks.iter().map(|t| t.num_instances).sum();
    info!(
        "configuration loaded: {} tasks, {} threads",
        config.tasks.len(),
        total_threads
    );

    // Step 3: Convert config to runtime types
    let mut opts = AppOptions::from(&config.global);

    // Apply CLI overrides for precise-spin and log-sample-rate.
    // precise-spin is now the DEFAULT — only disabled when --calibrated is passed.
    opts.precise_spin = !cli.calibrated;
    opts.log_sample_rate = cli.log_sample_rate;

    // Step 3.5: Install signal handlers EARLY (before calibration, which
    // can take 8+ seconds). The handler sets SHUTDOWN_REQUESTED; the
    // monitor thread (started in step 6) bridges it to engine state.
    install_signal_handlers_early();

    // Step 4: Prepare cgroup v2 taskgroups before threads start.
    let mut taskgroup_controller = build_taskgroup_controller(&config)?;
    let taskgroups_for_threads = if taskgroup_controller.count() > 0 {
        taskgroup_controller.initialize()?;
        taskgroup_controller.add_cgroups()?;
        Some(Arc::new(taskgroup_controller.clone()))
    } else {
        None
    };

    // Step 5: Run calibration
    let ns_per_loop = run_calibration(&config, &opts)?;
    info!("calibration: {} ns/loop", ns_per_loop.0);

    // Step 6: Build engine state
    let state = build_engine_state(&config, opts, ns_per_loop, taskgroups_for_threads)?;
    let state = Arc::new(state);

    // Step 7: Start monitor thread (bridges SHUTDOWN_REQUESTED -> continue_running)
    start_shutdown_monitor(&state);

    // Step 8: Spawn worker threads
    let log_capacity = log_capacity_from_config(&config.global);
    let mut handles = spawn_threads(&config, &state, log_capacity)?;

    // Step 9: Wait for completion
    wait_for_completion(&config, &state);

    // Step 10: Shutdown
    info!("shutting down...");
    shutdown(&state, &mut handles);
    taskgroup_controller.reset_thread_taskgroup()?;
    taskgroup_controller.remove_cgroups()?;
    info!("all threads joined, exiting");

    // Check if any thread failed (e.g., scheduling error).
    // Return error to exit with non-zero code (matching C behavior).
    if state.thread_failed.load(Ordering::Relaxed) {
        return Err(AppError::Io(std::io::Error::other("thread failed")));
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Calibration
// ---------------------------------------------------------------------------

fn run_calibration(_config: &RtAppConfig, opts: &AppOptions) -> Result<NsPerLoop, AppError> {
    // If ns_per_loop is provided directly, use it
    if let Some(ns) = opts.calib_ns_per_loop {
        info!("using provided calibration: {} ns/loop", ns);
        return Ok(NsPerLoop(ns as u32));
    }

    // If precise_spin is enabled, calibration is unnecessary — run events
    // use clock-based spinning instead of calibrated loop counts.
    // Use a dummy value (1) since it won't be used for actual computation.
    if opts.precise_spin {
        info!("precise-spin mode: skipping calibration (not needed)");
        return Ok(NsPerLoop(1));
    }

    // Run calibration
    info!("running CPU calibration (this may take a few seconds)...");

    // Pin to the requested CPU during calibration (matching C behavior).
    // This ensures calibration measures the correct CPU's performance.
    let orig_affinity = if opts.calib_cpu >= 0 {
        use nix::sched::{sched_getaffinity, sched_setaffinity, CpuSet};
        use nix::unistd::Pid;

        debug!("pinning to CPU {} for calibration", opts.calib_cpu);

        // Save original affinity
        let orig = sched_getaffinity(Pid::from_raw(0)).ok();

        // Set affinity to calibration CPU
        let mut calib_set = CpuSet::new();
        if calib_set.set(opts.calib_cpu as usize).is_ok() {
            if let Err(e) = sched_setaffinity(Pid::from_raw(0), &calib_set) {
                warn!("failed to pin to CPU {}: {}", opts.calib_cpu, e);
            }
        }
        orig
    } else {
        None
    };

    let result = calibrate_cpu_cycles(ClockId::CLOCK_MONOTONIC);

    // Restore original affinity
    if let Some(orig) = orig_affinity {
        use nix::sched::sched_setaffinity;
        use nix::unistd::Pid;
        let _ = sched_setaffinity(Pid::from_raw(0), &orig);
    }

    result.ok_or(AppError::CalibrationFailed)
}

// ---------------------------------------------------------------------------
// RPS (Receive Packet Steering) configuration
// ---------------------------------------------------------------------------

/// Write the RPS CPU mask to the loopback interface, steering softirq
/// processing to the specified CPUs.
///
/// Matches the C version's `init_softirq_resource()` which writes to
/// `/sys/class/net/lo/queues/rx-0/rps_cpus`. Requires root and
/// `CONFIG_RPS` in the kernel.
fn configure_loopback_rps(rps_mask: u64) {
    let mask_str = format!("{rps_mask:x}");
    let path = "/sys/class/net/lo/queues/rx-0/rps_cpus";
    match std::fs::write(path, &mask_str) {
        Ok(()) => {
            log::info!("configured loopback RPS: rps_cpus=0x{mask_str}");
        }
        Err(e) => {
            log::error!("cannot write rps_cpus for loopback (requires root and CONFIG_RPS): {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// Engine state construction
// ---------------------------------------------------------------------------

fn build_engine_state(
    config: &RtAppConfig,
    opts: AppOptions,
    ns_per_loop: NsPerLoop,
    taskgroups: Option<Arc<TaskgroupController>>,
) -> Result<EngineState, AppError> {
    // Build barrier counter to determine barrier participant counts
    let barrier_counter = BarrierCounter::from_tasks(&config.tasks, &config.resources);

    // Build resource handles
    let mem_buffer_size = opts.mem_buffer_size.unwrap_or(4 * 1024 * 1024);
    let resources = build_resource_handles(
        &config.resources,
        &barrier_counter,
        mem_buffer_size,
        opts.softirq_packet_size,
    );

    // Configure RPS (Receive Packet Steering) for loopback if softirq_target_cpus
    // were specified. This steers softirq processing to the target CPUs, matching
    // the C version's init_softirq_resource() behavior.
    if opts.softirq_rps_mask != 0 {
        configure_loopback_rps(opts.softirq_rps_mask);
    }

    // Get application start time
    let t_start = clock_gettime(ClockId::CLOCK_MONOTONIC)
        .map_err(|e| std::io::Error::other(format!("clock_gettime: {e}")))?;
    let t_start_ns = timespec_to_nsec(&t_start);

    Ok(EngineState {
        continue_running: AtomicBool::new(true),
        thread_failed: AtomicBool::new(false),
        running_threads: AtomicI32::new(0),
        ns_per_loop,
        resources,
        taskgroups,
        precise_spin: opts.precise_spin,
        log_sample_rate: opts.log_sample_rate,
        opts,
        t_zero_ns: Mutex::new(None),
        t_start_ns,
    })
}

fn build_taskgroup_controller(config: &RtAppConfig) -> Result<TaskgroupController, AppError> {
    let mut controller = TaskgroupController::new();

    for task in &config.tasks {
        if let Some(path) = task.taskgroup.as_deref() {
            alloc_configured_taskgroup(
                &mut controller,
                path,
                task.taskgroup_cpu_weight,
                task.taskgroup_cpu_max.as_deref(),
            )?;
        }

        for phase in &task.phases {
            if let Some(path) = phase.taskgroup.as_deref() {
                alloc_configured_taskgroup(
                    &mut controller,
                    path,
                    phase.taskgroup_cpu_weight,
                    phase.taskgroup_cpu_max.as_deref(),
                )?;
            }
        }
    }

    Ok(controller)
}

fn alloc_configured_taskgroup(
    controller: &mut TaskgroupController,
    path: &str,
    cpu_weight: Option<u32>,
    cpu_max: Option<&str>,
) -> Result<(), TaskgroupError> {
    if path == "/" {
        return Ok(());
    }

    let name = TaskgroupName::new(path.to_owned())?;
    controller.alloc_taskgroup_with_config(name, cpu_weight, cpu_max)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Signal handling
// ---------------------------------------------------------------------------

/// Global flag set by signal handlers. Checked by the monitor thread.
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn sigterm_handler(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    // Write a marker to stderr so we can confirm the handler was called.
    // write() is async-signal-safe.
    unsafe {
        let msg = b"[SIGTERM caught]\n";
        libc::write(2, msg.as_ptr() as *const libc::c_void, msg.len());
    }
}

fn install_signal_handlers_early() {
    // Install signal handlers using raw libc sigaction BEFORE calibration.
    // Calibration can take 8+ seconds; without early handlers, SIGTERM
    // during calibration kills the process with the default action.
    unsafe {
        for &sig in &[libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = sigterm_handler as *const () as usize;
            sa.sa_flags = 0;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
    debug!("signal handlers installed for SIGINT, SIGTERM, SIGHUP, SIGQUIT");
}

fn start_shutdown_monitor(state: &Arc<EngineState>) {
    // Bridge the signal flag to engine state. Spawned after state is built.
    let state_clone = Arc::clone(state);
    thread::spawn(move || {
        while state_clone.continue_running.load(Ordering::Relaxed) {
            if SHUTDOWN_REQUESTED.load(Ordering::Relaxed) {
                info!("shutdown signal received");
                state_clone.continue_running.store(false, Ordering::SeqCst);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    });
}

// ---------------------------------------------------------------------------
// Thread spawning
// ---------------------------------------------------------------------------

fn spawn_threads(
    config: &RtAppConfig,
    state: &Arc<EngineState>,
    log_capacity: usize,
) -> Result<Vec<ThreadHandle>, AppError> {
    // Count total threads for the startup barrier
    let total_threads: usize = config
        .tasks
        .iter()
        .filter(|t| t.num_instances > 0)
        .map(|t| t.num_instances as usize)
        .sum();

    if total_threads == 0 {
        return Ok(Vec::new());
    }

    // Create startup barrier (all threads + main thread)
    let startup_barrier = Arc::new(Barrier::new(total_threads + 1));

    let mut handles = Vec::with_capacity(total_threads);
    let mut thread_idx = 0usize;

    for task in &config.tasks {
        // Skip tasks with instance=0 (they are forked, not spawned at startup)
        if task.num_instances == 0 {
            debug!("skipping task '{}' (instance=0, forked only)", task.name);
            continue;
        }

        for instance in 0..task.num_instances {
            let tdata = task_config_to_thread_data(task, &config.global, ThreadIndex(thread_idx));

            let handle = create_thread(
                &tdata,
                ThreadIndex(thread_idx),
                false, // not forked
                instance,
                Some(Arc::clone(&startup_barrier)),
                Arc::clone(state),
                log_capacity,
            )?;

            handles.push(handle);
            thread_idx += 1;
        }
    }

    // Wait at the startup barrier for all threads to be ready
    info!("waiting for {} threads to start...", total_threads);
    startup_barrier.wait();
    info!("all threads started");

    state
        .running_threads
        .store(total_threads as i32, Ordering::SeqCst);

    Ok(handles)
}

// ---------------------------------------------------------------------------
// Wait for completion
// ---------------------------------------------------------------------------

fn wait_for_completion(config: &RtAppConfig, state: &Arc<EngineState>) {
    // If a duration is set, wait for that duration
    if let Some(duration) = state.opts.duration {
        info!("running for {} seconds...", duration.as_secs());

        let check_interval = Duration::from_millis(100);
        let mut elapsed = Duration::ZERO;

        while elapsed < duration && state.continue_running.load(Ordering::Relaxed) {
            thread::sleep(check_interval);
            elapsed += check_interval;
        }

        if elapsed >= duration {
            info!("duration elapsed, signaling shutdown");
            state.continue_running.store(false, Ordering::SeqCst);
        }
    } else {
        // No duration: wait until all threads finish or signal received
        info!("running until threads complete (no duration limit)");

        // Check periodically if threads are still running
        // In the full implementation, we'd track thread completion
        // For now, we just wait for signals
        while state.continue_running.load(Ordering::Relaxed)
            && state.running_threads.load(Ordering::Relaxed) > 0
        {
            thread::sleep(Duration::from_millis(100));
        }
    }

    let _ = config; // Silence unused warning
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use rt_app_rs::config::parse_config_str;

    #[test]
    fn parse_minimal_config_succeeds() {
        let json = r#"{
            "tasks": {
                "thread0": {
                    "run": 1000,
                    "sleep": 1000
                }
            }
        }"#;
        let config = parse_config_str(json).unwrap();
        assert_eq!(config.tasks.len(), 1);
    }

    #[test]
    fn app_options_from_config() {
        let json = r#"{
            "global": {
                "duration": 5,
                "calibration": 100,
                "gnuplot": true
            },
            "tasks": {
                "t1": { "run": 1000, "sleep": 1000 }
            }
        }"#;
        let config = parse_config_str(json).unwrap();
        let opts = AppOptions::from(&config.global);

        assert_eq!(opts.duration, Some(Duration::from_secs(5)));
        assert_eq!(opts.calib_ns_per_loop, Some(100));
        assert!(opts.gnuplot);
    }
}

// ---------------------------------------------------------------------------
// IRQ-only mode config generation
// ---------------------------------------------------------------------------

/// Build an `RtAppConfig` containing only IRQ generator tasks from CLI flags.
///
/// Generates one SCHED_FIFO irq_gen thread per `--irq-cpus` entry, each pinned
/// to its CPU and producing softirq bursts at the configured rate. RPS steering
/// is configured via `--target-cpus`.
fn build_irq_only_config(cli: &Cli) -> Result<RtAppConfig, AppError> {
    if cli.irq_cpus.is_empty() {
        return Err(AppError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "--irq-only requires --irq-cpus (e.g., --irq-cpus 12,13,14,15)",
        )));
    }
    if cli.target_cpus.is_empty() {
        return Err(AppError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "--irq-only requires --target-cpus (e.g., --target-cpus 0,2,4,6)",
        )));
    }

    let target_cpus_json: String = cli
        .target_cpus
        .iter()
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(", ");

    let mut tasks = String::new();
    for (i, &cpu) in cli.irq_cpus.iter().enumerate() {
        if i > 0 {
            tasks.push_str(",\n");
        }
        tasks.push_str(&format!(
            r#"        "irq_gen_{i}": {{
            "cpus": [{cpu}],
            "policy": "SCHED_FIFO",
            "priority": 1,
            "loop": -1,
            "softirq": {softirq_dur},
            "timer": {{ "ref": "ig{i}", "period": {softirq_period} }}
        }}"#,
            softirq_dur = cli.softirq_duration,
            softirq_period = cli.softirq_period,
        ));
    }

    let json = format!(
        r#"{{
    "global": {{
        "duration": {duration},
        "calibration": "CPU0",
        "default_policy": "SCHED_OTHER",
        "softirq_packet_size": 64,
        "softirq_target_cpus": [{target_cpus}]
    }},
    "tasks": {{
{tasks}
    }}
}}"#,
        duration = cli.duration,
        target_cpus = target_cpus_json,
    );

    info!(
        "IRQ-only config: {} generators on CPUs {:?}, targeting CPUs {:?}, {}us/{}/us, {}s",
        cli.irq_cpus.len(),
        cli.irq_cpus,
        cli.target_cpus,
        cli.softirq_duration,
        cli.softirq_period,
        cli.duration,
    );

    parse_config_str(&json).map_err(AppError::Config)
}
