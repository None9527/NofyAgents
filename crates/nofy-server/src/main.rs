use clap::{Args, Parser, Subcommand};
use nofy_agent_host::{
    auth::{AccessKeyReference, Authorizer},
    credentials::FileCredentials,
    native,
};
use nofy_agent_runtime::credentials::EnvironmentCredentials;
use nofy_server::{ServerBuilder, WORKER_STACK_BYTES, assembly, dev_proxy, image_cli};
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[derive(Parser)]
#[command(
    name = "nofyd",
    about = "Resident Nofy daemon (microkernel + extensions), runtime image tools, and dev-proxy"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    serve: ServeArgs,
}

#[derive(Args)]
struct ServeArgs {
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// JSON array of {token_env,scopes}; token values never belong in this file.
    #[arg(long)]
    access_file: Option<PathBuf>,
    #[arg(long, default_value = "127.0.0.1:7331")]
    listen: SocketAddr,
    /// The kernel API is plain HTTP and carries Bearer tokens, so a
    /// non-loopback listener is refused unless this is passed explicitly.
    /// Put it behind a TLS-terminating proxy or tunnel when you do.
    #[arg(long)]
    allow_non_loopback: bool,
    #[arg(long, default_value = "local")]
    credential_authority: String,
    #[arg(long, default_value = "NOFY_SECRET_")]
    credential_prefix: String,
    #[arg(long, default_value_t = 8)]
    concurrency: usize,
    /// Host credential reference containing the Eval PostgreSQL/MySQL URL.
    /// Requires the network-eval-storage feature; omitted means local SQLite.
    #[arg(long)]
    eval_db_credential: Option<String>,
    /// Trusted operator-owned JSON array of independent evolution campaign profiles.
    #[arg(long)]
    evolution_profile_file: Option<PathBuf>,
    /// Trusted declarative independent case Host blueprint; no parent credentials or projects are inherited.
    #[arg(long)]
    case_host_profile_file: Option<PathBuf>,
    /// Trusted credential reference for the PostgreSQL/MySQL runtime authority.
    /// Requires network-runtime-storage; omitted means local SQLite.
    #[arg(long)]
    runtime_db_credential: Option<String>,
    /// Import/apply a `nofy.deployment/v1` system before listening.
    #[arg(long)]
    system_file: Option<PathBuf>,
    /// Independent trusted source grants; never obtained from a deployment.
    #[arg(long)]
    source_policy_file: Option<PathBuf>,
    /// External versioned source-template registry, containing index.json.
    #[arg(long)]
    preset_dir: Option<PathBuf>,
    /// Register an explicit source module directory: --module-dir name=/absolute/path.
    #[arg(long)]
    module_dir: Vec<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Print the immutable identity of a trusted case Host profile without starting a Host.
    CaseHostProfileId {
        #[arg(long)]
        file: PathBuf,
    },
    /// Capture or sign deterministic runtime dependency images.
    Image {
        #[command(subcommand)]
        action: ImageCommand,
    },
    /// Run the independent BFF development Web reverse proxy targeting a running `nofyd`.
    DevProxy {
        /// Upstream `nofyd` origin (e.g. http://127.0.0.1:7331).
        #[arg(long)]
        upstream: String,
        /// Environment variable name holding the scoped Bearer token for upstream `nofyd`.
        #[arg(long, default_value = "NOFY_DEV_PROXY_TOKEN")]
        token_env: String,
        /// Directory containing built frontend assets (must include index.html).
        #[arg(long)]
        dist: PathBuf,
        /// Address for the development Web listener.
        #[arg(long, default_value = "127.0.0.1:5173")]
        listen: SocketAddr,
        /// Explicit development origin required for a non-loopback Web listener.
        #[arg(long)]
        origin: Option<String>,
    },
}

