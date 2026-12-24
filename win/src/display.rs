// Lists the displays and finds the graphics card each one hangs on.

use crate::sys::{failed, wide};
use protocol::media::DisplayInfo;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HMODULE, LUID, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_GPU_PREFERENCE_MINIMUM_POWER,
    DXGI_OUTPUT_DESC, IDXGIAdapter1, IDXGIFactory1, IDXGIFactory4, IDXGIFactory6, IDXGIOutput1,
    IDXGIOutput6,
};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::core::{Interface, PCWSTR};

pub struct Display {
    /// `id` is "DISPLAY1": the Windows name without the `\\.\` in front.
    pub info: DisplayInfo,
    pub monitor: HMONITOR,
    /// The card that drives this display. Capture and encoding use a device made on it.
    pub adapter: IDXGIAdapter1,
    pub output: IDXGIOutput1,
    /// Place on the desktop in physical pixels.
    pub bounds: RECT,
}

impl Display {
    /// Whether Windows shows this display in HDR. None when this Windows cannot tell.
    pub fn hdr(&self) -> Option<bool> {
        let output: IDXGIOutput6 = self.output.cast().ok()?;
        // SAFETY: a plain call on a live interface; the struct is returned by value.
        let desc = unsafe { output.GetDesc1() }.ok()?;
        Some(desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
    }
}

/// All displays that are part of the desktop. Empty when Windows reports none or refuses.
pub fn displays() -> Vec<Display> {
    // SAFETY: no arguments; the result owns its reference.
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };
    let owners = owners();
    let mut found: Vec<Display> = Vec::new();
    for adapter in adapters(&factory) {
        for (output, desc) in outputs(&adapter) {
            let name = wide(&desc.DeviceName);
            let id = name.rsplit('\\').next().unwrap_or(&name).to_string();
            if found.iter().any(|d| d.info.id == id) {
                continue;
            }
            // On a laptop with two cards DXGI can list a display under the card that does not
            // drive it. Capturing there works badly or not at all, so move to the real owner.
            let owner = owners
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(&name))
                .and_then(|(_, luid)| on_adapter(&factory, *luid, &name));
            let (adapter, output) = owner.unwrap_or_else(|| (adapter.clone(), output));
            found.push(describe(id, adapter, output, &desc));
        }
    }
    found
}

/// A device on this card, ready for capture, conversion and encoding on several threads.
pub fn create_device(adapter: &IDXGIAdapter1) -> Result<ID3D11Device, String> {
    let mut device = None;
    // SAFETY: the driver type must be UNKNOWN when an adapter is given, so no software module is
    // needed; `device` is a live local that receives an owned reference.
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .map_err(|e| failed("D3D11CreateDevice", &e))?;
    let device = device.ok_or("D3D11CreateDevice gave no device")?;
    multithread(&device)?;
    Ok(device)
}

/// Turns on Direct3D's own locking. Capture and the encoder use the device from their own
/// threads, so without it our drawing commands would race with theirs.
pub(crate) fn multithread(device: &ID3D11Device) -> Result<ID3D11Multithread, String> {
    // SAFETY: a plain call on a live interface.
    let context =
        unsafe { device.GetImmediateContext() }.map_err(|e| failed("GetImmediateContext", &e))?;
    let lock: ID3D11Multithread = context
        .cast()
        .map_err(|e| failed("ID3D11Multithread", &e))?;
    // SAFETY: a plain call on a live interface. It returns the setting from before.
    let _ = unsafe { lock.SetMultithreadProtected(true) };
    Ok(lock)
}

fn adapters(factory: &IDXGIFactory1) -> Vec<IDXGIAdapter1> {
    let by_preference: Option<IDXGIFactory6> = factory.cast().ok();
    let adapter = |index| match &by_preference {
        Some(factory) => {
            // The card that saves power comes first because it normally drives a laptop's screen.
            let order = DXGI_GPU_PREFERENCE_MINIMUM_POWER;
            // SAFETY: a plain call on a live interface; an index past the end is an error.
            unsafe { factory.EnumAdapterByGpuPreference(index, order) }.ok()
        }
        // SAFETY: as above.
        None => unsafe { factory.EnumAdapters1(index) }.ok(),
    };
    (0..).map_while(adapter).collect()
}

/// The adapter's outputs that are part of the desktop.
fn outputs(adapter: &IDXGIAdapter1) -> Vec<(IDXGIOutput1, DXGI_OUTPUT_DESC)> {
    (0..)
        // SAFETY: a plain call on a live interface; an index past the end is an error.
        .map_while(|i| unsafe { adapter.EnumOutputs(i) }.ok())
        .filter_map(|output| {
            // SAFETY: a plain call on a live interface; the struct is returned by value.
            let desc = unsafe { output.GetDesc() }.ok()?;
            let output = output.cast().ok()?;
            desc.AttachedToDesktop.as_bool().then_some((output, desc))
        })
        .collect()
}

