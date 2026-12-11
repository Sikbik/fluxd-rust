fn main() {
    fluxd::crypto_rng::disable_core_dumps();
    fluxd::configure_allocator_for_low_memory();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    if let Err(err) = rt.block_on(fluxd::run_entry(true)) {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
