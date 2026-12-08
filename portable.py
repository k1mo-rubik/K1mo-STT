"""Package a Windows x64 release from clean runtime assets, never from a user profile."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
import zipfile


ROOT = Path(__file__).resolve().parent
MODEL_SHA = "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe"
FFMPEG_SHA = "2ce797a0f88d7f067180338fb227f7b1928ea727bd9a4d7a1d022f7c52af71a3"


def check_hash(path, expected):
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
            raise ValueError(f"Unexpected digest for {path.name}")


def add_rust_notices(archive):
    raw = subprocess.check_output([
        "cargo", "metadata", "--format-version=1", "--locked", "--features", "vulkan",
        "--filter-platform", "x86_64-pc-windows-msvc",
    ], cwd=ROOT)
    packages = json.loads(raw)["packages"]
    for package in packages:
        if not package["source"]:
            continue
        directory = Path(package["manifest_path"]).parent
        prefix = f"licenses/rust/{package['name']}-{package['version']}"
        archive.writestr(prefix + "/package.txt",
                         f"{package['name']} {package['version']}\n{package['license']}\n{package['repository']}\n")
        for item in directory.rglob("*"):
            if item.is_file() and item.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "OFL.")):
                archive.write(item, prefix + "/" + item.relative_to(directory).as_posix())


def build(args):
    model = args.assets / "ggml-base.bin"
    check_hash(model, MODEL_SHA)
    check_hash(args.ffmpeg / "ffmpeg.exe", FFMPEG_SHA)
    embedded = args.assets / "python"
    subprocess.run([str(embedded / "python.exe"), "-B", "-c",
                    "import sherpa_onnx, onnxruntime, kaldi_native_fbank; "
                    "assert 'DmlExecutionProvider' in onnxruntime.get_available_providers()"], check=True)
    args.output.parent.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(dir=args.output.parent) as temp:
        pending = Path(temp) / "release.zip"
        with zipfile.ZipFile(pending, "w", zipfile.ZIP_DEFLATED, compresslevel=5, strict_timestamps=False) as archive:
            archive.write(args.exe, "k1mo-stt.exe")
            version = tomllib.loads((ROOT / "Cargo.toml").read_text("utf-8"))["package"]["version"]
            archive.writestr("release.json", json.dumps({"version": version}))
            archive.writestr("portable.flag", "")
            archive.write(ROOT / "PORTABLE.txt", "START-HERE.txt")
            archive.write(model, "data/models/ggml-base.bin")
            archive.write(args.assets / "Whisper-LICENSE.txt", "licenses/Whisper-LICENSE.txt")
            for name in ["MSVCP140.dll", "VCRUNTIME140.dll", "VCRUNTIME140_1.dll"]:
                archive.write(args.crt / name, name)
            archive.write(Path(os.environ["SystemRoot"]) / "System32/vulkan-1.dll", "vulkan-1.dll")
            vk_notice = Path(os.environ["ProgramFiles(x86)"]) / "VulkanRT/VulkanRT-License.txt"
            archive.write(vk_notice, "licenses/VulkanRT-License.txt")
            archive.write(args.ffmpeg / "ffmpeg.exe", "ffmpeg.exe")
            for name in ["COPYING.GPLv3", "FFMPEG-NOTICE.txt"]:
                archive.write(args.ffmpeg / name, "licenses/ffmpeg/" + name)
            archive.write(args.assets / "ffmpeg-7.1.tar.xz", "licenses/ffmpeg/ffmpeg-7.1.tar.xz", zipfile.ZIP_STORED)
            archive.writestr("licenses/ffmpeg/buildconf.txt", subprocess.check_output(
                [str(args.ffmpeg / "ffmpeg.exe"), "-hide_banner", "-buildconf"], stderr=subprocess.STDOUT))
            for item in sorted(embedded.rglob("*")):
                rel = item.relative_to(embedded)
                if item.is_file() and "__pycache__" not in rel.parts and item.suffix != ".pyc":
                    if rel.parts[:3] in [("Lib", "site-packages", "Scripts"), ("Lib", "site-packages", "bin")]:
                        continue
                    archive.write(item, "python/" + rel.as_posix())
            add_rust_notices(archive)
        with zipfile.ZipFile(pending) as archive:
            bad = archive.testzip()
            if bad:
                raise ValueError(f"CRC failure: {bad}")
        os.replace(pending, args.output)


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--exe", type=Path, default=ROOT / "target/release/k1mo-stt.exe")
    p.add_argument("--assets", type=Path, default=ROOT / "target/portable-assets")
    p.add_argument("--ffmpeg", type=Path, default=ROOT / "target/qa-media/portable-tools")
    p.add_argument("--crt", type=Path, required=True, help="x64 Microsoft.VC143.CRT redistributable directory")
    p.add_argument("--output", type=Path, default=ROOT / "dist/K1mo-STT-Windows-x64.zip")
    build(p.parse_args())
