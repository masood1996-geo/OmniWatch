//! `cargo run --bin sources [-- --live]`
//!
//! Lists the adapter registry (class, missing keys, disabled reason) without touching the
//! network, or with `--live` runs one sweep and prints per-source health. Secrets are never
//! printed — only variable names.

use omniwatch_server::config::Config;
use omniwatch_server::live::SharedClients;
use omniwatch_server::pipeline::sweep::SweepEngine;
use omniwatch_server::sources::registry::build_registry;
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let live = std::env::args().any(|arg| arg == "--live");
    let cfg = Arc::new(Config::load());
    let adapters = build_registry(&cfg);

    println!(
        "{:<18} {:<10} {:>4}  {:<26} REASON / NOTES",
        "ADAPTER", "CLASS", "TIER", "MISSING KEYS"
    );
    for adapter in &adapters {
        let meta = &adapter.meta;
        let reason = meta
            .disabled_reason
            .as_deref()
            .or(meta.notes.as_deref())
            .unwrap_or("");
        println!(
            "{:<18} {:<10} {:>4}  {:<26} {}",
            meta.id,
            meta.fetch_class.as_str(),
            meta.tier,
            meta.missing_keys.join(","),
            reason
        );
    }
    let mut counts = std::collections::BTreeMap::<&'static str, usize>::new();
    for adapter in &adapters {
        *counts.entry(adapter.meta.fetch_class.as_str()).or_default() += 1;
    }
    println!("\n{} adapters: {:?}", adapters.len(), counts);

    if !live {
        println!("\nMetadata only. Re-run with `--live` to execute one sweep.");
        return Ok(());
    }

    let engine = SweepEngine::new(cfg, SharedClients::new(), adapters);
    let result = engine.run().await;
    println!(
        "\nSweep: {} signals in {}ms ({} errors, {} disabled sources)\n",
        result.events.len(),
        result.duration_ms,
        result.error_sources,
        result.disabled_sources
    );
    let mut rows: Vec<_> = result.sources.iter().collect();
    rows.sort_by(|a, b| a.0.cmp(b.0));
    for (id, stats) in rows {
        println!(
            "{:<18} {:<10} {:>4} {:>7}ms  {}",
            id,
            stats.status.as_str(),
            stats.count,
            stats.latency_ms,
            stats.reason.as_deref().unwrap_or("")
        );
    }
    Ok(())
}
