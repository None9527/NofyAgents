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
    /// Trusted operator-owned JSON array of exact non-official pure generation
    /// route grants; not part of a system/Release or Agent configuration.
    #[arg(long)]
    generation_route_policy_file: Option<PathBuf>,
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
    /// Validate a bounded locked release and case inputs without opening any Host.
    CaseHostPreflight {
        #[arg(long)]
        profile_file: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        program: String,
        #[arg(long = "case-file", required = true)]
        case_files: Vec<PathBuf>,
    },
    /// Execute an exported locked deployment in an independent retained fixture
    /// without importing its original machine-local workspace into this Host.
    CaseHostEvaluate {
        #[arg(long)]
        profile_file: PathBuf,
        #[arg(long)]
        deployment: PathBuf,
        #[arg(long)]
        case_file: PathBuf,
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        trial: String,
        #[arg(long)]
        program: String,
    },
    /// Read an exact frozen independent case score or the parent disposition
    /// receipts. No Host, provider, registry or credential configuration is opened.
    CaseHostInspect {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        authority: String,
        #[arg(long)]
        case_id: String,
        #[arg(long, value_enum, default_value = "status")]
        view: CaseHostInspectView,
    },
    /// Explicitly seal a retained independent case without starting its Host.
    /// The original score is immutable; this does not settle uncertain effects.
    CaseHostFinalize {
        #[arg(long)]
        profile_file: PathBuf,
        /// Exact JSON score emitted by case-host-evaluate or case-host-inspect --view score.
        #[arg(long)]
        score_file: PathBuf,
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        acknowledge_unresolved: bool,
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

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum CaseHostInspectView {
    Score,
    Status,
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
        Some(Command::CaseHostPreflight {
            profile_file,
            deployment,
            program,
            case_files,
        }) => preflight_locked_case(profile_file, deployment, program, case_files),
        Some(Command::CaseHostEvaluate {
            profile_file,
            deployment,
            case_file,
            state_dir,
            trial,
            program,
        }) => {
            run_locked_case(
                profile_file,
                deployment,
                case_file,
                state_dir,
                trial,
                program,
            )
            .await
        }
        Some(Command::CaseHostInspect {
            state_dir,
            authority,
            case_id,
            view,
        }) => {
            let _guard = nofy_fs::private::verify_private_dir(&state_dir)?;
            let state = state_dir.canonicalize()?;
            match view {
                CaseHostInspectView::Score => {
                    let score =
                        nofy_agent_eval::case_host::admission_intent::export_frozen_case_score(
                            &state, &authority, &case_id,
                        )?;
                    println!("{}", serde_json::to_string(&score)?);
                }
                CaseHostInspectView::Status => {
                    let status = nofy_agent_eval::case_host::finalization::inspect_retained_case(
                        &state, &authority, &case_id,
                    )?;
                    println!("{}", serde_json::to_string(&status)?);
                }
            }
            Ok(())
        }
        Some(Command::CaseHostFinalize {
            profile_file,
            score_file,
            state_dir,
            reason,
            acknowledge_unresolved,
        }) => {
            finalize_locked_case(
                profile_file,
                score_file,
                state_dir,
                reason,
                acknowledge_unresolved,
            )
            .await
        }
        None => run_server(cli.serve).await,
    }
}

