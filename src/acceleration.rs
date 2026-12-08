use serde::{Deserialize, Serialize};
use std::sync::{Mutex, Once, OnceLock};

#[path = "dxgi.rs"]
mod dxgi;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevicePreference {
    #[default]
    Auto,
    Cpu,
    Vulkan {
        id: String,
        label: String,
    },
    #[serde(rename = "directml", alias = "direct_ml")]
    DirectMl {
        id: String,
        label: String,
    },
}

impl DevicePreference {
    pub fn label(&self) -> &str {
        match self {
            Self::Auto => "Автоматически",
            Self::Cpu => "CPU",
            Self::Vulkan { label, .. } | Self::DirectMl { label, .. } => label,
        }
    }

    pub(super) fn resolve(&self) -> Result<Option<&'static Device>, String> {
        install_logging();
        match self {
            Self::Auto => Ok(devices().first()),
            Self::Cpu => Ok(None),
            Self::DirectMl { .. } => {
                Err("Для Whisper выберите видеокарту Vulkan, CPU или автоматический режим.".into())
            }
            Self::Vulkan { id, label } => devices()
                .iter()
                .find(|d| d.id == *id)
                .map(Some)
                .ok_or_else(|| {
                    format!(
                        "Видеокарта «{label}» недоступна. Выберите другое устройство в настройках."
                    )
                }),
        }
    }

    pub(super) fn resolve_parakeet(&self) -> Result<Option<(u32, String)>, String> {
        if *self == Self::Cpu {
            return Ok(None);
        }
        // A factory describes the adapter ordering at the time it was created.
        // Obtain a fresh snapshot before passing an ordinal to ONNX Runtime.
        let list = match dxgi::refresh() {
            Ok(list) => list,
            Err(_) if *self == Self::Auto => return Ok(None),
            Err(error) => return Err(error),
        };
        self.parakeet_adapter(&list)
            .map(|device| device.map(|d| (d.ordinal, d.label.clone())))
    }

    fn parakeet_adapter<'a>(
        &self,
        list: &'a [dxgi::Adapter],
    ) -> Result<Option<&'a dxgi::Adapter>, String> {
        match self {
            Self::Cpu => Ok(None),
            Self::Auto => Ok(list.first()),
            Self::DirectMl { id, label } => list.iter().find(|d| &d.id == id).map(Some).ok_or_else(|| {
                format!("Видеокарта DirectML «{label}» недоступна. Выберите устройство в настройках.")
            }),
            Self::Vulkan { id, label } => {
                let name = label.split(" · ").next().unwrap_or(label);
                let mut matches = list.iter().filter(|d| {
                    if !d.name.eq_ignore_ascii_case(name) {
                        return false;
                    }
                    if let Some(address) = id.strip_prefix("pci:0000:") {
                        d.pci.as_deref() == Some(address)
                    } else {
                        id.strip_prefix("name:").is_some_and(|s| s.strip_suffix("#1") == Some(name))
                    }
                });
                match (matches.next(), matches.next()) {
                    (Some(device), None) => Ok(Some(device)),
                    _ => Err(format!("Не удалось сопоставить «{label}» с устройством DirectML. Выберите видеокарту для Parakeet в настройках.")),
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Cpu,
    Vulkan,
    DirectMl,
}

pub struct AccelerationStatus {
    pub gpu_supported: bool,
    pub devices: Option<Vec<DevicePreference>>,
    pub backend: Option<Backend>,
    pub detail: String,
}

pub(super) struct Device {
    pub name: String,
    id: String,
    pub whisper_index: i32,
    #[cfg(feature = "vulkan")]
    backend_name: String,
}

static DEVICES: OnceLock<Vec<Device>> = OnceLock::new();
static STATUS: Mutex<Option<(&'static str, Option<Backend>, String)>> = Mutex::new(None);

pub fn acceleration_status(model_id: &str, preference: &DevicePreference) -> AccelerationStatus {
    let parakeet = super::model(model_id).is_ok_and(|m| m.is_parakeet());
    let dxgi = if parakeet { dxgi::snapshot() } else { None };
    let devices = if parakeet {
        dxgi.as_ref().map(|result| match result {
            Ok(list) => list
                .iter()
                .map(|d| DevicePreference::DirectMl {
                    id: d.id.clone(),
                    label: d.label.clone(),
                })
                .collect(),
            Err(_) => Vec::new(),
        })
    } else {
        DEVICES.get().map(|list| {
            list.iter()
                .map(|d| DevicePreference::Vulkan {
                    id: d.id.clone(),
                    label: d.name.clone(),
                })
                .collect()
        })
    };
    let last = STATUS.try_lock().ok().and_then(|guard| {
        guard
            .as_ref()
            .filter(|(id, _, _)| *id == model_id)
            .map(|(_, backend, text)| (*backend, text.clone()))
    });
    let (backend, detail) = last.unwrap_or_else(|| {
        if parakeet {
            let detail = if *preference == DevicePreference::Cpu {
                "Для Parakeet выбран CPU.".into()
            } else {
                match dxgi.as_ref() {
                    None => {
                        "Устройство DirectML определится при открытии настроек или запуске модели."
                            .into()
                    }
                    Some(Err(error)) => error.clone(),
                    Some(Ok(list)) => match preference.parakeet_adapter(list) {
                        Ok(Some(d)) => format!(
                            "Для Parakeet выбрана {}. DirectML будет проверен при распознавании.",
                            d.label
                        ),
                        Ok(None) => "Видеокарты DirectML не найдены. Доступен CPU.".into(),
                        Err(error) => error,
                    },
                }
            };
            return (None, detail);
        }
        let detail = if matches!(preference, DevicePreference::DirectMl { .. }) {
            "Для Whisper выберите видеокарту Vulkan, CPU или автоматический режим."
        } else if let DevicePreference::Vulkan { id, .. } = preference
            && (!cfg!(feature = "vulkan")
                || DEVICES
                    .get()
                    .is_some_and(|ds| ds.iter().all(|d| &d.id != id)))
        {
            "Сохранённая видеокарта недоступна. Выберите другое устройство."
        } else if matches!(preference, DevicePreference::Cpu) {
            "Выбран CPU. Модель загрузится при распознавании."
        } else if !cfg!(feature = "vulkan") {
            "Whisper собран для CPU. Для работы на видеокарте нужна сборка с Vulkan."
        } else if DEVICES.get().is_some_and(Vec::is_empty) {
            "Доступных устройств Vulkan не найдено"
        } else if let Some(device) = DEVICES.get().and_then(|list| match preference {
            DevicePreference::Auto => list.first(),
            DevicePreference::Vulkan { id, .. } => list.iter().find(|d| d.id == *id),
            _ => None,
        }) {
            return (None, format!("Для Whisper доступен Vulkan · {}", device.name));
        } else {
            "Сборка с Vulkan. Устройство определится при загрузке модели."
        };
        (None, detail.into())
    });
    AccelerationStatus {
        gpu_supported: parakeet || cfg!(feature = "vulkan"),
        devices,
        backend,
        detail,
    }
}

pub(super) fn report(id: &'static str, backend: Option<Backend>, detail: impl Into<String>) {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, backend, detail.into()));
}

pub fn clear_device_status() {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn request_device_inventory(model_id: &str) {
    if super::model(model_id).is_ok_and(|m| m.is_parakeet()) {
        dxgi::request();
        return;
    }
    static START: Once = Once::new();
    START.call_once(|| {
        if cfg!(feature = "vulkan") {
            let _ = std::thread::Builder::new()
                .name("vulkan-devices".into())
                .spawn(devices);
        } else {
            devices();
        }
    });
}

pub(super) fn devices() -> &'static [Device] {
    DEVICES.get_or_init(|| {
        install_logging();
        #[cfg(feature = "vulkan")]
        {
            vulkan::enumerate()
        }
        #[cfg(not(feature = "vulkan"))]
        {
            Vec::new()
        }
    })
}

fn install_logging() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        #[cfg(feature = "vulkan")]
        vulkan::install_logging();
        #[cfg(not(feature = "vulkan"))]
        whisper_rs::install_logging_hooks();
    });
}

