"""Thin wrapper over Windows Portable Devices (MTP) COM API via comtypes."""
import ctypes
from ctypes import byref, c_ulong, c_wchar_p, POINTER
import datetime
import threading

import comtypes
import comtypes.client as cc
from comtypes import GUID

api = cc.GetModule("portabledeviceapi.dll")
types = cc.GetModule("portabledevicetypes.dll")

STGM_READ = 0
_free = ctypes.windll.ole32.CoTaskMemFree
_free.argtypes = [ctypes.c_void_p]
_free.restype = None


def _key(mod, fmtid, pid):
    k = mod._tagpropertykey()
    k.fmtid = GUID(fmtid)
    k.pid = pid
    return k


OBJ = "{EF6B490D-5CD8-437A-AFFC-DA8B60EE4A3C}"
CLIENT = "{204D9F0C-2292-4080-9F42-40664E70F859}"
KEYS = {
    "parent": 3, "name": 4, "puid": 5, "format": 6, "ctype": 7,
    "size": 11, "orig_name": 12, "created": 18, "modified": 19,
}
TK = {n: _key(api, OBJ, p) for n, p in KEYS.items()}
RES_DEFAULT = _key(api, "{E81E79BE-34F0-41BF-B53F-F1A06AE87842}", 0)
RES_THUMB = _key(api, "{C7C407BA-98FA-46B5-9960-23FEC124CFDE}", 0)

CT_FOLDER = GUID("{27E2E392-A111-48E0-AB0C-E17705A05F85}")
CT_FUNC = GUID("{99ED0160-17FF-4C44-9D98-1D7A6F941921}")
CT_IMAGE = GUID("{EF2107D5-A52A-4243-A26B-62D4176D7603}")
CT_VIDEO = GUID("{9261B03C-3D78-4519-85E3-02C5E1F50BB9}")

VT_DATE = 7
VT_FILETIME = 64
VT_LPWSTR = 31


def _ole_date(d):
    return datetime.datetime(1899, 12, 30) + datetime.timedelta(days=d)


def list_devices():
    """Return [(pnp_id, friendly_name)]."""
    mgr = cc.CreateObject(api.PortableDeviceManager, interface=api.IPortableDeviceManager)
    mgr.RefreshDeviceList()
    count = c_ulong(0)
    raw = mgr._IPortableDeviceManager__com_GetDevices
    raw(None, byref(count))
    if not count.value:
        return []
    arr = (c_wchar_p * count.value)()
    raw(arr, byref(count))
    out = []
    for i in range(count.value):
        pnp = arr[i]
        n = c_ulong(0)
        fn = mgr._IPortableDeviceManager__com_GetDeviceFriendlyName
        try:
            fn(pnp, None, byref(n))
            buf = (ctypes.c_ushort * n.value)()
            fn(pnp, buf, byref(n))
            name = ctypes.wstring_at(ctypes.addressof(buf))
        except Exception:
            name = pnp
        out.append((pnp, name))
    return out


