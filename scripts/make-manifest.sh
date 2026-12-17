#!/usr/bin/env bash
# Build and sign latest.json, the release manifest ibd trusts.
#
#   scripts/make-manifest.sh VERSION BASE_URL DIST_DIR KEY_PEM [NOTES] > latest.json
#
# DIST_DIR holds the release's programs named <program>-<arch>-linux or
# <program>-<arch>-windows.exe or <program>-<arch>-macos (e.g. ibd-x86_64-linux, inferencebuddy-aarch64-linux,
# ibd-x86_64-windows.exe); BASE_URL is where they'll be downloaded from. KEY_PEM is the
# ed25519 release key (openssl genpkey -algorithm ed25519); its public half is
# ibd/release-key.pub. Needs openssl and python3.
set -euo pipefail
version=$1 base=$2 dist=$3 key=$4 notes=${5:-}
manifest=$(python3 - "$version" "$base" "$dist" "$notes" <<'EOF'
import hashlib, json, os, sys
version, base, dist, notes = sys.argv[1:5]
files = {}
for name in sorted(os.listdir(dist)):
    for prog in ("inferencebuddy", "ibd"):
        if not name.startswith(prog + "-"):
            continue
        rest = name[len(prog) + 1:]
        if rest.endswith("-windows.exe"):
            target, key = rest[:-4], prog + ".exe"
        elif rest.endswith("-windows") or rest.endswith("-linux") or rest.endswith("-macos"):
            target, key = rest, prog
        else:
            continue
        sha = hashlib.sha256(open(os.path.join(dist, name), "rb").read()).hexdigest()
        files.setdefault(target, {})[key] = {"url": f"{base.rstrip('/')}/{name}", "sha256": sha}
        break
if not files:
    sys.exit(f"no <program>-<arch>-linux, -macos or -windows.exe files in {dist}")
print(json.dumps({"version": version, "notes": notes, "files": files}, separators=(",", ":")), end="")
EOF
)
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
printf '%s' "$manifest" > "$tmp"
sig=$(openssl pkeyutl -sign -rawin -inkey "$key" -in "$tmp" | od -An -tx1 | tr -d ' \n')
python3 -c 'import json,sys; print(json.dumps({"manifest": sys.argv[1], "sig": sys.argv[2]}, indent=1))' "$manifest" "$sig"
