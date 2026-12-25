"""Move files on the PC to the Windows Recycle Bin.

IFileOperation with a progress sink: before each file Windows says whether the file can really be recycled.
A disk without a Recycle Bin (flash drive, network folder) would otherwise delete the file for good and silently,
so such a delete is aborted and reported instead.
"""
import ctypes
import os
import threading
from ctypes import HRESULT, POINTER, byref, c_int, c_uint32, c_void_p, c_wchar_p

import comtypes
from comtypes import COMMETHOD, GUID, IUnknown

_CLSID_FILE_OPERATION = GUID("{3ad05575-8857-4850-9277-11b85bdb8e09}")
_IID_SHELL_ITEM = GUID("{43826d1e-e718-42ee-bc55-a1e261c37bfe}")
_FOF_SILENT, _FOF_NOCONFIRMATION, _FOF_ALLOWUNDO = 0x4, 0x10, 0x40
_FOF_NOCONFIRMMKDIR, _FOF_NOERRORUI = 0x200, 0x400
_FOFX_RECYCLEONDELETE, _FOFX_ADDUNDORECORD = 0x80000, 0x20000000
_FLAGS = (_FOF_SILENT | _FOF_NOCONFIRMATION | _FOF_ALLOWUNDO | _FOF_NOCONFIRMMKDIR | _FOF_NOERRORUI
          | _FOFX_RECYCLEONDELETE | _FOFX_ADDUNDORECORD)
_TSF_DELETE_RECYCLE_IF_POSSIBLE = 0x80
_E_ABORT = -2147467260  # 0x80004004
# sharing violation, lock violation, COPYENGINE_E_SHARING_VIOLATION_SRC
_IN_USE = (0x80070020, 0x80070021, 0x80270027)

NO_BIN = "на этом диске нет корзины Windows, файл не тронут"


def _m(name, *args):
    return COMMETHOD([], HRESULT, name, *[(["in"], t) for t in args])


class IFileOperationProgressSink(IUnknown):
    _iid_ = GUID("{04b0f1a7-9490-44bc-96e1-4296a31252e2}")
    _methods_ = [
        _m("StartOperations"),
        _m("FinishOperations", c_int),
        _m("PreRenameItem", c_uint32, c_void_p, c_wchar_p),
        _m("PostRenameItem", c_uint32, c_void_p, c_wchar_p, c_int, c_void_p),
        _m("PreMoveItem", c_uint32, c_void_p, c_void_p, c_wchar_p),
        _m("PostMoveItem", c_uint32, c_void_p, c_void_p, c_wchar_p, c_int, c_void_p),
        _m("PreCopyItem", c_uint32, c_void_p, c_void_p, c_wchar_p),
        _m("PostCopyItem", c_uint32, c_void_p, c_void_p, c_wchar_p, c_int, c_void_p),
        _m("PreDeleteItem", c_uint32, c_void_p),
        _m("PostDeleteItem", c_uint32, c_void_p, c_int, c_void_p),
        _m("PreNewItem", c_uint32, c_void_p, c_wchar_p),
        _m("PostNewItem", c_uint32, c_void_p, c_wchar_p, c_wchar_p, c_uint32, c_int, c_void_p),
        _m("UpdateProgress", c_uint32, c_uint32),
        _m("ResetTimer"),
        _m("PauseTimer"),
        _m("ResumeTimer"),
    ]


