#![recursion_limit = "256"]

use anyhow::Context;
use clap::Parser;
use config::{declare_event, CallbackSignature};
use kumo_chrono_helper::DateTime;
use kumo_server_common::diagnostic_logging::{DiagnosticFormat, LoggingConfig};
use kumo_server_common::start::StartConfig;
use kumo_server_lifecycle::LifeCycle;
use kumo_server_runtime::{available_parallelism, rt_spawn};
use nix::sys::resource::{getrlimit, setrlimit, Resource};
use nix::unistd::{Uid, User};
use std::ffi::CString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

declare_event! {
pub static PRE_INIT_SIG: Multiple("pre_init") -> ();
}
declare_event! {
pub static VALIDATE_SIG: Multiple("validate_config") -> ();
}

mod accounting;
mod delivery_metrics;
mod dmarc;
mod egress_source;
mod http_server;
mod logging;
mod lua_deliver;
mod metrics_helper;
mod mod_kumo;
mod queue;
mod ready_queue;
mod smtp_dispatcher;
mod smtp_server;
mod spf;
mod spool;
mod xfer;

/// KumoMTA Daemon.
///
/// Full docs available at: <https://docs.kumomta.com>
#[derive(Clone, Debug, Parser)]
#[command(about, version=version_info::kumo_version())]
struct Opt {
    /// Lua policy file to load.
    #[arg(long, default_value = "/opt/kumomta/etc/policy/init.lua")]
    policy: PathBuf,

    /// When set, run the policy init function in validation mode,
    /// then stop. In validation mode, listeners are not started
    /// and the spool is not acquired.
    #[arg(long)]
    validate: bool,

    /// Rather than spawning kumod in service mode, execute
    /// the policy script as a standalone script and then exit.
    /// Use kumo.on('main') to define the entrypoint for the script
    /// and receive the arguments from --script-args.
    #[arg(long)]
    script: bool,

    /// Directory where diagnostic log files will be placed.
    ///
    /// If omitted, diagnostics will be printed to stderr.
    #[arg(long)]
    diag_log_dir: Option<PathBuf>,

    /// How diagnostic logs render. full, compact and pretty are intended
    /// for human consumption.
    ///
    /// json outputs machine readable records.
    #[arg(long, default_value = "full")]
    diag_format: DiagnosticFormat,

    /// Instead of running the daemon, output the openapi spec json
    /// to stdout.
    #[arg(long)]
    dump_openapi_spec: bool,

    /// Instead of running the daemon, output the list of lruttl caches
    /// to stdout.
    #[arg(long)]
    dump_lruttl_caches: bool,

    /// Instead of running the daemon, output the list of metric metadata
    /// to stdout.
    #[arg(long)]
    dump_metric_metadata: bool,

    /// Required if started as root; specifies which user to run as once
    /// privileges have been dropped.
    ///
    /// If you truly wish to run as root,
    /// start as root and set `--user root` to make it explicit.
    #[arg(long)]
    user: Option<String>,

    /// Deprecated: List of arguments to pass to the `main` event when
    /// running in --script mode. Can be used multiple times.
    ///
    /// `kumod --script --script-args foo --script-args bar`
    ///
    /// is the deprecated equivalent to the preferred:
    ///
    /// `kumod --script -- foo bar`
    ///
    /// and is preserved for legacy compatibility.
    #[arg(long = "script-args", requires("script"))]
    legacy_script_args: Vec<String>,

    /// List of arguments to pass to the `main` event when
    /// running in --script mode.
    #[arg(last(true), requires("script"))]
    script_args: Vec<String>,
}

