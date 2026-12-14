use anyhow::{Context, Result};
use gpui_util::ResultExt;
use itertools::Itertools;
use windows::Win32::{
    Foundation::HMODULE,
    Graphics::{
        Direct3D::{
            D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
            D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        },
        Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_DEBUG,
            D3D11_FEATURE_D3D10_X_HARDWARE_OPTIONS, D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS,
            D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
        },
        Dxgi::{
            CreateDXGIFactory2, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_DEBUG,
            DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory6,
        },
    },
};
use windows::core::Interface;

use crate::hybrid::{self, RendererBackend};
use crate::{DirectXGlobalElements, DirectXRenderPipelines};
use parking_lot::Mutex;
use std::sync::Arc;

pub(crate) fn try_to_recover_from_device_lost<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    (0..5)
        .map(|i| {
            if i > 0 {
                // Add a small delay before retrying
                std::thread::sleep(std::time::Duration::from_millis(100 + i * 10));
            }
            f()
        })
        .find_or_last(Result::is_ok)
        .unwrap()
        .context("DirectXRenderer failed to recover from lost device after multiple attempts")
}

/// Pipelines and global buffers built ahead of time (on the monitor thread) for the first
/// window that adopts a freshly created device.
pub(crate) struct Prewarmed {
    pub(crate) globals: DirectXGlobalElements,
    pub(crate) pipelines: DirectXRenderPipelines,
}

// SAFETY: D3D11 device objects are free-threaded; this is only ever moved between threads.
unsafe impl Send for Prewarmed {}

#[derive(Clone)]
pub(crate) struct DirectXDevices {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) dxgi_factory: IDXGIFactory6,
    pub(crate) device: ID3D11Device,
    pub(crate) device_context: ID3D11DeviceContext,
    /// Whether this is the hardware device or WARP.
    pub(crate) backend: RendererBackend,
    /// Set on the copy sent to windows during a planned (non-device-lost) backend switch.
    pub(crate) graceful_switch: bool,
    pub(crate) prewarmed: Arc<Mutex<Option<Prewarmed>>>,
}

impl DirectXDevices {
    /// Creates devices for the backend the process is currently on (or, at startup, the one the
    /// renderer mode asks for). Falls back to WARP when no hardware adapter works.
    pub(crate) fn new() -> Result<Self> {
        let devices = Self::create(hybrid::desired_backend_for_new_devices())?;
        hybrid::set_current_backend(devices.backend);
        Ok(devices)
    }

    /// Like [`create`](Self::create), plus builds the per-device pipelines up front.
    pub(crate) fn create_prewarmed(backend: RendererBackend) -> Result<Self> {
        let devices = Self::create(backend)?;
        // Only use the pre-built pieces if the backend we got is the one requested.
        if devices.backend == backend {
            let globals = DirectXGlobalElements::new(&devices.device)
                .context("Prewarming global elements")?;
            let pipelines = DirectXRenderPipelines::new(&devices.device)
                .context("Prewarming render pipelines")?;
            *devices.prewarmed.lock() = Some(Prewarmed { globals, pipelines });
        }
        Ok(devices)
    }

    pub(crate) fn create(backend: RendererBackend) -> Result<Self> {
        let debug_layer_available = check_debug_layer_available();
        let dxgi_factory =
            get_dxgi_factory(debug_layer_available).context("Creating DXGI factory")?;

        let mut created = None;
        if backend == RendererBackend::Gpu {
            let started = std::time::Instant::now();
            match get_hardware_adapter(&dxgi_factory, debug_layer_available) {
                Ok(c) => {
                    // (what an app remembers to decide on the fast start: see `hybrid::gpu_device_ms`)
                    hybrid::note_gpu_device(started.elapsed());
                    created = Some((RendererBackend::Gpu, c))
                }
                Err(err) => {
                    log::warn!("No usable hardware adapter ({err:#}); falling back to WARP");
                    hybrid::set_hardware_available(false);
                }
            }
        }
        let (backend, (adapter, device, device_context, feature_level)) = match created {
            Some(c) => c,
            None => (
                RendererBackend::Cpu,
                get_warp_adapter(&dxgi_factory, debug_layer_available)
                    .context("Creating WARP device")?,
            ),
        };
        match feature_level {
            D3D_FEATURE_LEVEL_11_1 => {
                log::info!("Created {} device with Direct3D 11.1 feature level.", backend.label())
            }
            D3D_FEATURE_LEVEL_11_0 => {
                log::info!("Created {} device with Direct3D 11.0 feature level.", backend.label())
            }
            D3D_FEATURE_LEVEL_10_1 => {
                log::info!("Created {} device with Direct3D 10.1 feature level.", backend.label())
            }
            other => log::info!("Created {} device with feature level {:?}.", backend.label(), other),
        }

        Ok(Self {
            adapter,
            dxgi_factory,
            device,
            device_context,
            backend,
            graceful_switch: false,
            prewarmed: Arc::new(Mutex::new(None)),
        })
    }
}

