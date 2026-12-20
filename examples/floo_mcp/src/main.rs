//! Floo MCP Integration Example
//!
//! [Floo](https://getfloo.com) lets agents build and run production web
//! apps: hosting, Postgres, auth, scheduled jobs and storage, managed
//! through its remote MCP server. This example shows how to:
//!
//! 1. Connect to Floo's remote MCP server over Streamable HTTP, passing a
//!    Floo API key as a Bearer token.
//! 2. Discover all tools the server exposes.
//! 3. Register the Floo tools into a [`ToolRegistry`] so they can be used by
//!    any MoFA agent alongside builtin tools.
//!
//! It is the remote counterpart of the `mcp_tools` example, which connects
//! to a local server over stdio.
//!
//! ## Prerequisites
//!
//! A Floo API key, exported as `FLOO_KEY`:
//!
//! ```text
//! export FLOO_KEY=<your Floo API key>
//! ```
//!
//! See <https://getfloo.com/docs/guides/mcp> for how to get a key. Floo
//! offers a 7-day free trial.
//!
//! ## Running
//!
//! ```text
//! cargo run -p floo_mcp
//! ```
//!
//! The example only lists and registers tools; it does not call any, so it
//! makes no changes to your Floo account.

use mofa_foundation::agent::tools::ToolRegistry;
use mofa_foundation::agent::tools::mcp::McpClientManager;
use mofa_kernel::agent::components::mcp::{McpClient, McpServerConfig};
use std::env;
use tracing::info;

/// Floo's remote MCP endpoint (Streamable HTTP).
const FLOO_MCP_URL: &str = "https://api.getfloo.com/mcp";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let floo_key = env::var("FLOO_KEY").map_err(|_| {
        "FLOO_KEY is not set. Export your Floo API key first:\n\
         \texport FLOO_KEY=<your Floo API key>\n\
         See https://getfloo.com/docs/guides/mcp"
    })?;

    println!("═══════════════════════════════════════════════════════════");
    println!("  MoFA — Floo MCP Integration Example");
    println!("  Floo MCP server: {FLOO_MCP_URL}");
    println!("═══════════════════════════════════════════════════════════\n");

    // The server name "floo" is how this connection is referenced below.
    // `with_bearer_token` takes the bare API key; the transport sends it as
    // `Authorization: Bearer <key>`.
    let config =
        McpServerConfig::http("floo", FLOO_MCP_URL).with_bearer_token(floo_key);

    // ── Step 1: Connect via McpClientManager directly ──────────────────────

    println!("Step 1 — Connecting to Floo via McpClientManager …");

    let mut manager = McpClientManager::new();
    manager.connect(config.clone()).await.map_err(|e| {
        eprintln!(
            "\n[ERROR] Could not connect to the Floo MCP server: {e}\n\n\
             Check that FLOO_KEY holds a valid Floo API key.\n"
        );
        e
    })?;

    info!("Connected.  Fetching server info …");
    let server_info = manager.server_info("floo").await?;
    println!("  Server: {} v{}", server_info.name, server_info.version);
    if let Some(instructions) = &server_info.instructions {
        println!("  Instructions: {instructions}");
    }

    // ── Step 2: Discover available tools ───────────────────────────────────

    println!("\nStep 2 — Listing available Floo tools …");

    let tools = manager.list_tools("floo").await?;
    println!("  Found {} tool(s):", tools.len());
    for tool in &tools {
        println!("    • {} — {}", tool.name, tool.description);
    }

    manager.disconnect("floo").await?;
    info!("Direct McpClientManager connection closed.");

    // ── Step 3: Register all Floo tools in ToolRegistry ────────────────────
    //
    // After `load_mcp_server`, each Floo tool is wrapped in an
    // McpToolAdapter and registered as a standard MoFA `Tool`, so an agent
    // holding the registry can deploy apps, provision Postgres, schedule
    // jobs and more through Floo.

    println!("\nStep 3 — Loading Floo tools into ToolRegistry …");

    let mut registry = ToolRegistry::new();
    let registered_names = registry.load_mcp_server(config).await?;

    println!(
        "  Registered {} Floo tool(s) into ToolRegistry:",
        registered_names.len()
    );
    for name in &registered_names {
        println!("    ✓ {name}");
    }

    let mcp_tools = registry.filter_by_source("mcp");
    println!(
        "\n  filter_by_source(\"mcp\") returned {} tool(s).",
        mcp_tools.len()
    );

    // ── Unload the server and verify cleanup ───────────────────────────────

    println!("\nStep 4 — Unloading Floo from registry …");

    let removed = registry.unload_mcp_server("floo").await?;
    println!("  Removed {} tool(s): {removed:?}", removed.len());

    let remaining_mcp = registry.filter_by_source("mcp");
    assert!(
        remaining_mcp.is_empty(),
        "All MCP tools must be removed after unload"
    );
    println!("  Registry is now free of MCP tools. ✓");

    println!("\n═══════════════════════════════════════════════════════════");
    println!("  Done!  See https://getfloo.com/docs/guides/mcp for Floo.");
    println!("═══════════════════════════════════════════════════════════");

    Ok(())
}