impl Opt {
    fn drop_privs(&self) -> anyhow::Result<()> {
        let uid = Uid::effective();
        if !uid.is_root() {
            if let Some(user_name) = &self.user {
                let user = User::from_name(&user_name)?
                    .ok_or_else(|| anyhow::anyhow!("Invalid user {user_name}"))?;
                if user.uid != uid {
                    anyhow::bail!(
                        "--user '{user_name}' resolves to uid {} \
                         which doesn't match your uid {uid}, and you are not root",
                        user.uid
                    );
                }
            }

            return Ok(());
        }

        let user_name = self.user.as_ref().ok_or_else(|| {
            anyhow::anyhow!("When running as root, you must set --user to the user to run as")
        })?;
        let user = User::from_name(&user_name)?
            .ok_or_else(|| anyhow::anyhow!("Invalid user {user_name}"))?;

        let account_name =
            CString::new(user.name.as_str()).context("user name contains an embedded NUL")?;
        nix::unistd::initgroups(&account_name, user.gid)
            .with_context(|| format!("initializing groups for {}", user.name))?;

        #[cfg(target_os = "linux")]
        {
            use caps::{CapSet, Capability, CapsHashSet};
            use nix::unistd::{getresgid, getresuid, setresgid, setresuid};

            let mut target_set = CapsHashSet::new();
            target_set.insert(Capability::CAP_NET_BIND_SERVICE);

            setresgid(user.gid, user.gid, user.gid).context("setresgid")?;

            // The kernel drops the permitted capability set as soon as none of
            // the uids of a process is still 0. Keepcaps retains it across the
            // setresuid call until we can reduce it to CAP_NET_BIND_SERVICE.
            caps::securebits::set_keepcaps(true).context("enabling keepcaps")?;
            setresuid(user.uid, user.uid, user.uid).context("setresuid")?;
            caps::securebits::set_keepcaps(false).context("disabling keepcaps")?;

            // Clearing the inheritable set also empties ambient, which is
            // constrained to be a subset of inheritable.
            caps::clear(None, CapSet::Inheritable).context("clearing inheritable capabilities")?;
            caps::set(None, CapSet::Effective, &target_set)
                .with_context(|| format!("setting effective caps to {target_set:?}"))?;
            caps::set(None, CapSet::Permitted, &target_set)
                .with_context(|| format!("setting permitted caps to {target_set:?}"))?;

            let uids = getresuid().context("getresuid")?;
            anyhow::ensure!(
                uids.real == user.uid && uids.effective == user.uid && uids.saved == user.uid,
                "privilege drop left unexpected UIDs: {uids:?}"
            );

            let gids = getresgid().context("getresgid")?;
            anyhow::ensure!(
                gids.real == user.gid && gids.effective == user.gid && gids.saved == user.gid,
                "privilege drop left unexpected GIDs: {gids:?}"
            );

            anyhow::ensure!(
                caps::read(None, CapSet::Permitted)? == target_set,
                "privilege drop left unexpected permitted capabilities"
            );
            anyhow::ensure!(
                caps::read(None, CapSet::Effective)? == target_set,
                "privilege drop left unexpected effective capabilities"
            );
            anyhow::ensure!(
                caps::read(None, CapSet::Inheritable)?.is_empty(),
                "privilege drop left inheritable capabilities"
            );
        }

        #[cfg(not(target_os = "linux"))]
        {
            nix::unistd::setgid(user.gid).context("setgid")?;
            nix::unistd::setuid(user.uid).context("setuid")?;
        }

        Ok(())
    }
}

fn main() -> anyhow::Result<()> {
    let opts = Opt::parse();

    if opts.dump_openapi_spec {
        let api_docs = crate::http_server::make_router().docs;
        println!("{}", api_docs.to_pretty_json()?);
        return Ok(());
    }

    if opts.dump_lruttl_caches {
        println!(
            "{}",
            serde_json::to_string_pretty(&lruttl::get_definitions())?
        );
        return Ok(());
    }

    if opts.dump_metric_metadata {
        let data = kumo_prometheus::export_metadata();
        println!("{}", serde_json::to_string_pretty(&data)?);
        return Ok(());
    }

    // This MUST happen before we spawn any threads,
    // which is why we manually set up the tokio
    // runtime after we've called it.
    opts.drop_privs().context("drop_privs")?;

    let (_no_file_soft, no_file_hard) = getrlimit(Resource::RLIMIT_NOFILE)?;
    setrlimit(Resource::RLIMIT_NOFILE, no_file_hard, no_file_hard).context("setrlimit NOFILE")?;

    kumo_server_common::panic::register_panic_hook();
    let next_id = Arc::new(AtomicUsize::new(0));

    let n_threads = match std::env::var("KUMOD_MAIN_THREADS") {
        Ok(n) => n.parse()?,
        Err(_) => available_parallelism()?,
    };

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(n_threads)
        .on_thread_park(|| kumo_server_memory::purge_thread_cache())
        .event_interval(
            std::env::var("KUMOD_EVENT_INTERVAL")
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(61),
        )
        .max_io_events_per_tick(
            std::env::var("KUMOD_IO_EVENTS_PER_TICK")
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(1024),
        )
        .thread_name_fn({
            let next_id = next_id.clone();
            move || {
                let id = next_id.fetch_add(1, Ordering::SeqCst);
                format!("main-{id}")
            }
        })
        .max_blocking_threads(
            std::env::var("KUMOD_MAX_BLOCKING_THREADS")
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(512),
        )
        .build()
        .unwrap()
        .block_on(async move { run(opts).await })?;
    tracing::info!("application logic complete, returning from main");
    Ok(())
}

