Test-only RSA keys (PKCS#1 DER, base64) for the Cloudflare Access JWT
tests (`tests/v2_p0_6_cf_access.rs`). Generated with
`openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048` and
converted with `openssl rsa -traditional -outform DER`. They sign throwaway
test tokens only and protect nothing.
