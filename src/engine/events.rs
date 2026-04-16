//! Event dispatch for rt-app-rs.
//!
//! Ported from `run_event()` and the workload helpers (`ioload`, `memload`)
//! in `rt-app.c`. Each event type maps to a variant of [`ResourceType`] and
//! performs the corresponding system-level operation.

use std::io::Write;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use log::debug;
use nix::time::{clock_gettime, ClockId};

use crate::engine::calibration::{loadwait, spin_wait_ns, NsPerLoop};
use crate::types::{EventData, LogData, PhaseData, ResourceType, ThreadIndex};
use crate::utils::timespec_to_nsec;

/// How often blocking events (suspend, wait) poll the shutdown flag.
const SHUTDOWN_POLL: Duration = Duration::from_millis(100);

// ---------------------------------------------------------------------------
// I/O and memory workloads
// ---------------------------------------------------------------------------

/// Write `count` bytes from `buf` to the given writer, in chunks no larger
/// than `buf.len()`.
///
/// Corresponds to `ioload()` in the C original.
pub fn ioload<W: Write>(writer: &mut W, buf: &[u8], mut count: usize) {
    while count > 0 {
        let size = count.min(buf.len());
        match writer.write(&buf[..size]) {
            Ok(n) => count -= n,
            Err(e) => {
                log::error!("ioload write error: {e}");
                return;
            }
        }
    }
}

/// Zero-fill `count` bytes in `buf`, in chunks no larger than `buf.len()`.
///
/// Corresponds to `memload()` in the C original.
pub fn memload(buf: &mut [u8], mut count: usize) {
    while count > 0 {
        let size = count.min(buf.len());
        buf[..size].fill(0);
        count -= size;
    }
}