async fn perform_init(opts: Opt) -> anyhow::Result<()> {
    let nodeid = kumo_server_common::nodeid::NodeId::get();
    tracing::info!("Version is {}", version_info::kumo_version());
    tracing::info!("NodeId is {nodeid}");
    let num_cores = available_parallelism()?;
    tracing::info!("available_parallelism={num_cores}");
    if num_cores < 4 {
        tracing::error!(
            "Running a production workload with fewer than 4 cores is not recommended. \
            available_parallelism={num_cores}."
        );
    }
    let start_time = DateTime::now();

    let mut config = config::load_config().await.context("load_config")?;

    if opts.script {
        // Convert the list of strings into a MultiValue so that
        // the event handler can be like:
        // `kumo.on('main', function(arg1, arg2)`
        // rather than receiving an array and manually unpacking
        // the argument list
        #[derive(Clone)]
        struct ParamList(Vec<String>);
        impl mlua::IntoLuaMulti for ParamList {
            fn into_lua_multi(self, lua: &mlua::Lua) -> mlua::Result<mlua::MultiValue> {
                let mut args = vec![];
                for arg in self.0 {
                    args.push(mlua::Value::String(lua.create_string(arg)?));
                }
                Ok(mlua::MultiValue::from_vec(args))
            }
        }

        let main_sig = CallbackSignature::<ParamList, ()>::new("main");

        let mut script_args = opts.legacy_script_args;
        script_args.append(&mut opts.script_args.clone());

        // Spawn the main callback in the background so that perform_init
        // returns immediately. This allows wait_for_shutdown() to run
        // and properly handle ctrl+c and other shutdown signals.
        let _ = rt_spawn("main", async move {
            let result = config
                .async_call_callback(&main_sig, ParamList(script_args))
                .await;
            LifeCycle::request_shutdown(result).await;
        });

        return Ok(());
    }

    config
        .async_call_callback(&PRE_INIT_SIG, ())
        .await
        .context("call pre_init callback")?;

    let init_sig = CallbackSignature::<(), ()>::new("init");
    config
        .async_call_callback(&init_sig, ())
        .await
        .context("call init callback")?;

    if opts.validate {
        config
            .async_call_callback(&VALIDATE_SIG, ())
            .await
            .context("call validate_config callback")?;

        if config::validation_failed() {
            anyhow::bail!("Validation failed");
        }

        LifeCycle::request_shutdown(Ok(())).await;
    } else {
        config::epoch::start_monitor();
        lruttl::spawn_memory_monitor();
        crate::spool::SpoolManager::get()
            .start_spool(start_time)
            .await
            .context("start_spool")?;
    }

    config.put();

    Ok(())
}

async fn emit_shutdown_logging_event() {
    let Ok(mut config) = config::load_config().await else {
        return;
    };

    let shutdown_sig = CallbackSignature::<(), ()>::new("shutdown_logging");
    config.async_call_callback(&shutdown_sig, ()).await.ok();
}

async fn run(opts: Opt) -> anyhow::Result<()> {
    kumo_server_runtime::assign_main_runtime(tokio::runtime::Handle::current());
    config::VALIDATE_ONLY.store(opts.validate, std::sync::atomic::Ordering::Relaxed);

    let res = StartConfig {
        logging: LoggingConfig {
            log_dir: opts.diag_log_dir.clone(),
            diag_format: opts.diag_format,
            filter_env_var: "KUMOD_LOG",
            default_filter: if opts.validate || opts.script {
                "error"
            } else {
                "kumod=info,config=info,kumo_server_common=info,kumo_server_runtime=info,lruttl=info,mod_memoize=info,spool=info,lua=info,kumo_api_types=info,kumo_mac_address=info"
            },
        },
        lua_funcs: &[
            kumo_server_common::register,
            crate::mod_kumo::register,
            crate::spool::register,
            crate::logging::register,
            message::dkim::register,
            crate::spf::register,
            crate::dmarc::register,
            crate::xfer::lua::register,
        ],
        policy: &opts.policy,
    }
    .run(
        {
            let opts = opts.clone();
            async move {
                perform_init(opts).await
            }
        },
        async move {
            emit_shutdown_logging_event().await;
            crate::logging::Logger::signal_shutdown().await;
        }
    )
    .await;

    if !opts.validate && !opts.script {
        if let Err(err) = crate::accounting::ACCT.wait_for_shutdown().await {
            tracing::error!("error flushing ACCT: {err:#}");
        }
    }

    if let Err(err) = crate::spool::SpoolManager::shutdown().await {
        tracing::error!("error shutting down spool: {err:#}");
    }

    res
}
