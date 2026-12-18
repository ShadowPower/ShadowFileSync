"""Build a signed MSIX and a stable Windows App Installer update feed."""
from pathlib import Path
import hashlib
import zipfile
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory
from urllib.parse import urlsplit
from xml.etree import ElementTree as ET

NAME = "io.shadowfilesync.ShadowFileSync"
FEED = "ShadowFileSync.appinstaller"


def publication_directory(base):
    uri = urlsplit(base)
    if (uri.scheme != "https" or not uri.hostname or uri.username is not None
            or uri.port == 0 or any(c in base for c in "?#\\")
            or any(c.isspace() or ord(c) < 32 for c in base)):
        raise ValueError("Specify an HTTPS publication directory without credentials or query")
    return base.rstrip("/") + "/"


def parse_cn(publisher):
    """Extract CN value from an X.509 subject, handling reordered RDNs and escaped commas."""
    match = re.search(r"(?:^|,\s*)CN=((?:\\.|[^,])+)", publisher)
    if not match:
        raise ValueError("Specify a valid signing certificate subject containing CN=")
    return re.sub(r"\\(.)", r"\1", match.group(1)).strip()


def manifests(version, publisher, base, arch="x64"):
    base = publication_directory(base)
    display_publisher = parse_cn(publisher)
    if arch not in ("x64", "arm64"):
        raise ValueError(f"Unsupported MSIX architecture: {arch}")
    if not re.fullmatch(r"\d+\.\d+\.\d+", version) or any(int(n) > 65535 for n in version.split(".")):
        raise ValueError("MSIX release requires a numeric major.minor.patch version")
    filename = f"shadowfilesync-{version}-windows-{arch}.msix"
    identity = dict(Name=NAME, Publisher=publisher, Version=version + ".0", ProcessorArchitecture=arch)
    package = ET.Element("Package", {
        "xmlns": "http://schemas.microsoft.com/appx/manifest/foundation/windows10",
        "xmlns:uap": "http://schemas.microsoft.com/appx/manifest/uap/windows10",
        "xmlns:uap3": "http://schemas.microsoft.com/appx/manifest/uap/windows10/3",
        "xmlns:uap5": "http://schemas.microsoft.com/appx/manifest/uap/windows10/5",
        "xmlns:rescap": "http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities",
        "IgnorableNamespaces": "uap uap3 uap5 rescap",
    })
    ET.SubElement(package, "Identity", identity)
    props = ET.SubElement(package, "Properties")
    ET.SubElement(props, "DisplayName").text = "ShadowFileSync"
    ET.SubElement(props, "PublisherDisplayName").text = display_publisher
    ET.SubElement(props, "Logo").text = "Logo50.png"
    resources = ET.SubElement(package, "Resources")
    ET.SubElement(resources, "Resource", Language="zh-CN")
    ET.SubElement(resources, "Resource", Language="en-US")
    ET.SubElement(ET.SubElement(package, "Dependencies"), "TargetDeviceFamily",
                  Name="Windows.Desktop", MinVersion="10.0.17763.0", MaxVersionTested="10.0.26100.0")
    app = ET.SubElement(ET.SubElement(package, "Applications"), "Application", Id="ShadowFileSync",
                        Executable="shadowfilesync.exe", EntryPoint="Windows.FullTrustApplication")
    ET.SubElement(app, "uap:VisualElements", DisplayName="ShadowFileSync", Description="ShadowFileSync",
                  Square150x150Logo="Logo150.png", Square44x44Logo="Logo44.png", BackgroundColor="transparent")
    extensions = ET.SubElement(app, "Extensions")
    ext = ET.SubElement(extensions, "uap3:Extension", Category="windows.fileTypeAssociation")
    association = ET.SubElement(ext, "uap3:FileTypeAssociation", Name="shadowfilesynctask",
                                Parameters='--edit -- "%1"')
    types = ET.SubElement(association, "uap:SupportedFileTypes")
    for suffix in [".ffs_gui", ".ffs_batch", ".ffs_real"]:
        ET.SubElement(types, "uap:FileType").text = suffix
    alias_ext = ET.SubElement(extensions, "uap5:Extension", Category="windows.appExecutionAlias",
                              Executable="shadowfilesync.exe", EntryPoint="Windows.FullTrustApplication")
    alias = ET.SubElement(alias_ext, "uap5:AppExecutionAlias")
    ET.SubElement(alias, "uap5:ExecutionAlias", Alias="shadowfilesync.exe")
    ET.SubElement(ET.SubElement(package, "Capabilities"), "rescap:Capability", Name="runFullTrust")
    feed = ET.Element("AppInstaller", xmlns="http://schemas.microsoft.com/appx/appinstaller/2018",
                      Version=identity["Version"], Uri=base + FEED)
    ET.SubElement(feed, "MainPackage", **identity, Uri=base + filename)
    settings = ET.SubElement(feed, "UpdateSettings")
    ET.SubElement(settings, "OnLaunch", HoursBetweenUpdateChecks="12")
    ET.SubElement(settings, "AutomaticBackgroundTask")
    return filename, ET.ElementTree(package), ET.ElementTree(feed)


