//! Read-only Windows MMDevice playback endpoint discovery for the Settings menu.
//! The endpoint ID is opaque, persisted locally only to select the same device;
//! names are labels, never used as identifiers. No audio streams are opened.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use windows::{
    core::PWSTR,
    Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Foundation::RPC_E_CHANGED_MODE,
        Media::Audio::{
            eConsole, eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
            DEVICE_STATE_ACTIVE,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
            StructuredStorage::{PropVariantClear, PropVariantToStringAlloc, PROPVARIANT},
            CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
        },
    },
};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct RenderDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}
impl fmt::Debug for RenderDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderDevice")
            .field("name", &self.name)
            .field("is_default", &self.is_default)
            .finish_non_exhaustive()
    }
}

struct Apartment(bool);
impl Apartment {
    fn new() -> Result<Self> {
        // A task worker may already be initialized for COM on a different
        // apartment model. Only balance a successful initialization ourselves.
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result == RPC_E_CHANGED_MODE {
            return Ok(Self(false));
        }
        result.ok()?;
        Ok(Self(true))
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct ComString(PWSTR);
impl ComString {
    fn text(&self) -> Result<String> {
        if self.0 .0.is_null() {
            anyhow::bail!("missing endpoint property");
        }
        // SAFETY: strings are allocator-owned, documented null-terminated COM
        // return values, copied before this guard frees the pointer.
        Ok(unsafe { self.0.to_string()? })
    }
}
impl Drop for ComString {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 .0.cast())) };
        }
    }
}
struct Property(PROPVARIANT);
impl Drop for Property {
    fn drop(&mut self) {
        unsafe {
            let _ = PropVariantClear(&mut self.0);
        }
    }
}

fn endpoint_id(device: &IMMDevice) -> Result<String> {
    let owned = ComString(unsafe { device.GetId()? });
    let text = owned.text()?;
    anyhow::ensure!(
        !text.is_empty() && text.len() <= 2048 && !text.contains(['\0', '\r', '\n']),
        "invalid endpoint identifier"
    );
    Ok(text)
}
fn friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: COM apartment is active, property store is read-only and both
    // allocations are wrapped in guards before any fallible operation.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let property = Property(unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?);
    let name = ComString(unsafe { PropVariantToStringAlloc(&property.0) }.ok()?);
    sanitize_label(&name.text().ok()?)
}
fn sanitize_label(name: &str) -> Option<String> {
    let result: String = name.chars().filter(|c| !c.is_control()).take(120).collect();
    let result = result.trim();
    (!result.is_empty()).then(|| result.to_owned())
}

/// Synchronous active eRender enumeration. Call from a background worker; do
/// not display IDs. The UI supplies a separate None = Windows default option.
pub fn enumerate_render_devices() -> Result<Vec<RenderDevice>> {
    let _apartment = Apartment::new().context("initialize audio discovery")?;
    // SAFETY: COM apartment initialized on this thread. Smart pointers own
    // all returned interfaces and release them before apartment shutdown.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .context("create Windows audio device enumerator")?;
    let default = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .ok()
        .and_then(|device| endpoint_id(&device).ok());
    let collection = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
        .context("list active Windows playback endpoints")?;
    let count = unsafe { collection.GetCount() }?.min(128);
    let mut devices = Vec::new();
    for index in 0..count {
        let Ok(device) = (unsafe { collection.Item(index) }) else {
            continue;
        };
        let Ok(id) = endpoint_id(&device) else {
            continue;
        };
        let is_default = default.as_ref() == Some(&id);
        let name = friendly_name(&device).unwrap_or_else(|| "Playback device".into());
        devices.push(RenderDevice {
            id,
            name,
            is_default,
        });
    }
    label_devices(&mut devices);
    Ok(devices)
}

fn label_devices(devices: &mut Vec<RenderDevice>) {
    // A buggy provider can report an endpoint twice. Preserve one stable row
    // per opaque ID, consistent with the playback mixer, before label numbering.
    devices.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then_with(|| b.is_default.cmp(&a.is_default))
            .then_with(|| a.name.cmp(&b.name))
    });
    devices.dedup_by(|a, b| a.id == b.id);
    // Stable ordering, even with multiple identical hardware adapters. Identity
    // remains the opaque endpoint ID; only duplicate visible labels are numbered.
    devices.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut index = 0;
    while index < devices.len() {
        let name = devices[index].name.to_lowercase();
        let mut end = index + 1;
        while end < devices.len() && devices[end].name.to_lowercase() == name {
            end += 1;
        }
        if end - index > 1 {
            for (offset, device) in devices[index..end].iter_mut().enumerate() {
                device.name = format!("{} ({})", device.name, offset + 1);
            }
        }
        index = end;
    }
    devices.sort_by_key(|d| !d.is_default);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_endpoint_id_is_listed_only_once() {
        let mut devices = vec![
            RenderDevice {
                id: "same-id".into(),
                name: "Fixture speakers".into(),
                is_default: false,
            },
            RenderDevice {
                id: "same-id".into(),
                name: "Fixture speakers".into(),
                is_default: true,
            },
        ];
        label_devices(&mut devices);
        assert_eq!(devices.len(), 1);
        assert!(devices[0].is_default);
        assert_eq!(devices[0].name, "Fixture speakers");
    }
    #[test]
    fn labels_do_not_leak_ids_and_disambiguate_duplicates() {
        let mut devices = vec![
            RenderDevice {
                id: "private-b".into(),
                name: "Speakers".into(),
                is_default: false,
            },
            RenderDevice {
                id: "private-a".into(),
                name: "Speakers".into(),
                is_default: true,
            },
        ];
        label_devices(&mut devices);
        assert!(devices[0].is_default);
        assert_ne!(devices[0].name, devices[1].name);
        assert!(!format!("{devices:?}").contains("private-"));
        assert_eq!(
            sanitize_label("  Speaker\n\0  ").as_deref(),
            Some("Speaker")
        );
    }
}
