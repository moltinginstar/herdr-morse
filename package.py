#!/usr/bin/env python3
"""Stage prebuilt helpers under prebuilt/ so installs need no Rust toolchain.

    python3 package.py macos-universal=PATH linux-aarch64=PATH linux-x86_64=PATH

Each PATH must be a release herdr-morse built from the current source. The
source hash is written to prebuilt/SOURCE.sha256; build.sh only uses a prebuilt
helper while that hash still matches, so a stale binary is never installed.
"""
import argparse
from pathlib import Path
import shutil
import subprocess

ROOT = Path(__file__).resolve().parent
# Expected executable header per platform: Mach-O universal, or ELF e_machine.
FORMATS = {
    "macos-universal": lambda b: b[:4] == bytes.fromhex("cafebabe"),
    "linux-aarch64": lambda b: b[:4] == b"\x7fELF" and b[18:20] == (0xB7).to_bytes(2, "little"),
    "linux-x86_64": lambda b: b[:4] == b"\x7fELF" and b[18:20] == (0x3E).to_bytes(2, "little"),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binaries", nargs="+", metavar="PLATFORM=PATH")
    args = parser.parse_args()
    staged = {}
    for item in args.binaries:
        platform, _, path = item.partition("=")
        if platform not in FORMATS or not path:
            parser.error(f"expected one of {', '.join(FORMATS)}=PATH, got {item}")
        binary = Path(path)
        if not binary.is_file() or not FORMATS[platform](binary.read_bytes()[:20]):
            parser.error(f"{binary} is not a {platform} executable")
        staged[platform] = binary
    # One hash covers every staged binary, so a partial restage would vouch for stale ones.
    if missing := sorted(set(FORMATS) - set(staged)):
        parser.error(f"stage every platform together; missing {', '.join(missing)}")
    source = subprocess.run(["sh", "build.sh", "--source-hash"], cwd=ROOT, check=True,
                            capture_output=True, text=True).stdout.strip()
    for platform, binary in staged.items():
        target = ROOT / "prebuilt" / platform / "herdr-morse"
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(binary, target)
        target.chmod(0o755)
        print(f"{platform}: {target.relative_to(ROOT)}")
    (ROOT / "prebuilt/SOURCE.sha256").write_text(source + "\n")
    print(f"source: {source}")


if __name__ == "__main__":
    main()
