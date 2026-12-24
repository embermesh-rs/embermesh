#!/usr/bin/env python3
"""Check that every firmware image of a release reports the version of the release's tag.

    python3 -I .github/scripts/check-image-versions.py <tag> <file or directory>...

Reads the version out of the finished files, as a node would show it, so an image that was built
without the tag (EM_RELEASE_TAG, see embermesh/src/version.rs) or for another one is never released.
A directory stands for the images in it; other files there (licences, archives) are left out.

 - nRF images (.uf2, -ota.zip, .hex, .elf) hold the text "EmberMesh <tag>".
 - ESP32-S3 images (-merged.bin, .bin, .ota) hold the tag without its "v" in the app descriptor, and
   a .ota holds the tag in its header too.

An "EmberMesh v..." text with another version is an error in every image. Exit status 1 if a file
reports another version or none, and if there is no image at all.
"""
import io
import os
import re
import sys
import zipfile

TAG_RE = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?")
# What embermesh/src/version.rs puts in every image (FIRMWARE_VERSION). A NUL ends it there, so the
# text after it in the image never adds a digit.
TEXT_RE = re.compile(rb"EmberMesh (v[0-9]+(?:\.[0-9]+)*(?:-rc\.[0-9]+)?)")

UF2_MAGICS = (0x0A324655, 0x9E5D5157, 0x0AB16F30)
# embermesh/src/ota_image.rs.
OTA_MAGIC, OTA_HEADER_LEN, OTA_VERSION = b"EMBEROTA", 160, slice(44, 60)
# esp_app_desc_t, at the start of an app image's first segment.
DESC_MAGIC, DESC_AT, DESC_VERSION = 0xABCD5432, 0x20, slice(16, 48)
# The partition table of a merged image, and its first app slot (type app, subtype ota_0).
TABLE_AT, TABLE_LEN, ENTRY_LEN, ENTRY_MAGIC, OTA_0 = 0x8000, 0xC00, 32, b"\xaa\x50", b"\x00\x10"


def u32(data: bytes, at: int) -> int:
    if at < 0 or at + 4 > len(data):
        raise ValueError("the file is too short")
    return int.from_bytes(data[at : at + 4], "little")


def text(field: bytes) -> str:
    """The text of a NUL-padded field."""
    return field.split(b"\0", 1)[0].decode("ascii", "replace")


def joined(chunks: dict[int, bytes]) -> bytes:
    """The memory that `chunks` (address: bytes) fill, with a line break in each gap, so that no
    text is read across one."""
    out, end = [], None
    for at in sorted(chunks):
        if end is not None and at != end:
            out.append(b"\n")
        out.append(chunks[at])
        end = at + len(chunks[at])
    return b"".join(out)


def uf2(data: bytes) -> bytes:
    if not data or len(data) % 512:
        raise ValueError("not a UF2 file")
    chunks = {}
    for at in range(0, len(data), 512):
        block = data[at : at + 512]
        size = u32(block, 16)
        if (u32(block, 0), u32(block, 4), u32(block, 508)) != UF2_MAGICS or size > 476:
            raise ValueError(f"UF2 block {at // 512} is damaged")
        chunks[u32(block, 12)] = block[32 : 32 + size]
    return joined(chunks)


def intel_hex(data: bytes) -> bytes:
    chunks, base = {}, 0
    for number, line in enumerate(data.decode("ascii").split(), 1):
        record = bytes.fromhex(line[1:]) if line.startswith(":") else b""
        if len(record) < 5 or len(record) != record[0] + 5 or sum(record) % 256:
            raise ValueError(f"line {number} is not an Intel HEX record")
        kind, body = record[3], record[4:-1]
        if kind == 0:
            chunks[base + int.from_bytes(record[1:3], "big")] = body
        elif kind in (2, 4):
            base = int.from_bytes(body, "big") << (4 if kind == 2 else 16)
    return joined(chunks)


def dfu_zip(data: bytes) -> bytes:
    with zipfile.ZipFile(io.BytesIO(data)) as package:
        names = [n for n in package.namelist() if n.endswith(".bin")]
        if len(names) != 1:
            raise ValueError(f"{len(names)} .bin files in the package, not one")
        return package.read(names[0])


def app_version(app: bytes) -> str:
    """The version in the app descriptor of an ESP32-S3 app image."""
    if u32(app, DESC_AT) != DESC_MAGIC:
        raise ValueError("no app descriptor")
    return text(app[DESC_AT:][DESC_VERSION])


def merged_app(data: bytes) -> bytes:
    """The app in the first app slot of a merged flash image."""
    table = data[TABLE_AT : TABLE_AT + TABLE_LEN]
    for at in range(0, len(table), ENTRY_LEN):
        entry = table[at : at + ENTRY_LEN]
        if entry[:2] != ENTRY_MAGIC:
            break
        if entry[2:4] == OTA_0:
            return data[u32(entry, 4) :]
    raise ValueError("no app slot in the partition table")


def versions(name: str, data: bytes) -> dict[str, str]:
    """Every version that the image `name` holds, as a tag, by where it was read."""
    found = {}
    if name.endswith(".uf2"):
        image = uf2(data)
    elif name.endswith("-ota.zip"):
        image = dfu_zip(data)
    elif name.endswith(".hex"):
        image = intel_hex(data)
    elif name.endswith(".elf"):
        image = data
    elif name.endswith(".ota"):
        if data[: len(OTA_MAGIC)] != OTA_MAGIC:
            raise ValueError("not an OTA package")
        found["OTA header"] = text(data[OTA_VERSION])
        image = data[OTA_HEADER_LEN:]
        found["app descriptor"] = "v" + app_version(image)
    else:
        image = merged_app(data) if name.endswith("-merged.bin") else data
        found["app descriptor"] = "v" + app_version(image)
    for n, hit in enumerate(TEXT_RE.finditer(image), 1):
        found[f"text {n}"] = hit[1].decode("ascii")
    if not found:
        raise ValueError("holds no EmberMesh version")
    return found


def is_image(name: str) -> bool:
    return name.endswith((".uf2", "-ota.zip", ".hex", ".elf", ".ota", ".bin"))


def main(argv: list[str]) -> int:
    if len(argv) < 3:
        print(__doc__, file=sys.stderr)
        return 2
    tag, files = argv[1], []
    if not TAG_RE.fullmatch(tag):
        print(f"::error::{tag} is not a release tag")
        return 1
    for path in argv[2:]:
        if os.path.isdir(path):
            files += [os.path.join(path, n) for n in sorted(os.listdir(path)) if is_image(n)]
        else:
            files.append(path)
    if not files:
        print("::error::no firmware image to check")
        return 1
    bad = 0
    for path in files:
        try:
            if not is_image(path):
                raise ValueError("not a firmware image")
            with open(path, "rb") as f:
                found = versions(os.path.basename(path), f.read())
            wrong = [f"{where}: {said}" for where, said in found.items() if said != tag]
            if wrong:
                raise ValueError(f"does not report {tag} ({', '.join(wrong)})")
        except (ValueError, OSError, zipfile.BadZipFile) as e:
            print(f"::error::{path}: {e}")
            bad += 1
        else:
            print(f"ok {path}: {tag} ({', '.join(found)})")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
