"""Build the per-user Windows installer from a K1mo STT portable release ZIP."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib
from urllib.parse import urlsplit
import zipfile


ROOT = Path(__file__).resolve().parent
BASE_MODEL = "data/models/ggml-base.bin"
EXECUTABLE = "k1mo-stt.exe"
FILES = {
    EXECUTABLE, "ffmpeg.exe", "vulkan-1.dll", "MSVCP140.dll",
    "VCRUNTIME140.dll", "VCRUNTIME140_1.dll", BASE_MODEL,
}


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write_silent_launcher(directory, installer_name):
    launcher = directory / "Install-Silent.bat"
    launcher.write_text(
        "@echo off\n"
        "setlocal DisableDelayedExpansion\n"
        f'set "setup=%~dp0{installer_name}"\n'
        'if not exist "%setup%" (\n'
        f"    echo Missing {installer_name} next to this batch file. 1>&2\n"
        "    exit /b 2\n"
        ")\n"
        '"%setup%" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- %*\n'
        "exit /b %errorlevel%\n",
        encoding="ascii", newline="\r\n",
    )
    return launcher


def find_tool(name, explicit, candidates):
    for candidate in [explicit] if explicit else [shutil.which(name), *candidates]:
        if candidate and Path(candidate).is_file():
            return Path(candidate).resolve()
    raise ValueError(f"{name} not found. Specify its full path (see --help).")


def stage(archive, destination, requested_version):
    with zipfile.ZipFile(archive) as release:
        names = set(release.namelist())
        required = FILES | {"portable.flag", "python/python.exe", "licenses/Whisper-LICENSE.txt"}
        if missing := required - names:
            raise ValueError(f"Incomplete portable archive: {sorted(missing)}")
        for item in release.infolist():
            name = item.filename
            if name not in FILES and not name.startswith(("python/", "licenses/")):
                continue
            if item.is_dir():
                continue
            if any(part in ("", ".", "..") for part in name.split("/")) or any(c in name for c in "\\:"):
                raise ValueError(f"Invalid archive path: {name}")
            target = destination / name
            target.parent.mkdir(parents=True, exist_ok=True)
            with release.open(item) as source, target.open("xb") as output:
                shutil.copyfileobj(source, output)
        if "release.json" in names:
            version = json.loads(release.read("release.json"))["version"]
            if requested_version and requested_version != version:
                raise ValueError("Requested version differs from release.json")
        elif requested_version:
            version = requested_version
        else:
            # Older ZIPs predate release.json. Accept the local project version
            # only if its built executable matches the packaged one byte-for-byte.
            local = ROOT / "target/release" / EXECUTABLE
            if not local.is_file() or digest(local) != digest(destination / EXECUTABLE):
                raise ValueError("Legacy archive. Specify its release version with --version.")
            version = tomllib.loads((ROOT / "Cargo.toml").read_text("utf-8"))["package"]["version"]
    if not isinstance(version, str) or not re.fullmatch(r"[0-9]+(?:\.[0-9]+){2,3}", version):
        raise ValueError("Expected a numeric release version such as 0.1.0")
    if any(int(part) > 65535 for part in version.split(".")):
        raise ValueError("Windows file version components must fit in 16 bits")
    return version


def build(args):
    if args.update_feed_url:
        url = urlsplit(args.update_feed_url)
        if (not args.cert_thumbprint or url.scheme != "https" or not url.hostname
                or url.username or url.password or url.query or url.fragment
                or not url.path.endswith("/latest.json")):
            raise ValueError("--update-feed-url requires signing and an HTTPS URL ending in /latest.json")
    compiler_locations = [ROOT / "target/build-tools/inno-setup/ISCC.exe"]
    for env_name in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]:
        if base := os.environ.get(env_name):
            folder = Path(base) / ("Programs" if env_name == "LOCALAPPDATA" else "")
            compiler_locations.append(folder / "Inno Setup 7/ISCC.exe")
    compiler = find_tool("ISCC.exe", args.iscc, compiler_locations)
    args.output_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output_dir) as temp:
        work = Path(temp).resolve()
        payload = work / "payload"
        version = stage(args.archive, payload, args.version)
        file_version = ".".join((version.split(".") + ["0"])[:4])
        command = [str(compiler), "--quiet", "--no-ide-signtools", f"--output-dir={work}",
                   f"--define=Payload={payload}", f"--define=ReleaseVersion={version}",
                   f"--define=FileVersion={file_version}"]
        if args.cert_thumbprint is not None:
            thumb = args.cert_thumbprint.replace(" ", "").upper()
            if not re.fullmatch(r"[0-9A-F]{40}", thumb):
                raise ValueError("Expected a certificate-store thumbprint of 40 hex digits")
            sdk = Path(os.environ["ProgramFiles(x86)"]) / "Windows Kits/10/bin"
            signer = find_tool("signtool.exe", args.signtool, sorted(sdk.glob("*/x64/signtool.exe"), reverse=True))
            signing = ["sign", "/s", "My", "/sha1", thumb, "/fd", "SHA256",
                       "/tr", "http://timestamp.digicert.com", "/td", "SHA256"]
            subprocess.run([signer, *signing, payload / EXECUTABLE], check=True)
            verify = [signer, "verify", "/pa", "/all", "/tw"]
            subprocess.run([*verify, payload / EXECUTABLE], check=True)
            # Inno's $f expands to a quoted target path, $q to a literal quote.
            tool_path = str(signer).replace("$", "$$")
            command += ["--define=SignRelease", f"--signtool=release=$q{tool_path}$q {' '.join(signing)} $f"]
        if args.update_feed_url:
            (payload / "update-channel.json").write_text(json.dumps({"url": args.update_feed_url}), encoding="utf-8")
            command.append("--define=UpdateChannel")
        subprocess.run([*command, ROOT / "installer/setup.iss"], check=True)
        output = work / f"K1mo-STT-{version}-Windows-x64-Setup.exe"
        if args.cert_thumbprint is not None:
            subprocess.run([*verify, output], check=True)
        checksum = work / (output.name + ".sha256")
        sha256 = digest(output)
        checksum.write_text(f"{sha256}  {output.name}\n", encoding="ascii")
        launcher = write_silent_launcher(work, output.name)
        if args.update_feed_url:
            manifest = work / "latest.json"
            manifest.write_text(json.dumps({"version": version, "sha256": sha256,
                                            "bytes": output.stat().st_size}, indent=2), encoding="utf-8")
        output.replace(args.output_dir / output.name)
        checksum.replace(args.output_dir / checksum.name)
        launcher.replace(args.output_dir / launcher.name)
        if args.update_feed_url:
            manifest.replace(args.output_dir / manifest.name)
        print(args.output_dir / output.name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, default=ROOT / "dist/K1mo-STT-Windows-x64.zip")
    parser.add_argument("--version", help="Version for older ZIPs without release.json")
    parser.add_argument("--output-dir", type=Path, default=ROOT / "dist")
    parser.add_argument("--iscc", type=Path, help="Path to Inno Setup 7 ISCC.exe")
    parser.add_argument("--cert-thumbprint", help="Code-signing certificate in CurrentUser/My")
    parser.add_argument("--signtool", type=Path, help="Path to Windows SDK SignTool.exe")
    parser.add_argument("--update-feed-url", help="HTTPS address of latest.json alongside the signed installers")
    try:
        build(parser.parse_args())
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError, zipfile.BadZipFile) as error:
        parser.exit(1, f"Installer build failed: {error}\n")
