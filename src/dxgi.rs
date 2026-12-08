use std::collections::HashMap;
use std::mem::size_of;
use std::ptr;
use std::sync::{Mutex, Once};
use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTERADDRESS, D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID,
    D3DKMT_QUERYADAPTERINFO, D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo,
    KMTQAITYPE_ADAPTERADDRESS,
};
use windows::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DisplayConfigGetDeviceInfo,
    },
    Foundation::LUID,
    Graphics::{
        Direct3D::D3D_FEATURE_LEVEL_11_0,
        Direct3D12::{D3D12CreateDevice, ID3D12Device},
        Dxgi::{
            CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1,
            IDXGIFactory1,
        },
    },
};
use windows::core::Interface;

#[derive(Clone)]
pub(super) struct Adapter {
    pub ordinal: u32,
    pub id: String,
    pub name: String,
    pub label: String,
    pub pci: Option<String>,
}

type Inventory = Result<Vec<Adapter>, String>;
static INVENTORY: Mutex<Option<Inventory>> = Mutex::new(None);

pub(super) fn snapshot() -> Option<Inventory> {
    INVENTORY
        .try_lock()
        .ok()
        .and_then(|snapshot| snapshot.clone())
}

pub(super) fn refresh() -> Inventory {
    let result = enumerate().map_err(|e| format!("Не удалось получить список видеокарт DXGI: {e}"));
    *INVENTORY.lock().unwrap_or_else(|e| e.into_inner()) = Some(result.clone());
    result
}

pub(super) fn request() {
    static START: Once = Once::new();
    START.call_once(|| {
        if let Err(error) = std::thread::Builder::new()
            .name("dxgi-devices".into())
            .spawn(refresh)
        {
            *INVENTORY.lock().unwrap_or_else(|e| e.into_inner()) = Some(Err(error.to_string()));
        }
    });
}

fn wide(field: &[u16]) -> String {
    let len = field
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(field.len());
    String::from_utf16_lossy(&field[..len])
}

fn device_path(luid: LUID) -> Option<String> {
    let mut packet = DISPLAYCONFIG_ADAPTER_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
            adapterId: luid,
            id: 0,
        },
        ..Default::default()
    };
    // The packet includes the fixed-size output buffer referenced by its header.
    if unsafe { DisplayConfigGetDeviceInfo(&mut packet.header) } != 0 {
        return None;
    }
    let path = wide(&packet.adapterDevicePath);
    (!path.is_empty()).then(|| format!("pnp:{}", path.to_lowercase()))
}

fn pci_address(luid: LUID) -> Option<String> {
    let mut opened = D3DKMT_OPENADAPTERFROMLUID {
        AdapterLuid: luid,
        hAdapter: 0,
    };
    // The query writes only into the local address buffer. Close the temporary
    // kernel handle after the query regardless of whether the driver supports it.
    unsafe {
        if D3DKMTOpenAdapterFromLuid(&mut opened).0 < 0 {
            return None;
        }
        let mut address = D3DKMT_ADAPTERADDRESS::default();
        let mut query = D3DKMT_QUERYADAPTERINFO {
            hAdapter: opened.hAdapter,
            Type: KMTQAITYPE_ADAPTERADDRESS,
            pPrivateDriverData: ptr::from_mut(&mut address).cast(),
            PrivateDriverDataSize: size_of::<D3DKMT_ADAPTERADDRESS>() as u32,
        };
        let status = D3DKMTQueryAdapterInfo(&mut query);
        let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER {
            hAdapter: opened.hAdapter,
        });
        if status.0 < 0
            || address.BusNumber > 255
            || address.DeviceNumber > 31
            || address.FunctionNumber > 7
        {
            return None;
        }
        Some(format!(
            "{:02x}:{:02x}.{:x}",
            address.BusNumber, address.DeviceNumber, address.FunctionNumber
        ))
    }
}

fn enumerate() -> windows::core::Result<Vec<Adapter>> {
    // ORT's DML device_id is precisely the index passed to IDXGIFactory::EnumAdapters.
    // Keep the unfiltered ordinal even if software or non-D3D12 devices are skipped.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut devices = Vec::new();
    let mut name_counts = HashMap::<String, usize>::new();
    for ordinal in 0.. {
        let adapter = match unsafe { factory.EnumAdapters(ordinal) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(error),
        };
        let desc = unsafe { adapter.cast::<IDXGIAdapter1>()?.GetDesc1()? };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        // D3D12 accepts a null output pointer for a feature-level capability check.
        if unsafe {
            D3D12CreateDevice::<_, ID3D12Device>(&adapter, D3D_FEATURE_LEVEL_11_0, ptr::null_mut())
        }
        .is_err()
        {
            continue;
        }
        let name = wide(&desc.Description);
        let pci = pci_address(desc.AdapterLuid);
        let id = device_path(desc.AdapterLuid).unwrap_or_else(|| {
            let hardware = format!(
                "hw:{:x}:{:x}:{:x}:{:x}",
                desc.VendorId, desc.DeviceId, desc.SubSysId, desc.Revision
            );
            match &pci {
                Some(address) => format!("{hardware}@{address}"),
                None => hardware,
            }
        });
        let boot_luid = (desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart);
        *name_counts.entry(name.clone()).or_default() += 1;
        devices.push((
            Adapter {
                ordinal,
                id,
                label: name.clone(),
                name,
                pci,
            },
            boot_luid,
        ));
    }
    let mut id_counts = HashMap::<String, usize>::new();
    for (d, _) in &devices {
        *id_counts.entry(d.id.clone()).or_default() += 1;
    }
    Ok(devices
        .into_iter()
        .map(|(mut d, (high, low))| {
            if id_counts[&d.id] > 1 {
                // Identical cards without distinct PnP/PCI identities can only be
                // disambiguated for this boot. After a reboot ask for a fresh choice.
                d.id.push_str(&format!("@luid:{high:08x}{low:08x}"));
            }
            if name_counts[&d.name] > 1 {
                d.label = match &d.pci {
                    Some(address) => format!("{} · PCI {address}", d.name),
                    None => format!("{} · DXGI {}", d.name, d.ordinal),
                };
            }
            d
        })
        .collect())
}
