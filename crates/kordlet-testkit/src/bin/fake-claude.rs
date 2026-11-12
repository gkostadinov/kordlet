//! Stand-in for the Claude Code CLI that replays recorded wire transcripts (see `kordlet_testkit::fake_cli::claude`).

fn main() {
    std::process::exit(kordlet_testkit::fake_cli::claude::main());
}