async fn finalize_locked_case(
    profile_file: PathBuf,
    score_file: PathBuf,
    state_dir: PathBuf,
    reason: String,
    acknowledge_unresolved: bool,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    use nofy_agent_eval::{
        CaseExecutionResult,
        case_host::finalization::{FinalizeStandaloneCase, finalize_standalone_case},
    };
    use nofy_agent_runtime::system::content_digest;
    use nofy_server::case_host::config::CaseHostFile;
    use std::{io::Read, path::Path};
    fn bounded(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
        let file = nofy_fs::path::open_no_follow_nonblocking(
            std::fs::OpenOptions::new().read(true),
            path,
        )?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "finalization input must be a regular file",
            ));
        }
        let mut bytes = Vec::new();
        file.take(max + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "finalization input exceeds bound",
            ));
        }
        Ok(bytes)
    }
    if !acknowledge_unresolved || reason.trim().is_empty() || reason.len() > 4096 {
        return Err("case finalization requires --acknowledge-unresolved and reason".into());
    }
    let _guard = nofy_fs::private::verify_private_dir(&state_dir)?;
    let state = state_dir.canonicalize()?;
    let profile: CaseHostFile = serde_json::from_slice(&bounded(&profile_file, 4 * 1024 * 1024)?)?;
    let score: CaseExecutionResult =
        serde_json::from_slice(&bounded(&score_file, 16 * 1024 * 1024)?)?;
    let evidence = score
        .case_evidence
        .clone()
        .ok_or("independent score lacks case evidence")?;
    let request = FinalizeStandaloneCase {
        evidence,
        case_id: score.case_id.clone(),
        expected_score_digest: content_digest(&score)?,
        reason,
        acknowledge_unresolved,
    };
    // Check the exported score and the existing provider root before
    // constructing a provider. Administration cannot seed missing authority.
    let frozen = nofy_agent_eval::case_host::admission_intent::export_frozen_case_score(
        &state,
        &request.evidence.authority,
        &request.case_id,
    )?;
    if content_digest(&frozen)? != request.expected_score_digest {
        return Err("independent score differs from original frozen receipt".into());
    }
    let case_root = state.join("eval").join("case-hosts");
    let _root = nofy_fs::private::verify_private_dir(&case_root)?;
    let provider = profile.into_provider(case_root)?;
    let result = finalize_standalone_case(&state, &provider, request).await?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

fn read_standalone_input(path: &std::path::Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let file =
        nofy_fs::path::open_no_follow_nonblocking(std::fs::OpenOptions::new().read(true), path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "standalone input must be a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "standalone input exceeds bound",
        ));
    }
    Ok(bytes)
}

fn preflight_locked_case(
    profile_file: PathBuf,
    deployment: PathBuf,
    program: String,
    case_files: Vec<PathBuf>,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    use nofy_agent_eval::{EvalCaseSpec, case_host::CaseHostProvider};
    use nofy_agent_host::loader::deployment::DeploymentFile;
    use nofy_agent_runtime::system::SystemFile;
    use nofy_server::case_host::config::CaseHostFile;
    use std::collections::BTreeSet;

    if case_files.is_empty() || case_files.len() > 64 {
        return Err("case preflight requires 1 to 64 inputs".into());
    }
    let profile: CaseHostFile =
        serde_json::from_slice(&read_standalone_input(&profile_file, 4 * 1024 * 1024)?)?;
    let deployment =
        DeploymentFile::from_json(&read_standalone_input(&deployment, 32 * 1024 * 1024)?)?;
    if !deployment.runtime_sources.is_empty() {
        return Err("standalone case does not grant external runtime acquisition".into());
    }
    let SystemFile::Locked(bundle) = deployment.system else {
        return Err("standalone case requires a locked exported release".into());
    };
    if !bundle.lock.programs.contains_key(&program) {
        return Err("standalone case program missing from locked release".into());
    }
    // Construction validates the immutable profile but neither opens a
    // registry nor touches the designated authority path.
    let provider = profile.into_provider(std::env::current_dir()?.join("case-hosts"))?;
    provider.validate_budgeted_bundle(&bundle)?;
    let ceiling = provider
        .native_budget_ceiling()
        .ok_or("case preflight requires a budget")?;
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    for path in case_files {
        let case: EvalCaseSpec =
            serde_json::from_slice(&read_standalone_input(&path, 32 * 1024 * 1024)?)?;
        case.validate()?;
        if !seen.insert(case.id.clone()) {
            return Err("duplicate case preflight identity".into());
        }
        ids.push(case.id);
    }
    println!(
        "{}",
        serde_json::json!({
            "profile": provider.profile(),
            "release": bundle.digest,
            "program": program,
            "case_ids": ids,
            "native_case_budget_ceiling": ceiling,
        })
    );
    Ok(())
}

