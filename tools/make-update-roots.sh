#!/bin/sh
# Writes the root certificates the app trusts when it checks GitHub for updates, from this Mac's
# system roots. Run it again if GitHub or its download servers move to a root not listed here.
# The app checks https://api.github.com and downloads from github.com, which redirects to
# release-assets.githubusercontent.com.
set -e
cd "$(dirname "$0")/.."
KEYCHAIN=/System/Library/Keychains/SystemRootCertificates.keychain
OUT=crates/app-3ds/src/update_roots.pem
: > "$OUT"
for name in "ISRG Root X1" "ISRG Root X2" \
  "USERTrust ECC Certification Authority" "USERTrust RSA Certification Authority" \
  "Sectigo Public Server Authentication Root E46" "Sectigo Public Server Authentication Root R46" \
  "DigiCert Global Root CA" "DigiCert Global Root G2" "DigiCert Global Root G3" \
  "DigiCert High Assurance EV Root CA"; do
  pem=$(security find-certificate -a -p -c "$name" "$KEYCHAIN")
  count=$(printf '%s\n' "$pem" | grep -c BEGIN || true)
  if [ "$count" != 1 ]; then
    echo "Found $count certificates for $name, not 1." >&2
    exit 1
  fi
  printf '# %s\n%s\n' "$name" "$pem" >> "$OUT"
done
echo "Wrote $OUT"
