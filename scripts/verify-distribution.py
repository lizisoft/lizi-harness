"""Verify release assets against the source checkout before replacing or uploading them."""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import zipfile
from pathlib import Path, PurePosixPath
from xml.etree import ElementTree


ROOT = Path(__file__).resolve().parent.parent
TEXT_SUFFIXES = {
    ".bat", ".c", ".cjs", ".cpp", ".css", ".h", ".hpp", ".html", ".js", ".json",
    ".lock", ".m", ".md", ".py", ".rs", ".sh", ".swift", ".svg", ".toml", ".txt", ".xml",
}
EXCLUDED_DIRS = {"target", "node_modules", "__pycache__"}
SCREENSHOTS = (
    "review.png", "welcome.png", "approval.png", "diff.png", "studio-21.png",
    "settings-21.png", "review-22.png", "delivery-30.png",
)
COMMON_FILES = (
    "README.md", "README.en.md", "LICENSE", "LIZI.md", "clients/remote/relay.py",
    "evals/run.py", "evals/cases.py", "evals/practical.py", "scripts/verify-evals.py",
    "sdk/lizi-extension.schema.json", "extensions/examples/review-workflow/lizi-extension.json",
    "editors/vscode/README.md",
)
VSIX_FILES = {
    "extension/package.json": "package.json",
    "extension/extension.js": "extension.js",
    "extension/LICENSE.txt": "LICENSE",
    "extension/readme.md": "README.md",
}


def source_version(root: Path) -> str:
    with (root / "Cargo.toml").open("rb") as file:
        version = tomllib.load(file)["workspace"]["package"]["version"]
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError(f"Unexpected release version: {version}")
    return version


def source_fingerprint(root: Path) -> str:
    """Hash build inputs independently of checkout path and CRLF/LF conversion."""
    files = [root / "Cargo.toml", root / "Cargo.lock"]
    for directory in (root / "crates", root / "vendor"):
        for current, directories, names in os.walk(directory, followlinks=False):
            directories[:] = [name for name in directories if not name.startswith(".") and name not in EXCLUDED_DIRS]
            for name in names:
                path = Path(current) / name
                if not name.startswith(".") and path.is_file() and not path.is_symlink():
                    files.append(path)
    digest = hashlib.sha256()
    for path in sorted(files, key=lambda file: file.relative_to(root).as_posix()):
        contents = path.read_bytes()
        if path.suffix.lower() in TEXT_SUFFIXES:
            contents = contents.replace(b"\r\n", b"\n")
        digest.update(path.relative_to(root).as_posix().encode("utf-8") + b"\0")
        digest.update(hashlib.sha256(contents).digest())
    return digest.hexdigest()


def sha256(path: Path) -> str:
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def matching_source(contents: bytes, source: Path) -> bool:
    expected = source.read_bytes()
    if source.suffix.lower() in TEXT_SUFFIXES or source.name == "LICENSE":
        return contents.replace(b"\r\n", b"\n") == expected.replace(b"\r\n", b"\n")
    return contents == expected


def extension_package(root: Path) -> dict:
    package = json.loads((root / "editors/vscode/package.json").read_text(encoding="utf-8"))
    if package["version"] != source_version(root):
        raise ValueError("VS Code package.json version does not match the workspace version")
    return package


def vsix_name(root: Path) -> str:
    package = extension_package(root)
    return f'{package["name"]}-{package["version"]}.vsix'


def zip_members(archive: zipfile.ZipFile) -> set[str]:
    files = set()
    for entry in archive.infolist():
        name = entry.filename.rstrip("/")
        if not name or "\\" in name or PurePosixPath(name).is_absolute() or any(part in {"", ".", ".."} for part in name.split("/")):
            raise ValueError(f"Unsafe archive entry: {entry.filename}")
        if entry.is_dir():
            continue
        if name in files:
            raise ValueError(f"Duplicate archive entry: {name}")
        files.add(name)
    corrupt = archive.testzip()
    if corrupt:
        raise ValueError(f"CRC check failed: {corrupt}")
    return files


