use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "shirabe", about = "Lightweight headless browser automation")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Start standalone browser + debug API server.
    Debug {
        /// Port to listen on.
        #[arg(short, long, default_value = "3001")]
        port: u16,

        /// Initial URL.
        #[arg(short, long, default_value = "about:blank")]
        url: String,

        /// Proxy server for Chrome.
        #[arg(long)]
        proxy: Option<String>,

        /// Attach to a browser that is already running instead of starting one:
        /// a devtools endpoint like http://127.0.0.1:9222, or a browser
        /// WebSocket URL. Rule 10.6's reuse path; the attached browser is
        /// never closed by shirabe.
        #[arg(long)]
        connect: Option<String>,
    },
    /// Run the MCP (Model Context Protocol) server. Hosts the headless browser
    /// in-process and exposes its automation tools over stdio by default, or
    /// over stateless streamable HTTP with --http (for a node that dials the
    /// engine where stdio cannot reach, e.g. across a container boundary).
    #[cfg(feature = "mcp")]
    Mcp {
        /// Serve streamable HTTP on this address instead of stdio
        /// (e.g. 0.0.0.0:3908). Set SHIRABE_MCP_TOKEN to require a bearer.
        #[arg(long, value_name = "ADDR")]
        http: Option<std::net::SocketAddr>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Install ring crypto provider for rustls (required with rustls-no-provider feature)
    shirabe::tls::install_ring_provider();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();

    match cli.cmd {
        Some(Command::Debug {
            port,
            url,
            proxy,
            connect,
        }) => {
            tracing::info!("Starting shirabe debug server on port {}", port);

            let cfg = shirabe::DebugServerConfig {
                base_url: url,
                dev_port: 0,
                dist_dir: "(standalone)".to_string(),
                package_name: "shirabe".to_string(),
                proxy,
                connect,
            };

            shirabe::start_debug_server(cfg, port).await?;
        }
        #[cfg(feature = "mcp")]
        Some(Command::Mcp { http }) => match http {
            Some(bind) => shirabe::mcp::run_http(bind).await?,
            None => shirabe::mcp::run().await?,
        },
        None => {
            #[cfg(feature = "mcp")]
            {
                eprintln!("Usage: shirabe debug --port 3001 [--proxy http://localhost:7890]");
                eprintln!("       shirabe mcp [--http 0.0.0.0:3908]");
            }
            #[cfg(not(feature = "mcp"))]
            {
                eprintln!("Usage: shirabe debug --port 3001 [--proxy http://localhost:7890]");
            }
        }
    }

    Ok(())
}
