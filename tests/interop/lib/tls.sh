# Shared TLS helpers for the interop test suite.
#
# Sourced by the peer scripts that run the mutual TLS tests (TESTS 6 and 7).
#
# A test CA signs one end-entity certificate per node, and each side trusts
# only the CA. The CA is needed: wolfSSL (DTNME) refuses to load a CA:FALSE
# certificate as a trust anchor, and rustls (Hardy) refuses a CA:TRUE
# certificate as a peer's end-entity certificate, so no single self-signed
# certificate serves both. The files are named .crt and .key rather than .pem;
# all of them are PEM.

# quiet_openssl ARGS...
#
# Runs openssl with ARGS, printing its standard error only when it fails.
quiet_openssl() {
    local stderr status=0
    stderr=$(openssl "$@" 2>&1 >/dev/null) || status=$?
    if [ "$status" -ne 0 ]; then
        printf 'openssl %s failed:\n%s\n' "$1" "$stderr" >&2
    fi
    return "$status"
}

# make_tls_ca DIR NAME
#
# Writes a self-signed CA certificate and its P-256 private key to
# DIR/NAME.crt and DIR/NAME.key, valid for one day.
make_tls_ca() {
    local dir="$1" name="$2"
    cat > "$dir/$name.cnf" << CNF
[req]
distinguished_name = dn
prompt = no
x509_extensions = ext

[dn]
CN = Hardy interop test CA $name

[ext]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
CNF
    quiet_openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
        -days 1 -config "$dir/$name.cnf" \
        -keyout "$dir/$name.key" -out "$dir/$name.crt"
}

# make_tls_identity DIR NAME NODE_NUM CA_NAME
#
# Writes an end-entity certificate for ipn:NODE_NUM.0, signed by the CA in
# DIR/CA_NAME.crt and DIR/CA_NAME.key, and its P-256 private key to
# DIR/NAME.crt and DIR/NAME.key, valid for one day. The certificate serves
# both TLS roles and names the node three ways, one for each check made on
# it:
#   - DNS:localhost, which Hardy verifies when it dials a loopback address;
#   - IP:127.0.0.1, which a peer that verifies the dialled address checks
#     (RFC 9174 Section 4.4.1, Network Address);
#   - otherName id-on-bundleEID ipn:NODE_NUM.0 (RFC 9174 Section 4.4.1,
#     NODE-ID), for a peer that authenticates node IDs.
make_tls_identity() {
    local dir="$1" name="$2" node_num="$3" ca="$4"
    cat > "$dir/$name.cnf" << CNF
[req]
distinguished_name = dn
prompt = no

[dn]
CN = localhost

[ext]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = serverAuth, clientAuth
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid
subjectAltName = DNS:localhost, IP:127.0.0.1, otherName:1.3.6.1.5.5.7.8.11;IA5:ipn:$node_num.0
CNF
    quiet_openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
        -config "$dir/$name.cnf" -keyout "$dir/$name.key" -out "$dir/$name.csr" \
        && quiet_openssl x509 -req -in "$dir/$name.csr" -days 1 \
            -CA "$dir/$ca.crt" -CAkey "$dir/$ca.key" -CAcreateserial \
            -extfile "$dir/$name.cnf" -extensions ext -out "$dir/$name.crt"
}

# peer_sent_tls_alert ALERT
#
# Returns 0 when the last hardy_ping failed to dial (exit code 2) because the
# peer sent the fatal TLS alert ALERT, named as rustls names it
# (CertificateRequired, UnknownCA). bp ping exits 2 for a local error too,
# such as an unreadable certificate, so the alert is what shows that the
# peer refused the handshake.
peer_sent_tls_alert() {
    [ "$PING_EXIT" -eq 2 ] && grep -qF "received fatal alert: $1" <<< "$PING_OUTPUT"
}
