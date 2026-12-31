mod commands;
mod config;
mod models;
mod requests;
mod utils;

use clap::{Parser, Subcommand};
use commands::*;
use std::process::ExitCode;

#[derive(Parser)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum Commands {
    Create {
        #[arg(short, long, default_value_t = false)]
        save: bool,
    },

    #[command(visible_alias = "bal")]
    Balance {},

    Send {
        #[arg(short, long)]
        to: String,

        #[arg(short, long)]
        amount: String,

        /// On a deployer-share refusal, wait and resend the same signed transfer once.
        #[arg(long)]
        retry_deployer_share: bool,
    },

    /// Check the original Protocol 7 deploy once, without signing or resubmitting.
    Reconcile {
        #[arg(long)]
        deploy_id: String,
    },

    #[command(visible_alias = "hist")]
    History {
        #[arg(short, long)]
        limit: Option<u32>,
    },

    Export {
        #[arg(short, long, value_enum, default_value_t = ExportFormat::Json)]
        format: ExportFormat,

        #[arg(short, long)]
        output: Option<String>,

        #[arg(short, long)]
        limit: Option<u32>,
    },
}

impl Cli {
    pub fn print_default_help() {
        println!("ASI Chain Wallet CLI\n");
        println!("Use 'help' to see available commands");
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    dotenv::dotenv().ok();

    let cli = Cli::parse();
    let config = match config::Config::from_env() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("Error loading configuration: {}", e);
            return ExitCode::FAILURE;
        }
    };

    let result = match &cli.command {
        Some(Commands::Create { save }) => handle_create_wallet(*save),
        Some(Commands::Balance {}) => handle_get_balance(&config).await,
        Some(Commands::Send {
            to,
            amount,
            retry_deployer_share,
        }) => handle_send(&config, to, amount, *retry_deployer_share).await,
        Some(Commands::Reconcile { deploy_id }) => protocol7::reconcile(&config, deploy_id).await,
        Some(Commands::History { .. } | Commands::Export { .. })
            if matches!(config.protocol, config::Protocol::Native(_)) =>
        {
            Err(anyhow::anyhow!(
                "Protocol 7 transfer history and export are unavailable"
            ))
        }
        Some(Commands::History { limit }) => handle_get_history(&config, *limit).await,
        Some(Commands::Export {
            format,
            output,
            limit,
        }) => handle_export(&config, format, output.as_deref(), *limit).await,
        None => {
            Cli::print_default_help();
            Ok(())
        }
    };

    if let Err(e) = result {
        eprintln!("Error: {e:#}");
        // Return normally so errors that own resources (e.g. PersistError's
        // temporary wallet file) are dropped before the process exits.
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
