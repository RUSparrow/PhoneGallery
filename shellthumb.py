"""Thumbnails of files on the PC, made by the Windows shell (the same ones Explorer shows).

Covers every format Explorer can preview, applies EXIF rotation and needs neither Pillow nor ffmpeg.
IShellItemImageFactory gives an HBITMAP, GDI+ saves it as JPEG.
"""
import ctypes
import os
import threading
import uuid
from ctypes import POINTER, byref, c_int, c_uint32, c_void_p, c_wchar_p


class _GUID(ctypes.Structure):
    _fields_ = [("b", ctypes.c_ubyte * 16)]

    def __init__(self, s):
        super().__init__((ctypes.c_ubyte * 16)(*uuid.UUID(s).bytes_le))


class _SIZE(ctypes.Structure):
    _fields_ = [("cx", ctypes.c_long), ("cy", ctypes.c_long)]


class _GdiplusStartupInput(ctypes.Structure):
    _fields_ = [("version", c_uint32), ("callback", c_void_p), ("no_thread", c_int), ("no_codecs", c_int)]


_IID_IMAGE_FACTORY = "bcc18b79-ba16-442f-80c4-8a59c30c463b"
_CLSID_JPEG = "557cf401-1a04-11d3-9a73-0000f81ef32e"
_COINIT_APARTMENTTHREADED = 2
_SIIGBF_THUMBNAILONLY = 8  # fail instead of returning the file type's icon

_lock = threading.Lock()
_gdiplus = None


def _gdip():
    global _gdiplus
    with _lock:
        if _gdiplus is None:
            g = ctypes.WinDLL("gdiplus")
            g.GdipCreateBitmapFromHBITMAP.argtypes = [c_void_p, c_void_p, POINTER(c_void_p)]
            g.GdipSaveImageToFile.argtypes = [c_void_p, c_wchar_p, c_void_p, c_void_p]
            g.GdipDisposeImage.argtypes = [c_void_p]
            token = c_void_p()
            if g.GdiplusStartup(byref(token), byref(_GdiplusStartupInput(1, None, 0, 0)), None):
                raise OSError("GdiplusStartup failed")
            _gdiplus = g
        return _gdiplus


def _save_jpeg(hbm, out):
    g = _gdip()
    img = c_void_p()
    if g.GdipCreateBitmapFromHBITMAP(hbm, None, byref(img)):
        return False
    try:
        return g.GdipSaveImageToFile(img, out, byref(_GUID(_CLSID_JPEG)), None) == 0
    finally:
        g.GdipDisposeImage(img)


def _make(path, out, size):
    shell32, gdi32 = ctypes.WinDLL("shell32"), ctypes.WinDLL("gdi32")
    create = shell32.SHCreateItemFromParsingName
    create.argtypes = [c_wchar_p, c_void_p, c_void_p, POINTER(c_void_p)]
    gdi32.DeleteObject.argtypes = [c_void_p]
    item = c_void_p()
    if create(path, None, byref(_GUID(_IID_IMAGE_FACTORY)), byref(item)) < 0:
        return False
    vtbl = ctypes.cast(ctypes.cast(item, POINTER(c_void_p))[0], POINTER(c_void_p))
    release = ctypes.WINFUNCTYPE(c_uint32, c_void_p)(vtbl[2])
    get_image = ctypes.WINFUNCTYPE(c_int, c_void_p, _SIZE, c_int, POINTER(c_void_p))(vtbl[3])
    try:
        hbm = c_void_p()
        if get_image(item, _SIZE(size, size), _SIIGBF_THUMBNAILONLY, byref(hbm)) < 0 or not hbm:
            return False
        try:
            return _save_jpeg(hbm, out)
        finally:
            gdi32.DeleteObject(hbm)
    finally:
        release(item)


def make_thumb(path, out, size=400):
    """Write a JPEG thumbnail of `path` to `out`. False when Windows has no preview for this file."""
    res = []

    def run():  # the shell wants an STA, the server threads are MTA
        ole32 = ctypes.WinDLL("ole32")
        ole32.CoInitializeEx(None, _COINIT_APARTMENTTHREADED)
        try:
            res.append(_make(path, out, size))
        except Exception:
            pass
        finally:
            ole32.CoUninitialize()

    t = threading.Thread(target=run)
    t.start()
    t.join()
    return bool(res and res[0]) and os.path.exists(out)