def verify_vsix(path: Path, root: Path) -> None:
    package = extension_package(root)
    expected_files = set(VSIX_FILES) | {"[Content_Types].xml", "extension.vsixmanifest"}
    with zipfile.ZipFile(path) as archive:
        if zip_members(archive) != expected_files:
            raise ValueError(f"VSIX has incorrect file contents: {path}")
        for member, relative in VSIX_FILES.items():
            if not matching_source(archive.read(member), root / "editors/vscode" / relative):
                raise ValueError(f"VSIX member differs from current source: {member}")
        manifest = ElementTree.fromstring(archive.read("extension.vsixmanifest"))
        namespace = "{http://schemas.microsoft.com/developer/vsx-schema/2011}"
        identity = manifest.find(f"{namespace}Metadata/{namespace}Identity")
        if identity is None or any(identity.get(attr) != package[key] for attr, key in (
            ("Id", "name"), ("Version", "version"), ("Publisher", "publisher"),
        )):
            raise ValueError("VSIX manifest identity does not match package.json")
        assets = manifest.findall(f"{namespace}Assets/{namespace}Asset")
        if {asset.get("Path") for asset in assets} != {
            "extension/package.json", "extension/readme.md", "extension/LICENSE.txt",
        }:
            raise ValueError("VSIX references incorrect manifest assets")
        content_types = ElementTree.fromstring(archive.read("[Content_Types].xml"))
        expected_types = {
            "js": "application/javascript", "json": "application/json", "md": "text/markdown",
            "txt": "text/plain", "vsixmanifest": "text/xml",
        }
        declared_types = {entry.get("Extension"): entry.get("ContentType") for entry in content_types}
        if declared_types != expected_types:
            raise ValueError("VSIX is missing valid content type declarations")


def verify_windows_architecture(contents: bytes, name: str) -> None:
    offset = int.from_bytes(contents[60:64], "little")
    if contents[:2] != b"MZ" or contents[offset:offset + 6] != b"PE\0\0\x64\x86":
        raise ValueError(f"Expected a Windows x64 executable: {name}")


def verify_binaries(bin_dir: Path, root: Path) -> None:
    expected = {"version": source_version(root), "source_sha256": source_fingerprint(root)}
    suffix = ".exe" if os.name == "nt" else ""
    for name in ("lizi", "lizi-studio"):
        binary = (bin_dir / (name + suffix)).resolve(strict=True)
        contents = binary.read_bytes()
        if os.name == "nt":
            verify_windows_architecture(contents, binary.name)
        if expected["source_sha256"].encode("ascii") not in contents:
            raise ValueError(f"Executable was not built from the current source: {binary.name}")
        # The hidden build-info flag exits before loading configuration or launching a UI.
        with tempfile.TemporaryDirectory(prefix="lizi-build-info-") as folder:
            receipt = Path(folder) / "build-info.json"
            subprocess.run(
                [str(binary), "--build-info", str(receipt)], cwd=folder,
                check=True, timeout=30, capture_output=True,
                creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
            )
            actual = json.loads(receipt.read_text(encoding="utf-8"))
        if actual != expected:
            raise ValueError(f"Stale or incompatible binary {binary.name}: {actual}; expected {expected}")
        print(f"[Verified] {binary.name}: {expected['version']} / {expected['source_sha256']}")


def common_files(root: Path) -> list[str]:
    docs = sorted(path.relative_to(root).as_posix() for path in (root / "docs").glob("*.md"))
    return list(COMMON_FILES) + docs + [f"docs/screenshots/{name}" for name in SCREENSHOTS]


def stage_common(stage: Path, root: Path) -> None:
    for name in common_files(root):
        destination = stage / name
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(root / name, destination)


def verify_zip(path: Path, root: Path, stage: Path | None = None) -> None:
    prefix = f"Lizi-Studio-v{source_version(root)}-windows-x64/"
    expected = set(common_files(root)) | {"start-lizi.bat"}
    binary_names = {"dist/lizi.exe", "dist/lizi-studio.exe"}
    vsix_member = f"editors/vscode/{vsix_name(root)}"
    source_digest = source_fingerprint(root).encode("ascii")
    with zipfile.ZipFile(path) as archive:
        names = zip_members(archive)
        if names != {prefix + name for name in expected | binary_names | {vsix_member}}:
            raise ValueError(f"Portable ZIP has missing or unexpected files: {path}")
        for name in expected:
            if not matching_source(archive.read(prefix + name), root / name):
                raise ValueError(f"Portable ZIP member differs from current source: {name}")
        for name in binary_names:
            contents = archive.read(prefix + name)
            verify_windows_architecture(contents, name)
            if source_digest not in contents:
                raise ValueError(f"Portable ZIP contains a stale executable: {name}")
        with tempfile.TemporaryDirectory(prefix="lizi-portable-vsix-") as directory:
            vsix = Path(directory) / vsix_name(root)
            vsix.write_bytes(archive.read(prefix + vsix_member))
            verify_vsix(vsix, root)
        if stage is not None:
            staged_names = {file.relative_to(stage).as_posix() for file in stage.rglob("*") if file.is_file()}
            if {prefix + name for name in staged_names} != names:
                raise ValueError("Portable ZIP file list does not match staging")
            for name in staged_names:
                with archive.open(prefix + name) as file:
                    digest = hashlib.file_digest(file, "sha256").hexdigest()
                if digest != sha256(stage / name):
                    raise ValueError(f"Portable ZIP changed during compression: {name}")


