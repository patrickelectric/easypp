#!/usr/bin/env bash
set -euo pipefail

if (( $# < 2 || $# > 3 )); then
    printf 'Usage: %s <easypp-binary> <output-directory> [expected-tag]\n' "$0" >&2
    exit 2
fi

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
binary=$(realpath -- "$1")
output=$2
tag=${3-}
export LC_ALL=C

if [[ ${binary##*/} == *.exe ]]; then
    platform=windows-x86_64
elif [[ $(uname -s) == Darwin ]]; then
    platform=macos-aarch64
else
    header=$(readelf --file-header -- "$binary")
    segments=$(readelf --program-headers --wide -- "$binary")
    dynamic=$(readelf --dynamic -- "$binary")
    if [[ $segments == *INTERP* || $dynamic == *'(NEEDED)'* ]]; then
        printf 'Expected a statically linked Linux executable: %s\n' "$binary" >&2
        exit 1
    fi
    if [[ $header == *"Advanced Micro Devices X86-64"* ]]; then
        platform=linux-x86_64
    elif [[ $header == *AArch64* ]]; then
        platform=linux-aarch64
    else
        printf 'Expected a Linux x86-64 or AArch64 executable: %s\n' "$binary" >&2
        exit 1
    fi
fi

if identity=$("$binary" --version 2> /dev/null); then
    :
else
    # A cross built binary does not run here, use the workspace version instead
    identity="easypp $(sed -n 's/^version = "\(.*\)"/\1/p' "$repo/Cargo.toml" | head -n 1)"
fi
if [[ $identity =~ ^easypp\ ([0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?)$ ]]; then
    version=${BASH_REMATCH[1]}
else
    printf 'Unexpected easypp version output: %s\n' "$identity" >&2
    exit 1
fi
if [[ -n $tag && $tag != "v$version" ]]; then
    printf 'Tag %s does not match the binary version v%s\n' "$tag" "$version" >&2
    exit 1
fi

epoch=${SOURCE_DATE_EPOCH:-$(git -C "$repo" log -1 --format=%ct)}
name="easypp-$version-$platform"
workspace=$(mktemp -d)
trap 'rm -rf -- "$workspace"' EXIT

if [[ $platform == windows-* ]]; then
    archive="$name.zip"
    mkdir -p "$workspace/$name/bin"
    cp "$binary" "$workspace/$name/bin/easypp.exe"
    chmod 755 "$workspace/$name/bin/easypp.exe"
else
    archive="$name.tar.gz"
    mkdir -p "$workspace/$name/bin"
    cp "$binary" "$workspace/$name/bin/easypp"
    chmod 755 "$workspace/$name/bin/easypp"
fi
mkdir -p "$workspace/$name/share/licenses/easypp"
cp "$repo/LICENSE" "$workspace/$name/share/licenses/easypp/LICENSE"
chmod 644 "$workspace/$name/share/licenses/easypp/LICENSE"
if [[ $platform == windows-* ]]; then
    python - "$workspace" "$name" "$archive" "$epoch" << 'PY'
import os, sys, zipfile
from datetime import datetime, timezone

workspace, name, archive, epoch = sys.argv[1:]
root = os.path.join(workspace, name)
paths = [root]
for directory, dirs, files in os.walk(root):
    dirs.sort()
    for entry in sorted(dirs + files):
        paths.append(os.path.join(directory, entry))

stamp = datetime.fromtimestamp(int(epoch), timezone.utc)
date_time = (stamp.year, stamp.month, stamp.day, stamp.hour, stamp.minute, stamp.second)
with zipfile.ZipFile(os.path.join(workspace, archive), "w", zipfile.ZIP_DEFLATED) as z:
    for path in paths:
        name = os.path.relpath(path, workspace).replace(os.sep, "/")
        mode = 0o755 if os.access(path, os.X_OK) else 0o644
        if os.path.isdir(path):
            info = zipfile.ZipInfo(name + "/", date_time)
            info.external_attr = (mode << 16) | 0x10
            z.writestr(info, b"")
        else:
            info = zipfile.ZipInfo(name, date_time)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = mode << 16
            with open(path, "rb") as f:
                z.writestr(info, f.read())
PY
elif [[ $(uname -s) == Darwin ]]; then
    # BSD tar lacks --sort=name and --numeric-owner
    python3 - "$workspace" "$name" "$archive" "$epoch" << 'PY'
import gzip, os, sys, tarfile

workspace, name, archive, epoch = sys.argv[1:]
epoch = int(epoch)
root = os.path.join(workspace, name)
paths = [root]
for directory, dirs, files in os.walk(root):
    dirs.sort()
    for entry in sorted(dirs + files):
        paths.append(os.path.join(directory, entry))

with open(os.path.join(workspace, archive), "wb") as f:
    with gzip.GzipFile(filename="", mode="wb", fileobj=f, mtime=epoch) as gz:
        with tarfile.open(fileobj=gz, mode="w", format=tarfile.GNU_FORMAT) as tar:
            for path in paths:
                info = tar.gettarinfo(path, os.path.relpath(path, workspace))
                info.uid = info.gid = 0
                info.uname = info.gname = ""
                info.mtime = epoch
                if info.isfile():
                    with open(path, "rb") as src:
                        tar.addfile(info, src)
                else:
                    tar.addfile(info)
PY
else
    tar -C "$workspace" --sort=name --mtime="@$epoch" --numeric-owner --owner=0 --group=0 -cf - "$name" |
        gzip -n > "$workspace/$archive"
fi
(
    cd -- "$workspace"
    if command -v sha256sum > /dev/null; then
        sha256sum "$archive" > "$archive.sha256"
    else
        shasum -a 256 "$archive" > "$archive.sha256"
    fi
)

mkdir -p -- "$output"
cp "$workspace/$archive" "$workspace/$archive.sha256" "$output"
printf '%s\n' "$archive"
