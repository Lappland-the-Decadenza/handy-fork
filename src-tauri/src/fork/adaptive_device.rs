//! Adaptive compute-device choice (fork addition).
//!
//! With `HANDY_ADAPTIVE_DEVICE=1` in the environment, every model load picks
//! the fastest device that is not busy right now:
//!
//! 1. the discrete NVIDIA GPU, when its utilization and memory pressure are
//!    low (NVML probe);
//! 2. otherwise the CPU, when it has a comfortable amount of idle time;
//! 3. otherwise the integrated AMD GPU (Vulkan), which stays out of the way
//!    of both;
//! 4. the persisted accelerator setting if none of the above is available.
//!
//! Later candidates also serve as fallbacks when loading the model on an
//! earlier one fails. Without the environment variable nothing is probed and
//! the stock persisted behaviour is untouched.

use crate::engine_supervisor::{
    DeviceInfo, DeviceSelector, EngineSupervisor, LoadSpec, LoadedInfo,
};
use crate::managers::transcription::{resolve_gpu_device, select_transcribe_backend};
use crate::settings::get_settings;
use log::{info, warn};
use std::path::Path;
use tauri::AppHandle;
use transcribe_cpp::Backend;

/// One candidate: backend, device selector, label for logs.
pub type Choice = (Backend, DeviceSelector, String);

/// A model loaded on the first candidate that worked.
pub struct Loaded {
    pub backend: Backend,
    pub device: DeviceSelector,
    pub info: LoadedInfo,
}

/// NVIDIA is treated as busy above this GPU (SM) utilization, in percent.
const NVIDIA_MAX_GPU_UTIL: u32 = 12;
/// ... or above this memory-controller utilization, in percent.
const NVIDIA_MAX_MEM_UTIL: u32 = 50;
/// ... or with less than this much VRAM free (the model needs ~250 MiB).
const NVIDIA_MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// The CPU is treated as busy above this fraction of non-idle time.
const CPU_MAX_BUSY: f64 = 0.30;
/// How long the CPU probe measures.
const CPU_PROBE_MS: u64 = 240;

/// Whether adaptive selection is enabled for this process.
pub fn enabled() -> bool {
    matches!(
        std::env::var("HANDY_ADAPTIVE_DEVICE").ok().as_deref(),
        Some("1") | Some("on") | Some("true")
    )
}

/// Lower-cased name and description: Vulkan devices carry the bare adapter
/// name in one of the two ("NVIDIA GeForce RTX 5070 Ti"), so match on both.
fn device_text(d: &DeviceInfo) -> String {
    format!("{} {}", d.name, d.description).to_ascii_lowercase()
}

fn is_nvidia(text: &str) -> bool {
    text.contains("nvidia")
        || text.contains("geforce")
        || text.contains("rtx")
        || text.contains("quadro")
}

fn is_integrated_gpu(text: &str) -> bool {
    // The Ryzen iGPU reports as "AMD Radeon(TM) Graphics"; discrete AMD cards
    // are "Radeon RX ..." without "Graphics".
    text.contains("radeon") && text.contains("graphics")
}

fn is_any_amd_gpu(text: &str) -> bool {
    text.contains("amd") || text.contains("radeon")
}