async fn run_locked_case(
    profile_file: PathBuf,
    deployment: PathBuf,
    case_file: PathBuf,
    state_dir: PathBuf,
    trial: String,
    program: String,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    use nofy_agent_eval::{EvalCaseSpec, EvalEngine};
    use nofy_agent_host::{auth::Scope, loader::deployment::DeploymentFile};
    use nofy_agent_runtime::system::SystemFile;
    use nofy_server::case_host::config::CaseHostFile;
    use std::collections::BTreeSet;
    let profile: CaseHostFile =
        serde_json::from_slice(&read_standalone_input(&profile_file, 4 * 1024 * 1024)?)?;
    let case: EvalCaseSpec =
        serde_json::from_slice(&read_standalone_input(&case_file, 32 * 1024 * 1024)?)?;
    let deployment =
        DeploymentFile::from_json(&read_standalone_input(&deployment, 32 * 1024 * 1024)?)?;
    if !deployment.runtime_sources.is_empty() {
        return Err("standalone case does not grant external runtime acquisition".into());
    }
    let SystemFile::Locked(bundle) = deployment.system else {
        return Err("standalone case requires a locked exported release".into());
    };
    let state = state_dir.canonicalize().or_else(|_| {
        nofy_fs::private::ensure_private_dir(&state_dir)?;
        state_dir.canonicalize()
    })?;
    let provider = Arc::new(profile.into_provider(state.join("eval").join("case-hosts"))?);
    let auth = Authorizer::new(vec![(
        format!("case-local-{}", uuid::Uuid::new_v4().simple()),
        BTreeSet::from([Scope::Read]),
    )])?;
    let mut builder = ServerBuilder::new(&state, auth).with_session_titles(false);
    if let Some(helper) = assembly::locate_daemon_helper() {
        builder = builder.with_loader_helper(helper);
    }
    let host = builder.build().await?;
    if host
        .control()
        .inspect()
        .await?
        .is_some_and(|v| !v.data.publications.is_empty())
    {
        return Err("standalone case requires a scoring Host without imported releases".into());
    }
    let engine = EvalEngine::open(host.state_dir())?.with_case_host_provider(provider.clone());
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let ctx = host.context();
    let worker = tokio::spawn(async move { host.run_worker(worker_stop, 2).await });
    let result = engine
        .evaluate_locked_case_with_receipt(
            &ctx,
            provider.profile(),
            &trial,
            &bundle,
            &program,
            &case,
            &stop,
        )
        .await;
    stop.cancel();
    worker.await??;
    let scored = result?;
    let result = scored.result;
    // Deliver the frozen historical score independently of helper cleanup.
    println!("{}", serde_json::to_string(&result)?);
    let completed = result
        .case_runtime_observation
        .as_ref()
        .is_some_and(|observation| {
            observation.closed_at_scored_record()
                && observation.root_tool_recovery
                    == nofy_agent_eval::RecoveryObservation::NotObserved
                && observation.attached_tool_recovery
                    == nofy_agent_eval::RecoveryObservation::NotObserved
                && observation
                    .native_budget
                    .as_ref()
                    .is_some_and(|budget| budget.no_native_reservations_observed())
        });
    if nofy_sandbox::platform_supported() && !scored.replayed && completed {
        // Scoring and cleanup are independent. A verifier failure may still
        // have a Closed job. Never use the administrative shutdown command
        // here; it can cancel non-surviving sessions.
        if ctx
            .loader()
            .daemon
            .shutdown_idle_if_running()
            .await
            .is_err()
        {
            eprintln!("scoring helper idle shutdown unavailable; score retained");
        }
        if let Some(evidence) = &result.case_evidence {
            let child = state
                .join("eval")
                .join("case-hosts")
                .join(&evidence.authority)
                .join("host");
            match nofy_sandbox::DaemonClient::open_for_state_dir(&child) {
                Ok(client) => {
                    if client.shutdown_idle_if_running().await.is_err() {
                        eprintln!("case helper idle shutdown unavailable; score retained");
                    }
                }
                Err(_) => eprintln!("case helper unavailable; score retained"),
            }
        }
    }
    if !result.passed {
        return Err("standalone case failed verification".into());
    }
    Ok(())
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
    let registry = if let Some(path) = args.generation_route_policy_file {
        let grants = serde_json::from_slice(&tokio::fs::read(path).await?)?;
        native::registry_with_generation_routes(credentials.clone(), grants)?
    } else {
        native::registry(credentials.clone())?
    };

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
