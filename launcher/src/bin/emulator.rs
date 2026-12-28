//! Stands in for the Android SDK's `emulator`. See `droidvm_launcher::emulator`.

fn main() {
    std::process::exit(droidvm_launcher::emulator::main());
}
