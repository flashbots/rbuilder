//! CLI tool to validate a rbuilder config file

use clap::Parser;
use rbuilder::live_builder::config::Config;
use rbuilder_config::load_toml_config;
use std::path::PathBuf;

#[derive(Parser, Debug)]
struct Cli {
    #[clap(long, help = "Config file path", env = "RBUILDER_CONFIG")]
    config: PathBuf,
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let cli = Cli::parse();

    let config_path = &cli.config;
    let config: Config = load_toml_config(config_path)?;

    let problems = config.validate();
    if problems.is_empty() {
        println!("Config file '{}' is valid", config_path.display());
        return Ok(());
    }

    for problem in &problems {
        eprintln!("Config error: {problem}");
    }
    eprintln!(
        "Config file '{}' has {} error(s)",
        config_path.display(),
        problems.len()
    );
    std::process::exit(1);
}