#[derive(Subcommand)]
enum ImageCommand {
    /// Capture an explicit local runtime dependency closure without executing it.
    Capture {
        #[arg(long)]
        definition: PathBuf,
        /// Output must not already exist. No source paths are written into it.
        #[arg(long)]
        output: PathBuf,
    },
    /// Sign exact runtime image transport bytes with a local protected Ed25519 seed.
    Sign {
        #[arg(long)]
        image: PathBuf,
        /// Base64-encoded 32-byte seed in a private file, never an argv value.
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        key_id: String,
        #[arg(long)]
        output: PathBuf,
    },
}

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if let Some(Command::Image { action }) = cli.command {
        return run_image(action);
    }

    // Windows defaults the OS main thread to a 1 MiB stack, while
    // `tokio::runtime::Builder::thread_stack_size` only sizes worker threads.
    // Run the resident server runtime on a dedicated `WORKER_STACK_BYTES` thread
    // so `block_on(...)` and the worker loop never overflow the main stack.
    let result = std::thread::Builder::new()
        .name("nofyd-main".into())
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || -> std::result::Result<(), String> {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(nofy_tty_utils::runtime::capped_worker_threads().get())
                .thread_stack_size(WORKER_STACK_BYTES)
                .enable_all()
                .build()
                .map_err(|err| err.to_string())?
                .block_on(run_async(cli))
                .map_err(|err| err.to_string())
        })?
        .join();
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(message)) => Err(message.into()),
        Err(_) => Err("nofyd runtime thread terminated unexpectedly".into()),
    }
}

fn run_image(action: ImageCommand) -> std::result::Result<(), Box<dyn std::error::Error>> {
    match action {
        ImageCommand::Capture { definition, output } => {
            let digest = image_cli::capture(&definition, &output)?;
            println!("{digest}");
            Ok(())
        }
        ImageCommand::Sign {
            image,
            key_file,
            key_id,
            output,
        } => {
            let summary = image_cli::sign(&image, &key_file, &key_id, &output)?;
            println!("{summary}");
            Ok(())
        }
    }
}

async fn run_async(cli: Cli) -> std::result::Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Some(Command::DevProxy {
            upstream,
            token_env,
            dist,
            listen,
            origin,
        }) => run_dev_proxy(upstream, token_env, dist, listen, origin).await,
        Some(Command::Image { .. }) => Ok(()),
        Some(Command::CaseHostProfileId { file }) => {
            let config: nofy_server::case_host::config::CaseHostFile =
                serde_json::from_slice(&tokio::fs::read(file).await?)?;
            let provider = config.into_provider(std::env::current_dir()?.join("case-hosts"))?;
            println!("{}", provider.profile());
            Ok(())
        }
        None => run_server(cli.serve).await,
    }
}

async fn run_dev_proxy(
    upstream: String,
    token_env: String,
    dist: PathBuf,
    listen: SocketAddr,
    origin: Option<String>,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let token = Zeroizing::new(std::env::var(&token_env).map_err(|_| {
        format!("dev-proxy requires scoped upstream Bearer token in env var {token_env}")
    })?);
    let proxy = dev_proxy::bind(&upstream, token, &dist, listen, origin.as_deref()).await?;
    let shutdown = CancellationToken::new();
    let serve = proxy.serve(shutdown.clone());
    tokio::pin!(serve);
    tokio::select! {
        result = &mut serve => {
            shutdown.cancel();
            result?;
        }
        result = nofy_tty_utils::shutdown_signal() => {
            result?;
            shutdown.cancel();
            serve.await?;
        }
    }
    Ok(())
}

