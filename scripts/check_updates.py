"""Offline checks for release metadata. No code signing or submission."""
import sys
from pathlib import Path
import plistlib
from xml.etree import ElementTree as ET
from tempfile import TemporaryDirectory
from zipfile import ZipFile
from windows_update import manifests, check_msix
from check_package import check_finder_types, check_notarization

publisher = "CN=Test & Example, O=Example, C=US"
base = "https://example.org/test"
name, manifest, feed = manifests("1.4.3", publisher, base)
app, config = [ET.fromstring(ET.tostring(tree.getroot())) for tree in (manifest, feed)]
identity = app.find("{*}Identity")
entry = config.find("{*}MainPackage")
assert entry.attrib == {**identity.attrib, "Uri": base + "/" + name}
assert identity.get("Version") == "1.4.3.0" and identity.get("Publisher") == publisher
assert config.get("Uri") == base + "/ShadowFileSync.appinstaller"
assert config.find(".//{*}OnLaunch").get("HoursBetweenUpdateChecks") == "12"
assert config.find(".//{*}AutomaticBackgroundTask") is not None
assert len(app.findall(".//{*}FileType")) == 3
for invalid in ["http://example.org", "file:///tmp", "https://user@example.org", base + "?x=1", base + "#",
                "https://example.org:99999", base + "\\folder"]:
    try:
        manifests("1.2.3", publisher, invalid)
    except ValueError:
        continue
    raise AssertionError(invalid)
script = Path(__file__).with_name("package_macos.sh").read_text()
plist = script.split("<<PLIST\n")[1].split("\nPLIST")[0].replace("$version", "1.4.3")
check_finder_types(plistlib.loads(plist.encode()))
with TemporaryDirectory() as folder:
    binary = Path(folder) / "shadowfilesync.exe"
    binary.write_bytes(b"fixture")
    msix = binary.with_name(name)
    with ZipFile(msix, "w") as package:
        package.writestr("AppxManifest.xml", ET.tostring(app))
        package.writestr("LICENSE-LUCIDE", "Lucide license")
        package.write(binary, binary.name)
    check_msix(msix, binary, config)
    for field in ["Publisher", "Version", "Uri", "Executable", "FeedVersion", "FeedOrigin", "Schedule"]:
        binary.write_bytes(b"fixture")
        changed = ET.fromstring(ET.tostring(config))
        if field == "FeedVersion":
            changed.set("Version", "1.4.2.0")
        elif field == "FeedOrigin":
            changed.set("Uri", "https://example.com/test/ShadowFileSync.appinstaller")
        elif field == "Schedule":
            changed.find(".//{*}OnLaunch").set("HoursBetweenUpdateChecks", "0")
        elif field == "Executable":
            binary.write_bytes(b"changed")
        else:
            changed.find("{*}MainPackage").set(field, "changed")
        try:
            check_msix(msix, binary, changed)
        except ValueError:
            continue
        raise AssertionError(field)
assert check_notarization({"id": "sample", "status": "Accepted"}) == "sample"
for result in [{"status": "Accepted"}, {"id": "sample"}, {"id": "sample", "status": "Invalid"},
               {"id": "sample", "status": "In Progress"}]:
    try:
        check_notarization(result)
    except ValueError:
        continue
    raise AssertionError(result)
print("Passed Windows update identity, schedule and URLs, macOS Finder registration and notary results")

if __name__ == "__main__" and sys.argv[1:] == ["--sdk"]:
    from windows_update import pack
    root = Path(__file__).resolve().parents[1]
    with TemporaryDirectory() as folder:
        msix = Path(folder) / name
        pack(root, root / "target/release/shadowfilesync.exe", manifest, msix)
        check_msix(msix, root / "target/release/shadowfilesync.exe", config)
    print("Passed Windows SDK package validation")