def verify_app(app: Path, root: Path) -> None:
    with (app / "Contents/Info.plist").open("rb") as file:
        info = plistlib.load(file)
    version = source_version(root)
    if info.get("CFBundleVersion") != version or info.get("CFBundleShortVersionString") != version:
        raise ValueError("macOS app version does not match Cargo.toml")
    if info.get("CFBundleExecutable") != "lizi-studio":
        raise ValueError("macOS app launcher is incorrect")
    if not (app / "Contents/Resources/AppIcon.icns").is_file():
        raise ValueError("macOS app icon missing")
    verify_binaries(app / "Contents/MacOS", root)


def verify_tree(source: Path, destination: Path) -> None:
    def entries(root: Path) -> dict[str, str]:
        result = {}
        for path in root.rglob("*"):
            name = path.relative_to(root).as_posix()
            if path.is_symlink():
                result[name] = "link:" + os.readlink(path)
            elif path.is_file():
                result[name] = sha256(path)
        return result

    expected = entries(source)
    actual = entries(destination)
    unexpected = set(actual) - set(expected)
    # hdiutil may add its volume-level metadata while creating a filesystem.
    volume_metadata = {
        ".DS_Store", ".fseventsd", ".Spotlight-V100", ".Trashes", ".VolumeIcon.icns",
        ".disk_label", ".disk_label_2x", ".DocumentRevisions-V100", ".TemporaryItems",
    }
    if any(actual.get(name) != digest for name, digest in expected.items()) or any(
        name.split("/")[0] not in volume_metadata for name in unexpected
    ):
        raise ValueError("Mounted distribution differs from its staging directory")


def valid_asset_name(name: str) -> None:
    if not re.fullmatch(r"[A-Za-z0-9._-]+", name) or name in {".", ".."}:
        raise ValueError(f"Invalid asset name: {name}")


def asset_file(directory: Path, name: str) -> Path:
    valid_asset_name(name)
    file = directory / name
    if file.is_symlink() or not file.is_file() or file.stat().st_size == 0:
        raise ValueError(f"Missing, empty or non-regular asset: {file}")
    return file


def write_manifest(directory: Path, manifest_name: str, names: list[str]) -> None:
    valid_asset_name(manifest_name)
    if len(names) != len(set(names)) or manifest_name in names:
        raise ValueError("Duplicate manifest entry")
    lines = []
    for name in sorted(names):
        file = asset_file(directory, name)
        lines.append(f"{sha256(file)}  {name}\n")
    (directory / manifest_name).write_text("".join(lines), encoding="ascii", newline="\n")
    verify_manifest(directory, manifest_name, set(names))


def verify_manifest(directory: Path, manifest_name: str, expected: set[str] | None = None) -> list[str]:
    names = []
    for line in asset_file(directory, manifest_name).read_text(encoding="ascii").splitlines():
        match = re.fullmatch(r"([0-9a-f]{64})  ([A-Za-z0-9._-]+)", line)
        if not match:
            raise ValueError(f"Malformed SHA256 manifest: {manifest_name}")
        digest, name = match.groups()
        valid_asset_name(name)
        if name == manifest_name or name in names:
            raise ValueError(f"Self reference or duplicate SHA256 entry: {name}")
        if sha256(asset_file(directory, name)) != digest:
            raise ValueError(f"SHA256 mismatch: {name}")
        names.append(name)
    if not names or (expected is not None and set(names) != expected):
        raise ValueError(f"Incorrect assets listed in {manifest_name}")
    return names


@contextmanager
def release_lock(destination: Path):
    """A concurrent publisher must finish before another asset set can be replaced."""
    lock_path = destination.parent / f".{destination.name}-publish.lock"
    with lock_path.open("a+b") as lock:
        if os.name == "nt":
            import msvcrt
            lock.seek(0)
            msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl
            fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def replace_assets(stage: Path, destination: Path, manifest_name: str, names: list[str]) -> None:
    backups = Path(tempfile.mkdtemp(prefix=".release-backup-", dir=destination))
    replaced = []
    try:
        for name in names:
            target = destination / name
            # Preserve the old file until its validated replacement is ready.
            if target.exists():
                shutil.copy2(target, backups / name)
            os.replace(stage / name, target)
            replaced.append(name)
        verify_manifest(destination, manifest_name, set(names[:-1]))
    except BaseException:
        try:
            for name in reversed(replaced):
                target = destination / name
                backup = backups / name
                if backup.exists():
                    os.replace(backup, target)
                else:
                    target.unlink()
        except OSError as error:
            raise RuntimeError(f"Release rollback failed; backups retained in {backups}") from error
        shutil.rmtree(backups)
        raise
    else:
        try:
            shutil.rmtree(backups)
        except OSError as error:
            print(f"[Warning] Release verified, but old backups could not be removed: {backups}: {error}", file=sys.stderr)


