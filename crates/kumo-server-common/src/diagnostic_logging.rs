use anyhow::Context;
use clap::ValueEnum;
use std::path::PathBuf;
use std::sync::OnceLock;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{fmt, EnvFilter, Layer};

// Why in the heck is this a function and not simply the reload handle itself?
// The reason is because the tracing_subscriber crate makes heavy use of composed
// generic types and with the configuration we have chosen, some of the layers have
// `impl Layer` types that cannot be named here.
// <https://en.wiktionary.org/wiki/Voldemort_type>
//
// Even if it could be named, writing out its type here would make your eyes bleed.
// Even the rust compiler doesn't want to print the name, instead writing it out
// to a separate debugging file in its diagnostics!
//
// The approach taken is to stash a closure into this, and the closure capture
// the reload handle and operates upon it.
//
// This way we don't need to name the type, and won't need to struggle with re-naming
// it if we change the layering of the log subscriber.
static TRACING_FILTER_RELOAD_HANDLE: OnceLock<
    Box<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>,
> = OnceLock::new();

pub fn set_diagnostic_log_filter(new_filter: &str) -> anyhow::Result<()> {
    let func = TRACING_FILTER_RELOAD_HANDLE
        .get()
        .ok_or_else(|| anyhow::anyhow!("unable to retrieve filter reload handle"))?;
    (func)(new_filter)
}

/// Builds an `EnvFilter` from `spec` that always shows deprecation
/// warnings unless `spec` overrides their level.
fn build_filter(spec: &str) -> anyhow::Result<EnvFilter> {
    // EnvFilter keeps the last directive it sees for a given target and
    // discards any earlier one for that same target. Prepending our
    // directive before `spec` means a `deprecation=...` directive in `spec`
    // is the later one and overrides it.
    let spec = format!("{}=warn,{spec}", config::DEPRECATION_TARGET);
    EnvFilter::try_new(spec).map_err(Into::into)
}

#[derive(Debug, Clone, Copy, ValueEnum)]
#[clap(rename_all = "kebab_case")]
pub enum DiagnosticFormat {
    Pretty,
    Full,
    Compact,
    Json,
}

pub struct LoggingConfig<'a> {
    pub log_dir: Option<PathBuf>,
    pub filter_env_var: &'a str,
    pub default_filter: &'a str,
    pub diag_format: DiagnosticFormat,
}

impl LoggingConfig<'_> {
    pub fn init(&self) -> anyhow::Result<()> {
        let (non_blocking, _non_blocking_flusher);
        let log_writer = if let Some(log_dir) = &self.log_dir {
            let file_appender = tracing_appender::rolling::hourly(log_dir, "log");
            (non_blocking, _non_blocking_flusher) = tracing_appender::non_blocking(file_appender);
            BoxMakeWriter::new(non_blocking)
        } else {
            BoxMakeWriter::new(std::io::stderr)
        };

        let layer = fmt::layer().with_thread_names(true).with_writer(log_writer);
        let layer = match self.diag_format {
            DiagnosticFormat::Pretty => layer.pretty().boxed(),
            DiagnosticFormat::Full => layer.boxed(),
            DiagnosticFormat::Compact => layer.compact().boxed(),
            DiagnosticFormat::Json => layer.json().boxed(),
        };

        let env_filter = build_filter(
            std::env::var(self.filter_env_var)
                .as_deref()
                .unwrap_or(self.default_filter),
        )?;
        let (env_filter, reload_handle) = tracing_subscriber::reload::Layer::new(env_filter);
        tracing_subscriber::registry()
            .with(layer.with_filter(env_filter))
            .init();

        TRACING_FILTER_RELOAD_HANDLE
            .set(Box::new(move |new_filter: &str| {
                let f = build_filter(new_filter)
                    .with_context(|| format!("parsing log filter '{new_filter}'"))?;
                reload_handle.reload(f).context("applying new log filter")
            }))
            .map_err(|_| anyhow::anyhow!("failed to assign reloadable logging filter"))?;

        metrics::set_global_recorder(metrics_prometheus::Recorder::builder().build())?;
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::Context;

    /// Records the target of every event delivered to this layer.
    struct CaptureTargets(Arc<Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> Layer<S> for CaptureTargets {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            self.0
                .lock()
                .unwrap()
                .push(event.metadata().target().to_string());
        }
    }

    /// Returns the targets that pass the filter built from `spec`.
    fn passed_targets(spec: &str) -> Vec<String> {
        let captured = Arc::new(Mutex::new(vec![]));
        let subscriber = tracing_subscriber::registry()
            .with(CaptureTargets(Arc::clone(&captured)).with_filter(build_filter(spec).unwrap()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: config::DEPRECATION_TARGET, "deprecated");
            tracing::warn!(target: "unlisted", "unlisted");
        });
        let targets = captured.lock().unwrap().clone();
        targets
    }

    #[test]
    fn deprecations_pass_filters_that_omit_them() {
        k9::assert_equal!(passed_targets("kumod=info"), vec!["deprecation"]);
        k9::assert_equal!(passed_targets("error"), vec!["deprecation"]);
        k9::assert_equal!(passed_targets(""), vec!["deprecation"]);
        k9::assert_equal!(
            passed_targets("unlisted=warn"),
            vec!["deprecation", "unlisted"]
        );
    }

    #[test]
    fn operator_can_silence_deprecations() {
        k9::assert_equal!(
            passed_targets("deprecation=off,unlisted=warn"),
            vec!["unlisted"]
        );
    }

    #[test]
    fn invalid_filter_is_rejected() {
        build_filter("kumod=bogus").unwrap_err();
    }
}