async fn run_server(args: ServeArgs) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let state_dir = args
        .state_dir
        .ok_or("--state-dir is required when running nofyd server")?;
    let access_file = args
        .access_file
        .ok_or("--access-file is required when running nofyd server")?;

    let access: Vec<AccessKeyReference> =
        serde_json::from_slice(&tokio::fs::read(access_file).await?)?;
    let auth = Authorizer::from_environment(access)?;
    let initial = Arc::new(EnvironmentCredentials::new(
        &args.credential_authority,
        &args.credential_prefix,
    )?);
    let credentials = Arc::new(FileCredentials::open(
        state_dir.join("credentials.json"),
        &args.credential_authority,
        Some(initial),
    )?);
    let registry = native::registry(credentials.clone())?;

    let mut builder = ServerBuilder::new(&state_dir, auth)
        .with_registry(registry)
        .with_credentials(credentials.clone());
    if let Some(path) = args.case_host_profile_file {
        let config: nofy_server::case_host::config::CaseHostFile =
            serde_json::from_slice(&tokio::fs::read(path).await?)?;
        let provider = config.into_provider(state_dir.join("eval").join("case-hosts"))?;
        eprintln!("Independent case Host profile: {}", provider.profile());
        builder = builder.with_case_host_provider(Arc::new(provider));
    }
    if let Some(path) = args.evolution_profile_file {
        let profiles: Vec<nofy_server::extensions::EvolutionProfile> =
            serde_json::from_slice(&tokio::fs::read(path).await?)?;
        builder = builder.with_evolution_profiles(profiles);
    }
    if let Some(reference) = args.eval_db_credential {
        #[cfg(feature = "network-eval-storage")]
        {
            use nofy_agent_runtime::credentials::CredentialProvider;
            let url = credentials
                .resolve(&reference)
                .await?
                .ok_or("Eval database credential is unavailable")?;
            let backend = nofy_agent_eval::NetworkEvalBackend::connect(&url).await?;
            builder = builder.with_eval_backend(Arc::new(backend));
        }
        #[cfg(not(feature = "network-eval-storage"))]
        {
            let _ = reference;
            return Err(
                "Eval database selection requires the network-eval-storage build feature".into(),
            );
        }
    }
    if let Some(reference) = args.runtime_db_credential {
        #[cfg(feature = "network-runtime-storage")]
        {
            use nofy_agent_runtime::credentials::CredentialProvider;
            let url = credentials
                .resolve(&reference)
                .await?
                .ok_or("Runtime database credential is unavailable")?;
            builder = builder.with_runtime_database(url);
        }
        #[cfg(not(feature = "network-runtime-storage"))]
        {
            let _ = reference;
            return Err(
                "Runtime database selection requires the network-runtime-storage build feature"
                    .into(),
            );
        }
    }
    if let Some(daemon_bin) = assembly::locate_daemon_helper() {
        builder = builder.with_loader_helper(daemon_bin);
    }
    if let Some(directory) = args.preset_dir {
        builder = builder.with_templates(directory);
    }
    for binding in args.module_dir {
        let (repository, path) = binding
            .split_once('=')
            .ok_or("module-dir requires name=/absolute/path")?;
        builder = builder.with_module_directory(repository, std::path::Path::new(path));
    }
    let host = builder.build().await?;

    if let Some(path) = args.source_policy_file {
        let sources = host.loader().sources.clone();
        tokio::task::spawn_blocking(move || sources.bootstrap_file(&path)).await??;
    }
    if let Some(path) = args.system_file {
        assembly::bootstrap_system_file(&host, &path).await?;
    }

    check_listen(args.listen, args.allow_non_loopback)?;
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    eprintln!("Nofy kernel listening on http://{}", listener.local_addr()?);
    let shutdown = CancellationToken::new();
    let server_stop = shutdown.clone();
    let server = axum::serve(listener, host.router())
        .with_graceful_shutdown(async move { server_stop.cancelled().await });
    let worker = host.run_worker(shutdown.clone(), args.concurrency);
    tokio::pin!(worker);
    let server = std::future::IntoFuture::into_future(server);
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => {
            host.shutdown();
            shutdown.cancel();
            result?;
            worker.await?;
        }
        result = &mut worker => {
            host.shutdown();
            shutdown.cancel();
            result?;
            server.await?;
        }
        result = nofy_tty_utils::shutdown_signal() => {
            result?;
            host.shutdown();
            shutdown.cancel();
            let (server_result, worker_result) = tokio::join!(server, worker);
            server_result?;
            worker_result?;
        }
    }
    Ok(())
}

fn check_listen(address: SocketAddr, allow_non_loopback: bool) -> Result<(), String> {
    if address.ip().is_loopback() {
        return Ok(());
    }
    if !allow_non_loopback {
        return Err(format!(
            "refusing to listen on non-loopback address {address}: the kernel API is plain HTTP \
             with Bearer tokens; pass --allow-non-loopback only behind TLS termination or a tunnel"
        ));
    }
    eprintln!(
        "warning: kernel API listening on non-loopback {address} without TLS; \
         access tokens are sent in clear text unless a TLS proxy or tunnel protects this port"
    );
    Ok(())
}

#[cfg(test)]
mod listen_tests {
    use super::check_listen;

    #[test]
    fn loopback_is_always_allowed_and_other_addresses_need_the_flag() {
        for loopback in ["127.0.0.1:7331", "[::1]:7331", "127.0.0.2:1"] {
            assert!(check_listen(loopback.parse().unwrap(), false).is_ok());
        }
        for exposed in ["0.0.0.0:7331", "[::]:7331", "192.168.1.5:7331"] {
            let address = exposed.parse().unwrap();
            assert!(check_listen(address, false).is_err(), "{exposed}");
            assert!(check_listen(address, true).is_ok(), "{exposed}");
        }
    }
}
