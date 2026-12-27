//! Background metrics collection.
//!
//! A single worker thread owns all hardware samplers (sysinfo, DXGI/NVML/WMI, thermal
//! zones) and the PresentMon child process.  It publishes immutable `Snapshot`s into a
//! shared slot and asks egui to repaint.  The UI thread never blocks on WMI / PresentMon.
//!
//! Refresh policy:
//! * Hardware metrics: every 5 s in Simple mode, every 1.5 s in Advanced mode.
//! * PresentMon runs in both modes (FPS is shown in Simple as well): it is started on
//!   startup / retried automatically, frame statistics are recomputed at most every
//!   300 ms from a 1000-frame ring buffer, and it is stopped on shutdown.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::io::{BufRead, BufReader, Read};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};
use wmi::Variant;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::gpu::{GpuSampler, WmiPool};

/// Private ETW session used by the bundled PresentMon.  It is deliberately different from
/// PresentMon's default session name so we never interfere with other tools.
const SESSION_NAME: &str = "PerfMonitorOverlay";
const SIMPLE_INTERVAL: Duration = Duration::from_secs(5);
const ADVANCED_INTERVAL: Duration = Duration::from_millis(1500);
const FPS_PUBLISH_INTERVAL: Duration = Duration::from_millis(300);
const FRAME_BUFFER: usize = 1000;
/// How many recent frames (in ms of presentation time) decide the "active" application.
const ACTIVE_WINDOW_MS: f64 = 1500.0;
/// An application that has not presented for this long is considered inactive.
const ACTIVE_STALE: Duration = Duration::from_millis(2000);
const PROC_PRUNE_AGE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Simple,
    Advanced,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct FpsStats {
    pub fps: f32,
    pub low1: f32,
    pub low01: f32,
}

#[derive(Clone, Default, Debug)]
pub struct Snapshot {
    pub ready: bool,
    pub cpu_usage: f32,
    pub per_core: Vec<f32>,
    pub cpu_freq_mhz: u64,
    pub cpu_brand: String,
    pub cpu_cores: usize,
    pub cpu_threads: usize,
    pub ram_used: u64,
    pub ram_total: u64,
    pub gpu_name: String,
    pub gpu_usage: Option<f32>,
    pub gpu_freq_mhz: Option<u32>,
    pub gpu_temp_c: Option<f32>,
    pub vram_used: Option<u64>,
    pub vram_total: Option<u64>,
    pub cpu_temp_c: Option<f32>,
    pub uptime_s: u64,
    pub fps: Option<FpsStats>,
    pub fps_app: String,
}

pub enum Cmd {
    SetMode(Mode),
    Shutdown,
}

pub struct Worker {
    tx: Sender<Cmd>,
    handle: Option<JoinHandle<()>>,
    shared: Arc<Mutex<Snapshot>>,
}

