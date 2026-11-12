//! The test-kit command line.

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("diff") => kordlet_testkit::diff::main(args.collect()),
        _ => {
            eprintln!("usage: kordlet-testkit diff --v1 <url> --v2 <url> --routes <file>");
            ExitCode::from(2)
        }
    }
}
