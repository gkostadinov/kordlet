//! Stand-in for the Codex CLI that replays recorded wire transcripts (see `kordlet_testkit::fake_cli::codex`).

fn main() {
    std::process::exit(kordlet_testkit::fake_cli::codex::main());
}
