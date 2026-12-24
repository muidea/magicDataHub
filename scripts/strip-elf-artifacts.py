#!/usr/bin/env python3
"""Strip ELF debug/symbol sections while preserving GNU Build-ID and DuckDB footers.

- Regular ELF executables: archive debug sections via `objcopy --only-keep-debug`
  (when `--symbols-dir` is set) and run `strip --strip-all` (keeps SHF_ALLOC
  sections such as `.dynsym` and `.note.gnu.build-id`).
- DuckDB extensions (`*.duckdb_extension`): split the trailing metadata/signature
  footer (after exact ELF64 end offset), archive debug sections, run
  `strip --strip-unneeded`, re-append the exact footer bytes, and verify both
  the trailing footer and Build-ID remain intact.
"""

from __future__ import annotations

import argparse
import os
import re
import struct
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import List, Optional, Tuple


ELF_MAGIC = b"\x7fELF"
ELFCLASS64 = 2
SHT_NOBITS = 8
BUILD_ID_RE = re.compile(r"Build ID:\s*([0-9a-fA-F]+)")


def run_cmd(cmd: List[str]) -> str:
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if proc.returncode != 0:
        raise RuntimeError(
            f"command failed ({proc.returncode}): {' '.join(cmd)}\n"
            f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
        )
    return proc.stdout


def parse_elf64_end(data: bytes) -> int:
    if len(data) < 64 or data[:4] != ELF_MAGIC:
        raise ValueError("not an ELF file")
    ei_class = data[4]
    ei_data = data[5]
    if ei_class != ELFCLASS64:
        raise ValueError(f"unsupported ELF class: {ei_class}")
    endian = "<" if ei_data == 1 else ">"

    e_phoff, e_shoff = struct.unpack_from(endian + "QQ", data, 32)
    e_phentsize, e_phnum, e_shentsize, e_shnum = struct.unpack_from(endian + "HHHH", data, 54)

    elf_end = 64
    if e_phoff and e_phnum:
        elf_end = max(elf_end, e_phoff + e_phentsize * e_phnum)
        for i in range(e_phnum):
            off = e_phoff + i * e_phentsize
            p_offset, _, _, p_filesz = struct.unpack_from(endian + "QQQQ", data, off + 8)
            elf_end = max(elf_end, p_offset + p_filesz)

    if e_shoff and e_shnum:
        elf_end = max(elf_end, e_shoff + e_shentsize * e_shnum)
        for i in range(e_shnum):
            off = e_shoff + i * e_shentsize
            sh_type = struct.unpack_from(endian + "I", data, off + 4)[0]
            sh_offset, sh_size = struct.unpack_from(endian + "QQ", data, off + 24)
            if sh_type != SHT_NOBITS:
                elf_end = max(elf_end, sh_offset + sh_size)

    if elf_end > len(data):
        raise ValueError(f"computed ELF end {elf_end} exceeds file length {len(data)}")
    return elf_end


def read_build_id(path: Path) -> Optional[str]:
    out = run_cmd(["readelf", "-n", str(path)])
    m = BUILD_ID_RE.search(out)
    return m.group(1).lower() if m else None


def archive_debug_symbols(
    elf_path: Path,
    source_name: str,
    build_id: Optional[str],
    symbols_dir: Path,
) -> Optional[str]:
    if not build_id or len(build_id) < 4:
        return None
    rel_path = Path(".build-id") / build_id[:2] / f"{build_id[2:]}.debug"
    dest = symbols_dir / rel_path
    dest.parent.mkdir(parents=True, exist_ok=True)
    run_cmd(["objcopy", "--only-keep-debug", str(elf_path), str(dest)])
    manifest = symbols_dir / "symbols.manifest"
    with manifest.open("a", encoding="utf-8") as fp:
        fp.write(f"{source_name} {build_id} {rel_path.as_posix()}\n")
    return rel_path.as_posix()


def strip_one(
    src: Path,
    dst: Path,
    symbols_dir: Optional[Path],
) -> Tuple[int, int, Optional[str], int]:
    is_ext = src.name.endswith(".duckdb_extension")
    raw = src.read_bytes()
    orig_size = len(raw)
    orig_mode = src.stat().st_mode & 0o7777
    elf_end = parse_elf64_end(raw)
    trailing = raw[elf_end:]

    if is_ext:
        if not trailing or b"duckdb_signature" not in trailing:
            raise ValueError(
                f"{src}: expected DuckDB extension footer with duckdb_signature "
                f"(elf_end={elf_end}, file_size={orig_size}, trailing={len(trailing)})"
            )

    with tempfile.TemporaryDirectory(prefix="strip_elf_") as tmp:
        tmp_elf = Path(tmp) / src.name
        tmp_elf.write_bytes(raw[:elf_end])

        build_id_before = read_build_id(tmp_elf)
        if symbols_dir is not None:
            archive_debug_symbols(tmp_elf, src.name, build_id_before, symbols_dir)

        strip_flag = "--strip-unneeded" if is_ext else "--strip-all"
        run_cmd(["strip", strip_flag, str(tmp_elf)])

        build_id_after = read_build_id(tmp_elf)
        if build_id_before and build_id_after != build_id_before:
            raise RuntimeError(
                f"{src}: Build-ID changed during strip ({build_id_before} -> {build_id_after})"
            )

        stripped_payload = tmp_elf.read_bytes()
        final_bytes = stripped_payload + trailing if is_ext else stripped_payload
        if is_ext and not final_bytes.endswith(trailing):
            raise RuntimeError(f"{src}: DuckDB footer verification failed")

        dst.parent.mkdir(parents=True, exist_ok=True)
        tmp_out = dst.with_name(f".{dst.name}.strip_tmp.{os.getpid()}")
        try:
            tmp_out.write_bytes(final_bytes)
            os.chmod(tmp_out, orig_mode)
            os.replace(tmp_out, dst)
        finally:
            if tmp_out.exists():
                tmp_out.unlink()

        return orig_size, len(final_bytes), build_id_after, len(trailing)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--symbols-dir", type=Path, default=None, help="Archive Build-ID .debug files here")
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--in-place", action="store_true", help="Replace input files in place")
    group.add_argument("--output-dir", type=Path, default=None, help="Write stripped files to this directory")
    group.add_argument("--output", type=Path, default=None, help="Write single stripped file to this exact path")
    parser.add_argument("files", nargs="+", type=Path, help="ELF binaries or .duckdb_extension files")
    args = parser.parse_args()

    if args.output is not None and len(args.files) != 1:
        parser.error("--output requires exactly one input file")

    if args.symbols_dir is not None:
        args.symbols_dir.mkdir(parents=True, exist_ok=True)

    total_before = 0
    total_after = 0
    for src in args.files:
        if not src.exists():
            print(f"[SKIP] {src} (not found)", file=sys.stderr)
            continue
        if args.output is not None:
            dst = args.output
        elif args.in_place:
            dst = src
        else:
            dst = args.output_dir / src.name
        before, after, build_id, footer_len = strip_one(src, dst, args.symbols_dir)
        total_before += before
        total_after += after
        saved = before - after
        footer_note = f" footer={footer_len}B" if footer_len else ""
        print(
            f"[STRIP] {src.name:40s} {before/1048576:6.2f}MB -> {after/1048576:6.2f}MB "
            f"(saved {saved/1048576:6.2f}MB) build-id={build_id or 'none'}{footer_note}"
        )

    print(
        f"[TOTAL] {total_before/1048576:.2f}MB -> {total_after/1048576:.2f}MB "
        f"(saved {(total_before - total_after)/1048576:.2f}MB)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
