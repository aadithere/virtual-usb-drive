fn main() {
    // WinFsp is linked with delay loading so the engine can start (and show a
    // clear error) even when the WinFsp driver is not installed.
    winfsp::build::winfsp_link_delayload();
}
