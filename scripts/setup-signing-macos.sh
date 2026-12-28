#!/usr/bin/env bash
# Create a self-signed code signing certificate for local Detent builds, once per Mac.
#
# macOS ties Accessibility and Input Monitoring approvals to an app's signature. An ad-hoc
# signature changes with every build, so every rebuild loses them. A fixed certificate keeps
# the signature's identity the same. bundle-macos.sh uses it whenever it exists.
#
# The certificate lives in a keychain of its own, readable only by this user. Your login
# keychain, keychain search list and system trust settings are left alone.
set -euo pipefail

SIGN_DIR="${DETENT_SIGNING_DIR:-$HOME/Library/Application Support/detent/signing}"
KEYCHAIN="$SIGN_DIR/detent.keychain-db"
PASSWORD_FILE="$SIGN_DIR/keychain-password"

if [[ -f "$KEYCHAIN" && -s "$PASSWORD_FILE" ]]; then
  echo "Signing certificate already set up: $SIGN_DIR"
  exit 0
fi
if [[ -e "$KEYCHAIN" || -e "$PASSWORD_FILE" ]]; then
  echo "Error: $SIGN_DIR is incomplete. Look at it and move it aside before running this again." >&2
  exit 1
fi

umask 077
mkdir -p "$SIGN_DIR"
TMP="$(mktemp -d)"
DONE=0
cleanup() {
  rm -rf "$TMP"
  if [[ "$DONE" != 1 ]]; then
    security delete-keychain "$KEYCHAIN" 2>/dev/null || true
    rm -f "$PASSWORD_FILE"
  fi
}
trap cleanup EXIT

cat > "$TMP/cert.conf" <<'CONF'
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = Detent Local Signing
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
CONF

openssl rand -hex 24 > "$PASSWORD_FILE"
PASSWORD="$(cat "$PASSWORD_FILE")"
/usr/bin/openssl req -x509 -newkey rsa:2048 -sha256 -nodes -days 7300 \
  -config "$TMP/cert.conf" -keyout "$TMP/key.pem" -out "$TMP/cert.pem" 2>/dev/null
/usr/bin/openssl pkcs12 -export -inkey "$TMP/key.pem" -in "$TMP/cert.pem" \
  -name "Detent Local Signing" -out "$TMP/cert.p12" -passout "file:$PASSWORD_FILE"

security create-keychain -p "$PASSWORD" "$KEYCHAIN"
security unlock-keychain -p "$PASSWORD" "$KEYCHAIN"
# No idle timeout: a slow build must not find it locked again when it comes to sign.
security set-keychain-settings "$KEYCHAIN"
security import "$TMP/cert.p12" -k "$KEYCHAIN" -P "$PASSWORD" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple: -s -k "$PASSWORD" "$KEYCHAIN" >/dev/null
DONE=1
echo "Created signing certificate: $SIGN_DIR"
