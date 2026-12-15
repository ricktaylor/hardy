#!/bin/sh
# Generates the CA and server certificate of the TLS-only test PostgreSQL
# server into /out/certs, owned by the owner of /out so the host user can
# read and remove them. A certificate valid for at least another day is
# kept.
set -eu

certs=/out/certs
mkdir -p "$certs"
cd "$certs"
apk add --no-cache openssl >/dev/null

if [ -f server.crt ] && openssl x509 -checkend 86400 -noout -in server.crt >/dev/null; then
	exit 0
fi

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
	-keyout ca.key -out ca.crt -days 30 -subj "/CN=Hardy test CA" \
	-addext "basicConstraints=critical,CA:TRUE" \
	-addext "keyUsage=critical,keyCertSign,cRLSign"

openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
	-keyout server.key -out server.csr -subj "/CN=localhost"

cat > server.ext <<'EXT'
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1
EXT

openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
	-days 30 -extfile server.ext -out server.crt

rm -f ca.key ca.srl server.csr server.ext
chmod 644 ca.crt server.crt server.key
chown -R "$(stat -c %u:%g /out)" "$certs"