class Device:
    """One opened MTP device. All COM calls are serialized with a lock;
    each thread that uses it must have called comtypes.CoInitialize (we use MTA)."""

    def __init__(self, pnp_id, name=""):
        self.pnp_id = pnp_id
        self.name = name
        self.lock = threading.RLock()
        self.dev = cc.CreateObject(api.PortableDevice, interface=api.IPortableDevice)
        info = cc.CreateObject(types.PortableDeviceValues, interface=api.IPortableDeviceValues)
        info.SetStringValue(byref(_key(api, CLIENT, 2)), "PhoneGallery")
        info.SetUnsignedIntegerValue(byref(_key(api, CLIENT, 3)), 1)
        info.SetUnsignedIntegerValue(byref(_key(api, CLIENT, 4)), 0)
        info.SetUnsignedIntegerValue(byref(_key(api, CLIENT, 5)), 0)
        self.dev.Open(pnp_id, info)
        self.content = self.dev.Content()
        self.props = self.content.Properties()
        self.res = self.content.Transfer()
        self.keycol = cc.CreateObject(types.PortableDeviceKeyCollection,
                                      interface=api.IPortableDeviceKeyCollection)
        for n in KEYS:
            self.keycol.Add(byref(TK[n]))

    def close(self):
        try:
            self.dev.Close()
        except Exception:
            pass

    # ---- enumeration -------------------------------------------------
    def children(self, parent_id):
        with self.lock:
            enum = self.content.EnumObjects(0, parent_id, None)
            raw = enum._IEnumPortableDeviceObjectIDs__com_Next
            ids = []
            while True:
                arr = (ctypes.c_void_p * 128)()
                fetched = c_ulong(0)
                raw(128, ctypes.cast(arr, POINTER(c_wchar_p)), byref(fetched))
                for i in range(fetched.value):
                    ids.append(ctypes.wstring_at(arr[i]))
                    _free(arr[i])
                if fetched.value < 128:
                    break
            return ids

    def info(self, obj_id):
        with self.lock:
            vals = self.props.GetValues(obj_id, self.keycol)
        d = {"id": obj_id}

        def s(n):
            try:
                return vals.GetStringValue(byref(TK[n]))
            except Exception:
                return None
        d["name"] = s("orig_name") or s("name")
        d["puid"] = s("puid")
        try:
            d["size"] = vals.GetUnsignedLargeIntegerValue(byref(TK["size"]))
        except Exception:
            d["size"] = None
        try:
            d["ctype"] = vals.GetGuidValue(byref(TK["ctype"]))
        except Exception:
            d["ctype"] = None
        d["modified"] = self._date(vals, "modified") or self._date(vals, "created")
        return d

    def _date(self, vals, n):
        try:
            pv = vals.GetValue(byref(TK[n]))
        except Exception:
            return None
        u = getattr(pv, pv._fields_[4][0])
        try:
            if pv.vt == VT_DATE:
                return _ole_date(u.date)
            if pv.vt == VT_FILETIME:
                ft = u.filetime
                v = (ft.dwHighDateTime << 32) | ft.dwLowDateTime
                return datetime.datetime(1601, 1, 1) + datetime.timedelta(microseconds=v / 10)
            if pv.vt == VT_LPWSTR and u.pwszVal:
                txt = u.pwszVal
                for fmt in ("%Y/%m/%d:%H:%M:%S", "%Y%m%dT%H%M%S"):
                    try:
                        return datetime.datetime.strptime(txt[:19], fmt)
                    except ValueError:
                        pass
        except Exception:
            return None
        return None

    # ---- changes -----------------------------------------------------
    def rename(self, obj_id, name):
        """Rename a file on the phone; the object id stays the same."""
        vals = cc.CreateObject(types.PortableDeviceValues, interface=api.IPortableDeviceValues)
        vals.SetStringValue(byref(TK["orig_name"]), name)
        with self.lock:
            self.props.SetValues(obj_id, vals)
        # a refused property is reported inside the results, not as an error: ask the phone what it has now
        if self.info(obj_id)["name"] != name:
            raise OSError("телефон не дал переименовать файл")

    def delete(self, obj_id):
        """Delete a file on the phone for good (MTP itself has no trash)."""
        ids = cc.CreateObject(types.PortableDevicePropVariantCollection,
                              interface=api.IPortableDevicePropVariantCollection)
        add = ids._IPortableDevicePropVariantCollection__com_Add
        pv = add.argtypes[0]._type_()
        pv.vt = VT_LPWSTR
        getattr(pv, pv._fields_[4][0]).pwszVal = obj_id
        add(byref(pv))
        with self.lock:
            # S_FALSE (some objects were not deleted) is not raised by comtypes
            hr = self.content._IPortableDeviceContent__com_Delete(0, ids, None)
        if hr:
            raise OSError("телефон не дал удалить файл")

    # ---- data ----------------------------------------------------------
    def open_stream(self, obj_id, thumb=False):
        with self.lock:
            bufsize = c_ulong(0)
            raw = self.res._IPortableDeviceResources__com_GetStream
            stream = POINTER(api.IStream)()
            raw(obj_id, byref(RES_THUMB if thumb else RES_DEFAULT), STGM_READ, byref(bufsize), byref(stream))
        return stream, max(bufsize.value, 256 * 1024)

    def read_chunks(self, obj_id, thumb=False, chunk=None):
        stream, opt = self.open_stream(obj_id, thumb)
        size = chunk or max(opt, 1024 * 1024)
        buf = (ctypes.c_ubyte * size)()
        raw = stream._ISequentialStream__com_RemoteRead
        while True:
            got = c_ulong(0)
            with self.lock:
                raw(buf, size, byref(got))
            if got.value == 0:
                break
            yield bytes(buf[:got.value]) if got.value < size else bytes(buf)
        del stream

    def read_all(self, obj_id, thumb=False):
        return b"".join(self.read_chunks(obj_id, thumb))
