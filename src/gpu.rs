//! GPU discovery (DXGI) and live GPU sampling.
//!
//! * Primary adapter is picked with DXGI (`CreateDXGIFactory1` / `EnumAdapters1`),
//!   skipping software adapters and preferring the adapter with the most dedicated VRAM.
//! * NVIDIA adapters are sampled through NVML (utilisation, VRAM, graphics clock, temperature).
//! * Everything else (or if NVML fails) falls back to the Windows GPU performance counters
//!   exposed through WMI (`Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine` /
//!   `GPUAdapterMemory`).  GPU clock and temperature are not available through those
//!   counters, so they are reported as `None` (shown as N/A).

use std::collections::HashMap;

use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor};
use nvml_wrapper::Nvml;
use wmi::{Variant, WMIConnection};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};

#[derive(Clone, Default)]
pub struct GpuSample {
    pub usage_pct: Option<f32>,
    pub freq_mhz: Option<u32>,
    pub temp_c: Option<f32>,
    pub vram_used: Option<u64>,
    pub vram_total: Option<u64>,
}

struct Adapter {
    name: String,
    vendor: u32,
    dedicated_vram: u64,
    /// `luid_0xHHHHHHHH_0xLLLLLLLL`, the identifier used by the GPU WMI counters.
    luid: String,
}

/// Shared, lazily-created WMI connections.  Both the GPU counters and the thermal
/// counters live in the default `root\cimv2` namespace, so a single connection is shared
/// between them; `root\WMI` (ACPI thermal zones) is opened separately and released again
/// when a query fails.
#[derive(Default)]
pub struct WmiPool {
    default: Option<WMIConnection>,
    default_tried: bool,
    root: Option<WMIConnection>,
    root_tried: bool,
}

impl WmiPool {
    pub fn default_conn(&mut self) -> Option<&WMIConnection> {
        if !self.default_tried {
            self.default = WMIConnection::new().ok();
            self.default_tried = true;
        }
        self.default.as_ref()
    }

    pub fn root_conn(&mut self) -> Option<&WMIConnection> {
        if !self.root_tried {
            self.root = WMIConnection::with_namespace_path("ROOT\\WMI").ok();
            self.root_tried = true;
        }
        self.root.as_ref()
    }

    /// Drops the `root\WMI` connection (called after a failed query); the next
    /// `root_conn()` call will reconnect.
    pub fn drop_root(&mut self) {
        self.root = None;
        self.root_tried = false;
    }
}

pub struct GpuSampler {
    adapter: Option<Adapter>,
    nvml: Option<Nvml>,
}

impl GpuSampler {
    pub fn new() -> Self {
        let adapter = detect_adapter();
        let nvml = match &adapter {
            Some(a) if a.vendor == 0x10DE => Nvml::init().ok(),
            _ => None,
        };
        Self { adapter, nvml }
    }

    pub fn name(&self) -> String {
        self.adapter
            .as_ref()
            .map(|a| a.name.clone())
            .unwrap_or_default()
    }

    pub fn sample(&mut self, pool: &mut WmiPool) -> GpuSample {
        let mut s = GpuSample::default();
        let Some(adapter) = self.adapter.as_ref() else {
            return s;
        };

        let mut got_usage = false;
        let mut got_vram = false;

        // ---- NVIDIA path: NVML
        if let Some(nvml) = &self.nvml {
            if let Ok(dev) = nvml.device_by_index(0) {
                if let Ok(u) = dev.utilization_rates() {
                    s.usage_pct = Some((u.gpu as f32).clamp(0.0, 100.0));
                    got_usage = true;
                }
                if let Ok(m) = dev.memory_info() {
                    s.vram_used = Some(m.used);
                    s.vram_total = Some(m.total);
                    got_vram = true;
                }
                if let Ok(c) = dev.clock_info(Clock::Graphics) {
                    s.freq_mhz = Some(c);
                }
                if let Ok(t) = dev.temperature(TemperatureSensor::Gpu) {
                    s.temp_c = Some(t as f32);
                }
            }
        }

        // ---- Fallback / non-NVIDIA path: WMI GPU performance counters
        if !got_usage || !got_vram {
            if let Some(wmi) = pool.default_conn() {
                if !got_usage {
                    if let Ok(rows) = wmi.raw_query::<HashMap<String, Variant>>(
                        "SELECT Name, UtilizationPercentage FROM \
                         Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine \
                         WHERE UtilizationPercentage > 0",
                    ) {
                        let mut max_util: f64 = 0.0;
                        for row in &rows {
                            let name = str_of(row.get("Name"));
                            if luid_of(name).is_some_and(|l| l.eq_ignore_ascii_case(&adapter.luid)) {
                                if let Some(v) = num_of(row.get("UtilizationPercentage")) {
                                    if v > max_util {
                                        max_util = v;
                                    }
                                }
                            }
                        }
                        s.usage_pct = Some((max_util as f32).clamp(0.0, 100.0));
                    }
                }
                if !got_vram {
                    if let Ok(rows) = wmi.raw_query::<HashMap<String, Variant>>(
                        "SELECT Name, DedicatedUsage FROM \
                         Win32_PerfFormattedData_GPUPerformanceCounters_GPUAdapterMemory",
                    ) {
                        let mut sum: u64 = 0;
                        let mut matched = false;
                        let mut max_any: u64 = 0;
                        for row in &rows {
                            let name = str_of(row.get("Name"));
                            let v = num_of(row.get("DedicatedUsage")).unwrap_or(0.0).max(0.0) as u64;
                            if v > max_any {
                                max_any = v;
                            }
                            if luid_of(name).is_some_and(|l| l.eq_ignore_ascii_case(&adapter.luid)) {
                                sum = sum.saturating_add(v);
                                matched = true;
                            }
                        }
                        if matched {
                            s.vram_used = Some(sum);
                        } else if !rows.is_empty() {
                            // Counter row names did not match our LUID: use the busiest adapter.
                            s.vram_used = Some(max_any);
                        }
                    }
                }
            }
        }

        if s.vram_total.is_none() && adapter.dedicated_vram > 0 {
            s.vram_total = Some(adapter.dedicated_vram);
        }
        s
    }
}

fn detect_adapter() -> Option<Adapter> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
    let mut found: Vec<Adapter> = Vec::new();
    let mut index = 0u32;
    loop {
        let Ok(dxgi_adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        index += 1;
        let Ok(desc) = (unsafe { dxgi_adapter.GetDesc1() }) else {
            continue;
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let end = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..end])
            .trim()
            .to_string();
        let luid = format!(
            "luid_0x{:08X}_0x{:08X}",
            desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart
        );
        found.push(Adapter {
            name,
            vendor: desc.VendorId,
            dedicated_vram: desc.DedicatedVideoMemory as u64,
            luid,
        });
    }
    found.into_iter().max_by_key(|a| a.dedicated_vram)
}

fn str_of(v: Option<&Variant>) -> &str {
    match v {
        Some(Variant::String(s)) => s.as_str(),
        _ => "",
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

/// Extracts `luid_0x..._0x...` from names like
/// `pid_740_luid_0x00000000_0x000105DF_phys_0_eng_0_engtype_3D`.
fn luid_of(name: &str) -> Option<&str> {
    let start = name.find("luid_")?;
    let rest = &name[start..];
    let end = rest.find("_phys_").unwrap_or(rest.len());
    Some(&rest[..end])
}
