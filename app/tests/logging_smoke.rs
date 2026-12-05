#[test]
fn logging_smoke() {
    logos::logging::init(std::path::Path::new("/tmp/opencode/test.logos.log"));
    tracing::error!("ERROR line test");
    tracing::info!("INFO line test");
    tracing::warn!("WARN line test");
    println!("=== marker: all events emitted ===");
}