/// Ordered device candidates for one model load, best first. Empty when
/// adaptive selection is disabled or no device can be picked at all (the
/// caller then keeps the persisted setting).
pub fn candidates(devices: &[DeviceInfo]) -> Vec<Choice> {
    if !enabled() {
        return Vec::new();
    }
    let nvidia = devices
        .iter()
        .find(|d| d.is_gpu() && is_nvidia(&device_text(d)))
        .cloned();
    let igpu = devices
        .iter()
        .find(|d| d.is_gpu() && is_integrated_gpu(&device_text(d)))
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.is_gpu() && is_any_amd_gpu(&device_text(d)))
        })
        .cloned();

    let nv = if nvidia.is_some() {
        win::probe_nvidia()
    } else {
        None
    };
    let cpu_busy = win::cpu_busy();
    let out = order(nvidia.as_ref(), igpu.as_ref(), nv.as_ref(), cpu_busy);

    info!(
        "Adaptive device probe: nvidia={} cpu_busy={:.0}% igpu={} -> [{}]",
        match &nv {
            Some(p) => format!(
                "gpu {}% mem {}% free {} of {} MiB{}",
                p.gpu_util,
                p.mem_util,
                p.free_bytes / (1024 * 1024),
                p.total_bytes / (1024 * 1024),
                if p.idle() { " (idle)" } else { " (busy)" }
            ),
            None => "unavailable".to_string(),
        },
        cpu_busy * 100.0,
        if igpu.is_some() { "present" } else { "none" },
        out.iter()
            .map(|c| c.2.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    out
}

/// Priority order: an idle NVIDIA GPU, else an idle CPU, else the integrated
/// GPU. Idle options after the first stay on the list as load fallbacks.
fn order(
    nvidia: Option<&DeviceInfo>,
    igpu: Option<&DeviceInfo>,
    nv: Option<&NvProbe>,
    cpu_busy: f64,
) -> Vec<Choice> {
    let mut out = Vec::new();
    if let (Some(device), Some(probe)) = (nvidia, nv) {
        if probe.idle() {
            out.push((
                Backend::Auto,
                DeviceSelector::Key(device.key.clone()),
                format!("NVIDIA '{}' (idle)", device.name),
            ));
        }
    }
    if cpu_busy <= CPU_MAX_BUSY {
        out.push((
            Backend::Cpu,
            DeviceSelector::Auto,
            format!("CPU (busy {:.0}%)", cpu_busy * 100.0),
        ));
    }
    if let Some(device) = igpu {
        out.push((
            Backend::Auto,
            DeviceSelector::Key(device.key.clone()),
            format!("iGPU '{}'", device.name),
        ));
    }
    out
}

/// Resolves the persisted accelerator preference and loads the model through
/// [`load_model`].
///
/// With `device_index` (the `--device-index` flag) that exact device is
/// hard-selected and never falls back. Otherwise the adaptive chain runs when
/// [`enabled`] is true, with the persisted preference kept as the final
/// fallback.
pub fn load_for_settings(
    engine: &EngineSupervisor,
    model_path: &Path,
    app_handle: &AppHandle,
    device_index: Option<usize>,
) -> Result<Loaded, String> {
    if let Some(index) = device_index {
        // A pinned device never consults settings or falls back.
        return load_model(engine, model_path, None, Some(index));
    }
    let settings = get_settings(app_handle);
    let accelerator = settings.transcribe_accelerator;
    let persisted = match resolve_gpu_device(accelerator, settings.transcribe_gpu_device.as_deref())
    {
        // Backend::Auto accepts an exact GPU device.
        Some(key) => (Backend::Auto, DeviceSelector::Key(key)),
        // Without a valid exact device, backend selection handles the retired
        // generic GPU state and host CPU guard.
        None => (select_transcribe_backend(accelerator), DeviceSelector::Auto),
    };
    load_model(engine, model_path, Some(persisted), None)
}

fn load_model(
    engine: &EngineSupervisor,
    model_path: &Path,
    persisted: Option<(Backend, DeviceSelector)>,
    device_index: Option<usize>,
) -> Result<Loaded, String> {
    let adaptive = enabled() && device_index.is_none();
    let mut choices: Vec<Choice> = Vec::new();
    if let Some(index) = device_index {
        choices.push((
            Backend::Auto,
            DeviceSelector::Index(index),
            format!("--device-index {index}"),
        ));
    } else {
        if adaptive {
            let devices = engine.devices().unwrap_or_default();
            choices = candidates(&devices);
        }
        if let Some((backend, device)) = persisted {
            if choices.is_empty() {
                choices.push((backend, device.clone(), "persisted setting".to_string()));
            } else if !choices
                .iter()
                .any(|(b, d, _)| *b == backend && *d == device)
            {
                // Last resort if every adaptive choice fails to load.
                choices.push((backend, device, "persisted setting (fallback)".to_string()));
            }
        }
    }
    let mut last_error: Option<String> = None;
    for (backend, device, label) in choices {
        let requested_device = format!("{:?}", device);
        match engine.load(LoadSpec {
            path: model_path.to_path_buf(),
            backend,
            device: device.clone(),
        }) {
            Ok(info) => {
                if adaptive {
                    info!(
                        "Model loaded via {} (backend {:?}, device {})",
                        label, backend, requested_device
                    );
                }
                return Ok(Loaded {
                    backend,
                    device,
                    info,
                });
            }
            Err(e) => {
                if adaptive {
                    warn!("Model load via {} failed: {}", label, e);
                }
                last_error = Some(e.to_string());
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "no transcription device could load the model".to_string()))
}

/// What the NVIDIA utilization probe saw.
struct NvProbe {
    gpu_util: u32,
    mem_util: u32,
    free_bytes: u64,
    total_bytes: u64,
}

impl NvProbe {
    fn idle(&self) -> bool {
        self.gpu_util <= NVIDIA_MAX_GPU_UTIL
            && self.mem_util <= NVIDIA_MAX_MEM_UTIL
            && self.free_bytes >= NVIDIA_MIN_FREE_BYTES
    }
}

#[cfg(target_os = "windows")]
mod win {
    use super::NvProbe;
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use windows::core::{s, w};
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    #[repr(C)]
    struct NvUtil {
        gpu: u32,
        memory: u32,
    }

    #[repr(C)]
    struct NvMem {
        total: u64,
        free: u64,
        used: u64,
    }

    type NvInit = unsafe extern "C" fn() -> i32;
    type NvHandle = unsafe extern "C" fn(u32, *mut *mut c_void) -> i32;
    type NvUtilFn = unsafe extern "C" fn(*mut c_void, *mut NvUtil) -> i32;
    type NvMemFn = unsafe extern "C" fn(*mut c_void, *mut NvMem) -> i32;

    struct Nvml {
        handle: *mut c_void,
        util: NvUtilFn,
        mem: NvMemFn,
    }

    // The NVML handle is an opaque driver-side object; its calls are
    // thread-safe and only used through the shared library.
    unsafe impl Send for Nvml {}
    unsafe impl Sync for Nvml {}

    static NVML: OnceLock<Option<Nvml>> = OnceLock::new();

    fn nvml() -> Option<&'static Nvml> {
        NVML.get_or_init(|| unsafe {
            let lib = match LoadLibraryW(w!("nvml.dll")) {
                Ok(lib) => lib,
                Err(e) => {
                    log::debug!(
                        "Adaptive probe: nvml.dll unavailable ({}); NVIDIA treated as busy",
                        e
                    );
                    return None;
                }
            };
            let init: NvInit = match GetProcAddress(lib, s!("nvmlInit_v2")) {
                Some(proc) => std::mem::transmute_copy(&proc),
                None => {
                    let _ = FreeLibrary(lib);
                    return None;
                }
            };
            let get_handle: NvHandle =
                match GetProcAddress(lib, s!("nvmlDeviceGetHandleByIndex_v2")) {
                    Some(proc) => std::mem::transmute_copy(&proc),
                    None => {
                        let _ = FreeLibrary(lib);
                        return None;
                    }
                };
            let util: NvUtilFn = match GetProcAddress(lib, s!("nvmlDeviceGetUtilizationRates")) {
                Some(proc) => std::mem::transmute_copy(&proc),
                None => {
                    let _ = FreeLibrary(lib);
                    return None;
                }
            };
            let mem: NvMemFn = match GetProcAddress(lib, s!("nvmlDeviceGetMemoryInfo")) {
                Some(proc) => std::mem::transmute_copy(&proc),
                None => {
                    let _ = FreeLibrary(lib);
                    return None;
                }
            };
            if init() != 0 {
                let _ = FreeLibrary(lib);
                return None;
            }
            let mut handle: *mut c_void = std::ptr::null_mut();
            if get_handle(0, &mut handle) != 0 || handle.is_null() {
                let _ = FreeLibrary(lib);
                return None;
            }
            Some(Nvml { handle, util, mem })
        })
        .as_ref()
    }

    /// Samples NVIDIA utilization three times, 150 ms apart, and reports the
    /// highest values (so a momentary burst counts as busy).
    pub(super) fn probe_nvidia() -> Option<NvProbe> {
        let nv = nvml()?;
        let (mut max_gpu, mut max_mem) = (0u32, 0u32);
        let (mut free, mut total) = (0u64, 0u64);
        for sample in 0..3 {
            if sample > 0 {
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            let mut util = NvUtil { gpu: 0, memory: 0 };
            let mut mem = NvMem {
                total: 0,
                free: 0,
                used: 0,
            };
            let ok = unsafe {
                (nv.util)(nv.handle, &mut util) == 0 && (nv.mem)(nv.handle, &mut mem) == 0
            };
            if !ok {
                return None;
            }
            max_gpu = max_gpu.max(util.gpu);
            max_mem = max_mem.max(util.memory);
            free = mem.free;
            total = mem.total;
        }
        Some(NvProbe {
            gpu_util: max_gpu.min(100),
            mem_util: max_mem.min(100),
            free_bytes: free,
            total_bytes: total,
        })
    }

    /// Fraction (0..1) of CPU time that was not idle over [`CPU_PROBE_MS`].
    pub(super) fn cpu_busy() -> f64 {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::GetSystemTimes;

        fn ticks(t: FILETIME) -> u64 {
            ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64
        }
        fn sample() -> Option<(u64, u64, u64)> {
            let (mut idle, mut kernel, mut user) = (
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
            );
            // GetSystemTimes returns kernel time including idle time.
            unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()? };
            Some((ticks(idle), ticks(kernel), ticks(user)))
        }

        let Some((idle0, kernel0, user0)) = sample() else {
            return 0.5;
        };
        std::thread::sleep(std::time::Duration::from_millis(super::CPU_PROBE_MS));
        let Some((idle1, kernel1, user1)) = sample() else {
            return 0.5;
        };
        let idle = idle1.saturating_sub(idle0) as f64;
        let total = (kernel1.saturating_sub(kernel0) + user1.saturating_sub(user0)) as f64;
        if total <= 0.0 {
            return 0.5;
        }
        (1.0 - idle / total).clamp(0.0, 1.0)
    }
}

#[cfg(not(target_os = "windows"))]
mod win {
    use super::NvProbe;

    pub(super) fn probe_nvidia() -> Option<NvProbe> {
        None
    }

    pub(super) fn cpu_busy() -> f64 {
        0.5
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transcribe_cpp::DeviceType;

    fn dev(name: &str, kind: &str) -> DeviceInfo {
        DeviceInfo {
            name: name.to_string(),
            description: String::new(),
            kind: kind.to_string(),
            device_type: DeviceType::Gpu,
            device_id: None,
            device_uuid: None,
            memory_total: 16 * 1024 * 1024 * 1024,
            index: Some(0),
            key: format!("[\"vulkan\",\"id\",\"{name}\"]"),
        }
    }

    fn probe(gpu_util: u32, mem_util: u32, free_gib: u64) -> NvProbe {
        NvProbe {
            gpu_util,
            mem_util,
            free_bytes: free_gib * 1024 * 1024 * 1024,
            total_bytes: 16 * 1024 * 1024 * 1024,
        }
    }

    #[test]
    fn image_helpers() {
        assert!(is_nvidia("nvidia geforce rtx 5070 ti"));
        assert!(!is_nvidia("amd radeon(tm) graphics"));
        assert!(is_integrated_gpu("amd radeon(tm) graphics"));
        assert!(!is_integrated_gpu("amd radeon rx 7900 xtx"));
        assert!(is_any_amd_gpu("amd radeon rx 7900 xtx"));
    }

    #[test]
    fn idle_nvidia_wins_over_idle_cpu() {
        let nv = dev("NVIDIA GeForce RTX 5070 Ti", "vulkan");
        let ig = dev("AMD Radeon(TM) Graphics", "vulkan");
        let o = order(Some(&nv), Some(&ig), Some(&probe(3, 10, 14)), 0.05);
        let labels: Vec<_> = o.iter().map(|c| c.0).collect();
        assert_eq!(labels, vec![Backend::Auto, Backend::Cpu, Backend::Auto]);
        assert_eq!(o[0].1, DeviceSelector::Key(nv.key.clone()));
        assert_eq!(o[1].1, DeviceSelector::Auto);
        assert_eq!(o[2].1, DeviceSelector::Key(ig.key.clone()));
    }

    #[test]
    fn busy_nvidia_falls_to_idle_cpu() {
        let nv = dev("NVIDIA GeForce RTX 5070 Ti", "vulkan");
        let ig = dev("AMD Radeon(TM) Graphics", "vulkan");
        let o = order(Some(&nv), Some(&ig), Some(&probe(60, 10, 14)), 0.10);
        let labels: Vec<_> = o.iter().map(|c| c.0).collect();
        assert_eq!(labels, vec![Backend::Cpu, Backend::Auto]);
        assert_eq!(o[0].1, DeviceSelector::Auto);
    }

    #[test]
    fn busy_nvidia_and_busy_cpu_fall_to_igpu() {
        let nv = dev("NVIDIA GeForce RTX 5070 Ti", "vulkan");
        let ig = dev("AMD Radeon(TM) Graphics", "vulkan");
        let o = order(Some(&nv), Some(&ig), Some(&probe(60, 10, 14)), 0.60);
        assert_eq!(o.len(), 1);
        assert_eq!(o[0].1, DeviceSelector::Key(ig.key.clone()));
    }

    #[test]
    fn nvidia_with_little_free_vram_or_high_mem_util_is_busy() {
        let nv = dev("NVIDIA GeForce RTX 5070 Ti", "vulkan");
        let ig = dev("AMD Radeon(TM) Graphics", "vulkan");
        for p in [probe(2, 10, 1), probe(2, 80, 14), probe(13, 10, 14)] {
            let o = order(Some(&nv), Some(&ig), Some(&p), 0.10);
            assert_eq!(
                o[0].0,
                Backend::Cpu,
                "probe {}/{}%/{GiB}",
                p.gpu_util,
                p.mem_util,
                GiB = p.free_bytes >> 30
            );
        }
    }

    #[test]
    fn without_nvidia_probe_or_devices_the_chain_skips_them() {
        let nv = dev("NVIDIA GeForce RTX 5070 Ti", "vulkan");
        let ig = dev("AMD Radeon(TM) Graphics", "vulkan");
        let o = order(Some(&nv), Some(&ig), None, 0.10);
        assert_eq!(o.len(), 2);
        assert_eq!(o[0].0, Backend::Cpu);
        assert_eq!(o[1].1, DeviceSelector::Key(ig.key.clone()));
        assert!(order(None, None, None, 0.90).is_empty());
    }

    #[test]
    fn device_text_uses_name_and_description() {
        let mut d = dev("Vulkan0", "vulkan");
        d.description = "NVIDIA GeForce RTX 5070 Ti".to_string();
        assert!(is_nvidia(&device_text(&d)));
        assert!(is_nvidia("vulkan0 nvidia geforce rtx 5070 ti"));
    }
}