impl Worker {
    pub fn spawn(ctx: eframe::egui::Context, mode: Mode) -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Mutex::new(Snapshot::default()));
        let shared_bg = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("perf-worker".into())
            .spawn(move || worker_main(rx, shared_bg, ctx, mode))
            .ok();
        Self {
            tx,
            handle,
            shared,
        }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    /// Stops the worker (and PresentMon) and waits for it to finish.  Idempotent.
    pub fn shutdown(&mut self) {
        let _ = self.tx.send(Cmd::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.shared
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn cpu_kind() -> CpuRefreshKind {
    CpuRefreshKind::nothing().with_usage().with_frequency()
}

fn mem_kind() -> MemoryRefreshKind {
    MemoryRefreshKind::nothing().with_ram()
}

fn full_kind() -> RefreshKind {
    RefreshKind::nothing().with_cpu(cpu_kind()).with_memory(mem_kind())
}

fn publish(shared: &Mutex<Snapshot>, ctx: &eframe::egui::Context, snap: &Snapshot) {
    if let Ok(mut g) = shared.lock() {
        *g = snap.clone();
    }
    ctx.request_repaint();
}

fn worker_main(rx: Receiver<Cmd>, shared: Arc<Mutex<Snapshot>>, ctx: eframe::egui::Context, initial_mode: Mode) {
    let mut sys = match System::new_with_specifics(full_kind()) {
        Ok(s) => s,
        Err(_) => {
            thread::sleep(Duration::from_millis(300));
            match System::new_with_specifics(full_kind()) {
                Ok(s) => s,
                Err(_) => {
                    eprintln!("perf_monitor: failed to initialise sysinfo");
                    return;
                }
            }
        }
    };

    let threads = sys.cpus().len();
    let cores = System::physical_core_count().unwrap_or(0);
    let cpu_brand = sys
        .cpus()
        .first()
        .map(|c| c.brand().trim().to_owned())
        .unwrap_or_default();
    let mut gpu = GpuSampler::new();
    let mut temps = TempSampler::new();
    let mut wmi = WmiPool::default();
    let mut snap = Snapshot {
        cpu_brand,
        cpu_cores: cores,
        cpu_threads: threads,
        gpu_name: gpu.name(),
        ..Default::default()
    };
    let mut mode = initial_mode;
    let mut pm = PresentMon::new(find_presentmon());

    // Publish static fields right away so the first paint already shows the hardware names.
    publish(&shared, &ctx, &snap);

    // Give sysinfo a short baseline window so the first CPU usage value is meaningful.
    let mut next_hw = Instant::now() + Duration::from_millis(650);
    let mut next_fps = Instant::now();
    let mut pm_retry_at = Instant::now();
    let mut pm_quick_exits: u32 = 0;
    let mut next_health = Instant::now();

    loop {
        // ---- wait for a command or the next deadline
        let now = Instant::now();
        let mut due = next_hw;
        if pm.is_running() {
            // Keep FPS fresh and notice a PresentMon exit promptly.
            due = due
                .min(next_fps)
                .min(now + Duration::from_millis(500));
        } else {
            due = due.min(pm_retry_at);
        }
        let timeout = due.saturating_duration_since(Instant::now());

        let mut shutdown = false;
        let mut cmds: Vec<Cmd> = Vec::new();
        match rx.recv_timeout(timeout) {
            Ok(c) => cmds.push(c),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => shutdown = true,
        }
        while !shutdown {
            match rx.try_recv() {
                Ok(c) => cmds.push(c),
                Err(_) => break,
            }
        }
        for c in cmds {
            match c {
                Cmd::Shutdown => shutdown = true,
                Cmd::SetMode(m) => {
                    if m != mode {
                        mode = m;
                        // PresentMon keeps running (FPS is shown in both modes); only the
                        // hardware refresh interval changes.
                        next_hw = Instant::now();
                    }
                }
            }
        }
        if shutdown {
            break;
        }

        // ---- PresentMon lifecycle (runs in both modes)
        let now = Instant::now();
        if pm.is_running() {
            if now >= next_health {
                next_health = now + Duration::from_millis(500);
                if let Some(ran_for) = pm.check_exited() {
                    let quick = ran_for < Duration::from_secs(2);
                    pm_quick_exits = if quick { pm_quick_exits.saturating_add(1) } else { 0 };
                    pm_retry_at = now
                        + if pm_quick_exits >= 3 {
                            Duration::from_secs(30)
                        } else if quick {
                            Duration::from_secs(2)
                        } else {
                            Duration::from_millis(800)
                        };
                    snap.fps = None;
                    snap.fps_app.clear();
                    publish(&shared, &ctx, &snap);
                }
            }
        } else if now >= pm_retry_at {
            if pm.start() {
                next_fps = now;
                snap.fps = None;
                snap.fps_app.clear();
                next_hw = now;
            } else {
                pm_retry_at = now + Duration::from_secs(10);
            }
        }

        // ---- periodic hardware refresh
        let now = Instant::now();
        let mut refreshed = false;
        if now >= next_hw {
            refresh_hardware(&mut sys, &mut gpu, &mut temps, &mut wmi, &mut snap);
            refreshed = true;
            next_hw = now
                + if mode == Mode::Simple {
                    SIMPLE_INTERVAL
                } else {
                    ADVANCED_INTERVAL
                };
        }

        // ---- frame statistics (throttled; recomputed on a timer so stale values expire)
        let mut fps_updated = false;
        if pm.is_running() && now >= next_fps {
            next_fps = now + FPS_PUBLISH_INTERVAL;
            let new_stats = pm.stats();
            let changed = match (&new_stats, &snap.fps) {
                (Some((s, app)), Some(old)) => s != old || *app != snap.fps_app,
                (None, None) => false,
                _ => true,
            };
            if changed {
                match new_stats {
                    Some((stats, app)) => {
                        snap.fps = Some(stats);
                        snap.fps_app = app;
                    }
                    None => {
                        snap.fps = None;
                        snap.fps_app.clear();
                    }
                }
                fps_updated = true;
            }
        }

        if refreshed || fps_updated {
            publish(&shared, &ctx, &snap);
        }
    }

    // Leaving the worker: make sure PresentMon and its ETW session are gone.
    pm.stop();
}

fn refresh_hardware(
    sys: &mut System,
    gpu: &mut GpuSampler,
    temps: &mut TempSampler,
    wmi: &mut WmiPool,
    snap: &mut Snapshot,
) {
    sys.refresh_cpu_specifics(cpu_kind());
    snap.cpu_usage = sys.global_cpu_usage().clamp(0.0, 100.0);
    {
        let cpus = sys.cpus();
        snap.per_core = cpus.iter().map(|c| c.usage().clamp(0.0, 100.0)).collect();
        if !cpus.is_empty() {
            let sum: u64 = cpus.iter().map(|c| c.frequency()).sum();
            snap.cpu_freq_mhz = sum / cpus.len() as u64;
        }
    }

    sys.refresh_memory_specifics(mem_kind());
    snap.ram_total = sys.total_memory();
    snap.ram_used = sys.used_memory();
    snap.uptime_s = System::uptime().unwrap_or(0);

    // A failed counter query yields `None`; keep the last known value in that case
    // instead of flashing N/A on a transient WMI error.
    let g = gpu.sample(wmi);
    if g.usage_pct.is_some() {
        snap.gpu_usage = g.usage_pct;
    }
    if g.freq_mhz.is_some() {
        snap.gpu_freq_mhz = g.freq_mhz;
    }
    if g.temp_c.is_some() {
        snap.gpu_temp_c = g.temp_c;
    }
    if g.vram_used.is_some() {
        snap.vram_used = g.vram_used;
    }
    if g.vram_total.is_some() {
        snap.vram_total = g.vram_total;
    }

    snap.cpu_temp_c = temps.sample(wmi);
    snap.ready = true;
}

// =====================================================================================
// CPU temperature (optional; most desktop motherboards do not expose a usable zone)
// =====================================================================================

struct TempSampler {
    msacpi_next: Instant,
}

impl TempSampler {
    fn new() -> Self {
        Self {
            msacpi_next: Instant::now(),
        }
    }

    fn sample(&mut self, pool: &mut WmiPool) -> Option<f32> {
        let now = Instant::now();

        // 1) ACPI thermal zones (tenths of Kelvin).  Many boards simply do not implement it,
        //    so failures are throttled to one retry per 30 s.
        if now >= self.msacpi_next {
            let mut best: Option<f32> = None;
            if let Some(conn) = pool.root_conn() {
                if let Ok(rows) = conn.raw_query::<HashMap<String, Variant>>(
                    "SELECT CurrentTemperature FROM MSAcpi_ThermalZoneTemperature",
                ) {
                    best = rows
                        .iter()
                        .filter_map(|r| num_of(r.get("CurrentTemperature")))
                        .filter_map(|v| {
                            let c = v / 10.0 - 273.15;
                            (25.0..=110.0).contains(&c).then_some(c as f32)
                        })
                        .fold(None, |a: Option<f32>, b| Some(a.map_or(b, |x| x.max(b))));
                }
            }
            if let Some(t) = best {
                return Some(t);
            }
            // Failed or implausible: release the root\WMI connection and retry later.
            pool.drop_root();
            self.msacpi_next = now + Duration::from_secs(30);
        }

        // 2) Thermal Zone Information performance counter.  Temperature is in Kelvin,
        //    HighPrecisionTemperature in tenths of Kelvin.  Only plausible values are
        //    accepted: firmware often reports a constant dummy value around 290 K (17 C).
        if let Some(conn) = pool.default_conn() {
            if let Ok(rows) = conn.raw_query::<HashMap<String, Variant>>(
                "SELECT Temperature, HighPrecisionTemperature FROM \
                 Win32_PerfFormattedData_Counters_ThermalZoneInformation",
            ) {
                let mut best: Option<f32> = None;
                for r in &rows {
                    let hi = num_of(r.get("HighPrecisionTemperature"))
                        .filter(|&v| v > 0.0)
                        .map(|v| v / 10.0 - 273.15);
                    let lo = num_of(r.get("Temperature"))
                        .filter(|&v| v > 0.0)
                        .map(|v| v - 273.15);
                    if let Some(c) = hi.or(lo) {
                        if (25.0..=110.0).contains(&c) {
                            let c = c as f32;
                            best = Some(best.map_or(c, |b| b.max(c)));
                        }
                    }
                }
                return best;
            }
        }
        None
    }
}

fn num_of(v: Option<&Variant>) -> Option<f64> {
    match v? {
        Variant::I1(x) => Some(*x as f64),
        Variant::I2(x) => Some(*x as f64),
        Variant::I4(x) => Some(*x as f64),
        Variant::I8(x) => Some(*x as f64),
        Variant::UI1(x) => Some(*x as f64),
        Variant::UI2(x) => Some(*x as f64),
        Variant::UI4(x) => Some(*x as f64),
        Variant::UI8(x) => Some(*x as f64),
        Variant::R4(x) => Some(*x as f64),
        Variant::R8(x) => Some(*x),
        Variant::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Variant::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

// =====================================================================================
// PresentMon process management and CSV frame-time parsing
// =====================================================================================

struct PresentMon {
    exe: Option<PathBuf>,
    store: Arc<Mutex<FrameStore>>,
    running: Option<Running>,
}

struct Running {
    child: Child,
    job: Option<HANDLE>,
    reader: Option<JoinHandle<()>>,
    started: Instant,
}

impl PresentMon {
    fn new(exe: Option<PathBuf>) -> Self {
        Self {
            exe,
            store: Arc::new(Mutex::new(FrameStore::default())),
            running: None,
        }
    }

    fn is_running(&self) -> bool {
        self.running.is_some()
    }

    fn start(&mut self) -> bool {
        self.stop();
        let Some(exe) = self.exe.clone() else {
            return false;
        };

        // Stop a leftover session from a previous crashed instance first.
        terminate_session(&exe);

        let mut cmd = Command::new(&exe);
        cmd.args([
            "--output_stdout",
            "--session_name",
            SESSION_NAME,
            "--stop_existing_session",
            "--terminate_on_proc_exit",
            "--no_console_stats",
            "--exclude",
            "perf_monitor.exe",
        ]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(_) => return false,
        };
        // Make sure PresentMon dies with us even if our process is terminated abruptly.
        let job = create_kill_on_close_job(&child);

        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            close_job(job);
            return false;
        };

        if let Ok(mut st) = self.store.lock() {
            st.cols = None;
            st.procs.clear();
        }

        let store = Arc::clone(&self.store);
        let reader = thread::Builder::new()
            .name("presentmon-reader".into())
            .spawn(move || reader_main(stdout, store))
            .ok();

        self.running = Some(Running {
            child,
            job,
            reader,
            started: Instant::now(),
        });
        true
    }

    /// Terminates PresentMon (and its ETW session) and waits for it to exit.
    fn stop(&mut self) {
        let Some(mut r) = self.running.take() else {
            return;
        };
        // Ask the ETW session to stop; PresentMon normally exits right after that.
        if let Some(exe) = self.exe.clone() {
            terminate_session(&exe);
        }
        let t0 = Instant::now();
        loop {
            match r.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if t0.elapsed() >= Duration::from_millis(700) {
                        let _ = r.child.kill();
                        let _ = r.child.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(_) => {
                    let _ = r.child.kill();
                    let _ = r.child.wait();
                    break;
                }
            }
        }
        // Closing the job kills any straggler process that inherited the pipe.
        close_job(r.job.take());
        if let Some(h) = r.reader.take() {
            let _ = h.join();
        }
        if let Ok(mut st) = self.store.lock() {
            st.cols = None;
            st.procs.clear();
        }
    }

    /// Returns how long PresentMon ran if it has exited on its own.
    fn check_exited(&mut self) -> Option<Duration> {
        let exited = match self.running.as_mut() {
            Some(r) => matches!(r.child.try_wait(), Ok(Some(_))),
            None => false,
        };
        if !exited {
            return None;
        }
        let r = self.running.take()?;
        close_job(r.job);
        if let Some(h) = r.reader {
            let _ = h.join();
        }
        if let Ok(mut st) = self.store.lock() {
            st.cols = None;
            st.procs.clear();
        }
        Some(r.started.elapsed())
    }

    fn stats(&mut self) -> Option<(FpsStats, String)> {
        let mut st = self.store.lock().ok()?;
        compute_stats(&mut st, Instant::now())
    }
}

fn close_job(job: Option<HANDLE>) {
    if let Some(j) = job {
        unsafe {
            let _ = CloseHandle(j);
        }
    }
}

fn create_kill_on_close_job(child: &Child) -> Option<HANDLE> {
    unsafe {
        let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .is_err()
        {
            let _ = CloseHandle(job);
            return None;
        }
        if AssignProcessToJobObject(job, HANDLE(child.as_raw_handle() as *mut c_void)).is_err() {
            let _ = CloseHandle(job);
            return None;
        }
        Some(job)
    }
}

/// Runs `PresentMon.exe --session_name <ours> --terminate_existing_session` and waits
/// (briefly) for it to finish.  This stops and deletes our private ETW session.
fn terminate_session(exe: &Path) {
    let mut cmd = Command::new(exe);
    cmd.args([
        "--session_name",
        SESSION_NAME,
        "--terminate_existing_session",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .creation_flags(CREATE_NO_WINDOW.0);
    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if t0.elapsed() >= Duration::from_millis(1200) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break,
        }
    }
}

/// Looks for `bin/PresentMon.exe` next to the executable, in the working directory and in
/// their parent directories (covers `target/release/perf_monitor.exe` -> `<repo>/bin`).
fn find_presentmon() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(Path::to_path_buf);
        for _ in 0..5 {
            if let Some(d) = dir {
                roots.push(d.clone());
                dir = d.parent().map(Path::to_path_buf);
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let mut dir = Some(cwd);
        for _ in 0..4 {
            if let Some(d) = dir {
                if !roots.contains(&d) {
                    roots.push(d.clone());
                }
                dir = d.parent().map(Path::to_path_buf);
            }
        }
    }
    for root in roots {
        let candidate = root.join("bin").join("PresentMon.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[derive(Default)]
struct FrameStore {
    cols: Option<CsvCols>,
    procs: HashMap<u32, ProcFrames>,
}

#[derive(Clone, Copy)]
struct CsvCols {
    app: usize,
    pid: usize,
    ms: usize,
}

struct ProcFrames {
    app: String,
    ring: VecDeque<f32>,
    last_seen: Instant,
}

fn reader_main(stdout: impl Read, store: Arc<Mutex<FrameStore>>) {
    let mut rdr = BufReader::with_capacity(64 * 1024, stdout);
    let mut line = String::with_capacity(1024);
    loop {
        line.clear();
        match rdr.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let raw = line.trim_end_matches(['\r', '\n']);
        if raw.is_empty() {
            continue;
        }
        let mut fields: Vec<&str> = Vec::with_capacity(48);
        split_csv(raw, &mut fields);
        if fields.is_empty() {
            continue;
        }

        // Header row (also re-sent by PresentMon when necessary): locate the columns by name.
        if fields[0].eq_ignore_ascii_case("Application") {
            let mut app = None;
            let mut pid = None;
            let mut ms = None;
            for (i, f) in fields.iter().enumerate() {
                if f.eq_ignore_ascii_case("Application") {
                    app = Some(i);
                } else if f.eq_ignore_ascii_case("ProcessID") {
                    pid = Some(i);
                } else if f.eq_ignore_ascii_case("MsBetweenPresents") {
                    ms = Some(i);
                }
            }
            if let (Some(app), Some(pid), Some(ms)) = (app, pid, ms) {
                if let Ok(mut st) = store.lock() {
                    st.cols = Some(CsvCols { app, pid, ms });
                }
            }
            continue;
        }

        let mut st = match store.lock() {
            Ok(g) => g,
            Err(_) => break,
        };
        let Some(cols) = st.cols else {
            continue;
        };
        let need = cols.app.max(cols.pid).max(cols.ms) + 1;
        if fields.len() < need {
            continue;
        }
        let app = fields[cols.app].trim();
        if app.is_empty() || is_ignored_app(app) {
            continue;
        }
        let Ok(pid) = fields[cols.pid].trim().parse::<u32>() else {
            continue;
        };
        let Ok(ms) = fields[cols.ms].trim().parse::<f32>() else {
            continue;
        };
        if !(ms.is_finite() && ms > 0.0 && ms <= 10_000.0) {
            continue;
        }

        let now = Instant::now();
        let p = st.procs.entry(pid).or_insert_with(|| ProcFrames {
            app: app.to_owned(),
            ring: VecDeque::with_capacity(FRAME_BUFFER),
            last_seen: now,
        });
        if !p.app.eq_ignore_ascii_case(app) {
            // PID was reused by another application.
            p.app.clear();
            p.app.push_str(app);
            p.ring.clear();
        }
        if p.ring.len() >= FRAME_BUFFER {
            p.ring.pop_front();
        }
        p.ring.push_back(ms);
        p.last_seen = now;
    }
}

fn is_ignored_app(app: &str) -> bool {
    app.eq_ignore_ascii_case("<unknown>")
        || app.eq_ignore_ascii_case("dwm.exe")
        || app.eq_ignore_ascii_case("perf_monitor.exe")
}

/// Splits one CSV line, honouring double quotes (quoted fields may contain commas).
fn split_csv<'a>(line: &'a str, out: &mut Vec<&'a str>) {
    out.clear();
    let bytes = line.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                out.push(strip_quotes(&line[start..i]));
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(strip_quotes(&line[start..]));
}

fn strip_quotes(s: &str) -> &str {
    let s = s.trim();
    match s.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        Some(inner) => inner,
        None => s,
    }
}

/// Picks the active application and computes FPS / 1% Low / 0.1% Low from its ring buffer.
///
/// * active application = the one that presented the most frames during the last
///   `ACTIVE_WINDOW_MS`; ties go to the most recently active one; applications that have
///   not presented for `ACTIVE_STALE` are ignored.
/// * FPS          = 1000 / mean(frame time)
/// * 1% Low       = 1000 / mean(slowest max(1, ceil(n * 0.01)) frames)
/// * 0.1% Low     = 1000 / mean(slowest max(1, ceil(n * 0.001)) frames)
fn compute_stats(store: &mut FrameStore, now: Instant) -> Option<(FpsStats, String)> {
    store
        .procs
        .retain(|_, p| now.saturating_duration_since(p.last_seen) < PROC_PRUNE_AGE);

    let mut best: Option<(&ProcFrames, u64)> = None;
    for p in store.procs.values() {
        if now.saturating_duration_since(p.last_seen) > ACTIVE_STALE || p.ring.is_empty() {
            continue;
        }
        let mut acc = 0.0f64;
        let mut count = 0u64;
        for &ms in p.ring.iter().rev() {
            let cms = ms as f64;
            if count > 0 && acc + cms > ACTIVE_WINDOW_MS {
                break;
            }
            acc += cms;
            count += 1;
            if acc >= ACTIVE_WINDOW_MS {
                break;
            }
        }
        if count == 0 {
            continue;
        }
        let better = match &best {
            None => true,
            Some((bp, bc)) => count > *bc || (count == *bc && p.last_seen > bp.last_seen),
        };
        if better {
            best = Some((p, count));
        }
    }

    let (p, _) = best?;
    let n = p.ring.len();
    if n == 0 {
        return None;
    }
    let mean = p.ring.iter().map(|&v| v as f64).sum::<f64>() / n as f64;
    if mean <= 0.0 {
        return None;
    }
    let fps = 1000.0 / mean;

    let mut sorted: Vec<f32> = p.ring.iter().copied().collect();
    sorted.sort_unstable_by(|a, b| b.total_cmp(a)); // slowest (largest ms) first

    let low = |fraction: f64| -> f32 {
        let k = (((n as f64) * fraction).ceil() as usize).clamp(1, n);
        let avg = sorted[..k].iter().map(|&v| v as f64).sum::<f64>() / k as f64;
        (1000.0 / avg) as f32
    };

    let stats = FpsStats {
        fps: fps as f32,
        low1: low(0.01),
        low01: low(0.001),
    };
    Some((stats, p.app.clone()))
}
