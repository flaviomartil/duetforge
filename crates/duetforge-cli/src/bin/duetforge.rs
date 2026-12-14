//! `duetforge` — forge-native binary: mcp | serve | chat | submit | status |
//! login | import-cookies (+ owner client verbs).

use clap::Parser;
use duetforge_cli::{dispatch_forge, ForgeCli};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = ForgeCli::parse();
    std::process::exit(dispatch_forge(cli).await);
}
