//! Synthetic TLS fixtures for the Hub SMTP notification tests (HUB-02).
//!
//! These files are test-only, synthetic certificates for loopback tests; they
//! protect no real service and are never installed into a production trust
//! store. They were generated with the Nix-provided OpenSSL 3.5.9 binary:
//!
//! ```sh
//! openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 \
//!   -pkeyopt ec_param_enc:named_curve -out ca.key
//! openssl req -x509 -new -key ca.key -sha256 -days 36500 \
//!   -subj "/CN=3GPP Glue Hub Fixture CA" \
//!   -addext "basicConstraints=critical,CA:TRUE" \
//!   -addext "keyUsage=critical,keyCertSign,cRLSign" -out ca.cert
//! openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 \
//!   -pkeyopt ec_param_enc:named_curve -out server.key
//! openssl req -new -key server.key -subj "/CN=localhost" -out server.csr
//! cat > server.ext <<'EOF'
//! basicConstraints=critical,CA:FALSE
//! keyUsage=critical,digitalSignature
//! extendedKeyUsage=serverAuth
//! subjectAltName=DNS:localhost,IP:127.0.0.1
//! EOF
//! openssl x509 -req -in server.csr -CA ca.cert -CAkey ca.key -CAcreateserial \
//!   -out server.cert -days 36500 -sha256 -extfile server.ext
//! openssl x509 -in ca.cert -outform DER -out ca.cert.der
//! openssl x509 -in server.cert -outform DER -out server.cert.der
//! openssl pkcs8 -topk8 -nocrypt -in server.key -outform DER -out server.key.der
//! ```
//!
//! Files:
//!
//! * `ca.cert.der` — root CA certificate DER, added to the client trust store
//!   through the test/private-CA `with_extra_root_der` seam.
//! * `server.cert.der` — leaf certificate DER (`CN=localhost`, SAN
//!   `DNS:localhost, IP:127.0.0.1`, valid 2026-12-23 to 2126-11-29).
//! * `server.key.der` — PKCS#8 DER private key for the leaf certificate.
//!
//! The CA key, leaf key PEM and signing files were deleted after conversion;
//! only the DER files needed by the tests are committed.