def check_msix(msix, binary, feed):
    """Check the final package against the update feed and signed executable."""
    if isinstance(feed, ET.ElementTree):
        feed = feed.getroot()
    namespace = "{http://schemas.microsoft.com/appx/appinstaller/2018}"
    uri = feed.get("Uri", "")
    if feed.tag != namespace + "AppInstaller" or not uri.endswith("/" + FEED):
        raise ValueError("Unexpected App Installer feed identity")
    base = publication_directory(uri.removesuffix(FEED))
    entries = feed.findall(namespace + "MainPackage")
    if len(entries) != 1 or entries[0].get("Uri") != base + msix.name:
        raise ValueError("App Installer points to a different package")
    entry = entries[0]
    if feed.get("Version") != entry.get("Version"):
        raise ValueError("App Installer feed and package versions differ")
    settings = feed.find(namespace + "UpdateSettings")
    if (settings is None or settings.find(namespace + "AutomaticBackgroundTask") is None
            or settings.find(namespace + "OnLaunch[@HoursBetweenUpdateChecks='12']") is None):
        raise ValueError("Missing automatic update settings")
    with zipfile.ZipFile(msix) as archive:
        manifest = ET.fromstring(archive.read("AppxManifest.xml"))
        identity = manifest.find("{*}Identity")
        for field in ("Name", "Publisher", "Version", "ProcessorArchitecture"):
            if identity is None or not entry.get(field) or identity.get(field) != entry.get(field):
                raise ValueError("App Installer identity mismatch: " + field)
        application = manifest.find("./{*}Applications/{*}Application")
        if application is None or application.get("Executable") != binary.name:
            raise ValueError("Wrong MSIX executable")
        types = {kind.text for kind in application.findall(".//{*}FileType")}
        if types != {".ffs_gui", ".ffs_batch", ".ffs_real"}:
            raise ValueError("Missing Windows task file associations")
        names = set(archive.namelist())
        if "LICENSE-LUCIDE" not in names:
            raise ValueError("MSIX package is missing LICENSE-LUCIDE attribution")
        with archive.open(binary.name) as packed, binary.open("rb") as original:
            if hashlib.file_digest(packed, "sha256").digest() != hashlib.file_digest(original, "sha256").digest():
                raise ValueError("MSIX executable differs from release binary")


def write_sha256(path):
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    path.with_name(path.name + ".sha256").write_text(f"{digest}  {path.name}\n", encoding="ascii")


def build(root, version, publisher, base, binary, sign, verify, makeappx="makeappx.exe", arch="x64"):
    filename, package, feed = manifests(version, publisher, base, arch=arch)
    dist = root / "target/dist"
    with TemporaryDirectory(dir=dist) as tmp:
        msix = Path(tmp) / filename
        pack(root, binary, package, msix, makeappx=makeappx)
        subprocess.run([*sign, msix], check=True)
        subprocess.run([*verify, msix], check=True)
        feed.write(Path(tmp) / FEED, encoding="utf-8", xml_declaration=True)
        check_msix(msix, binary, ET.parse(Path(tmp) / FEED))
        final_msix = dist / filename
        final_feed = dist / FEED
        msix.replace(final_msix)
        (Path(tmp) / FEED).replace(final_feed)
        write_sha256(final_msix)
        write_sha256(final_feed)


def pack(root, binary, package, msix, makeappx="makeappx.exe"):
    from PIL import Image
    with TemporaryDirectory() as tmp:
        stage = Path(tmp) / "files"
        stage.mkdir()
        shutil.copy2(binary, stage / binary.name)
        shutil.copy2(root / "icons/LICENSE-LUCIDE", stage / "LICENSE-LUCIDE")
        for license_name in ("LICENSE-MIT", "LICENSE-APACHE"):
            src = root / license_name
            if src.is_file():
                shutil.copy2(src, stage / license_name)
        package.write(stage / "AppxManifest.xml", encoding="utf-8", xml_declaration=True)
        with Image.open(root / "assets/shadowfilesync.png") as icon:
            for size in (44, 50, 150):
                icon.resize((size, size), Image.Resampling.LANCZOS).save(stage / f"Logo{size}.png")
        subprocess.run([makeappx, "pack", "/d", stage, "/p", msix], check=True)
