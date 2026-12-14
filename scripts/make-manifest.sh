#!/usr/bin/env bash
# Build and sign latest.json, the release manifest ibd trusts.
#
#   scripts/make-manifest.sh VERSION BASE_URL DIST_DIR KEY_PEM [NOTES] > latest.json
#
# DIST_DIR holds the release's programs named <program>-<arch>-linux (e.g.
# ibd-x86_64-linux, inferencebuddy-aarch64-linux); BASE_URL is where they'll be downloaded
# from. KEY_PEM is the ed25519 release key (openssl genpkey -algorithm ed25519); its public
# half is ibd/release-key.pub. Needs openssl and python3.
set -euo pipefail
version=$1 base=$2 dist=$3 key=$4 notes=${5:-}
manifest=$(python3 - "$version" "$base" "$dist" "$notes" <<'EOF'
import hashlib, json, os, sys
version, base, dist, notes = sys.argv[1:5]
files = {}
for name in sorted(os.listdir(dist)):
    for prog in ("inferencebuddy", "ibd"):
        if name.startswith(prog + "-") and name.endswith("-linux"):
            target = name[len(prog) + 1:]
            sha = hashlib.sha256(open(os.path.join(dist, name), "rb").read()).hexdigest()
            files.setdefault(target, {})[prog] = {"url": f"{base.rstrip('/')}/{name}", "sha256": sha}
            break
if not files:
    sys.exit(f"no <program>-<arch>-linux files in {dist}")
print(json.dumps({"version": version, "notes": notes, "files": files}, separators=(",", ":")), end="")
EOF
)
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
printf '%s' "$manifest" > "$tmp"
sig=$(openssl pkeyutl -sign -rawin -inkey "$key" -in "$tmp" | od -An -tx1 | tr -d ' \n')
python3 -c 'import json,sys; print(json.dumps({"manifest": sys.argv[1], "sig": sys.argv[2]}, indent=1))' "$manifest" "$sig"
