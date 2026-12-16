#![recursion_limit = "256"]

mod mcp;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use backend_clap::ClapPluginLoader;
use backend_vst3::Vst3PluginLoader;
use clap::{Parser, Subcommand};
use host_core::inspector_protocol::INSPECTOR_SOCK_ENV;
use host_core::{
    DisplayDriver, HostError, InspectorServer, PluginBackend, PluginLoader, Scenario, Session,
};
use tracing_subscriber::EnvFilter;
use x11_driver::X11Driver;

/// Format-routing plugin loader supporting both `.clap` and `.vst3` plugins transparently.
struct CompositePluginLoader;

impl PluginLoader for CompositePluginLoader {
    fn load(
        &self,
        path: &Path,
        plugin_id: Option<&str>,
    ) -> Result<Box<dyn PluginBackend>, HostError> {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let path_str = path.to_string_lossy().to_ascii_lowercase();

        if ext == "vst3" || path_str.contains(".vst3/") {
            return Vst3PluginLoader.load(path, plugin_id);
        }
        if ext == "clap" || path_str.contains(".clap/") {
            return ClapPluginLoader.load(path, plugin_id);
        }

        // For bare `.so`/`.dylib` test libraries, try CLAP first, then VST3.
        match ClapPluginLoader.load(path, plugin_id) {
            Ok(b) => Ok(b),
            Err(clap_err) => Vst3PluginLoader.load(path, plugin_id).map_err(|vst3_err| {
                HostError::LoadFailed(format!(
                    "failed to load {} as CLAP ({clap_err}) or VST3 ({vst3_err})",
                    path.display()
                ))
            }),
        }
    }
}

#[derive(Parser)]
#[command(
    name = "pluginchamber",
    version,
    about = "Virtual GUI & DSP test chamber for CLAP/VST3 audio plugins"
)]
struct Cli {
    /// X11 display name (defaults to $DISPLAY).
    #[arg(long, global = true)]
    display: Option<String>,

    /// Disable X11 display driver (audio/params/state only).
    #[arg(long, global = true)]
    headless: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the MCP JSON-RPC 2.0 server over stdio.
    Mcp,
    /// Execute a TOML or JSON test scenario.
    Run {
        /// Path to scenario `.toml` or `.json` file.
        scenario: PathBuf,
        /// Print full JSON report instead of human summary.
        #[arg(long)]
        json: bool,
    },
    /// Inspect a CLAP or VST3 plugin's descriptor and parameters.
    Inspect {
        /// Path to `.clap` or `.vst3` plugin binary or bundle.
        plugin: PathBuf,
        /// Optional specific CLAP plugin ID or VST3 class ID / name inside the bundle.
        #[arg(long)]
        plugin_id: Option<String>,
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
}

fn create_display(display: Option<&str>, headless: bool) -> Option<Box<dyn DisplayDriver>> {
    if headless {
        return None;
    }
    match X11Driver::connect(display) {
        Ok(driver) => {
            tracing::info!(
                display = driver.display_name().unwrap_or("<default>"),
                xtest = driver.xtest_available(),
                "connected to X11 display"
            );
            Some(Box::new(driver))
        }
        Err(err) => {
            tracing::warn!(
                "X11 display unavailable ({err}); running in audio-only mode until DISPLAY is available"
            );
            None
        }
    }
}

/// Bind a session-scoped Tier 1 UI inspector Unix socket and publish its path in
/// `PLUGINCHAMBER_INSPECTOR_SOCK` during single-threaded startup before any plugin
/// audio/GUI worker threads are spawned.
fn create_session_inspector() -> Option<InspectorServer> {
    match InspectorServer::bind_unique() {
        Ok(server) => {
            let sock = server.socket_path().to_path_buf();
            // SAFETY: Called once on the main thread during startup before any plugin
            // libraries or worker threads are spawned.
            unsafe {
                std::env::set_var(INSPECTOR_SOCK_ENV, &sock);
            }
            tracing::info!(socket = %sock.display(), "listening for Tier 1 UI inspector clients");
            Some(server)
        }
        Err(err) => {
            tracing::warn!("UI inspector socket unavailable ({err}); Tier 1 tools disabled");
            None
        }
    }
}

fn main() -> ExitCode {
    // Always write logs to stderr so stdout stays 100% clean for MCP stdio JSON-RPC.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Mcp => {
            let inspector = create_session_inspector();
            let display = create_display(cli.display.as_deref(), cli.headless);
            let session =
                Session::with_inspector(Box::new(CompositePluginLoader), display, inspector);
            if let Err(err) = mcp::run_stdio_server(session) {
                eprintln!("MCP server error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Commands::Run { scenario, json } => {
            let parsed = match Scenario::from_file(&scenario) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("Failed to load scenario {}: {err}", scenario.display());
                    return ExitCode::FAILURE;
                }
            };
            let inspector = create_session_inspector();
            let display = create_display(cli.display.as_deref(), cli.headless);
            let mut session =
                Session::with_inspector(Box::new(CompositePluginLoader), display, inspector);
            let report = session.run_scenario(&parsed);

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!(
                    "Scenario '{}' — {} ({} steps)",
                    report.name,
                    if report.passed { "PASSED" } else { "FAILED" },
                    report.steps_run
                );
                for o in &report.outcomes {
                    let mark = if o.passed { "PASS" } else { "FAIL" };
                    println!("  [{mark}] #{:02} {}: {}", o.index, o.action, o.detail);
                }
            }

            if report.passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Commands::Inspect {
            plugin,
            plugin_id,
            json,
        } => {
            let loader = CompositePluginLoader;
            let backend = match loader.load(&plugin, plugin_id.as_deref()) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("Failed to load {}: {err}", plugin.display());
                    return ExitCode::FAILURE;
                }
            };
            let desc = backend.descriptor();
            let params = backend.list_params();
            if json {
                let out = serde_json::json!({
                    "descriptor": desc,
                    "params": params,
                });
                println!("{}", serde_json::to_string_pretty(&out).unwrap());
            } else {
                println!("Plugin: {} ({})", desc.name, desc.id);
                println!(
                    "Vendor: {} | Version: {} | Format: {:?}",
                    desc.vendor, desc.version, desc.format
                );
                if !desc.description.is_empty() {
                    println!("Description: {}", desc.description);
                }
                println!("Parameters ({}):", params.len());
                for p in &params {
                    println!(
                        "  [{}] {} (module='{}', range={}..={}, default={})",
                        p.id, p.name, p.module, p.min_value, p.max_value, p.default_value
                    );
                }
            }
            ExitCode::SUCCESS
        }
    }
}
