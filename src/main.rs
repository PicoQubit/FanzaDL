mod app;
mod auth;
mod cli;
mod dcv;
mod dmm;
mod parts;
mod rights;
mod tui;
mod wsdcf;

use std::io::IsTerminal;

use anyhow::{Result, bail};
use clap::Parser;

use crate::app::AppContext;
use crate::cli::Cli;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let ctx = AppContext::new(cli.data_dir, cli.json)?;

    match cli.command {
        Some(command) => cli::run(&ctx, command).await,
        None if std::io::stdin().is_terminal() => tui::run(&ctx).await,
        None => bail!(
            "No command provided in non-interactive mode. Run with --help to see available commands."
        ),
    }
}
