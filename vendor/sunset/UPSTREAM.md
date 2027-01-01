# Sunset provenance

Vendored from the crates.io sunset 0.6.0 source distribution, fetched for this integration.
Original archive SHA-256 3b52312b804ac95f10d3963f6ef5889117ad678bd6ce977be4aa4cf491bad78f

Upstream project https://github.com/mkj/sunset
License 0BSD, original LICENSE retained.

Local changes add three server channel methods to Runner for sending exit status,
EOF and CLOSE. Receiving EOF does not echo it automatically because SSH channel
EOF is directional. The packet encoding and cryptographic implementations remain
upstream code.

The X25519 key constructor receives a prefilled 32-byte entropy buffer so a
system entropy failure propagates as an error instead of panicking in the
infallible rand_core adapter. The bytes are not expanded or transformed by
this adapter. Dalek performs the unchanged X25519 operations.

Sensitive HMAC key variants erase themselves on drop. Temporary derived-key,
IV and derivation-block buffers use zeroize::Zeroizing. The upstream sha2
zeroize feature is enabled so SHA-256 contexts erase their internal state.
These changes affect memory cleanup only.

Whitespace-only cleanup removes trailing spaces and extra final blank lines in
README.md, changelog.md and src/ident.rs.
