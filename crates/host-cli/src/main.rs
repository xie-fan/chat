fn main() {
    if host_runtime::maybe_run_mcp_bridge() {
        return;
    }
    host_runtime::run_headless_cli();
}
