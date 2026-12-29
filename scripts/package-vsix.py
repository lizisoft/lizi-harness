"""Zero-dependency VS Code extension (.vsix) packager for editors/vscode."""
import argparse
import html
import json
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

CONTENT_TYPES_XML = (
    '<?xml version="1.0" encoding="utf-8"?>\n'
    '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
    '<Default Extension="js" ContentType="application/javascript"/>'
    '<Default Extension="json" ContentType="application/json"/>'
    '<Default Extension="md" ContentType="text/markdown"/>'
    '<Default Extension="txt" ContentType="text/plain"/>'
    '<Default Extension="vsixmanifest" ContentType="text/xml"/>'
    '</Types>\n'
)


def build_manifest(pkg: dict) -> str:
    ext_id = html.escape(str(pkg["name"]), quote=True)
    publisher = html.escape(str(pkg["publisher"]), quote=True)
    version = html.escape(str(pkg["version"]), quote=True)
    display_name = html.escape(str(pkg.get("displayName", pkg["name"])))
    description = html.escape(str(pkg.get("description", "")))
    categories = html.escape(",".join(pkg.get("categories", [])))
    engine = html.escape(str(pkg.get("engines", {}).get("vscode", "*")), quote=True)
    ext_kind = html.escape(",".join(pkg.get("extensionKind", [])), quote=True)
    return (
        '<?xml version="1.0" encoding="utf-8"?>\n'
        '<PackageManifest Version="2.0.0" '
        'xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011" '
        'xmlns:d="http://schemas.microsoft.com/developer/vsx-schema-design/2011">\n'
        '  <Metadata>\n'
        f'    <Identity Language="en-US" Id="{ext_id}" Version="{version}" Publisher="{publisher}" />\n'
        f'    <DisplayName>{display_name}</DisplayName>\n'
        f'    <Description xml:space="preserve">{description}</Description>\n'
        '    <Tags></Tags>\n'
        f'    <Categories>{categories}</Categories>\n'
        '    <GalleryFlags>Public</GalleryFlags>\n'
        '    <Properties>\n'
        f'      <Property Id="Microsoft.VisualStudio.Code.Engine" Value="{engine}" />\n'
        '      <Property Id="Microsoft.VisualStudio.Code.ExtensionDependencies" Value="" />\n'
        '      <Property Id="Microsoft.VisualStudio.Code.ExtensionPack" Value="" />\n'
        f'      <Property Id="Microsoft.VisualStudio.Code.ExtensionKind" Value="{ext_kind}" />\n'
        '      <Property Id="Microsoft.VisualStudio.Code.LocalizedLanguages" Value="" />\n'
        '      <Property Id="Microsoft.VisualStudio.Code.EnabledApiProposals" Value="" />\n'
        '      <Property Id="Microsoft.VisualStudio.Code.ExecutesCode" Value="true" />\n'
        '      <Property Id="Microsoft.VisualStudio.Services.GitHubFlavoredMarkdown" Value="true" />\n'
        '      <Property Id="Microsoft.VisualStudio.Services.Content.Pricing" Value="Free"/>\n'
        '    </Properties>\n'
        '    <License>extension/LICENSE.txt</License>\n'
        '  </Metadata>\n'
        '  <Installation>\n'
        '    <InstallationTarget Id="Microsoft.VisualStudio.Code"/>\n'
        '  </Installation>\n'
        '  <Dependencies/>\n'
        '  <Assets>\n'
        '    <Asset Type="Microsoft.VisualStudio.Code.Manifest" Path="extension/package.json" Addressable="true" />\n'
        '    <Asset Type="Microsoft.VisualStudio.Services.Content.Details" Path="extension/readme.md" Addressable="true" />\n'
        '    <Asset Type="Microsoft.VisualStudio.Services.Content.License" Path="extension/LICENSE.txt" Addressable="true" />\n'
        '  </Assets>\n'
        '</PackageManifest>\n'
    )


def main() -> None:
    root = Path(__file__).resolve().parent.parent
    ext_dir = root / "editors" / "vscode"
    pkg_path = ext_dir / "package.json"
    pkg = json.loads(pkg_path.read_text(encoding="utf-8"))
    default_out = root / "dist" / "release" / f'{pkg["name"]}-{pkg["version"]}.vsix'

    parser = argparse.ArgumentParser(description="Package editors/vscode into a .vsix file")
    parser.add_argument("--output", type=Path, default=default_out)
    args = parser.parse_args()

    output = args.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    manifest = build_manifest(pkg)

    # Stage beside the destination so a failed packaging run keeps the previous VSIX intact.
    with tempfile.TemporaryDirectory(prefix=".vsix-", dir=output.parent) as folder:
        staged = Path(folder) / output.name
        with zipfile.ZipFile(staged, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            zf.writestr("[Content_Types].xml", CONTENT_TYPES_XML.encode("utf-8"))
            zf.writestr("extension.vsixmanifest", manifest.encode("utf-8"))
            zf.write(pkg_path, "extension/package.json")
            zf.write(ext_dir / "extension.js", "extension/extension.js")
            zf.write(ext_dir / "LICENSE", "extension/LICENSE.txt")
            zf.write(ext_dir / "README.md", "extension/readme.md")
        subprocess.run([
            sys.executable, "-I", "-B", str(root / "scripts/verify-distribution.py"),
            "vsix", "--path", str(staged),
        ], check=True)
        staged.replace(output)

    print(f"[VSIX Package] Created {output} ({output.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