#[inline]
fn check_debug_layer_available() -> bool {
    #[cfg(debug_assertions)]
    {
        use windows::Win32::Graphics::Dxgi::{DXGIGetDebugInterface1, IDXGIInfoQueue};

        // (missing unless Windows' optional Graphics Tools are installed: DXGI_ERROR_SDK_COMPONENT_MISSING, 0x887A002D, is the usual
        // answer, and the warning below says it once; logging it as an error put an untranslated error line in every debug start)
        unsafe { DXGIGetDebugInterface1::<IDXGIInfoQueue>(0) }.is_ok()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

#[inline]
fn get_dxgi_factory(debug_layer_available: bool) -> Result<IDXGIFactory6> {
    let factory_flag = if debug_layer_available {
        DXGI_CREATE_FACTORY_DEBUG
    } else {
        #[cfg(debug_assertions)]
        log::info!(
            "No DXGI debug interface (Windows' Graphics Tools are not installed): DirectX debugging features are off."
        );
        DXGI_CREATE_FACTORY_FLAGS::default()
    };
    unsafe { Ok(CreateDXGIFactory2(factory_flag)?) }
}

type CreatedDevice = (
    IDXGIAdapter1,
    ID3D11Device,
    ID3D11DeviceContext,
    D3D_FEATURE_LEVEL,
);

/// What the user chose for this program in Windows' graphics settings (Settings > System > Display > Graphics): 1 power saving,
/// 2 high performance, 0 when nothing was chosen (Windows decides). Windows keeps it per program path.
fn user_gpu_preference() -> u32 {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::{HSTRING, w};
    let Ok(exe) = std::env::current_exe() else { return 0 };
    let name = HSTRING::from(exe.as_os_str());
    let mut buf = [0u16; 256];
    let mut len = (buf.len() * 2) as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\DirectX\\UserGpuPreferences"),
            &name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    if read.is_err() {
        return 0;
    }
    let text = String::from_utf16_lossy(&buf[..(len as usize / 2).min(buf.len())]);
    gpu_preference_of(&text)
}

/// The number in a value like "SwapEffectUpgradeEnable=1;GpuPreference=2;" (0 when it has none).
fn gpu_preference_of(text: &str) -> u32 {
    text.trim_end_matches('\0')
        .split(';')
        .find_map(|part| part.trim().strip_prefix("GpuPreference="))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0)
}

/// The hardware adapters in the order they are tried. A choice the user made for this program in Windows' graphics settings is
/// followed: Windows then lists that adapter first. Otherwise the adapter the primary monitor is connected to comes first. On a
/// laptop with two graphics chips that is the one built into the processor: it draws this interface easily, saves the battery,
/// spares a copy of every frame to the other chip, and only from it does Desktop Duplication work (a laptop with an RTX 3050 had
/// no HyperGlass in rustyfiles while Windows listed the RTX first, Discord 2026-12-14). With the monitors on a graphics card, as
/// on most desktops, that card comes first as before.
fn adapters_in_order(dxgi_factory: &IDXGIFactory6) -> Vec<IDXGIAdapter1> {
    let mut all = Vec::new();
    for adapter_index in 0.. {
        let Ok(adapter) = (unsafe { dxgi_factory.EnumAdapters(adapter_index) }) else {
            break;
        };
        if let Ok(adapter) = adapter.cast::<IDXGIAdapter1>() {
            all.push(adapter);
        }
    }
    let preference = user_gpu_preference();
    if preference != 0 {
        log::info!("GPU: this program is set to {} in Windows' graphics settings", if preference == 1 { "power saving" } else { "high performance" });
        return all;
    }
    let primary = unsafe {
        windows::Win32::Graphics::Gdi::MonitorFromPoint(
            windows::Win32::Foundation::POINT { x: 0, y: 0 },
            windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTOPRIMARY,
        )
    };
    let drives_primary = |adapter: &IDXGIAdapter1| {
        (0..).map_while(|o| unsafe { adapter.EnumOutputs(o) }.ok()).any(|output| {
            unsafe { output.GetDesc() }.is_ok_and(|d| d.Monitor == primary)
        })
    };
    if let Some(i) = all.iter().position(drives_primary) {
        if i != 0 {
            let first = all.remove(i);
            all.insert(0, first);
            log::info!("GPU: the adapter the primary monitor is connected to goes first");
        }
    }
    all
}

/// First hardware (non-software) adapter, in [`adapters_in_order`], that can create a usable D3D11 device.
fn get_hardware_adapter(
    dxgi_factory: &IDXGIFactory6,
    debug_layer_available: bool,
) -> Result<CreatedDevice> {
    for adapter in adapters_in_order(dxgi_factory) {
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let gpu_name = String::from_utf16_lossy(&desc.Description)
                .trim_matches(char::from(0))
                .to_string();
            if desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                log::info!("Skipping software adapter: {}", gpu_name);
                continue;
            }
            log::info!("Using GPU: {}", gpu_name);
        }
        // Check to see whether the adapter supports Direct3D 11 and create
        // the device if it does.
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut feature_level = D3D_FEATURE_LEVEL::default();
        if let Some(device) = get_device(
            &adapter,
            Some(&mut context),
            Some(&mut feature_level),
            debug_layer_available,
        )
        .log_err()
        {
            return Ok((adapter, device, context.unwrap(), feature_level));
        }
    }

    Err(anyhow::anyhow!("no hardware adapter supports Direct3D 11"))
}

