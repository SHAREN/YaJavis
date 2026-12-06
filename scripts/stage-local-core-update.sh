#!/bin/sh
# Local maintenance helper for the ordinary Jarvis supervisor update contract.
# Inputs: an already transferred candidate, its expected SHA256 and version,
# the expected current SHA256. Run only during owner-approved maintenance.
# Does not change authentication, firmware, network or plugin configuration.
set -eu
[ "$#" -eq 4 ] || { echo "usage: $0 candidate sha256 version current-sha256" >&2; exit 2; }
candidate=$1
digest=$2
version=$3
current=$4
D=/data/opt/jarvisd
NEXT=$D/jarvisd.next-rust
PENDING=$D/update-rust.json
PREVIOUS=$D/jarvisd.prev-rust
hash(){ sha256sum "$1" | awk '{print $1}'; }
fail(){ printf 'FAIL %s\n' "$*" >&2; exit 1; }
valid_hash(){ printf '%s\n' "$1" | grep -Eq '^[0-9a-f]{64}$'; }
valid_hash "$digest" && valid_hash "$current" || fail hash-format
printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([-a-zA-Z0-9.]*)$' || fail version-format
[ -f "$candidate" ] && [ ! -L "$candidate" ] || fail candidate
[ "$(hash "$candidate")" = "$digest" ] || fail candidate-checksum
[ "$(hash "$D/jarvisd")" = "$current" ] || fail current-checksum
for f in "$NEXT" "$PENDING" "$PREVIOUS" "$D/update-rust.write" "$NEXT.part"; do
 [ ! -e "$f" ] && [ ! -L "$f" ] || fail update-already-present
done
[ -x "$D/jarvis-supervisor" ] && [ -s /tmp/jarvisd/rust.ready ] || fail supervisor
[ "$(df -k /data | awk 'NR==2 {print $4}')" -ge 34500 ] || fail storage
[ "$(awk '/^MemAvailable:/ {print $2}' /proc/meminfo)" -ge 65536 ] || fail memory
health=$(wget -q -T 3 -O - http://127.0.0.1:8080/healthz) || fail health
echo "$health" | grep -q '"ready":true' || fail not-ready
echo "$health" | grep -q '"mic":true' || fail mic
# This helper is deliberately limited to module-free, owner-built images.
chmod 700 "$candidate"
image=$("$candidate" core-info) || fail candidate-image
echo "$image" | grep -Fq '"format":"yajavis-rust-1"' || fail format
echo "$image" | grep -Fq '"arch":"arm64"' || fail architecture
echo "$image" | grep -Fq "\"version\":\"$version\"" || fail candidate-version
echo "$image" | grep -Fq '"modules":[]' || fail candidate-modules
"$D/jarvisd" core-info | grep -Fq '"modules":[]' || fail installed-modules
# The supervisor validates the same checksum, commits the image and manages
# the startup rollback. Only its normal pending-update protocol is used.
umask 077
cp "$candidate" "$NEXT.part" || fail copy
chmod 755 "$NEXT.part"
[ "$(hash "$NEXT.part")" = "$digest" ] || fail copied-checksum
mv "$NEXT.part" "$NEXT"
sync
printf '{"version":"%s","sha256":"%s"}\n' "$version" "$digest" > "$D/update-rust.write"
mv "$D/update-rust.write" "$PENDING"
sync
echo "STAGED version=$version sha256=$digest"
# The caller must independently verify idle state before restarting via
# the existing service manager and verify health, microphone and VPN after.