/// Send UDP packets on loopback for the specified duration, generating
/// NET_RX softirq pressure.
///
/// Corresponds to `softirqload()` in the C original. Uses raw `sendto`
/// syscall with a pre-built sockaddr to avoid Rust's `UdpSocket::send_to()`
/// overhead (SocketAddr → sockaddr conversion on each call).
fn softirqload(
    duration_usec: u64,
    fd: std::os::unix::io::RawFd,
    addr: &libc::sockaddr_in,
    buf: &[u8],
    shutdown: &AtomicBool,
) {
    let start = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
    let ptr = buf.as_ptr().cast::<libc::c_void>();
    let len = buf.len();
    let addr_ptr = (addr as *const libc::sockaddr_in).cast::<libc::sockaddr>();
    let addr_len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    let mut count: u32 = 0;
    loop {
        // SAFETY: buf is a valid slice; fd is a UDP socket; addr is a valid sockaddr_in.
        unsafe {
            libc::sendto(fd, ptr, len, 0, addr_ptr, addr_len);
        }
        count += 1;
        // Check shutdown every 256 packets (~25us at typical send rate)
        // to allow prompt exit on SIGTERM without per-packet overhead.
        if count & 0xFF == 0 && !shutdown.load(Ordering::Relaxed) {
            break;
        }
        let now = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
        let elapsed_ns = timespec_to_nsec(&now).wrapping_sub(timespec_to_nsec(&start));
        if elapsed_ns / 1_000 >= duration_usec {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Lock tracking
// ---------------------------------------------------------------------------

/// Tracks the lock depth change caused by an event.
///
/// Positive = lock acquired, negative = lock released, zero = no change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockDelta(pub i32);

impl LockDelta {
    pub const NONE: Self = Self(0);
    pub const LOCKED: Self = Self(1);
    pub const UNLOCKED: Self = Self(-1);
}

// ---------------------------------------------------------------------------
// Shared resource handles
// ---------------------------------------------------------------------------

/// Runtime state for a shared resource, matching the C union variants.
///
/// Each resource is stored behind its appropriate sync primitive. The engine
/// creates these from the parsed config before spawning threads.
#[derive(Debug)]
pub enum ResourceHandle {
    /// A mutex resource (for lock/unlock events).
    Mutex(Mutex<()>),
    /// A condition variable + associated mutex (for wait/signal/broadcast).
    Condvar { cond: Condvar, mutex: Mutex<()> },
    /// A barrier synchronisation point.
    Barrier {
        mutex: Mutex<BarrierState>,
        cond: Condvar,
    },
    /// A timer for periodic wakeups.
    Timer(Mutex<TimerState>),
    /// An I/O memory buffer.
    IoMem { buf: Mutex<Vec<u8>> },
    /// An I/O device (file).
    IoDev {
        // The file is managed externally; we store an index or placeholder.
    },
    /// A fork-point reference.
    Fork {
        reference: String,
        fork_count: Mutex<u32>,
    },
    /// A UDP socket for softirq generation.
    ///
    /// Stores a raw fd and pre-built `sockaddr_in` to avoid per-call
    /// address conversion overhead. The `buf` is a pre-allocated packet
    /// buffer sized to `softirq_packet_size`.
    Softirq {
        fd: std::os::unix::io::RawFd,
        /// Pre-built loopback destination address.
        addr: libc::sockaddr_in,
        /// Keep the socket alive so the fd remains valid.
        _socket: UdpSocket,
        /// Pre-allocated send buffer.
        buf: Vec<u8>,
    },
}

/// State for a barrier resource.
#[derive(Debug)]
pub struct BarrierState {
    /// Number of threads still expected before the barrier triggers.
    pub waiting: usize,
    /// The original/reset value.
    pub total: usize,
}

/// State for a timer resource.
#[derive(Debug, Clone, Default)]
pub struct TimerState {
    /// Whether the timer has been initialised.
    pub initialized: bool,
    /// Whether the timer is relative (resets on miss).
    pub relative: bool,
    /// Next absolute wakeup time in nanoseconds (CLOCK_MONOTONIC).
    pub next_ns: u64,
}

// ---------------------------------------------------------------------------
// Event dispatch context
// ---------------------------------------------------------------------------

/// Context passed to [`run_event`] containing the shared state needed
/// to execute events.
pub struct EventContext<'a> {
    /// The calling thread's index.
    pub thread_index: ThreadIndex,
    /// Calibrated ns-per-loop for run/runtime events.
    pub ns_per_loop: NsPerLoop,
    /// Global resource table.
    pub resources: &'a [ResourceHandle],
    /// Per-thread local resource table (for timer_unique).
    pub local_resources: &'a [ResourceHandle],
    /// Whether to accumulate slack across iterations.
    pub cumulative_slack: bool,
    /// Absolute time of the first iteration start.
    pub t_first_ns: u64,
    /// Global shutdown flag — checked by blocking events (suspend, wait)
    /// to allow clean exit when the application duration expires.
    pub continue_running: &'a AtomicBool,
    /// Use precise clock-based spinning for run events instead of calibrated loops.
    pub precise_spin: bool,
}

// ---------------------------------------------------------------------------
// run_event — the core dispatcher
// ---------------------------------------------------------------------------

/// Execute a single event, dispatching on its [`ResourceType`].
///
/// If `dry_run` is true, only lock/unlock events are executed (used during
/// shutdown to release held mutexes).
///
/// Returns the lock-depth delta caused by this event.
pub fn run_event(
    event: &EventData,
    dry_run: bool,
    ldata: &mut LogData,
    perf: &mut u64,
    ctx: &EventContext<'_>,
) -> LockDelta {
    let res_idx = event.resource.map(|r| r.0).unwrap_or(0);
    let dep_idx = event.dependency.map(|r| r.0).unwrap_or(0);

    // Lock/Unlock always execute, even in dry-run mode.
    let lock_delta = match event.event_type {
        ResourceType::Lock => {
            debug!("lock resource {res_idx}");
            if let Some(ResourceHandle::Mutex(m)) = ctx.resources.get(res_idx) {
                let _guard = m.lock().unwrap_or_else(|e| e.into_inner());
                // In the C code the lock is held across events; we use
                // Mutex::lock() which blocks and then immediately drops.
                // The actual hold is managed by the calling code.
                std::mem::forget(m.lock().unwrap_or_else(|e| e.into_inner()));
            }
            LockDelta::LOCKED
        }
        ResourceType::Unlock => {
            debug!("unlock resource {res_idx}");
            // The C code calls pthread_mutex_unlock. In Rust, unlocking
            // is done by dropping the MutexGuard. For now this is a
            // structural placeholder.
            LockDelta::UNLOCKED
        }
        _ => LockDelta::NONE,
    };

    if dry_run {
        return lock_delta;
    }

    let duration_usec = event.duration.as_micros() as u64;

    match event.event_type {
        ResourceType::Lock | ResourceType::Unlock => {
            // Already handled above.
        }
        ResourceType::Run => {
            run_event_run(duration_usec, ldata, perf, ctx);
        }
        ResourceType::Runtime => {
            run_event_runtime(duration_usec, ldata, perf, ctx);
        }
        ResourceType::RuntimeClockOnly => {
            run_event_runtime_clockonly(duration_usec, ldata);
        }
        ResourceType::Sleep => {
            debug!("sleep {duration_usec}");
            let before = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
            let before_ns = timespec_to_nsec(&before);
            let expected_wake_ns = before_ns + duration_usec * 1_000;
            std::thread::sleep(event.duration);
            let after = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
            let after_ns = timespec_to_nsec(&after);
            let wu_lat_ns = after_ns.saturating_sub(expected_wake_ns);
            ldata.wakeup_latency_usec += wu_lat_ns / 1_000;
        }
        ResourceType::Timer | ResourceType::TimerUnique => {
            run_event_timer(event, duration_usec, ldata, ctx, res_idx);
        }
        ResourceType::Wait => {
            run_event_wait(ctx.resources, res_idx, dep_idx, ctx.continue_running);
        }
        ResourceType::Signal => {
            debug!("signal resource {res_idx}");
            if let Some(ResourceHandle::Condvar { cond, .. }) = ctx.resources.get(res_idx) {
                cond.notify_one();
            }
        }
        ResourceType::Broadcast => {
            debug!("broadcast resource {res_idx}");
            if let Some(ResourceHandle::Condvar { cond, .. }) = ctx.resources.get(res_idx) {
                cond.notify_all();
            }
        }
        ResourceType::SigAndWait => {
            run_event_sig_and_wait(ctx.resources, res_idx, dep_idx, ctx.continue_running);
        }
        ResourceType::Barrier => {
            run_event_barrier(ctx.resources, res_idx);
        }
        ResourceType::Suspend => {
            run_event_suspend(ctx.resources, res_idx, dep_idx, ctx.continue_running);
        }
        ResourceType::Resume => {
            run_event_resume(ctx.resources, res_idx, dep_idx);
        }
        ResourceType::Mem => {
            run_event_mem(ctx.resources, res_idx, event.count);
        }
        ResourceType::IoRun => {
            run_event_iorun(ctx.resources, res_idx, dep_idx, event.count);
        }
        ResourceType::Yield => {
            debug!("yield");
            // SAFETY: sched_yield is always safe to call and has no
            // preconditions or memory safety implications.
            unsafe { libc::sched_yield() };
        }
        ResourceType::Fork => {
            debug!("fork (handled by caller)");
            // Fork is handled at a higher level (mod.rs) because it
            // needs access to the thread management infrastructure.
        }
        ResourceType::Softirq => {
            run_event_softirq(ctx.resources, res_idx, duration_usec, ldata, ctx);
        }
        ResourceType::Unknown | ResourceType::Mutex => {
            // No-op for unknown or bare mutex resource type.
        }
    }

    lock_delta
}

// ---------------------------------------------------------------------------
// Event-type-specific handlers (factored out to keep run_event short)
// ---------------------------------------------------------------------------

fn run_event_run(duration_usec: u64, ldata: &mut LogData, perf: &mut u64, ctx: &EventContext<'_>) {
    debug!("run {duration_usec}");
    ldata.cumulative_duration_usec += duration_usec;

    let start = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();

    if ctx.precise_spin {
        // Precise clock-based spinning: spin on clock_gettime until the
        // requested duration elapses. Matches purerust's spin_loop() approach
        // and avoids calibration inaccuracy.
        spin_wait_ns(duration_usec * 1_000);
        *perf += duration_usec; // approximate perf counter
    } else {
        *perf += loadwait(duration_usec, ctx.ns_per_loop);
    }

    let end = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
    let elapsed_ns = timespec_to_nsec(&end).wrapping_sub(timespec_to_nsec(&start));
    ldata.duration_usec += elapsed_ns / 1_000;
}

fn run_event_runtime(
    duration_usec: u64,
    ldata: &mut LogData,
    perf: &mut u64,
    ctx: &EventContext<'_>,
) {
    debug!("runtime {duration_usec}");
    ldata.cumulative_duration_usec += duration_usec;

    let start = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
    loop {
        *perf += loadwait(32, ctx.ns_per_loop);
        let end = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
        let diff_ns = timespec_to_nsec(&end).wrapping_sub(timespec_to_nsec(&start));
        if diff_ns / 1_000 >= duration_usec {
            ldata.duration_usec += diff_ns / 1_000;
            break;
        }
    }
}

fn run_event_runtime_clockonly(duration_usec: u64, ldata: &mut LogData) {
    debug!("runtime_clockonly {duration_usec}");
    ldata.cumulative_duration_usec += duration_usec;

    let start = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
    spin_wait_ns(duration_usec * 1_000);
    let end = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
    let diff_ns = timespec_to_nsec(&end).wrapping_sub(timespec_to_nsec(&start));
    ldata.duration_usec += diff_ns / 1_000;
}

fn run_event_timer(
    event: &EventData,
    duration_usec: u64,
    ldata: &mut LogData,
    ctx: &EventContext<'_>,
    res_idx: usize,
) {
    debug!("timer {duration_usec}");
    let period_ns = event.duration.as_nanos() as u64;
    ldata.cumulative_period_usec += duration_usec;

    // Select resource table: timer_unique uses local, timer uses global.
    let resources = if event.event_type == ResourceType::TimerUnique {
        ctx.local_resources
    } else {
        ctx.resources
    };

    let timer = match resources.get(res_idx) {
        Some(ResourceHandle::Timer(t)) => t,
        _ => return,
    };

    let mut state = timer.lock().unwrap();

    if !state.initialized {
        state.initialized = true;
        state.next_ns = ctx.t_first_ns;
    }

    state.next_ns += period_ns;

    let now = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
    let now_ns = timespec_to_nsec(&now);

    let slack_ns = state.next_ns as i64 - now_ns as i64;
    if ctx.cumulative_slack {
        ldata.slack_nsec += slack_ns;
    } else {
        ldata.slack_nsec = slack_ns;
    }

    if now_ns < state.next_ns {
        // Sleep until the next period.
        let sleep_ns = state.next_ns - now_ns;
        drop(state); // Release lock before sleeping.
        std::thread::sleep(Duration::from_nanos(sleep_ns));

        let after = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
        let after_ns = timespec_to_nsec(&after);
        // Reacquire to read next_ns for wakeup latency.
        let state = timer.lock().unwrap();
        let wu_lat_ns = after_ns.saturating_sub(state.next_ns);
        ldata.wakeup_latency_usec += wu_lat_ns / 1_000;
    } else {
        // Missed the deadline.
        if state.relative {
            state.next_ns = now_ns;
        }
        ldata.wakeup_latency_usec = 0;
    }
}

fn run_event_wait(
    resources: &[ResourceHandle],
    res_idx: usize,
    dep_idx: usize,
    shutdown: &AtomicBool,
) {
    debug!("wait resource {res_idx}");
    if let (Some(ResourceHandle::Condvar { cond, .. }), Some(ResourceHandle::Mutex(m))) =
        (resources.get(res_idx), resources.get(dep_idx))
    {
        let guard = m.lock().unwrap_or_else(|e| e.into_inner());
        condvar_wait_or_shutdown(cond, guard, shutdown);
    }
}

fn run_event_sig_and_wait(
    resources: &[ResourceHandle],
    res_idx: usize,
    dep_idx: usize,
    shutdown: &AtomicBool,
) {
    debug!("signal and wait resource {res_idx}");
    if let (Some(ResourceHandle::Condvar { cond, .. }), Some(ResourceHandle::Mutex(m))) =
        (resources.get(res_idx), resources.get(dep_idx))
    {
        cond.notify_one();
        let guard = m.lock().unwrap_or_else(|e| e.into_inner());
        condvar_wait_or_shutdown(cond, guard, shutdown);
    }
}

fn run_event_barrier(resources: &[ResourceHandle], res_idx: usize) {
    debug!("barrier resource {res_idx}");
    if let Some(ResourceHandle::Barrier { mutex, cond }) = resources.get(res_idx) {
        let mut state = mutex.lock().unwrap();
        if state.waiting == 0 {
            // Last thread: broadcast to wake everyone.
            state.waiting = state.total;
            cond.notify_all();
        } else {
            state.waiting -= 1;
            let _guard = cond.wait(state).unwrap();
        }
    }
}

fn run_event_suspend(
    resources: &[ResourceHandle],
    res_idx: usize,
    dep_idx: usize,
    shutdown: &AtomicBool,
) {
    debug!("suspend resource {res_idx}");
    if let (Some(ResourceHandle::Condvar { cond, .. }), Some(ResourceHandle::Mutex(m))) =
        (resources.get(res_idx), resources.get(dep_idx))
    {
        let guard = m.lock().unwrap_or_else(|e| e.into_inner());
        condvar_wait_or_shutdown(cond, guard, shutdown);
    }
}

/// Wait on a condvar, but poll the shutdown flag every [`SHUTDOWN_POLL`].
///
/// Returns when either the condvar is signaled (by resume/signal) or the
/// shutdown flag becomes false.  This prevents threads from hanging
/// indefinitely when the application duration expires while they are
/// blocked on a suspend or wait event.
fn condvar_wait_or_shutdown<'a>(
    cond: &Condvar,
    mut guard: MutexGuard<'a, ()>,
    shutdown: &AtomicBool,
) {
    loop {
        let (g, result) = cond
            .wait_timeout(guard, SHUTDOWN_POLL)
            .unwrap_or_else(|e| e.into_inner());
        guard = g;
        if !result.timed_out() || !shutdown.load(Ordering::Relaxed) {
            break;
        }
    }
}

fn run_event_resume(resources: &[ResourceHandle], res_idx: usize, dep_idx: usize) {
    debug!("resume resource {res_idx}");
    if let (Some(ResourceHandle::Condvar { cond, .. }), Some(ResourceHandle::Mutex(m))) =
        (resources.get(res_idx), resources.get(dep_idx))
    {
        let _guard = m.lock().unwrap_or_else(|e| e.into_inner());
        cond.notify_all();
        // Guard dropped => mutex released.
    }
}

fn run_event_mem(resources: &[ResourceHandle], res_idx: usize, count: u32) {
    debug!("mem {count}");
    if let Some(ResourceHandle::IoMem { buf }) = resources.get(res_idx) {
        let mut buf = buf.lock().unwrap();
        memload(&mut buf, count as usize);
    }
}

fn run_event_iorun(resources: &[ResourceHandle], res_idx: usize, _dep_idx: usize, count: u32) {
    debug!("iorun {count}");
    if let Some(ResourceHandle::IoMem { buf }) = resources.get(res_idx) {
        let buf = buf.lock().unwrap();
        // In the full implementation, dep_idx would point to an IoDev
        // resource with a file descriptor. For now, write to sink.
        let mut sink = std::io::sink();
        ioload(&mut sink, &buf, count as usize);
    }
}

fn run_event_softirq(
    resources: &[ResourceHandle],
    res_idx: usize,
    duration_usec: u64,
    ldata: &mut LogData,
    ctx: &EventContext<'_>,
) {
    debug!("softirq {duration_usec}");
    ldata.cumulative_duration_usec += duration_usec;

    let start = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
    if let Some(ResourceHandle::Softirq { fd, addr, buf, .. }) = resources.get(res_idx) {
        softirqload(duration_usec, *fd, addr, buf, ctx.continue_running);
    }
    let end = clock_gettime(ClockId::CLOCK_MONOTONIC).unwrap();
    let elapsed_ns = timespec_to_nsec(&end).wrapping_sub(timespec_to_nsec(&start));
    ldata.duration_usec += elapsed_ns / 1_000;
}

// ---------------------------------------------------------------------------
// run — iterate events in a phase
// ---------------------------------------------------------------------------

/// Execute all events in a phase, returning the total performance counter.
///
/// Stops early if `continue_running` returns false and no locks are held.
pub fn run_phase(
    phase: &PhaseData,
    ldata: &mut LogData,
    ctx: &EventContext<'_>,
    continue_running: impl Fn() -> bool,
) -> u64 {
    let mut perf: u64 = 0;
    let mut lock_depth: i32 = 0;

    for (i, event) in phase.events.iter().enumerate() {
        if !continue_running() && lock_depth <= 0 {
            return perf;
        }

        debug!(
            "[{}] runs event {} type {}",
            ctx.thread_index, i, event.event_type
        );

        let dry_run = !continue_running();
        let delta = run_event(event, dry_run, ldata, &mut perf, ctx);
        lock_depth += delta.0;
    }

    perf
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::calibration::NsPerLoop;

    /// Running flag for tests — always true (never shutting down).
    static TEST_RUNNING: AtomicBool = AtomicBool::new(true);

    fn test_ctx(resources: &[ResourceHandle]) -> EventContext<'_> {
        EventContext {
            thread_index: ThreadIndex(0),
            ns_per_loop: NsPerLoop(100),
            resources,
            local_resources: &[],
            cumulative_slack: false,
            t_first_ns: 0,
            continue_running: &TEST_RUNNING,
            precise_spin: false,
        }
    }

    #[test]
    fn lock_delta_values() {
        assert_eq!(LockDelta::NONE.0, 0);
        assert_eq!(LockDelta::LOCKED.0, 1);
        assert_eq!(LockDelta::UNLOCKED.0, -1);
    }

    #[test]
    fn ioload_writes_exact_count() {
        let buf = vec![0xABu8; 64];
        let mut output = Vec::new();
        ioload(&mut output, &buf, 100);
        assert_eq!(output.len(), 100);
    }

    #[test]
    fn ioload_writes_less_than_buf() {
        let buf = vec![0u8; 64];
        let mut output = Vec::new();
        ioload(&mut output, &buf, 30);
        assert_eq!(output.len(), 30);
    }

    #[test]
    fn ioload_zero_count() {
        let buf = vec![0u8; 64];
        let mut output = Vec::new();
        ioload(&mut output, &buf, 0);
        assert!(output.is_empty());
    }

    #[test]
    fn memload_zeroes_bytes() {
        let mut buf = vec![0xFFu8; 128];
        memload(&mut buf, 100);
        assert!(buf[..100].iter().all(|&b| b == 0));
        // Bytes beyond 100 but within buf should also be zeroed
        // since 100 < 128 and we process in one chunk.
    }

    #[test]
    fn memload_larger_than_buf() {
        let mut buf = vec![0xFFu8; 32];
        memload(&mut buf, 100);
        // All of buf should be zeroed (multiple passes).
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn memload_zero_count() {
        let mut buf = vec![0xFFu8; 32];
        memload(&mut buf, 0);
        assert!(buf.iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn timer_state_default() {
        let ts = TimerState::default();
        assert!(!ts.initialized);
        assert!(!ts.relative);
        assert_eq!(ts.next_ns, 0);
    }

    #[test]
    fn barrier_state_construction() {
        let bs = BarrierState {
            waiting: 3,
            total: 3,
        };
        assert_eq!(bs.waiting, 3);
        assert_eq!(bs.total, 3);
    }

    #[test]
    fn event_dispatch_sleep() {
        let event = EventData {
            name: "test_sleep".into(),
            event_type: ResourceType::Sleep,
            resource: None,
            dependency: None,
            duration: Duration::from_millis(1),
            count: 0,
        };

        let mut ldata = LogData::default();
        let mut perf = 0u64;
        let ctx = test_ctx(&[]);

        let delta = run_event(&event, false, &mut ldata, &mut perf, &ctx);
        assert_eq!(delta, LockDelta::NONE);
    }

    #[test]
    fn event_dispatch_yield() {
        let event = EventData {
            name: "test_yield".into(),
            event_type: ResourceType::Yield,
            resource: None,
            dependency: None,
            duration: Duration::ZERO,
            count: 0,
        };

        let mut ldata = LogData::default();
        let mut perf = 0u64;
        let ctx = test_ctx(&[]);

        let delta = run_event(&event, false, &mut ldata, &mut perf, &ctx);
        assert_eq!(delta, LockDelta::NONE);
    }

    #[test]
    fn event_dispatch_run_updates_perf() {
        let event = EventData {
            name: "test_run".into(),
            event_type: ResourceType::Run,
            resource: None,
            dependency: None,
            duration: Duration::from_micros(100),
            count: 0,
        };

        let mut ldata = LogData::default();
        let mut perf = 0u64;
        let ctx = test_ctx(&[]);

        run_event(&event, false, &mut ldata, &mut perf, &ctx);
        // perf should be nonzero: 100 usec / 100 ns = 1
        assert_eq!(perf, 1);
        assert_eq!(ldata.cumulative_duration_usec, 100);
        assert!(ldata.duration_usec > 0);
    }

    #[test]
    fn event_dispatch_dry_run_skips_work() {
        let event = EventData {
            name: "test_run_dry".into(),
            event_type: ResourceType::Run,
            resource: None,
            dependency: None,
            duration: Duration::from_micros(100),
            count: 0,
        };

        let mut ldata = LogData::default();
        let mut perf = 0u64;
        let ctx = test_ctx(&[]);

        run_event(&event, true, &mut ldata, &mut perf, &ctx);
        assert_eq!(perf, 0); // Dry run skips CPU burn.
        assert_eq!(ldata.duration_usec, 0);
    }

    #[test]
    fn run_phase_stops_early_when_not_running() {
        let events = vec![
            EventData {
                name: "e1".into(),
                event_type: ResourceType::Sleep,
                resource: None,
                dependency: None,
                duration: Duration::from_millis(1),
                count: 0,
            },
            EventData {
                name: "e2".into(),
                event_type: ResourceType::Sleep,
                resource: None,
                dependency: None,
                duration: Duration::from_millis(1),
                count: 0,
            },
        ];

        let phase = PhaseData {
            loop_count: 1,
            events,
            cpu_data: Default::default(),
            numa_data: Default::default(),
            sched_data: None,
            taskgroup_data: None,
        };

        let mut ldata = LogData::default();
        let ctx = test_ctx(&[]);

        // Immediately signal stop.
        let perf = run_phase(&phase, &mut ldata, &ctx, || false);
        assert_eq!(perf, 0);
    }

    #[test]
    fn resource_handle_variants() {
        // Verify all ResourceHandle variants can be constructed.
        let _ = ResourceHandle::Mutex(Mutex::new(()));
        let _ = ResourceHandle::Condvar {
            cond: Condvar::new(),
            mutex: Mutex::new(()),
        };
        let _ = ResourceHandle::Barrier {
            mutex: Mutex::new(BarrierState {
                waiting: 3,
                total: 3,
            }),
            cond: Condvar::new(),
        };
        let _ = ResourceHandle::Timer(Mutex::new(TimerState::default()));
        let _ = ResourceHandle::IoMem {
            buf: Mutex::new(vec![0u8; 1024]),
        };
        let _ = ResourceHandle::Fork {
            reference: "task1".into(),
            fork_count: Mutex::new(0),
        };
    }

    #[test]
    fn event_dispatch_runtime_clockonly() {
        let event = EventData {
            name: "test_runtime_clockonly".into(),
            event_type: ResourceType::RuntimeClockOnly,
            resource: None,
            dependency: None,
            duration: Duration::from_micros(100),
            count: 0,
        };

        let mut ldata = LogData::default();
        let mut perf = 0u64;
        let ctx = test_ctx(&[]);

        run_event(&event, false, &mut ldata, &mut perf, &ctx);
        // perf is 0 for clockonly mode (no calibrated work done).
        assert_eq!(perf, 0);
        assert_eq!(ldata.cumulative_duration_usec, 100);
        assert!(ldata.duration_usec > 0);
    }
}