def publish_files(stage: Path, destination: Path, manifest_name: str) -> None:
    names = verify_manifest(stage, manifest_name) + [manifest_name]
    destination.mkdir(parents=True, exist_ok=True)
    with release_lock(destination):
        replace_assets(stage, destination, manifest_name, names)


def verify_release(directory: Path, root: Path, write_combined: bool) -> None:
    version = source_version(root)
    windows = f"Lizi-Studio-v{version}-windows-x64"
    windows_assets = {windows + ".zip", windows + "-setup.exe", vsix_name(root)}
    macos_assets = {f"Lizi-Studio-v{version}-macos-universal.dmg"}
    windows_manifest = "SHA256SUMS-windows-x64.txt"
    macos_manifest = "SHA256SUMS-macos-universal.txt"
    expected = windows_assets | macos_assets | {windows_manifest, macos_manifest}
    actual = {path.name for path in directory.iterdir()}
    if actual not in (expected, expected | {"SHA256SUMS.txt"}):
        raise ValueError(f"Unexpected or missing release asset(s): {sorted(actual ^ expected)}")
    verify_manifest(directory, windows_manifest, windows_assets)
    verify_manifest(directory, macos_manifest, macos_assets)
    verify_vsix(directory / vsix_name(root), root)
    verify_zip(directory / (windows + ".zip"), root)
    with zipfile.ZipFile(directory / (windows + ".zip")) as archive:
        with archive.open(f"{windows}/editors/vscode/{vsix_name(root)}") as file:
            embedded_digest = hashlib.file_digest(file, "sha256").hexdigest()
    if embedded_digest != sha256(directory / vsix_name(root)):
        raise ValueError("Portable ZIP contains a different VSIX than the standalone release asset")
    if write_combined:
        write_manifest(directory, "SHA256SUMS.txt", sorted(expected))
    else:
        verify_manifest(directory, "SHA256SUMS.txt", expected)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("version")
    commands.add_parser("fingerprint")
    commands.add_parser("vsix-name")
    binaries = commands.add_parser("binaries")
    binaries.add_argument("--bin-dir", type=Path, required=True)
    vsix = commands.add_parser("vsix")
    vsix.add_argument("--path", type=Path, required=True)
    archive = commands.add_parser("windows-zip")
    archive.add_argument("--path", type=Path, required=True)
    archive.add_argument("--stage", type=Path)
    app = commands.add_parser("macos-app")
    app.add_argument("--path", type=Path, required=True)
    common = commands.add_parser("stage-common")
    common.add_argument("--stage", type=Path, required=True)
    tree = commands.add_parser("tree")
    tree.add_argument("--source", type=Path, required=True)
    tree.add_argument("--destination", type=Path, required=True)
    manifest = commands.add_parser("manifest")
    manifest.add_argument("--directory", type=Path, required=True)
    manifest.add_argument("--name", required=True)
    manifest.add_argument("assets", nargs="+")
    publish = commands.add_parser("publish")
    publish.add_argument("--stage", type=Path, required=True)
    publish.add_argument("--destination", type=Path, required=True)
    publish.add_argument("--manifest", required=True)
    release = commands.add_parser("release")
    release.add_argument("--directory", type=Path, required=True)
    release.add_argument("--write-combined", action="store_true")
    args = parser.parse_args()
    if args.command == "version":
        print(source_version(args.root))
    elif args.command == "fingerprint":
        print(source_fingerprint(args.root))
    elif args.command == "vsix-name":
        print(vsix_name(args.root))
    elif args.command == "binaries":
        verify_binaries(args.bin_dir, args.root)
    elif args.command == "vsix":
        verify_vsix(args.path, args.root)
    elif args.command == "windows-zip":
        verify_zip(args.path, args.root, args.stage)
    elif args.command == "macos-app":
        verify_app(args.path, args.root)
    elif args.command == "stage-common":
        stage_common(args.stage, args.root)
    elif args.command == "tree":
        verify_tree(args.source, args.destination)
    elif args.command == "manifest":
        write_manifest(args.directory, args.name, args.assets)
    elif args.command == "publish":
        publish_files(args.stage, args.destination, args.manifest)
    elif args.command == "release":
        verify_release(args.directory, args.root, args.write_combined)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, RuntimeError, subprocess.SubprocessError, zipfile.BadZipFile, ElementTree.ParseError) as error:
        raise SystemExit(f"[Distribution verification failed] {error}") from None
