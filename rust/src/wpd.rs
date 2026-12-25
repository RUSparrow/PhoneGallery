//! Thin wrapper over Windows Portable Devices (MTP) COM API.
//! All threads that touch it must call `com_init()` (multithreaded apartment).

use std::cell::Cell;
use std::sync::Mutex;

use chrono::NaiveDateTime;
use windows::core::{Interface, GUID, HSTRING, PROPVARIANT, PWSTR};
use windows::Win32::Devices::PortableDevices::*;
use windows::Win32::Foundation::{FILETIME, S_OK};
use windows::Win32::System::Com::StructuredStorage::{PropVariantChangeType, PropVariantToFileTime, PROPVAR_CHANGE_FLAGS};
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::{PSTF_UTC, VT_LPWSTR};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

thread_local! { static COM: Cell<bool> = const { Cell::new(false) }; }

pub fn com_init() {
    COM.with(|c| {
        if !c.get() {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            c.set(true);
        }
    });
}

const OBJ: GUID = GUID::from_u128(0xEF6B490D_5CD8_437A_AFFC_DA8B60EE4A3C);
const CLIENT: GUID = GUID::from_u128(0x204D9F0C_2292_4080_9F42_40664E70F859);
const fn key(fmtid: GUID, pid: u32) -> PROPERTYKEY {
    PROPERTYKEY { fmtid, pid }
}
const K_NAME: PROPERTYKEY = key(OBJ, 4);
const K_CTYPE: PROPERTYKEY = key(OBJ, 7);
const K_SIZE: PROPERTYKEY = key(OBJ, 11);
const K_ORIG_NAME: PROPERTYKEY = key(OBJ, 12);
const K_CREATED: PROPERTYKEY = key(OBJ, 18);
const K_MODIFIED: PROPERTYKEY = key(OBJ, 19);
const RES_DEFAULT: PROPERTYKEY = key(GUID::from_u128(0xE81E79BE_34F0_41BF_B53F_F1A06AE87842), 0);
const RES_THUMB: PROPERTYKEY = key(GUID::from_u128(0xC7C407BA_98FA_46B5_9960_23FEC124CFDE), 0);

pub const CT_FOLDER: GUID = GUID::from_u128(0x27E2E392_A111_48E0_AB0C_E17705A05F85);
pub const CT_FUNC: GUID = GUID::from_u128(0x99ED0160_17FF_4C44_9D98_1D7A6F941921);
pub const CT_IMAGE: GUID = GUID::from_u128(0xEF2107D5_A52A_4243_A26B_62D4176D7603);
pub const CT_VIDEO: GUID = GUID::from_u128(0x9261B03C_3D78_4519_85E3_02C5E1F50BB9);

pub type Res<T> = Result<T, String>;

fn e<E: std::fmt::Display>(x: E) -> String {
    x.to_string()
}

unsafe fn take_pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const _));
    s
}

/// [(pnp_id, friendly_name)]
pub fn list_devices() -> Res<Vec<(String, String)>> {
    com_init();
    unsafe {
        let mgr: IPortableDeviceManager =
            CoCreateInstance(&PortableDeviceManager, None, CLSCTX_INPROC_SERVER).map_err(e)?;
        let _ = mgr.RefreshDeviceList();
        let mut n = 0u32;
        mgr.GetDevices(std::ptr::null_mut(), &mut n).map_err(e)?;
        if n == 0 {
            return Ok(vec![]);
        }
        let mut ids = vec![PWSTR::null(); n as usize];
        mgr.GetDevices(ids.as_mut_ptr(), &mut n).map_err(e)?;
        let mut out = Vec::new();
        for p in ids.into_iter().take(n as usize) {
            let pnp = take_pwstr(p);
            let h = HSTRING::from(pnp.as_str());
            let mut len = 0u32;
            let name = if mgr.GetDeviceFriendlyName(&h, PWSTR::null(), &mut len).is_ok() && len > 0 {
                let mut buf = vec![0u16; len as usize];
                match mgr.GetDeviceFriendlyName(&h, PWSTR(buf.as_mut_ptr()), &mut len) {
                    Ok(()) => String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())]),
                    Err(_) => pnp.clone(),
                }
            } else {
                pnp.clone()
            };
            out.push((pnp, name));
        }
        Ok(out)
    }
}

