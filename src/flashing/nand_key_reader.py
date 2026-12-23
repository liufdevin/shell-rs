import base64
import ctypes
import fcntl
import os

BLOCK = 4096
SECBLK_READ = 0x5614
KEY_NAME = b"szbaijie_key"
PATHS = [
    "/dev/mtd2",
    "/dev/by-name/bootloader",
    "/dev/nand0p1",
    "/dev/nanda",
    "/dev/ubiblock0_0",
]


class SecblkOp(ctypes.Structure):
    _fields_ = [
        ("item", ctypes.c_int),
        ("buf", ctypes.c_void_p),
        ("len", ctypes.c_uint),
    ]


def emit(marker, data):
    print(marker)
    text = base64.b64encode(data).decode("ascii")
    for start in range(0, len(text), 76):
        print(text[start : start + 76])


def read_item(fd, item):
    buffer = ctypes.create_string_buffer(BLOCK)
    op = SecblkOp(item, ctypes.addressof(buffer), BLOCK)
    fcntl.ioctl(fd, SECBLK_READ, ctypes.addressof(op))
    return buffer.raw


def key_index(map_block):
    if not any(map_block) or all(value == 0xFF for value in map_block):
        return None
    entries = map_block[: BLOCK - 8].split(b"\0")
    index = 1
    for entry in entries:
        if not entry:
            break
        name, separator, _ = entry.partition(b":")
        if separator and name == KEY_NAME:
            return index
        index += 1
    return None


last_error = "no_device"
for path in PATHS:
    if not os.path.exists(path):
        continue
    try:
        fd = os.open(path, os.O_RDONLY)
    except OSError as error:
        last_error = "open:" + str(error.errno)
        continue
    obj = None
    error_text = None
    try:
        map_block = read_item(fd, 0)
        slot = key_index(map_block)
        if slot is not None:
            try:
                obj = read_item(fd, slot)
            except OSError as error:
                error_text = "item:" + str(error.errno)
    except OSError as error:
        last_error = "ioctl:" + str(error.errno)
        os.close(fd)
        continue
    os.close(fd)
    print("NAND_DEV:" + path)
    emit("==NMAP_B64==", map_block)
    if obj is not None:
        emit("==NOBJ_B64==", obj)
    if error_text is not None:
        print("NAND_ERR:" + error_text)
    print("==NAND_END==")
    raise SystemExit(0)

print("NAND_ERR:" + last_error)
print("==NAND_END==")
