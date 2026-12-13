//! Command-line argument definitions via `clap`.

use std::net::SocketAddr;

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "zotmcp", version, about = "Zotero semantic library MCP server")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start the MCP server (`stdio` or `http` transport).
    Serve(ServeArgs),
    /// Run Zotero library synchronization.
    Sync(SyncArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Transport {
    Stdio,
    Http,
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    #[arg(long, value_enum, default_value_t = Transport::Stdio)]
    pub transport: Transport,

    #[arg(long, default_value = "127.0.0.1:8080")]
    pub bind: SocketAddr,

    #[arg(long)]
    pub profile: Option<String>,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Run one incremental delta sync and exit.
    #[arg(long)]
    pub once: bool,

    #[arg(long)]
    pub profile: Option<String>,
}
