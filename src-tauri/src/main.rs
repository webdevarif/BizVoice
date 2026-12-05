// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Headless mode for other programs (Hermes Agent STT): runs before any
    // window, tray or single-instance check, so it works while the app is
    // open and exits when the transcript is written.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("transcribe") {
        std::process::exit(bizvoice_lib::cli_transcribe(&args[2..]));
    }
    bizvoice_lib::run()
}
