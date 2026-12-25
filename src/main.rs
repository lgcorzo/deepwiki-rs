use crate::generator::workflow::launch;
use anyhow::Result;
use clap::Parser;

mod cache;
mod cli;
mod config;
mod generator;
mod i18n;
mod index;
mod integrations;
mod llm;
mod memory;
mod types;
mod utils;

#[tokio::main]
async fn main() -> Result<()> {
    let args = cli::Args::parse();

    // Handle subcommands
    if let Some(command) = args.command {
        return handle_subcommand(command, args.config).await;
    }

    // Default: run documentation generation
    let config = args.to_config();
    launch(&config).await
}

/// Handle CLI subcommands
async fn handle_subcommand(
    command: cli::Commands,
    config_path: Option<std::path::PathBuf>,
) -> Result<()> {
    match command {
        cli::Commands::SyncKnowledge { config, force } => {
            sync_knowledge(config.or(config_path), force).await
        }
        cli::Commands::Index {
            repo,
            output,
            incremental,
        } => {
            let (out_path, graph, stats) =
                index::build_index_with_stats(&repo, output.as_deref(), incremental)?;
            println!(
                "{}",
                serde_json::json!({
                    "status": "ok",
                    "output": out_path.to_string_lossy(),
                    "version": graph.version,
                    "extractor_version": graph.extractor_version,
                    "total_files": graph.total_files,
                    "total_symbols": graph.total_symbols,
                    "total_edges": graph.total_edges,
                    "reused_files": stats.reused_files,
                    "parsed_files": stats.parsed_files,
                    "cache_invalidated": stats.cache_invalidated,
                    "generated_at": graph.generated_at,
                })
            );
            Ok(())
        }
        cli::Commands::Context {
            repo,
            target,
            max_chars,
        } => {
            let slice = index::build_context(&repo, &target, max_chars)?;
            println!("{}", serde_json::to_string_pretty(&slice)?);
            Ok(())
        }
        cli::Commands::Diff { left, right, json } => {
            let left_graph = index::load_graph(&left)?;
            let right_graph = index::load_graph(&right)?;
            let report = index::compare_graphs(&left_graph, &right_graph);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "equivalent={} dangling_left={} dangling_right={} file_diffs={} symbol_diffs={} edge_diffs={}",
                    report.equivalent,
                    report.dangling_edges_left.len(),
                    report.dangling_edges_right.len(),
                    report.file_diffs.len(),
                    report.symbol_diffs.len(),
                    report.edge_diffs.len(),
                );
            }
            if !report.equivalent {
                std::process::exit(1);
            }
            Ok(())
        }
    }
}

/// Sync external knowledge sources
async fn sync_knowledge(config_path: Option<std::path::PathBuf>, force: bool) -> Result<()> {
    use integrations::KnowledgeSyncer;

    // Load configuration
    let config = if let Some(path) = config_path {
        config::Config::from_file(&path)?
    } else {
        // Try default location
        let default_path = std::path::PathBuf::from("litho.toml");
        if default_path.exists() {
            config::Config::from_file(&default_path)?
        } else {
            println!("⚠️  No configuration file found. Using defaults.");
            config::Config::default()
        }
    };

    // Create syncer
    let syncer = KnowledgeSyncer::new(config)?;

    // Check if sync is needed
    if !force && !syncer.should_sync()? {
        println!("✅ Knowledge cache is up to date. Use --force to sync anyway.");
        return Ok(());
    }

    // Perform sync
    syncer.sync_all().await?;

    Ok(())
}
