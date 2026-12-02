//! `intentocracy`: the human CLI (Python `intentocracy.cli:main`). `daemon run` serves the control plane in this process.
fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(intentocracy_core::cli::main_with(&argv));
}
