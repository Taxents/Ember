#!/bin/bash
# Makes the certificate Ember.app is signed with, once. Apple vouches for none of it (that takes a
# paid account), so it doesn't spare anyone the first "Open Anyway". What it does is tell the
# Keychain and macOS' permissions that an update is still the same Ember.
#   tools/mac/certificate.sh path/to/a/folder/outside/the/repository
# writes ember-mac.p12 and what to put in GitHub's two secrets, MAC_CERTIFICATE and
# MAC_CERTIFICATE_PASSWORD (Settings > Secrets and variables > Actions). Keep the folder as you keep
# ember.key: with another certificate, everyone is asked about everything once more.
set -euo pipefail
dir=$1
case "$(cd "$(dirname "$dir")" && pwd)/" in
    "$(cd "$(dirname "$0")/../.." && pwd)/"*) echo "not inside the repository" >&2; exit 1 ;;
esac
if [ -e "$dir/ember-mac.p12" ]; then
    echo "$dir/ember-mac.p12 is already there; it isn't replaced" >&2
    exit 1
fi
umask 077
mkdir -p "$dir"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cat > "$work/conf" <<'CONF'
[req]
distinguished_name = name
x509_extensions = for
prompt = no
[name]
CN = Ember
[for]
basicConstraints = critical, CA:false
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
CONF
openssl req -x509 -newkey rsa:3072 -nodes -days 7300 -config "$work/conf" \
    -keyout "$work/key.pem" -out "$work/cert.pem" 2> /dev/null
openssl rand -hex 24 | tr -d '\n' > "$dir/MAC_CERTIFICATE_PASSWORD.txt"
openssl pkcs12 -export -name Ember -inkey "$work/key.pem" -in "$work/cert.pem" \
    -out "$dir/ember-mac.p12" -passout "file:$dir/MAC_CERTIFICATE_PASSWORD.txt"
base64 < "$dir/ember-mac.p12" | tr -d '\n' > "$dir/MAC_CERTIFICATE.txt"
echo "Made in $dir. Put the two .txt files in the GitHub secrets of the same names."
