# SPDX-License-Identifier: MPL-2.0
"""Resources of a Windows program, by the functions of Windows for them."""

import ctypes
from ctypes import wintypes

ENGLISH = 0x409
AS_DATA = 0x2 | 0x20  # Read as a file; nothing in it runs.

_pointer = ctypes.c_void_p


def _function(name, result, *arguments):
    function = getattr(ctypes.WinDLL("kernel32", use_last_error=True), name)
    function.restype, function.argtypes = result, arguments
    return function


def _check(result):
    if not result:
        raise ctypes.WinError(ctypes.get_last_error())
    return result


def update(program, resources):
    """Add (type, id, bytes) resources, or replace the ones that are there."""
    begin = _function("BeginUpdateResourceW", _pointer, wintypes.LPCWSTR, wintypes.BOOL)
    put = _function(
        "UpdateResourceW",
        wintypes.BOOL,
        *(_pointer, _pointer, _pointer, wintypes.WORD, ctypes.c_char_p, wintypes.DWORD),
    )
    end = _function("EndUpdateResourceW", wintypes.BOOL, _pointer, wintypes.BOOL)
    handle = _check(begin(str(program), False))
    for kind, number, data in resources:
        _check(put(handle, kind, number, ENGLISH, data, len(data)))
    _check(end(handle, False))


def read(program, kind, number):
    """The bytes of one resource, or None."""
    load = _function("LoadLibraryExW", _pointer, wintypes.LPCWSTR, _pointer, wintypes.DWORD)
    find = _function("FindResourceW", _pointer, _pointer, _pointer, _pointer)
    size = _function("SizeofResource", wintypes.DWORD, _pointer, _pointer)
    get = _function("LoadResource", _pointer, _pointer, _pointer)
    lock = _function("LockResource", _pointer, _pointer)
    free = _function("FreeLibrary", wintypes.BOOL, _pointer)
    module = _check(load(str(program), None, AS_DATA))
    try:
        found = find(module, number, kind)
        if not found:
            return None
        return ctypes.string_at(_check(lock(_check(get(module, found)))), size(module, found))
    finally:
        free(module)
