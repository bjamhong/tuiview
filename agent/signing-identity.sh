#!/bin/sh
# Make the code-signing identity agent/build.sh signs with, if there is none yet.
#
#   agent/signing-identity.sh                    # in your login keychain
#   KEYCHAIN=/path/to.keychain agent/signing-identity.sh
#
# A self-signed certificate is enough: macOS ties the agent's Screen Recording
# permission to whatever signed it, so what matters is signing every build with the
# same one. Run it once per Mac you build on; it does nothing if the identity exists.
#
# The first build after this may ask whether codesign can use the key. Choose
# "Always Allow" so later builds don't ask.
set -eu
name=${TUIVIEW_AGENT_SIGN:-tuiview agent signing}
keychain=${KEYCHAIN:-$(security default-keychain -d user | sed 's/^ *"//; s/" *$//')}

if security find-certificate -c "$name" "$keychain" >/dev/null 2>&1; then
    echo "already there: \"$name\" in $keychain"
    exit 0
fi

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
# The system's openssl: its PKCS#12 files are ones `security import` can read.
ssl=/usr/bin/openssl
$ssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj "/CN=$name" \
    -keyout "$dir/key.pem" -out "$dir/cert.pem" \
    -addext "basicConstraints=critical,CA:false" \
    -addext "keyUsage=critical,digitalSignature" \
    -addext "extendedKeyUsage=critical,codeSigning" 2>/dev/null
pass=$($ssl rand -hex 16)
$ssl pkcs12 -export -inkey "$dir/key.pem" -in "$dir/cert.pem" -name "$name" \
    -out "$dir/identity.p12" -passout "pass:$pass"
security import "$dir/identity.p12" -k "$keychain" -P "$pass" -T /usr/bin/codesign >/dev/null
echo "made \"$name\" in $keychain"
