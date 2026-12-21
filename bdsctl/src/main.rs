fn main() {
    if let Err(error) = bdsctl::run() {
        eprintln!("bdsctl: {error:#}");
        std::process::exit(bdsctl::startup::exit_status(&error));
    }
}