class IFileOperation(IUnknown):
    _iid_ = GUID("{947aab5f-0a5c-4c13-b4d6-4bf7836fc9f8}")
    _methods_ = [
        _m("Advise", POINTER(IFileOperationProgressSink), POINTER(c_uint32)),
        _m("Unadvise", c_uint32),
        _m("SetOperationFlags", c_uint32),
        _m("SetProgressMessage", c_wchar_p),
        _m("SetProgressDialog", c_void_p),
        _m("SetProperties", c_void_p),
        _m("SetOwnerWindow", c_void_p),
        _m("ApplyPropertiesToItem", c_void_p),
        _m("ApplyPropertiesToItems", c_void_p),
        _m("RenameItem", c_void_p, c_wchar_p, c_void_p),
        _m("RenameItems", c_void_p, c_wchar_p),
        _m("MoveItem", c_void_p, c_void_p, c_wchar_p, c_void_p),
        _m("MoveItems", c_void_p, c_void_p),
        _m("CopyItem", c_void_p, c_void_p, c_wchar_p, c_void_p),
        _m("CopyItems", c_void_p, c_void_p),
        _m("DeleteItem", POINTER(IUnknown), c_void_p),
        _m("DeleteItems", c_void_p),
        _m("NewItem", c_void_p, c_uint32, c_wchar_p, c_wchar_p, c_void_p),
        _m("PerformOperations"),
        _m("GetAnyOperationsAborted", POINTER(c_int)),
    ]


class _Sink(comtypes.COMObject):
    _com_interfaces_ = [IFileOperationProgressSink]

    def __init__(self):
        super().__init__()
        self.no_bin = False
        self.hr = 0

    def IFileOperationProgressSink_PreDeleteItem(self, this, flags, item):
        if flags & _TSF_DELETE_RECYCLE_IF_POSSIBLE:
            return 0
        self.no_bin = True
        return _E_ABORT

    def IFileOperationProgressSink_PostDeleteItem(self, this, flags, item, hr, created):
        self.hr = hr
        return 0


def _ok(self, this, *args):
    return 0


for _name in ("StartOperations", "FinishOperations", "PreRenameItem", "PostRenameItem", "PreMoveItem", "PostMoveItem",
              "PreCopyItem", "PostCopyItem", "PreNewItem", "PostNewItem", "UpdateProgress", "ResetTimer", "PauseTimer",
              "ResumeTimer"):
    setattr(_Sink, "IFileOperationProgressSink_" + _name, _ok)


def _recycle(path):
    create = ctypes.WinDLL("shell32").SHCreateItemFromParsingName
    create.argtypes = [c_wchar_p, c_void_p, POINTER(GUID), POINTER(POINTER(IUnknown))]
    item = POINTER(IUnknown)()
    if create(path, None, byref(_IID_SHELL_ITEM), byref(item)) < 0:
        raise OSError("файл не найден")
    op = comtypes.CoCreateInstance(_CLSID_FILE_OPERATION, IFileOperation, comtypes.CLSCTX_INPROC_SERVER)
    op.SetOperationFlags(_FLAGS)
    sink = _Sink()
    cookie = c_uint32()
    op.Advise(sink.QueryInterface(IFileOperationProgressSink), byref(cookie))
    try:
        op.DeleteItem(item, None)
        try:
            op.PerformOperations()
        except comtypes.COMError as e:
            if not sink.no_bin:
                raise OSError(e.text or hex(e.hresult & 0xFFFFFFFF))
    finally:
        op.Unadvise(cookie)
    if sink.no_bin:
        raise OSError(NO_BIN)
    if os.path.exists(path):
        raise OSError("файл занят другой программой" if sink.hr & 0xFFFFFFFF in _IN_USE or not sink.hr
                      else f"Windows не удалила файл ({sink.hr & 0xFFFFFFFF:#x})")


def recycle(path):
    """Put the file into the Recycle Bin. Raises OSError and leaves the file alone if that is impossible."""
    err = []

    def run():  # the shell wants an STA, the server threads are MTA
        comtypes.CoInitializeEx(comtypes.COINIT_APARTMENTTHREADED)
        try:
            _recycle(os.path.normpath(path))
        except Exception as e:
            err.append(e)
        finally:
            comtypes.CoUninitialize()

    t = threading.Thread(target=run)
    t.start()
    t.join()
    if err:
        raise err[0] if isinstance(err[0], OSError) else OSError(str(err[0]))
