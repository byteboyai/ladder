#!/usr/bin/env bash
# Creates the self-signed code-signing identity used for local builds, in its
# own keychain that stays locked. Whoever can use this key can build a program
# macOS takes for Ladder AI Helper, with its permissions, so it must not sit in
# the login keychain. Run in a real terminal: it asks for passwords.
set -euo pipefail
NAME="ByteBoy Local Signing"
KEYCHAIN="$HOME/Library/Keychains/byteboy-signing.keychain-db"
if [[ -f "$KEYCHAIN" ]]; then
  echo "$KEYCHAIN already exists"
  security find-identity -v -p codesigning "$KEYCHAIN"
  exit 0
fi
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"; security lock-keychain "$KEYCHAIN" 2>/dev/null || true' EXIT
chmod 700 "$TMP"
cat > "$TMP/cert.cnf" <<CNF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $NAME
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
CNF
# /usr/bin/openssl (LibreSSL) writes a p12 that `security import` can read.
/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
  -keyout "$TMP/key.pem" -out "$TMP/cert.pem" -config "$TMP/cert.cnf" 2>/dev/null
PASS="$(/usr/bin/openssl rand -hex 16)"
/usr/bin/openssl pkcs12 -export -inkey "$TMP/key.pem" -in "$TMP/cert.pem" \
  -out "$TMP/id.p12" -passout "pass:$PASS" -name "$NAME"

echo "Choose a password for the new signing keychain (use one you use nowhere else)."
security create-keychain "$KEYCHAIN"
security set-keychain-settings -l -u -t 300 "$KEYCHAIN" # lock on sleep and after 5 min
security import "$TMP/id.p12" -k "$KEYCHAIN" -P "$PASS" -T /usr/bin/codesign
echo "Enter that password again so codesign may use the key."
security set-key-partition-list -S apple-tool:,apple: -s "$KEYCHAIN" >/dev/null
security add-trusted-cert -p codeSign -k "$KEYCHAIN" "$TMP/cert.pem"

# codesign finds identities only in keychains on the search list.
EXISTING=()
while IFS= read -r line; do
  line="${line#"${line%%[![:space:]]*}"}"
  line="${line%\"}"
  EXISTING+=("${line#\"}")
done < <(security list-keychains -d user)
security list-keychains -d user -s "${EXISTING[@]}" "$KEYCHAIN"
security find-identity -v -p codesigning "$KEYCHAIN" | grep -F "\"$NAME\""