pub(super) fn create_state(
    context: &whisper_rs::WhisperContext,
    device: Option<&Device>,
) -> Result<whisper_rs::WhisperState, String> {
    #[cfg(feature = "vulkan")]
    if let Some(gpu) = device {
        return vulkan::create_state(context, gpu);
    }
    let _ = device;
    context
        .create_state()
        .map_err(|e| format!("Не удалось создать распознаватель: {e}"))
}

#[cfg(feature = "vulkan")]
mod vulkan {
    use super::Device;
    use std::cell::Cell;
    use std::ffi::{CStr, c_char, c_void};
    use whisper_rs::{WhisperContext, WhisperState, whisper_rs_sys as sys};

    pub(super) fn install_logging() {
        // SAFETY: this process-wide callback never retains user data, allocates,
        // or emits log messages. Install before any Whisper or ggml operation.
        unsafe { whisper_rs::set_log_callback(Some(observe), std::ptr::null_mut()) };
    }

    pub(super) fn enumerate() -> Vec<Device> {
        let mut result = Vec::new();
        let mut occurrences = std::collections::HashMap::<String, usize>::new();
        let mut whisper_index = 0;
        // SAFETY: the static registry owns its devices and their NUL-terminated
        // names for the process lifetime. Only access indices returned by it.
        unsafe {
            for index in 0..sys::ggml_backend_dev_count() {
                let device = sys::ggml_backend_dev_get(index);
                let kind = sys::ggml_backend_dev_type(device);
                if kind != sys::ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_GPU
                    && kind != sys::ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_IGPU
                {
                    continue;
                }
                let backend = CStr::from_ptr(sys::ggml_backend_dev_name(device)).to_string_lossy();
                if vulkan_number(backend.as_bytes()).is_some() {
                    let name = CStr::from_ptr(sys::ggml_backend_dev_description(device))
                        .to_string_lossy()
                        .into_owned();
                    let mut props = std::mem::MaybeUninit::<sys::ggml_backend_dev_props>::zeroed();
                    sys::ggml_backend_dev_get_props(device, props.as_mut_ptr());
                    let pci = props.assume_init().device_id;
                    let address = (!pci.is_null()).then(|| CStr::from_ptr(pci).to_string_lossy());
                    // Some drivers omit PCI addresses. Number only adapters with
                    // the same description so unrelated GPUs may be reordered.
                    let (id, name) = match address.filter(|s| !s.is_empty()) {
                        Some(address) => {
                            (format!("pci:{address}"), format!("{name} · PCI {address}"))
                        }
                        None => {
                            let n = occurrences.entry(name.clone()).or_default();
                            *n += 1;
                            (format!("name:{name}#{n}"), format!("{name} · №{n}"))
                        }
                    };
                    let integrated = kind == sys::ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_IGPU;
                    result.push((integrated, Device {
                        name,
                        id,
                        whisper_index,
                        backend_name: backend.into_owned(),
                    }));
                }
                whisper_index += 1;
            }
        }
        // Prefer discrete GPUs in automatic mode, retaining Whisper's original ordinals.
        result.sort_by_key(|(integrated, _)| *integrated);
        result.into_iter().map(|(_, device)| device).collect()
    }

