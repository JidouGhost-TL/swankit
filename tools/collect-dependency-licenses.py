#!/usr/bin/env python3
"""Preserve license evidence for the complete resolved Cargo package inventory."""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import tarfile
import tomllib

MARKERS = ("LICENSE", "LICENCE", "NOTICE", "COPYING", "COPYRIGHT", "UNLICENSE")

# These published patch versions omit the workspace notices. Their paired
# core archives contain the upstream root notices at the same release commit.
PATCH_PACKAGE = "formatkit-patch"
PATCH_NOTICES = {
    "LICENSE-APACHE": "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30",
    "LICENSE-MIT": "06048a247dcb30b7118914e5fab9cc8e5d45f603b3c746fafc57f8fa62614662",
}
PATCH_WORKSPACE_NOTICES = {
    **PATCH_NOTICES,
    "NOTICE": "4fb3ac4cf8f901abf4065fab736992f17a61aff6e63107b8e7209e8f3588a0fe",
}
PATCH_ARCHIVES = {
    "0.1.1": {
        "patch_checksum": "3f52f0aa583a4aa23467a59c9a90e95a4c6b01a86308acf5cabbaf35e539fb3b",
        "core_checksum": "44b87354d0873192aa4a6dd5d0376cbaa377efef7874c5fe3efe93618c41490d",
        "commit": "0b4d49adcbd28eebcc4ab48c4c5e4a1dd7ce213b",
        "notices": PATCH_NOTICES,
    },
    "0.1.4": {
        "patch_checksum": "bf645547df1217294d86c6f1095770efd4fa0daaa8e6a8d45c8025b05232edd7",
        "core_checksum": "bd99a028d234f1d7ee95e0c708eb011491661a1e628885151398b15c36876f20",
        "commit": "3ee29c9c8ab6e7c769bcadd14e7ebed753af79f2",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    "0.1.5": {
        "patch_checksum": "0592ec0d559310be4f995540e6243fcd239b4dbb7eb82320694c8e87729c203e",
        "core_checksum": "7055db52dbe422e2e6955fc3cf1e0bc93dbe811f61aba4e3bbc0448b1328d3a0",
        "commit": "c3efbebe5eb635d17bb891853f96d727dcb939e3",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    "0.1.6": {
        "patch_checksum": "6cb6d63c589faf5ef6994604b66b014710b27447cdeaa4adc590bc39f8fb7690",
        "core_checksum": "0999861f8467a60449ef01d9e845675116b7d50df193b82d5798457cd5720f1c",
        "commit": "5f300193a672a34985f1078ade327aa127a4281c",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
}

SHARED_FORMATKIT_ARCHIVES = {
    ("formatkit-audio", "0.2.2"): {
        "checksum": "4c170843d0cbac1ad7d18738a3a8af8328f11d3df013dad14b08e681d38bdad0",
        "core_checksum": "1b45168b1c929d92da8f8bc9d83f98de6848a6146d8e5a8f07a66007ad89357d",
        "commit": "20be5ddc39cbc1d98c5953c770bf04f3bb0b8555",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    ("formatkit-image", "0.2.2"): {
        "checksum": "b545f26ac20603b63d705561e0f95a80d547a8fd36a319bad878f0f608d36e7f",
        "core_checksum": "1b45168b1c929d92da8f8bc9d83f98de6848a6146d8e5a8f07a66007ad89357d",
        "commit": "20be5ddc39cbc1d98c5953c770bf04f3bb0b8555",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    ("formatkit-schema", "0.2.2"): {
        "checksum": "5c9bf41d68d3b8a94bbfacc629430c679b6a88fdb52bf74c15eacda8bd29dba1",
        "core_checksum": "1b45168b1c929d92da8f8bc9d83f98de6848a6146d8e5a8f07a66007ad89357d",
        "commit": "20be5ddc39cbc1d98c5953c770bf04f3bb0b8555",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    ("formatkit-audio", "0.2.3"): {
        "checksum": "ba4b7386739759caffdf50f00ce88dad5546f84aee9937588874451ef8360a03",
        "core_checksum": "12e8478148ecb398a709dc5687d5492de4e44f354854746d2959c30150bb9431",
        "commit": "effd06a9a7044aeb27332bb32b0e2c15b6c88fa6",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    ("formatkit-image", "0.2.3"): {
        "checksum": "710e4ec4fd785eb5e3c199fccba0756a1901b502b4db358a40cbe65a472f8548",
        "core_checksum": "12e8478148ecb398a709dc5687d5492de4e44f354854746d2959c30150bb9431",
        "commit": "effd06a9a7044aeb27332bb32b0e2c15b6c88fa6",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    ("formatkit-schema", "0.2.3"): {
        "checksum": "89c071cad2cd82e3931b680244a745b271ee241e5a966ffb9c66273b201e3e84",
        "core_checksum": "12e8478148ecb398a709dc5687d5492de4e44f354854746d2959c30150bb9431",
        "commit": "effd06a9a7044aeb27332bb32b0e2c15b6c88fa6",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    ("formatkit-asset-map", "0.2.4"): {
        "checksum": "059950709df6f9e06ff6f38417cb7c7efd8f1d39d941d429f1d7df8d35ee455b",
        "core_checksum": "4b941552ae61181f3bb4797a3824433cdd9bc10fb2fec253d658cbbd06cd67a7",
        "commit": "fb3c3532d48907c46c926c6e9c602fbc4a3c0025",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    ("formatkit-audio", "0.2.4"): {
        "checksum": "58f5d3563aec4465a69270bbdb66ebe2c8185ca0045fc27e1fe7932d0c4c2f9f",
        "core_checksum": "4b941552ae61181f3bb4797a3824433cdd9bc10fb2fec253d658cbbd06cd67a7",
        "commit": "fb3c3532d48907c46c926c6e9c602fbc4a3c0025",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    ("formatkit-image", "0.2.4"): {
        "checksum": "6a8294d40e99e6a34fda87735571d359c80c9c966308a48d32153b278b4a4fb6",
        "core_checksum": "4b941552ae61181f3bb4797a3824433cdd9bc10fb2fec253d658cbbd06cd67a7",
        "commit": "fb3c3532d48907c46c926c6e9c602fbc4a3c0025",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
    ("formatkit-schema", "0.2.4"): {
        "checksum": "8c843670f83a2c1ace14aac52c2153a0710ab838be815ef49d3a6e570949af72",
        "core_checksum": "4b941552ae61181f3bb4797a3824433cdd9bc10fb2fec253d658cbbd06cd67a7",
        "commit": "fb3c3532d48907c46c926c6e9c602fbc4a3c0025",
        "notices": PATCH_WORKSPACE_NOTICES,
    },
}


def shared_notice_source(name, version):
    pin = SHARED_FORMATKIT_ARCHIVES[(name, version)]
    return {"repository": "https://github.com/JidouGhost-TL/formatkit", "commit": pin["commit"],
            "crate": "formatkit-core", "version": version, "checksum": pin["core_checksum"]}


def patch_notice_source(version):
    pin = PATCH_ARCHIVES[version]
    return {"repository": "https://github.com/JidouGhost-TL/formatkit", "commit": pin["commit"],
            "crate": "formatkit-core", "version": version, "checksum": pin["core_checksum"]}


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def relative(name):
    if not name or PurePosixPath(name).is_absolute() or "\\" in name or any(x in ("", ".", "..") for x in name.split("/")):
        raise ValueError("unsafe notice path")


def verify_bundle(root, lock_sha256=None):
    inventory_path = root / "DEPENDENCIES.json"
    if inventory_path.is_symlink():
        raise ValueError("symbolic notice inventory")
    inventory = json.loads(inventory_path.read_bytes())
    if inventory.get("schema") != "swankit-dependency-licenses/1" or inventory.get("scope") != "all-resolved-packages-including-build-dev-and-target-specific":
        raise ValueError("unknown dependency notice inventory")
    if lock_sha256 is not None and inventory.get("lock_sha256") != lock_sha256:
        raise ValueError("dependency notice lock binding differs")
    expected = {"DEPENDENCIES.json"}
    seen = set()
    if not inventory.get("packages"):
        raise ValueError("empty dependency notice inventory")
    for package in inventory["packages"]:
        key = (package["name"], package["version"])
        if key in seen or not package.get("licenses"):
            raise ValueError("duplicate or unlicensed package inventory")
        seen.add(key)
        for item in package["licenses"]:
            name = item["bundle_path"]
            relative(name)
            target = root / name
            if name in expected or target.is_symlink() or not target.is_file():
                raise ValueError("missing or duplicate dependency notice")
            raw = target.read_bytes()
            if len(raw) != item["bytes"] or sha(raw) != item["sha256"]:
                raise ValueError("dependency notice bytes changed")
            expected.add(name)
        if key[0] == PATCH_PACKAGE and key[1] in PATCH_ARCHIVES:
            pin = PATCH_ARCHIVES[key[1]]
            notices = {x["source_path"]: x["sha256"] for x in package["licenses"]}
            if (package.get("notice_source") != patch_notice_source(key[1])
                    or package.get("registry_checksum") != pin["patch_checksum"]
                    or notices != pin["notices"] or len(package["licenses"]) != len(pin["notices"])):
                raise ValueError("Formatkit patch notice provenance differs")
        elif key in SHARED_FORMATKIT_ARCHIVES:
            pin = SHARED_FORMATKIT_ARCHIVES[key]
            notices = {x["source_path"]: x["sha256"] for x in package["licenses"]}
            if (package.get("notice_source") != shared_notice_source(key[0], key[1])
                    or package.get("registry_checksum") != pin["checksum"]
                    or notices != pin["notices"] or len(package["licenses"]) != len(pin["notices"])):
                raise ValueError("Formatkit shared notice provenance differs")
    actual = set()
    for path in root.rglob("*"):
        if path.is_symlink():
            raise ValueError("symbolic dependency notice")
        if path.is_file():
            actual.add(path.relative_to(root).as_posix())
    if actual != expected:
        raise ValueError("dependency notice inventory coverage differs")
    return inventory


def registry_archive(cargo_home, name, version, checksum):
    archives = list((cargo_home / "registry/cache").glob("*/" + name + "-" + version + ".crate"))
    if len(archives) != 1:
        raise ValueError("missing or ambiguous published archive: " + name)
    raw = archives[0].read_bytes()
    if sha(raw) != checksum:
        raise ValueError("published archive checksum differs: " + name)
    prefix = name + "-" + version + "/"
    members = {}
    with tarfile.open(fileobj=io.BytesIO(raw), mode="r:gz") as archive:
        for member in archive:
            if member.isfile() and member.name.startswith(prefix):
                leaf = member.name[len(prefix):]
                relative(leaf)
                if leaf in members:
                    raise ValueError("duplicate published archive member")
                members[leaf] = archive.extractfile(member).read()
    return members


def patch_notices(cargo_home, patch_archive, patch_checksum, version):
    pin = PATCH_ARCHIVES[version]
    evidence = patch_notice_source(version)
    core_archive = registry_archive(cargo_home, evidence["crate"], evidence["version"], evidence["checksum"])
    pairs = ((patch_archive, PATCH_PACKAGE), (core_archive, evidence["crate"]))
    if patch_checksum != pin["patch_checksum"]:
        raise ValueError("Formatkit patch archive identity differs")
    for members, name in pairs:
        manifest = tomllib.loads(members["Cargo.toml"].decode())["package"]
        source = json.loads(members[".cargo_vcs_info.json"])["git"]
        if (manifest["name"] != name or manifest["version"] != evidence["version"]
                or manifest.get("repository") != evidence["repository"]
                or manifest.get("license") != "MIT OR Apache-2.0"
                or source["sha1"] != evidence["commit"] or source.get("dirty")):
            raise ValueError("Formatkit shared notice source does not match release commit")
    files = {name: core_archive[name] for name in pin["notices"]}
    if {name: sha(raw) for name, raw in files.items()} != pin["notices"]:
        raise ValueError("Formatkit notice bytes do not match published source")
    return files


def shared_notices(cargo_home, pkg_name, pkg_archive, pkg_checksum, version):
    pin = SHARED_FORMATKIT_ARCHIVES[(pkg_name, version)]
    evidence = shared_notice_source(pkg_name, version)
    core_archive = registry_archive(cargo_home, evidence["crate"], evidence["version"], evidence["checksum"])
    pairs = ((pkg_archive, pkg_name), (core_archive, evidence["crate"]))
    if pkg_checksum != pin["checksum"]:
        raise ValueError("Formatkit shared archive identity differs")
    for members, name in pairs:
        manifest = tomllib.loads(members["Cargo.toml"].decode())["package"]
        source = json.loads(members[".cargo_vcs_info.json"])["git"]
        if (manifest["name"] != name or manifest["version"] != evidence["version"]
                or manifest.get("repository") != evidence["repository"]
                or manifest.get("license") != "MIT OR Apache-2.0"
                or source["sha1"] != evidence["commit"] or source.get("dirty")):
            raise ValueError("Formatkit shared notice source does not match release commit")
    files = {name: core_archive[name] for name in pin["notices"]}
    if {name: sha(raw) for name, raw in files.items()} != pin["notices"]:
        raise ValueError("Formatkit notice bytes do not match published source")
    return files


def collect(metadata, lock_raw, cargo_home, output):
    lock = tomllib.loads(lock_raw.decode())
    pins = {(p["name"], p["version"], p.get("source")): p for p in lock["package"]}
    inventory = {"schema": "swankit-dependency-licenses/1",
                 "scope": "all-resolved-packages-including-build-dev-and-target-specific",
                 "lock_sha256": sha(lock_raw), "packages": []}
    payload = {}
    for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
        name, version, source = package["name"], package["version"], package.get("source")
        pin = pins.get((name, version, source))
        if pin is None:
            raise ValueError("resolved package absent from lockfile: " + name)
        root = Path(package["manifest_path"]).parent.resolve()
        archive_members = None
        checksum = None
        if source is not None:
            if source != "registry+https://github.com/rust-lang/crates.io-index" or not pin.get("checksum"):
                raise ValueError("unqualified dependency source: " + name)
            checksum = pin["checksum"]
            archive_members = registry_archive(cargo_home, name, version, checksum)
        license_file = package.get("license_file")
        selected = set()
        for path in root.rglob("*"):
            if path == output or output in path.parents:
                continue
            rel = path.relative_to(root)
            if path.is_file() and any(part.upper().startswith(MARKERS) for part in rel.parts):
                selected.add(rel.as_posix())
        if license_file:
            explicit = Path(license_file)
            if explicit.is_absolute():
                explicit = explicit.relative_to(root)
            relative(explicit.as_posix())
            selected.add(explicit.as_posix())
        record = {"name": name, "version": version, "declared_license": package.get("license"),
                  "source": source or "workspace", "registry_checksum": checksum, "licenses": []}
        files = {}
        if name == PATCH_PACKAGE and version in PATCH_ARCHIVES:
            if archive_members is None or selected:
                raise ValueError("unexpected Formatkit patch license input")
            files = patch_notices(cargo_home, archive_members, checksum, version)
            record["notice_source"] = patch_notice_source(version)
        elif (name, version) in SHARED_FORMATKIT_ARCHIVES:
            if archive_members is None or selected:
                raise ValueError("unexpected Formatkit shared license input")
            files = shared_notices(cargo_home, name, archive_members, checksum, version)
            record["notice_source"] = shared_notice_source(name, version)
        else:
            for rel in selected:
                path = root / rel
                if path.is_symlink() or not path.is_file():
                    raise ValueError("missing or symbolic declared license: " + name)
                raw = path.read_bytes()
                if archive_members is not None and archive_members.get(rel) != raw:
                    raise ValueError("license differs from published archive: " + name)
                files[rel] = raw
        if not files or not (package.get("license") or license_file):
            raise ValueError("missing declared license evidence: " + name)
        for rel, raw in sorted(files.items()):
            destination = name + "-" + version + "/" + rel
            relative(destination)
            payload[destination] = raw
            record["licenses"].append({"source_path": rel, "bundle_path": destination,
                                      "bytes": len(raw), "sha256": sha(raw)})
        inventory["packages"].append(record)
    payload["DEPENDENCIES.json"] = (json.dumps(inventory, indent=2, sort_keys=True) + "\n").encode()
    # Validate all inputs before writing; matching generated bundles are reused.
    if output.exists():
        verify_bundle(output, inventory["lock_sha256"])
        if {p.relative_to(output).as_posix(): p.read_bytes() for p in output.rglob("*") if p.is_file()} != payload:
            raise ValueError("generated notices differ; use a fresh source checkout")
    else:
        output.mkdir(parents=True)
        for name, raw in payload.items():
            path = output / name
            path.parent.mkdir(parents=True, exist_ok=True)
            with path.open("xb") as stream:
                stream.write(raw)
    verify_bundle(output, inventory["lock_sha256"])
    return {"status": "COLLECTED_AND_VERIFIED", "packages": len(inventory["packages"]),
            "notice_files": len(payload) - 1, "inventory_sha256": sha(payload["DEPENDENCIES.json"]),
            "scope": inventory["scope"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--metadata", type=Path, required=True)
    parser.add_argument("--lock", type=Path, required=True)
    parser.add_argument("--cargo-home", type=Path, default=os.environ.get("CARGO_HOME"), required=False)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.cargo_home is None:
        parser.error("explicit Cargo home is required")
    print(json.dumps(collect(json.loads(args.metadata.read_bytes()), args.lock.read_bytes(),
                             args.cargo_home.resolve(), args.output.resolve()), indent=2))


if __name__ == "__main__":
    main()
