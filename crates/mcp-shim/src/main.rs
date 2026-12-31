fn main() {
    if let Err(e) = cortadis_mcp_shim::run(std::env::args().skip(1).collect()) {
        eprintln!("cortadis-mcp-shim: {e}");
        std::process::exit(1);
    }
}