pub struct Info {
    pub name: String,
    pub size: u64,
    pub ctype: Option<GUID>,
    pub modified: Option<NaiveDateTime>,
}

struct Inner {
    dev: IPortableDevice,
    content: IPortableDeviceContent,
    props: IPortableDeviceProperties,
    res: IPortableDeviceResources,
    keys: IPortableDeviceKeyCollection,
}

/// One opened MTP device. COM calls are serialized with a mutex.
pub struct Device {
    pub pnp_id: String,
    inner: Mutex<Inner>,
}

// The device is created with the free-threaded marshaler class and used only from MTA threads.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

pub struct Stream<'a> {
    dev: &'a Device,
    stream: IStream,
    buf: Vec<u8>,
}

impl<'a> Stream<'a> {
    /// Next chunk; empty slice at the end.
    pub fn next_chunk(&mut self) -> Res<&[u8]> {
        let mut got = 0u32;
        let hr = {
            let _g = self.dev.inner.lock().unwrap();
            unsafe { self.stream.Read(self.buf.as_mut_ptr() as *mut _, self.buf.len() as u32, Some(&mut got)) }
        };
        if hr.is_err() {
            return Err(hr.message().to_string());
        }
        Ok(&self.buf[..got as usize])
    }
}

impl Device {
    pub fn open(pnp_id: &str) -> Res<Device> {
        com_init();
        unsafe {
            let dev: IPortableDevice = CoCreateInstance(&PortableDeviceFTM, None, CLSCTX_INPROC_SERVER).map_err(e)?;
            let info: IPortableDeviceValues =
                CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER).map_err(e)?;
            info.SetStringValue(&key(CLIENT, 2), &HSTRING::from("PhoneGallery")).map_err(e)?;
            info.SetUnsignedIntegerValue(&key(CLIENT, 3), 2).map_err(e)?;
            info.SetUnsignedIntegerValue(&key(CLIENT, 4), 0).map_err(e)?;
            info.SetUnsignedIntegerValue(&key(CLIENT, 5), 0).map_err(e)?;
            dev.Open(&HSTRING::from(pnp_id), &info).map_err(e)?;
            let content = dev.Content().map_err(e)?;
            let props = content.Properties().map_err(e)?;
            let res = content.Transfer().map_err(e)?;
            let keys: IPortableDeviceKeyCollection =
                CoCreateInstance(&PortableDeviceKeyCollection, None, CLSCTX_INPROC_SERVER).map_err(e)?;
            for k in [K_NAME, K_CTYPE, K_SIZE, K_ORIG_NAME, K_CREATED, K_MODIFIED] {
                keys.Add(&k).map_err(e)?;
            }
            Ok(Device { pnp_id: pnp_id.to_string(), inner: Mutex::new(Inner { dev, content, props, res, keys }) })
        }
    }

    pub fn close(&self) {
        let g = self.inner.lock().unwrap();
        unsafe {
            let _ = g.dev.Close();
        }
    }

    pub fn children(&self, parent: &str) -> Res<Vec<String>> {
        let g = self.inner.lock().unwrap();
        unsafe {
            let en = g.content.EnumObjects(0, &HSTRING::from(parent), None).map_err(e)?;
            let mut ids = Vec::new();
            loop {
                let mut arr = [PWSTR::null(); 128];
                let mut fetched = 0u32;
                let hr = en.Next(&mut arr, &mut fetched);
                for p in arr.iter().take(fetched as usize) {
                    ids.push(take_pwstr(*p));
                }
                if hr.is_err() {
                    return Err(hr.message().to_string());
                }
                if fetched < 128 {
                    break;
                }
            }
            Ok(ids)
        }
    }

    pub fn info(&self, obj: &str) -> Res<Info> {
        let vals = {
            let g = self.inner.lock().unwrap();
            unsafe { g.props.GetValues(&HSTRING::from(obj), &g.keys).map_err(e)? }
        };
        unsafe {
            let s = |k: &PROPERTYKEY| vals.GetStringValue(k).ok().map(|p| take_pwstr(p)).filter(|s| !s.is_empty());
            let name = s(&K_ORIG_NAME).or_else(|| s(&K_NAME)).unwrap_or_default();
            let size = vals.GetUnsignedLargeIntegerValue(&K_SIZE).unwrap_or(0);
            let ctype = vals.GetGuidValue(&K_CTYPE).ok();
            let modified = date(&vals, &K_MODIFIED).or_else(|| date(&vals, &K_CREATED));
            Ok(Info { name, size, ctype, modified })
        }
    }

    /// Rename a file on the phone; the object id stays the same.
    pub fn rename(&self, obj: &str, name: &str) -> Res<()> {
        {
            let g = self.inner.lock().unwrap();
            unsafe {
                let vals: IPortableDeviceValues =
                    CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER).map_err(e)?;
                vals.SetStringValue(&K_ORIG_NAME, &HSTRING::from(name)).map_err(e)?;
                g.props.SetValues(&HSTRING::from(obj), &vals).map_err(e)?;
            }
        }
        // a refused property is reported inside the results, not as an error: ask the phone what it has now
        if self.info(obj)?.name != name {
            return Err("телефон не дал переименовать файл".into());
        }
        Ok(())
    }

    /// Delete a file on the phone for good (MTP itself has no trash).
    pub fn delete(&self, obj: &str) -> Res<()> {
        let g = self.inner.lock().unwrap();
        unsafe {
            let ids: IPortableDevicePropVariantCollection =
                CoCreateInstance(&PortableDevicePropVariantCollection, None, CLSCTX_INPROC_SERVER).map_err(e)?;
            // PROPVARIANT::from(&str) makes a BSTR, WPD only takes LPWSTR
            let mut id = PROPVARIANT::default();
            PropVariantChangeType(&mut id, &PROPVARIANT::from(obj), PROPVAR_CHANGE_FLAGS(0), VT_LPWSTR).map_err(e)?;
            ids.Add(&id).map_err(e)?;
            // through the vtable: S_FALSE (some objects were not deleted) would look like success otherwise
            let hr = (Interface::vtable(&g.content).Delete)(
                Interface::as_raw(&g.content),
                PORTABLE_DEVICE_DELETE_NO_RECURSION.0 as u32,
                Interface::as_raw(&ids),
                std::ptr::null_mut(),
            );
            if hr != S_OK {
                return Err(if hr.is_err() { hr.message().to_string() } else { "телефон не дал удалить файл".into() });
            }
        }
        Ok(())
    }

    pub fn open_stream(&self, obj: &str, thumb: bool) -> Res<Stream<'_>> {
        let g = self.inner.lock().unwrap();
        let mut opt = 0u32;
        let mut st: Option<IStream> = None;
        unsafe {
            g.res
                .GetStream(&HSTRING::from(obj), if thumb { &RES_THUMB } else { &RES_DEFAULT }, 0, &mut opt, &mut st)
                .map_err(e)?;
        }
        let stream = st.ok_or("no stream")?;
        let size = (opt as usize).max(1024 * 1024);
        Ok(Stream { dev: self, stream, buf: vec![0u8; size] })
    }

    pub fn read_all(&self, obj: &str, thumb: bool) -> Res<Vec<u8>> {
        let mut s = self.open_stream(obj, thumb)?;
        let mut out = Vec::new();
        loop {
            let ch = s.next_chunk()?;
            if ch.is_empty() {
                break;
            }
            out.extend_from_slice(ch);
        }
        Ok(out)
    }
}

unsafe fn date(vals: &IPortableDeviceValues, k: &PROPERTYKEY) -> Option<NaiveDateTime> {
    if let Ok(p) = vals.GetStringValue(k) {
        let t = take_pwstr(p);
        let t = t.get(..19).unwrap_or(&t);
        for f in ["%Y/%m/%d:%H:%M:%S", "%Y%m%dT%H%M%S"] {
            if let Ok(d) = NaiveDateTime::parse_from_str(t, f) {
                return Some(d);
            }
        }
    }
    let pv = vals.GetValue(k).ok()?;
    let ft: FILETIME = PropVariantToFileTime(&pv, PSTF_UTC).ok()?;
    let v = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
    if v == 0 {
        return None;
    }
    let secs = (v / 10_000_000) as i64 - 11_644_473_600;
    chrono::DateTime::from_timestamp(secs, 0).map(|d| d.naive_utc())
}