/// Creates the device on Microsoft's WARP software rasterizer.
///
/// Prefers the explicit WARP adapter from DXGI; if that fails, uses
/// `D3D11CreateDevice(None, D3D_DRIVER_TYPE_WARP, ..)` and asks the device for its adapter.
fn get_warp_adapter(
    dxgi_factory: &IDXGIFactory6,
    debug_layer_available: bool,
) -> Result<CreatedDevice> {
    if let Ok(adapter) = unsafe { dxgi_factory.EnumWarpAdapter::<IDXGIAdapter1>() } {
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut feature_level = D3D_FEATURE_LEVEL::default();
        match get_device(
            &adapter,
            Some(&mut context),
            Some(&mut feature_level),
            debug_layer_available,
        ) {
            Ok(device) => {
                log::info!("Using WARP software rasterizer (via DXGI WARP adapter)");
                return Ok((adapter, device, context.unwrap(), feature_level));
            }
            Err(err) => log::warn!("WARP adapter device creation failed: {err:#}"),
        }
    }

    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let mut feature_level = D3D_FEATURE_LEVEL::default();
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_WARP,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature_level),
            Some(&mut context),
        )
        .context("D3D11CreateDevice(WARP)")?;
    }
    let device = device.context("WARP device missing")?;
    let adapter: IDXGIAdapter1 = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.cast()? };
    log::info!("Using WARP software rasterizer (via D3D_DRIVER_TYPE_WARP)");
    Ok((adapter, device, context.context("WARP context missing")?, feature_level))
}

#[inline]
fn get_device(
    adapter: &IDXGIAdapter1,
    context: Option<*mut Option<ID3D11DeviceContext>>,
    feature_level: Option<*mut D3D_FEATURE_LEVEL>,
    debug_layer_available: bool,
) -> Result<ID3D11Device> {
    let mut device: Option<ID3D11Device> = None;
    let device_flags = if debug_layer_available {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_DEBUG
    } else {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT
    };
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            device_flags,
            // 4x MSAA is required for Direct3D Feature Level 10.1 or better
            Some(&[
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
            ]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            feature_level,
            context,
        )?;
    }
    let device = device.unwrap();
    let mut data = D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS::default();
    unsafe {
        device
            .CheckFeatureSupport(
                D3D11_FEATURE_D3D10_X_HARDWARE_OPTIONS,
                &mut data as *mut _ as _,
                std::mem::size_of::<D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS>() as u32,
            )
            .context("Checking GPU device feature support")?;
    }
    if data
        .ComputeShaders_Plus_RawAndStructuredBuffers_Via_Shader_4_x
        .as_bool()
    {
        Ok(device)
    } else {
        Err(anyhow::anyhow!(
            "Required feature StructuredBuffer is not supported by GPU/driver"
        ))
    }
}

#[cfg(test)]
mod gpu_preference_tests {
    use super::gpu_preference_of;

    #[test]
    fn the_preference_is_read_from_windows_value() {
        assert_eq!(gpu_preference_of("GpuPreference=2;"), 2);
        assert_eq!(gpu_preference_of("SwapEffectUpgradeEnable=1;GpuPreference=1;"), 1);
        assert_eq!(gpu_preference_of("GpuPreference=0;\0"), 0);
        assert_eq!(gpu_preference_of("SwapEffectUpgradeEnable=1;"), 0);
        assert_eq!(gpu_preference_of(""), 0);
    }
}