    fn vulkan_number(name: &[u8]) -> Option<u32> {
        std::str::from_utf8(name.strip_prefix(b"Vulkan")?)
            .ok()?
            .parse()
            .ok()
    }

    // The backend initializer bundled with whisper-rs 0.16 logs its selection immediately
    // before dev_init, and reports failure if dev_init returns null. Observe
    // only that synchronous scope. Debug output can also contain dictated text.
    #[derive(Clone, Copy)]
    enum Selection {
        Idle,
        Waiting,
        Chosen(u32),
        Failed,
    }
    thread_local! { static SELECTION: Cell<Selection> = const { Cell::new(Selection::Idle) }; }

    unsafe extern "C" fn observe(_: sys::ggml_log_level, message: *const c_char, _: *mut c_void) {
        if message.is_null() {
            return;
        }
        let _ = SELECTION.try_with(|selection| {
            if matches!(selection.get(), Selection::Idle) {
                return;
            }
            // SAFETY: ggml supplies a valid C string for the duration of this call.
            let bytes = unsafe { CStr::from_ptr(message) }.to_bytes();
            let Some(line) = bytes.strip_prefix(b"whisper_backend_init_gpu: ") else {
                return;
            };
            if let Some(index) = line
                .strip_prefix(b"using ")
                .and_then(|s| s.strip_suffix(b" backend\n"))
                .and_then(vulkan_number)
            {
                selection.set(Selection::Chosen(index));
            } else if line.starts_with(b"failed to initialize ")
                || line.starts_with(b"no GPU found")
            {
                selection.set(Selection::Failed);
            }
        });
    }

    pub(super) fn create_state(
        context: &WhisperContext,
        device: &Device,
    ) -> Result<WhisperState, String> {
        SELECTION.set(Selection::Waiting);
        let state = context.create_state();
        let selected = SELECTION.replace(Selection::Idle);
        let state = state.map_err(|e| format!("Ошибка инициализации Vulkan: {e}"))?;
        match selected {
            Selection::Chosen(index)
                if vulkan_number(device.backend_name.as_bytes()) == Some(index) =>
            {
                Ok(state)
            }
            _ => Err("Whisper не подтвердил инициализацию выбранного устройства Vulkan".into()),
        }
    }
}
