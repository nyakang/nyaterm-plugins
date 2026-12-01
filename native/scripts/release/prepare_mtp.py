"""Build the pinned Unix MTP libraries and stage their relocatable shared runtime."""
from __future__ import annotations
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import urllib.request

ROOT = Path(__file__).resolve().parents[2]
SOURCES = (
    ("libusb-1.0.30", "https://github.com/libusb/libusb/releases/download/v1.0.30/libusb-1.0.30.tar.bz2", "fea36f34f9156400209595e300840767ab1a385ede1dc7ee893015aea9c6dbaf"),
    ("libmtp-1.1.23", "https://github.com/libmtp/libmtp/releases/download/v1.1.23/libmtp-1.1.23.tar.gz", "74a2b6e8cb4a0304e95b995496ea3ac644c29371649b892b856e22f12a0bdeed"),
)

def prefix(target):
    return Path(os.environ.get("NYATERM_MTP_DEPS_DIR", ROOT / "target" / "mtp-deps")) / target


def environment(target):
    env = os.environ.copy()
    if "windows" in target:
        return env
    root = prepare(target)
    env["PKG_CONFIG_PATH"] = str(root / "lib/pkgconfig")
    env["LD_LIBRARY_PATH"] = str(root / "lib") + os.pathsep + env.get("LD_LIBRARY_PATH", "")
    return env


def prepare(target):
    root = prefix(target)
    stamp = root / "SOURCE.json"
    expected = {"target": target, "sources": SOURCES}
    if stamp.exists() and json.loads(stamp.read_text()) == json.loads(json.dumps(expected)):
        return root
    if ("aarch64" in target) != (platform.machine().lower() in ("arm64", "aarch64")):
        raise RuntimeError("Build Unix MTP libraries on the target architecture")
    work = root / "build"
    work.mkdir(parents=True, exist_ok=True)
    root.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env["PKG_CONFIG_PATH"] = str(root / "lib/pkgconfig")
    env["LD_LIBRARY_PATH"] = str(root / "lib") + os.pathsep + env.get("LD_LIBRARY_PATH", "")
    for name, url, sha in SOURCES:
        archive = work / url.rsplit("/", 1)[1]
        if not archive.exists():
            with urllib.request.urlopen(url, timeout=60) as response, archive.open("wb") as output:
                shutil.copyfileobj(response, output)
        if hashlib.sha256(archive.read_bytes()).hexdigest() != sha:
            raise ValueError("MTP source checksum mismatch")
        with tarfile.open(archive) as source:
            if hasattr(tarfile, "data_filter"):
                source.extractall(work, filter="data")
            else:
                for member in source.getmembers():
                    path = (work / member.name).resolve()
                    if work.resolve() not in path.parents or not (member.isfile() or member.isdir()) or "\\" in member.name:
                        raise ValueError("Unsafe MTP source archive member")
                source.extractall(work)
        directory = work / name
        options = [str(directory / "configure"), "--prefix=" + str(root), "--disable-static", "--enable-shared"]
        if name.startswith("libusb"):
            if "linux" in target:
                options += ["--disable-udev"]
        else:
            options += ["--disable-mtpz", "--disable-doxygen", "--with-udev=" + str(root / "udev")]
        subprocess.run(options, cwd=directory, env=env, check=True)
        subprocess.run(["make", "-j4"], cwd=directory, env=env, check=True)
        subprocess.run(["make", "install"], cwd=directory, env=env, check=True)
        licenses = root / "licenses" / name
        licenses.mkdir(parents=True, exist_ok=True)
        for file in ("COPYING", "AUTHORS"):
            if (directory / file).exists():
                shutil.copy2(directory / file, licenses / file)
        # Distribute exact corresponding sources and the reproduction script.
        shutil.copy2(archive, licenses / archive.name)
    stamp.write_text(json.dumps(expected, indent=2) + "\n")
    return root


def stage(target, destination):
    if "windows" in target:
        return
    root = prepare(target)
    libraries = destination / "lib"
    libraries.mkdir()
    shutil.copytree(root / "licenses", destination / "licenses")
    shutil.copy2(root / "SOURCE.json", destination / "SOURCE.json")
    shutil.copy2(__file__, destination / "licenses" / "prepare_mtp.py")
    helper = destination / "nyaterm-mtp-helper"
    if "apple" in target:
        for name in ("libmtp.dylib", "libusb-1.0.dylib"):
            original = (root / "lib" / name).resolve()
            install_id = subprocess.check_output(["otool", "-D", str(original)], text=True).splitlines()[1].strip()
            shutil.copy2(original, libraries / Path(install_id).name)
        for binary in [helper, *libraries.iterdir()]:
            dependencies = subprocess.check_output(["otool", "-L", str(binary)], text=True).splitlines()[1:]
            if binary != helper:
                subprocess.run(["install_name_tool", "-id", "@loader_path/" + binary.name, str(binary)], check=True)
            for dependency in dependencies:
                old = dependency.strip().split(" (", 1)[0]
                if old.startswith(str(root)):
                    new = ("@executable_path/lib/" if binary == helper else "@loader_path/") + Path(old).name
                    subprocess.run(["install_name_tool", "-change", old, new, str(binary)], check=True)
    else:
        for pattern in ("libmtp.so.*", "libusb-1.0.so.*"):
            original = next((root / "lib").glob(pattern)).resolve()
            soname = subprocess.check_output(["patchelf", "--print-soname", str(original)], text=True).strip()
            shutil.copy2(original, libraries / soname)
        for binary in libraries.iterdir():
            subprocess.run(["patchelf", "--set-rpath", "$ORIGIN", str(binary)], check=True)
        subprocess.run(["patchelf", "--set-rpath", "$ORIGIN/lib", str(helper)], check=True)
        rules = root / "udev/rules.d/69-libmtp.rules"
        if rules.exists():
            shutil.copy2(rules, destination / "69-libmtp.rules")
