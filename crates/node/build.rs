fn main() {
    // Environment rustflags can replace even target-specific Cargo configuration.
    // Require the same target cfg that selects the backend in curve25519-dalek.
    if std::env::var("CARGO_CFG_CURVE25519_DALEK_BACKEND").as_deref() != Ok("serial") {
        panic!(
            "The daemon requires the serial curve25519-dalek backend. Restore the workspace \
             Cargo flags or include --cfg curve25519_dalek_backend=\"serial\" in custom rustflags."
        );
    }
}
