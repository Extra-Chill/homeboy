#!/usr/bin/env bash
# Exercise the build preflight and release packager without installing a cross-toolchain.
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "$0")" && pwd)"
builder="$script_dir/build-macos-on-linux.sh"
packager="$script_dir/macos-cross/package.py"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cd "$work"

# Stop at the first tool setup call and record the limit it inherited.
mkdir mock-bin
cat > mock-bin/python3 <<'SH'
#!/usr/bin/env bash
ulimit -Sn
exit 77
SH
chmod +x mock-bin/python3
status=0
(
  ulimit -Sn 1024 && PATH="$work/mock-bin:$PATH" "$builder" unused
) > inherited-limit || status=$?
test "$status" -eq 77
grep -Fx 65536 inherited-limit

status=0
(
  ulimit -n 1024 && PATH="$work/mock-bin:$PATH" "$builder" unused
) > inherited-limit 2> error || status=$?
test "$status" -eq 1
test ! -s inherited-limit
grep -F 'raise the hard limit (currently 1024) before building' error

python3 - <<'PY'
import struct
from pathlib import Path


def dylib(command, name):
    name = name.encode() + b"\0"
    size = 24 + (len(name) + 7) // 8 * 8
    return struct.pack("<6I", command, size, 24, 0, 0, 0) + name.ljust(size - 24, b"\0")


def fixture(name, *, cpu=0x100000C, signature=True, extra=b""):
    commands = [dylib(0xC, "/usr/lib/libSystem.B.dylib"),
                dylib(0xC, "/System/Library/Frameworks/Security.framework/Versions/A/Security")]
    if extra:
        commands.append(extra)
    blob = b""
    if signature:
        blob = struct.pack(">5I", 0xFADE0CC0, 20, 1, 0, 20)
        commands.append(struct.pack("<4I", 0x1D, 16, 32 + sum(map(len, commands)) + 16, len(blob)))
    header = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 2, len(commands), sum(map(len, commands)), 0, 0)
    Path(name).write_bytes(header + b"".join(commands) + blob)


fixture("valid")
fixture("wrong-arch", cpu=0x1000007)
fixture("unsigned", signature=False)
fixture("relative", extra=dylib(0x80000018, "@rpath/libforeign.dylib"))
fixture("foreign", extra=dylib(0xC, "/opt/local/libforeign.dylib"))
Path("truncated").write_bytes(Path("valid").read_bytes()[:-1])
Path("not-macho").write_text("not an executable" * 4)
PY

reject() {
  if python3 "$packager" "$1" rejected 'cargo fixture' > error 2>&1; then
    echo "unexpectedly packaged $1" >&2
    exit 1
  fi
  grep -F "$2" error
  test ! -e rejected
}
reject not-macho 'expected a thin Mach-O arm64 executable'
reject wrong-arch 'expected a thin Mach-O arm64 executable'
reject unsigned 'code signature is missing'
reject truncated 'invalid Mach-O code signature bounds'
reject relative 'non-system dylib: @rpath/libforeign.dylib'
reject foreign 'non-system dylib: /opt/local/libforeign.dylib'

for doc in README.md CHANGELOG.md LICENSE; do
  printf '%s\n' "$doc" > "$doc"
done
python3 "$packager" valid 'out dir' 'cargo fixture'
python3 - <<'PY'
import hashlib
import json
import tarfile
from pathlib import Path

out = Path("out dir")
target = "aarch64-apple-darwin"
root = f"homeboy-{target}"
name = f"{root}.tar.xz"
archive = out / name
manifest = out / f"{target}-dist-manifest.json"
sidecar = out / f"{name}.sha256"
assert set(out.iterdir()) == {archive, manifest, sidecar}
with tarfile.open(archive, "r:xz") as bundle:
    assert bundle.getmember(root).isdir()
    files = {"homeboy": "valid", **{doc: doc for doc in ("README.md", "CHANGELOG.md", "LICENSE")}}
    assert set(bundle.getnames()) == {root, *(f"{root}/{file}" for file in files)}
    for file, original in files.items():
        member = bundle.getmember(f"{root}/{file}")
        assert member.isfile() and member.mode == (0o755 if file == "homeboy" else 0o644)
        assert bundle.extractfile(member).read() == Path(original).read_bytes()
digest = hashlib.sha256(archive.read_bytes()).hexdigest()
assert sidecar.read_bytes() == f"{digest} *{name}\n".encode()
data = json.loads(manifest.read_text())
artifact = data["artifacts"][name]
assert artifact["name"] == name and artifact["target_triples"] == [target]
assert artifact["checksum"] == sidecar.name and artifact["checksums"] == {"sha256": digest}
assert data["artifacts"][sidecar.name]["kind"] == "checksum"
assert {asset["path"] for asset in artifact["assets"]} == set(files)
asset, = (asset for asset in artifact["assets"] if asset["kind"] == "executable")
assert asset["path"] == "homeboy"
binary = data["assets"][asset["id"]]
assert binary["target_triples"] == [target]
assert binary["linkage"]["system"][0]["path"] == "/usr/lib/libSystem.B.dylib"
assert data["systems"][binary["system"]]["build_environment"] == {"linux": {}}
print("ok: dist archive, checksum and local manifest")
PY