/// The hardware adapter with this id and its output with this name.
fn on_adapter(
    factory: &IDXGIFactory1,
    luid: LUID,
    name: &str,
) -> Option<(IDXGIAdapter1, IDXGIOutput1)> {
    let factory: IDXGIFactory4 = factory.cast().ok()?;
    // SAFETY: a plain call on a live interface; an unknown id is an error.
    let adapter: IDXGIAdapter1 = unsafe { factory.EnumAdapterByLuid(luid) }.ok()?;
    // SAFETY: a plain call on a live interface; the struct is returned by value.
    let desc = unsafe { adapter.GetDesc1() }.ok()?;
    if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
        return None;
    }
    let (output, _) = outputs(&adapter)
        .into_iter()
        .find(|(_, d)| wide(&d.DeviceName).eq_ignore_ascii_case(name))?;
    Some((adapter, output))
}

fn describe(
    id: String,
    adapter: IDXGIAdapter1,
    output: IDXGIOutput1,
    desc: &DXGI_OUTPUT_DESC,
) -> Display {
    let bounds = desc.DesktopCoordinates;
    let (width, height) = (
        (bounds.right - bounds.left).max(0) as u32,
        (bounds.bottom - bounds.top).max(0) as u32,
    );
    let (mut dpi, mut dpi_y) = (96, 96);
    // SAFETY: both pointers are to live locals; a monitor that is gone is an error.
    let known =
        unsafe { GetDpiForMonitor(desc.Monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) }.is_ok();
    if !known || dpi == 0 {
        dpi = 96;
    }
    let scaled = |pixels: u32| (u64::from(pixels) * 96 / u64::from(dpi)) as u32;

    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the struct is a live local with its size filled in, as the call requires.
    let known = unsafe { GetMonitorInfoW(desc.Monitor, &mut monitor) }.as_bool();
    let primary = known && monitor.dwFlags & MONITORINFOF_PRIMARY != 0;

    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: DeviceName is zero-terminated by DXGI and outlives the call; the struct is a live
    // local with its size filled in and asks for no driver data behind it.
    let known = unsafe {
        EnumDisplaySettingsW(
            PCWSTR(desc.DeviceName.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
    }
    .as_bool();
    // 0 and 1 mean "the hardware's default".
    let refresh_rate = match mode.dmDisplayFrequency {
        hz if known && hz > 1 => hz,
        _ => 60,
    };

    // SAFETY: a plain call on a live interface; the struct is returned by value.
    let gpu = unsafe { adapter.GetDesc1() }.map_or(String::new(), |d| wide(&d.Description));
    Display {
        info: DisplayInfo {
            name: id.clone(),
            id,
            width: scaled(width),
            height: scaled(height),
            pixel_width: width,
            pixel_height: height,
            refresh_rate,
            primary,
            gpu,
        },
        monitor: desc.Monitor,
        adapter,
        output,
        bounds,
    }
}

/// Windows name of every active display with the id of the card that drives it.
fn owners() -> Vec<(String, LUID)> {
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    // The number of displays can change between the two calls, so try again a few times.
    for _ in 0..3 {
        let (mut path_count, mut mode_count) = (0, 0);
        // SAFETY: both pointers are to live locals.
        let status = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if status != ERROR_SUCCESS {
            return Vec::new();
        }
        paths.resize(path_count as usize, Default::default());
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: both arrays have exactly the number of elements given in the counts, and
        // Windows writes back how many it used. No topology is asked for, as this flag requires.
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if status == ERROR_SUCCESS {
            paths.truncate(path_count as usize);
            break;
        }
        paths.clear();
        if status != ERROR_INSUFFICIENT_BUFFER {
            break;
        }
    }
    paths
        .iter()
        .filter_map(|path| {
            let source = &path.sourceInfo;
            let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            name.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            name.header.adapterId = source.adapterId;
            name.header.id = source.id;
            // The pointer must cover the whole struct, not only its header.
            let packet = (&raw mut name).cast();
            // SAFETY: the header is the first field of the live local `name`, and its type and
            // size tell Windows how much it may write.
            let status = unsafe { DisplayConfigGetDeviceInfo(packet) };
            (status == 0).then(|| (wide(&name.viewGdiDeviceName), source.adapterId))
        })
        .collect()
}
