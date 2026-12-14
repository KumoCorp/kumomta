use crate::delivery_metrics::MetricsWrappedConnection;
use crate::http_server::admin_trace_smtp_server_v1::{
    SmtpServerTraceEvent, SmtpServerTraceEventPayload, SmtpServerTraceManager,
};
use crate::logging::disposition::{log_disposition, LogDisposition, RecordType};
use crate::logging::rejection::{log_rejection, LogRejection};
use crate::metrics_helper::smtp_rejected_for_service;
use crate::queue::{DeliveryProto, IncrementAttempts, InsertReason, QueueConfig, QueueManager};
use crate::ready_queue::{AttemptConnectionDisposition, Dispatcher, QueueDispatcher};
use crate::spool::SpoolManager;
use anyhow::{anyhow, Context};
use async_trait::async_trait;
use cidr_map::{CidrMap, CidrSet};
use config::{
    any_err, declare_event, load_config, serialize_options, CallbackSignature, SerdeWrappedValue,
};
use data_encoding::BASE64;
use data_loader::KeySource;
use derive_where::derive_where;
use kumo_api_types::egress_path::TlsMode;
use kumo_chrono_helper::{DateTime, NonZeroDuration};
use kumo_log_types::ResolvedAddress;
use kumo_prometheus::prometheus::HistogramTimer;
use kumo_prometheus::{declare_metric, AtomicCounter};
use kumo_server_common::acct::{log_authn, AuthnAuditRecord};
use kumo_server_common::authn_authz::{AuthInfo, Identity, IdentityContext};
use kumo_server_common::http_server::auth::AuthKindResult;
use kumo_server_lifecycle::{Activity, ShutdownSubcription, ShuttingDownError};
use kumo_server_runtime::{accept_error_pause, spawn, Runtime};
use lruttl::declare_cache;
use mailparsing::ConformanceDisposition;
use memchr::memmem::Finder;
use message::Message;
use mlua::prelude::LuaUserData;
use mlua::{FromLuaMulti, IntoLuaMulti, LuaSerdeExt, UserData, UserDataMethods};
use openssl::x509::X509;
use parking_lot::FairMutex as Mutex;
use ppp::{HeaderResult, PartialResult};
use rfc5321::parser::{
    redacted_auth_command, Command, CommandVerb, EnvelopeAddress, MaybePartialCommand,
    PartialReason, XClientParameter, REDACTED,
};
use rfc5321::{subject_name, AsyncReadAndWrite, BoxedAsyncReadAndWrite, Response, TlsInformation};
use rustls::ServerConfig;
use serde::{Deserialize, Serialize};
use serde_json::json;
use smallvec::{smallvec, SmallVec};
use spool::SpoolId;
use std::collections::HashMap;
use std::fmt::Debug;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout_at;
use tokio_rustls::TlsAcceptor;
use tracing::{error, instrument, Level};
use utoipa::ToSchema;
use uuid::Uuid;

pub const DEFERRED_QUEUE_NAME: &str = "deferred_smtp_inject.kumomta.internal";

declare_cache! {
/// Caches TLS acceptor information for the esmtp listener
static TLS_CONFIG: LruCacheWithTtl<TlsAcceptorConfigKey, Arc<ServerConfig>>::new("smtp_server_tls_config", 128);
}

declare_event! {
static SMTP_SERVER_CONNECTION_CLOSED: Single(
    "smtp_server_connection_closed",
    connection_metadata: ConnectionMetaData,
    reason: CloseReason
) -> ();
}

declare_event! {
static SMTP_SERVER_DATA: Single(
    "smtp_server_data",
    message: Message,
    connection_metadata: ConnectionMetaData
) -> ();
}

declare_event! {
static SMTP_SERVER_SPLIT_TXN: Single(
    "smtp_server_split_transaction",
    message: Message,
    connection_metadata: ConnectionMetaData
) -> Option<Vec<Vec<EnvelopeAddress>>>;
}

declare_event! {
static SMTP_SERVER_MSG_RX: Single(
    "smtp_server_message_received",
    message: Message,
    connection_metadata: ConnectionMetaData
) -> ();
}

declare_event! {
static DEFERRED_SMTP_SERVER_MSG_INJECT: Single(
    "smtp_server_message_deferred_inject",
    message: Message,
    connection_metadata: ConnectionMetaData
) -> ();
}

declare_event! {
static SMTP_SERVER_REWRITE_RESPONSE: Single(
    "smtp_server_rewrite_response",
    status: u16,
    response: String,
    command: Option<String>,
    connection_metadata: ConnectionMetaData
) -> (Option<u16>, Option<String>);
}

declare_event! {
static SMTP_SERVER_AUTH_PLAIN: Single(
    "smtp_server_auth_plain",
    authz: &str,
    authc: &str,
    password: &str,
    connection_metadata: ConnectionMetaData,
    mechanism: &str
) -> SerdeWrappedValue<AuthKindResult>;
}

static CRLF: LazyLock<Finder> = LazyLock::new(|| Finder::new("\r\n"));

declare_metric! {
/// how long an incoming SMTP transaction takes
static TXN_LATENCY: Histogram("smtpsrv_transaction_duration");
}

declare_metric! {
/// how long it takes to receive the DATA portion
static READ_DATA_LATENCY: Histogram("smtpsrv_read_data_duration");
}

declare_metric! {
/// how long it takes to process the DATA portion and enqueue
static PROCESS_DATA_LATENCY: Histogram("smtpsrv_process_data_duration");
}

#[derive(Debug, Hash, PartialEq, Eq)]
struct DomainAndListener {
    pub domain: String,
    pub listener: String,
}

static SMTPSRV: LazyLock<Runtime> =
    LazyLock::new(|| Runtime::new("smtpsrv", |cpus| cpus * 3 / 8, &SMTPSRV_THREADS).unwrap());

static SMTPSRV_THREADS: AtomicUsize = AtomicUsize::new(0);

pub fn set_smtpsrv_threads(n: usize) {
    SMTPSRV_THREADS.store(n, Ordering::SeqCst);
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum CommandDisposition {
    /// Continue with the next command in the session
    Continue,
    /// Shut down the session; don't process any further commands
    Terminate,
}

/// The result of one step of a SASL exchange
enum AuthStep<T> {
    Value(T),
    Done(CommandDisposition),
}

/// The `smtp_auth_mechanisms` listener option. Its inline capacity covers
/// every `AuthMech` variant, because duplicates are rejected at load.
type AuthMechList = SmallVec<[AuthMech; 2]>;

/// Deserializes the `smtp_auth_mechanisms` listener option, returning an error
/// if it lists the same mechanism twice.
fn deserialize_smtp_auth_mechanisms<'de, D>(
    deserializer: D,
) -> Result<Option<AuthMechList>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mechanisms: Option<AuthMechList> = config::deserialize_optional_list(deserializer)?;
    if let Some(mechanisms) = &mechanisms {
        for (idx, mech) in mechanisms.iter().enumerate() {
            if mechanisms[..idx].contains(mech) {
                return Err(serde::de::Error::custom(format!(
                    "smtp_auth_mechanisms lists {} more than once",
                    mech.as_str()
                )));
            }
        }
    }
    Ok(mechanisms)
}

/// The SASL mechanisms that the ESMTP server implements
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMech {
    #[serde(rename = "PLAIN")]
    Plain,
    #[serde(rename = "LOGIN")]
    Login,
}

impl AuthMech {
    /// Mechanism names are case insensitive (RFC 4422)
    fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("PLAIN") {
            Some(Self::Plain)
        } else if name.eq_ignore_ascii_case("LOGIN") {
            Some(Self::Login)
        } else {
            None
        }
    }

    /// The canonical name, however the client spelled it
    fn as_str(&self) -> &'static str {
        match self {
            Self::Plain => "PLAIN",
            Self::Login => "LOGIN",
        }
    }

    /// Returns the context recorded for the identity that this mechanism
    /// authenticates
    fn authentication_context(&self) -> IdentityContext {
        match self {
            Self::Plain => IdentityContext::SmtpAuthPlainAuthentication,
            Self::Login => IdentityContext::SmtpAuthLogin,
        }
    }
}

/// Indicates how we should handle an incoming report
/// message, such as an OOB or Feedback report
#[derive(Serialize, Clone, Copy, Debug, Default)]
pub enum LogReportDisposition {
    /// Don't bother parsing for it; ignore it from the
    /// perspective of being an incoming report, just
    /// treat it like a regular message
    #[default]
    Ignore,
    /// Log the report, then silently drop the message.
    /// Do not relay it.
    LogThenDrop,
    /// Log the report, but then keep the message as a
    /// regular message and relay it
    LogThenRelay,
}

impl From<LogReportDisposition> for serde_json::Value {
    fn from(val: LogReportDisposition) -> Self {
        format!("{val:?}").into()
    }
}

impl From<bool> for LogReportDisposition {
    fn from(v: bool) -> Self {
        if v {
            Self::LogThenRelay
        } else {
            Self::Ignore
        }
    }
}

impl TryFrom<&str> for LogReportDisposition {
    type Error = ();
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "Ignore" => Ok(Self::Ignore),
            "LogThenDrop" => Ok(Self::LogThenDrop),
            "LogThenRelay" => Ok(Self::LogThenRelay),
            _ => Err(()),
        }
    }
}

impl LogReportDisposition {
    pub fn should_log(&self) -> bool {
        match self {
            Self::Ignore => false,
            Self::LogThenDrop | Self::LogThenRelay => true,
        }
    }

    pub fn should_relay(&self) -> bool {
        match self {
            Self::LogThenRelay => true,
            Self::Ignore | Self::LogThenDrop => false,
        }
    }
}

impl<'de> Deserialize<'de> for LogReportDisposition {
    fn deserialize<D>(d: D) -> Result<LogReportDisposition, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = LogReportDisposition;
            fn expecting(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
                fmt.write_str("a boolean value or one of 'Ignore', 'LogThenDrop' or 'LogThenRelay'")
            }

            // For legacy compatibility with the original boolean values
            fn visit_bool<E>(self, v: bool) -> Result<LogReportDisposition, E>
            where
                E: serde::de::Error,
            {
                Ok(v.into())
            }

            fn visit_str<E>(self, v: &str) -> Result<LogReportDisposition, E>
            where
                E: serde::de::Error,
            {
                v.try_into()
                    .map_err(|()| E::invalid_value(serde::de::Unexpected::Str(v), &self))
            }
        }
        d.deserialize_any(V)
    }
}

impl mlua::FromLua for LogReportDisposition {
    fn from_lua(value: mlua::Value, _lua: &mlua::Lua) -> Result<Self, mlua::Error> {
        match value {
            mlua::Value::Boolean(b) => return Ok(b.into()),
            mlua::Value::String(ref s) => {
                if let Ok(s) = s.to_str() {
                    if let Ok(v) = (&*s).try_into() {
                        return Ok(v);
                    }
                }
            }
            _ => {}
        }

        Err(mlua::Error::external(format!(
            "expected a boolean value or one of \
            'Ignore', 'LogThenDrop' or 'LogThenRelay', but got {value:?}"
        )))
    }
}

#[derive(Deserialize, Clone, Debug, Default, Serialize, mlua::FromLua)]
#[serde(deny_unknown_fields)]
pub struct EsmtpDomain {
    #[serde(default)]
    pub log_oob: LogReportDisposition,
    #[serde(default)]
    pub log_arf: LogReportDisposition,
    #[serde(default)]
    pub relay_to: bool,
    #[serde(default)]
    pub relay_from: CidrSet,

    // Deprecated and no longer used
    #[serde(default = "default_ttl", with = "duration_serde")]
    pub ttl: Duration,
}

impl LuaUserData for EsmtpDomain {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        config::impl_pairs_and_index(methods);
    }
}

fn default_ttl() -> Duration {
    Duration::from_secs(60)
}

#[derive(Deserialize, Serialize, Clone, Debug, ToSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TraceHeaders {
    /// Whether to add a Received: header
    #[serde(default = "default_true")]
    pub received_header: bool,

    /// Whether to add a supplemental trace header to encode
    /// additional metadata
    #[serde(default = "default_true")]
    pub supplemental_header: bool,

    /// The name of the supplemental trace header
    #[serde(default = "TraceHeaders::default_header_name")]
    pub header_name: String,

    /// List of meta keys that should be included in the
    /// supplemental header
    #[serde(default = "TraceHeaders::default_meta")]
    pub include_meta_names: Vec<String>,
}

impl Default for TraceHeaders {
    fn default() -> Self {
        Self {
            received_header: true,
            supplemental_header: true,
            header_name: Self::default_header_name(),
            include_meta_names: vec![],
        }
    }
}

impl TraceHeaders {
    fn default_header_name() -> String {
        "X-KumoRef".to_string()
    }

    fn default_meta() -> Vec<String> {
        vec![]
    }

    pub async fn apply_supplemental(&self, message: &Message) -> anyhow::Result<()> {
        if !self.supplemental_header {
            return Ok(());
        }
        let mut object = json!({
            // Marker to identify encoded supplemental header
            "_@_": "\\_/",
        });

        let recips = message.recipient_list_string().await?;
        match recips.len() {
            1 => {
                object.as_object_mut().unwrap().insert(
                    "recipient".to_string(),
                    recips.into_iter().next().unwrap().into(),
                );
            }
            _ => {
                object
                    .as_object_mut()
                    .unwrap()
                    .insert("recipient".to_string(), recips.into());
            }
        }

        for name in &self.include_meta_names {
            if let Ok(value) = message.get_meta(name).await {
                object
                    .as_object_mut()
                    .unwrap()
                    .insert(name.to_string(), value);
            }
        }

        let value = BASE64.encode(serde_json::to_string(&object)?.as_bytes());

        // The base64 payload is a single whitespace-free token, so the wrapper
        // only ever breaks it at the hard width; pass SOFT_WIDTH as the hard
        // width too to fold it at the same column as every other wrapped header.
        let folded =
            kumo_wrap::wrap_impl(value.as_str(), kumo_wrap::SOFT_WIDTH, kumo_wrap::SOFT_WIDTH);
        message
            .prepend_header(Some(&self.header_name), &folded)
            .await?;

        Ok(())
    }
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct TlsAcceptorConfigKey {
    pub hostname: String,
    pub tls_certificate: Option<KeySource>,
    pub tls_private_key: Option<KeySource>,
    pub tls_required_client_ca: Option<KeySource>,
}

/// The effective set of parameters for a given SmtpServerSession
#[derive(Clone, Debug)]
pub struct ConcreteEsmtpListenerParams {
    pub hostname: String,
    pub relay_hosts: CidrSet,
    pub banner: String,

    pub tls_certificate: Option<KeySource>,
    pub tls_private_key: Option<KeySource>,
    pub tls_required_client_ca: Option<KeySource>,
    pub tls_mode: TlsMode,

    pub deferred_spool: bool,
    pub deferred_queue: bool,
    pub allow_xclient: bool,
    pub smtp_auth_mechanisms: AuthMechList,
    pub require_proxy_protocol: bool,

    pub trace_headers: TraceHeaders,

    pub client_timeout: Duration,

    pub data_processing_timeout: Duration,
    pub batch_handling: BatchHandling,

    max_messages_per_connection: usize,
    max_recipients_per_message: usize,

    max_message_size: usize,

    data_buffer_size: usize,

    invalid_line_endings: ConformanceDisposition,
    line_length_hard_limit: usize,
}

impl ConcreteEsmtpListenerParams {
    pub async fn build_tls_acceptor(&self) -> anyhow::Result<TlsAcceptor> {
        let key = TlsAcceptorConfigKey {
            hostname: self.hostname.clone(),
            tls_private_key: self.tls_private_key.clone(),
            tls_certificate: self.tls_certificate.clone(),
            tls_required_client_ca: self.tls_required_client_ca.clone(),
        };

        let lookup = TLS_CONFIG
            .get_or_try_insert(
                &key,
                |_| Duration::from_secs(300),
                kumo_server_common::tls_helpers::make_server_config(
                    &self.hostname,
                    &self.tls_private_key,
                    &self.tls_certificate,
                    &self.tls_required_client_ca,
                ),
            )
            .await
            .map_err(|err| anyhow::anyhow!("{err:#}"))?;

        Ok(TlsAcceptor::from(lookup.item))
    }

    pub fn apply_generic(
        &mut self,
        base: GenericEsmtpListenerParams,
        my_address: &SocketAddr,
        peer_address: &SocketAddr,
        meta: &mut ConnectionMetaData,
    ) {
        if let Some(hostname) = base.hostname {
            self.hostname = hostname;
            meta.set_meta("hostname", self.hostname.to_string());
        }
        if let Some(relay_hosts) = base.relay_hosts {
            self.relay_hosts = relay_hosts;
        }
        if let Some(banner) = base.banner {
            self.banner = banner;
        }
        if let Some(batch_handling) = base.batch_handling {
            self.batch_handling = batch_handling;
        }
        if let Some(tls_certificate) = base.tls_certificate {
            self.tls_certificate.replace(tls_certificate);
        }
        if let Some(tls_private_key) = base.tls_private_key {
            self.tls_private_key.replace(tls_private_key);
        }
        if let Some(tls_required_client_ca) = base.tls_required_client_ca {
            self.tls_required_client_ca.replace(tls_required_client_ca);
        }
        if let Some(tls_mode) = base.tls_mode {
            self.tls_mode = tls_mode;
        }
        if let Some(deferred_spool) = base.deferred_spool {
            self.deferred_spool = deferred_spool;
        }
        if let Some(deferred_queue) = base.deferred_queue {
            self.deferred_queue = deferred_queue;
        }
        if let Some(trace_headers) = base.trace_headers {
            self.trace_headers = trace_headers;
        }
        if let Some(client_timeout) = base.client_timeout {
            self.client_timeout = client_timeout;
        }
        if let Some(data_processing_timeout) = base.data_processing_timeout {
            self.data_processing_timeout = data_processing_timeout;
        }
        if let Some(max_messages_per_connection) = base.max_messages_per_connection {
            self.max_messages_per_connection = max_messages_per_connection;
        }
        if let Some(max_recipients_per_message) = base.max_recipients_per_message {
            self.max_recipients_per_message = max_recipients_per_message;
        }
        if let Some(max_message_size) = base.max_message_size {
            self.max_message_size = max_message_size;
        }
        if let Some(data_buffer_size) = base.data_buffer_size {
            self.data_buffer_size = data_buffer_size;
        }
        if let Some(invalid_line_endings) = base.invalid_line_endings {
            self.invalid_line_endings = invalid_line_endings;
        }
        if let Some(line_length_hard_limit) = base.line_length_hard_limit {
            self.line_length_hard_limit = line_length_hard_limit;
        }
        if let Some(allow_xclient) = base.allow_xclient {
            self.allow_xclient = allow_xclient;
        }
        if let Some(smtp_auth_mechanisms) = &base.smtp_auth_mechanisms {
            self.smtp_auth_mechanisms = smtp_auth_mechanisms.clone();
        }
        if let Some(require_proxy_protocol) = base.require_proxy_protocol {
            self.require_proxy_protocol = require_proxy_protocol;
        }

        if let Some(map) = base.meta {
            for (k, v) in map.into_iter() {
                meta.set_meta(k, v);
            }
        }

        if let Some(peer) = &base.peer {
            if let Some(peer_params) = peer.get_prefix_match(peer_address.ip()) {
                self.apply_generic(*peer_params.clone(), my_address, peer_address, meta);
            }
        }

        // Consider via after peer, because peer is considered to be
        // less specific than via: via may have more specific peer blocks
        // contained inside it.
        // Yes, technically we will parse and apply via blocks defined
        // inside a peer recursively, but the intent is peer before via.
        if let Some(via) = &base.via {
            if let Some(via_params) = via.get_prefix_match(my_address.ip()) {
                self.apply_generic(*via_params.clone(), my_address, peer_address, meta);
            }
        }
    }
}

pub fn connection_gauge() -> AtomicCounter {
    crate::metrics_helper::connection_gauge_for_service("esmtp_listener")
}

pub fn connection_denied_counter() -> AtomicCounter {
    crate::metrics_helper::connection_denied_for_service("esmtp_listener")
}

pub fn accept_error_counter() -> AtomicCounter {
    crate::metrics_helper::accept_errors_for_service("esmtp_listener")
}

pub fn default_hostname() -> String {
    gethostname::gethostname()
        .to_str()
        .unwrap_or("localhost")
        .to_string()
}

impl Default for ConcreteEsmtpListenerParams {
    fn default() -> Self {
        Self {
            hostname: default_hostname(),
            relay_hosts: CidrSet::default_trusted_hosts(),
            batch_handling: BatchHandling::default(),
            banner: "KumoMTA".to_string(),
            tls_certificate: None,
            tls_private_key: None,
            tls_required_client_ca: None,
            tls_mode: TlsMode::default(),
            deferred_spool: false,
            deferred_queue: false,
            trace_headers: TraceHeaders::default(),
            client_timeout: Duration::from_secs(60),
            data_processing_timeout: Duration::from_secs(300),
            max_messages_per_connection: 10_000,
            max_recipients_per_message: 1024,
            max_message_size: 20 * 1024 * 1024,
            data_buffer_size: 128 * 1024,
            invalid_line_endings: ConformanceDisposition::default(),
            line_length_hard_limit: MAX_LINE_LEN,
            allow_xclient: false,
            smtp_auth_mechanisms: smallvec![AuthMech::Plain],
            require_proxy_protocol: false,
        }
    }
}

#[derive(Deserialize, Serialize, Copy, Clone, Debug, Default, PartialEq)]
pub enum BatchHandling {
    /// Every incoming recipient is given a separate message batch,
    /// so they each have a batch of 1
    #[default]
    BifurcateAlways,
    /// Extract the domains of the recipients and batch the recipients
    /// by domain
    BatchByDomain,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GenericEsmtpListenerParams {
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub relay_hosts: Option<CidrSet>,
    #[serde(default)]
    pub banner: Option<String>,

    #[serde(default)]
    pub batch_handling: Option<BatchHandling>,

    #[serde(default)]
    pub tls_certificate: Option<KeySource>,
    #[serde(default)]
    pub tls_private_key: Option<KeySource>,
    #[serde(default)]
    pub tls_required_client_ca: Option<KeySource>,

    #[serde(default)]
    pub tls_mode: Option<TlsMode>,

    #[serde(default)]
    pub deferred_spool: Option<bool>,

    #[serde(default)]
    pub deferred_queue: Option<bool>,

    #[serde(default)]
    pub trace_headers: Option<TraceHeaders>,

    #[serde(default, with = "duration_serde")]
    pub client_timeout: Option<Duration>,

    #[serde(default, with = "duration_serde")]
    pub data_processing_timeout: Option<Duration>,

    #[serde(default)]
    pub peer: Option<Arc<CidrMap<Box<GenericEsmtpListenerParams>>>>,

    #[serde(default)]
    pub via: Option<Arc<CidrMap<Box<GenericEsmtpListenerParams>>>>,

    #[serde(default)]
    pub meta: Option<HashMap<String, serde_json::Value>>,

    #[serde(default)]
    max_messages_per_connection: Option<usize>,
    #[serde(default)]
    max_recipients_per_message: Option<usize>,

    #[serde(default)]
    max_message_size: Option<usize>,

    #[serde(default)]
    data_buffer_size: Option<usize>,

    #[serde(default)]
    invalid_line_endings: Option<ConformanceDisposition>,

    #[serde(default)]
    line_length_hard_limit: Option<usize>,

    #[serde(default)]
    allow_xclient: Option<bool>,

    #[serde(default, deserialize_with = "deserialize_smtp_auth_mechanisms")]
    smtp_auth_mechanisms: Option<AuthMechList>,

    #[serde(default)]
    require_proxy_protocol: Option<bool>,
}

impl mlua::FromLua for GenericEsmtpListenerParams {
    fn from_lua(value: mlua::Value, lua: &mlua::Lua) -> Result<Self, mlua::Error> {
        config::from_lua_value(lua, value)
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct EsmtpListenerParams {
    #[serde(default = "EsmtpListenerParams::default_listen")]
    pub listen: String,

    #[serde(flatten)]
    base: GenericEsmtpListenerParams,

    #[serde(default = "EsmtpListenerParams::default_max_connections")]
    max_connections: usize,

    /// Accept-queue depth requested of the kernel. Defaults to the kernel
    /// maximum (`net.core.somaxconn` on Linux).
    #[serde(default)]
    listen_backlog: Option<u32>,
}

impl EsmtpListenerParams {
    fn default_max_connections() -> usize {
        32 * 1024
    }

    fn default_listen() -> String {
        "127.0.0.1:2025".to_string()
    }

    pub async fn run(self) -> anyhow::Result<()> {
        let connection_gauge = connection_gauge();

        let listener =
            kumo_server_common::listener::bind_with_backlog(&self.listen, self.listen_backlog)
                .with_context(|| format!("failed to bind to {}", self.listen))?;
        let listener = TcpListener::from_std(listener)
            .with_context(|| format!("wrapping listener for {}", self.listen))?;

        let addr = listener.local_addr()?;
        tracing::info!("smtp listener on {addr:?}");

        let mut shutting_down = ShutdownSubcription::get();
        let connection_limiter = Arc::new(tokio::sync::Semaphore::new(self.max_connections));
        spawn(format!("esmtp_listener {addr:?}"), async move {
            let denied = connection_denied_counter();
            let accept_errors = accept_error_counter();
            loop {
                tokio::select! {
                    _ = shutting_down.shutting_down() => {
                        tracing::info!("smtp listener on {addr:?} -> stopping");
                        // Keep the connection gauge alive for the lifetime
                        // of this listener so that it doesn't get reaped out
                        // of the reported set of metrics
                        drop(connection_gauge);
                        return Ok::<(), anyhow::Error>(());
                    }
                    result = listener.accept() => {
                        let (mut socket, peer_address) = match result {
                            Ok(accepted) => accepted,
                            Err(err) => {
                                // Keep looping instead of returning: exiting here
                                // would silently stop serving this port while the
                                // process stays alive, which looks healthy to any
                                // supervisor watching it.
                                match accept_error_pause(&err) {
                                    Some(pause) => {
                                        // Non-connection-level errors such as
                                        // EMFILE are rare and significant: count
                                        // them and log at error level.
                                        accept_errors.inc();
                                        tracing::error!("smtp listener on {addr:?} accept failed: {err:#}");
                                        // Pause before the next accept() to avoid
                                        // spinning the loop while the condition
                                        // persists.
                                        tokio::time::sleep(pause).await;
                                    }
                                    None => {
                                        // A peer that reset between the kernel
                                        // queuing the connection and our
                                        // accepting it. Any peer can trigger
                                        // this on demand. Report it only at
                                        // debug level to deny a hostile peer a
                                        // way to flood the logs.
                                        tracing::debug!("smtp listener on {addr:?} accept: {err:#}");
                                    }
                                }
                                continue;
                            }
                        };
                        let Ok(permit) = connection_limiter.clone().try_acquire_owned() else {
                            // We're over the limit. We make a "best effort" to respond;
                            // don't strain too hard here, as the purpose of the limit is
                            // to constrain resource utilization, so no sense going too
                            // hard in this case.

                            // Bump the connection denied counter, because the operator
                            // may want to note that we're at the limit and do something
                            // to mitigate it.
                            denied.inc();

                            let hostname = &self.base.hostname.clone().unwrap_or_else(default_hostname);
                            let response = format!("421 4.3.2 {hostname} too many concurrent sessions. Try later\r\n");
                            // We allow up to 2 seconds to write the response to
                            // the peer. Since we're not spawning this task, further
                            // accepts are blocked for up to that duration.
                            // That is OK as we're over our limit on connections
                            // anyway and don't want to/can't accept new connections
                            // right now anyway.
                            // We want to avoid spawning because that would allocate
                            // more memory and introduce additional concerns around
                            // tracking additional connections in the metrics.
                            // This way we should never have more than N+1 incoming
                            // connections on this listener.
                            let _ = tokio::time::timeout(
                                Duration::from_secs(2),
                                async move {
                                    let _ = socket.write(response.as_bytes()).await;
                                    socket.shutdown().await
                                }
                            ).await;

                            continue;
                        };

                        // No need for Nagle with SMTP request/response
                        if let Err(err) = socket.set_nodelay(true) {
                            tracing::error!("failed to set_nodelay for {peer_address:?}: {err:#}");
                            continue;
                        }
                        let my_address = match socket.local_addr() {
                            Ok(my_address) => my_address,
                            Err(err) => {
                                tracing::error!("failed to get local_addr for {peer_address:?}: {err:#}");
                                continue;
                            }
                        };
                        let params = self.clone();
                        SMTPSRV.spawn(
                            format!("SmtpServerSession {peer_address:?}"),
                            async move {
                                if let Err(err) =
                                    Box::pin(SmtpServerSession::run(socket, my_address, peer_address, params)).await
                                    {
                                        tracing::error!("SmtpServerSession::run: {err:#}");
                                }
                                drop(permit);
                            }
                        )?;
                    }
                };
            }
        })?;
        Ok(())
    }
}

/// Why an ESMTP server session ended; passed to smtp_server_connection_closed.
/// A session that ends without the server closing it was ended by the peer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CloseKind {
    Quit,
    #[default]
    PeerDisconnected,
    Timeout,
    Shutdown,
    LoadShed,
    Rejected,
    TlsFailed,
    ProxyFailed,
    Error,
}

impl CloseKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::PeerDisconnected => "peer_disconnected",
            Self::Timeout => "timeout",
            Self::Shutdown => "shutdown",
            Self::LoadShed => "load_shed",
            Self::Rejected => "rejected",
            Self::TlsFailed => "tls_failed",
            Self::ProxyFailed => "proxy_failed",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloseReason {
    kind: CloseKind,
    code: Option<u16>,
    response: Option<String>,
}

impl CloseReason {
    /// Records why the session is ending; the first reason wins
    fn note(slot: &mut Option<Self>, kind: CloseKind) {
        if slot.is_none() {
            *slot = Some(Self {
                kind,
                code: None,
                response: None,
            });
        }
    }

    /// Records a response sent to the client. It completes a noted reason,
    /// or becomes a rejection if it closes the connection.
    fn record_response(slot: &mut Option<Self>, status: u16, response: &str, closing: bool) {
        match slot {
            Some(reason) if reason.code.is_none() => {
                reason.code.replace(status);
                reason.response.replace(response.to_string());
            }
            None if closing => {
                *slot = Some(Self {
                    kind: CloseKind::Rejected,
                    code: Some(status),
                    response: Some(response.to_string()),
                });
            }
            _ => {}
        }
    }
}

impl std::fmt::Display for CloseReason {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.kind.as_str())?;
        if let Some(code) = self.code {
            write!(f, " {code}")?;
        }
        if let Some(response) = &self.response {
            write!(f, " {response}")?;
        }
        Ok(())
    }
}

impl mlua::IntoLua for CloseReason {
    fn into_lua(self, lua: &mlua::Lua) -> mlua::Result<mlua::Value> {
        let table = lua.create_table()?;
        table.set("kind", self.kind.as_str())?;
        table.set("code", self.code)?;
        table.set("response", self.response)?;
        Ok(mlua::Value::Table(table))
    }
}

#[derive(Error, Debug, Clone)]
#[error("{code} {message}")]
#[must_use]
pub struct RejectError {
    /// SMTP 3-digit response code
    pub code: u16,
    /// The textual portion of the response to send
    pub message: String,
    pub disconnect: RejectDisconnect,
}

#[derive(Debug, Clone, Default, Copy)]
pub enum RejectDisconnect {
    #[default]
    If421,
    FollowWith421,
    ForceDisconnect,
}

impl TryFrom<&str> for RejectDisconnect {
    type Error = ();
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "If421" => Ok(Self::If421),
            "FollowWith421" => Ok(Self::FollowWith421),
            "ForceDisconnect" => Ok(Self::ForceDisconnect),
            _ => Err(()),
        }
    }
}

impl mlua::FromLua for RejectDisconnect {
    fn from_lua(value: mlua::Value, _lua: &mlua::Lua) -> Result<Self, mlua::Error> {
        match value {
            mlua::Value::String(ref s) => {
                if let Ok(s) = s.to_str() {
                    if let Ok(v) = (&*s).try_into() {
                        return Ok(v);
                    }
                }
            }
            _ => {}
        }

        Err(mlua::Error::external(format!(
            "expected one of \
            'If421', 'FollowWith421' or 'ForceDisconnect', but got {value:?}"
        )))
    }
}

impl RejectError {
    pub fn from_lua(err: &mlua::Error) -> Option<Self> {
        match err {
            mlua::Error::CallbackError { cause, .. } => return Self::from_lua(cause),
            mlua::Error::ExternalError(err) => return Self::from_std_error(&**err),
            _ => None,
        }
    }

    pub fn from_std_error(err: &(dyn std::error::Error + 'static)) -> Option<Self> {
        if let Some(cause) = err.source() {
            return Self::from_std_error(cause);
        } else if let Some(rej) = err.downcast_ref::<Self>() {
            Some(rej.clone())
        } else if let Some(lua_err) = err.downcast_ref::<mlua::Error>() {
            Self::from_lua(lua_err)
        } else {
            None
        }
    }

    pub fn from_anyhow(err: &anyhow::Error) -> Option<Self> {
        Self::from_std_error(err.root_cause())
    }
}

/// Helper for tracing/printing as human readable text rather than
/// an array of decimal numbers
struct DebugPrintBuffer<'a>(&'a [u8]);

impl<'a> std::fmt::Debug for DebugPrintBuffer<'a> {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        let s = String::from_utf8_lossy(&self.0);
        write!(fmt, "{} bytes: {s:?}", self.0.len())
    }
}

struct DebugabbleReadBuffer(Vec<u8>);

impl std::ops::Deref for DebugabbleReadBuffer {
    type Target = Vec<u8>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for DebugabbleReadBuffer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl std::fmt::Debug for DebugabbleReadBuffer {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(fmt, "DebugabbleReadBuffer({:?})", DebugPrintBuffer(&self.0))
    }
}

pub struct SmtpServerSession {
    socket: Option<BoxedAsyncReadAndWrite>,
    close_reason: Option<CloseReason>,
    state: Option<TransactionState>,
    said_hello: Option<String>,
    peer_address: SocketAddr,
    my_address: SocketAddr,
    orig_peer_address: SocketAddr,
    orig_my_address: SocketAddr,
    tls_active: Option<TlsInformation>,
    read_buffer: DebugabbleReadBuffer,
    params: ConcreteEsmtpListenerParams,
    shutdown: ShutdownSubcription,
    rcpt_count: usize,
    authorization_id: Option<String>,
    authentication_id: Option<String>,
    meta: ConnectionMetaData,
    global_reception_count: AtomicCounter,
    reception_count: AtomicCounter,
    session_id: Uuid,
    domains: HashMap<String, Option<EsmtpDomain>>,
    config_params: EsmtpListenerParams,
}

#[derive_where(Debug)]
struct TransactionState {
    sender: EnvelopeAddress,
    recipients: Vec<EnvelopeAddress>,
    #[derive_where(skip)]
    _timer: HistogramTimer,
}

#[derive(Copy, Clone, Debug)]
pub struct RelayDisposition {
    /// Should queue for onward delivery
    pub relay: bool,
    /// Should accept to process ARF reports
    pub log_arf: LogReportDisposition,
    pub log_oob: LogReportDisposition,
}

impl RelayDisposition {
    pub fn accept_rcpt_to(&self) -> bool {
        self.relay || self.log_arf.should_log() || self.log_oob.should_log()
    }
}

impl SmtpServerSession {
    #[instrument(skip(params, my_address, peer_address))]
    pub async fn run<T>(
        socket: T,
        my_address: SocketAddr,
        peer_address: SocketAddr,
        params: EsmtpListenerParams,
    ) -> anyhow::Result<()>
    where
        T: AsyncReadAndWrite + Debug + Send + 'static,
    {
        let socket: BoxedAsyncReadAndWrite = Box::new(socket);
        let mut meta = ConnectionMetaData::new();
        meta.set_meta("reception_protocol", "ESMTP");
        meta.set_meta("received_via", my_address.to_string());
        meta.set_meta("received_from", peer_address.to_string());
        meta.auth_info
            .lock()
            .set_peer_address(Some(peer_address.ip()));

        let mut concrete_params = ConcreteEsmtpListenerParams::default();
        meta.set_meta("hostname", concrete_params.hostname.to_string());

        concrete_params.apply_generic(params.base.clone(), &my_address, &peer_address, &mut meta);

        let service = format!("esmtp_listener:{my_address}");

        let mut server = SmtpServerSession {
            socket: Some(socket),
            close_reason: None,
            state: None,
            said_hello: None,
            peer_address,
            orig_peer_address: peer_address,
            my_address,
            orig_my_address: my_address,
            tls_active: None,
            read_buffer: DebugabbleReadBuffer(Vec::with_capacity(1024)),
            params: concrete_params,
            shutdown: ShutdownSubcription::get(),
            rcpt_count: 0,
            authorization_id: None,
            authentication_id: None,
            meta,
            reception_count: crate::metrics_helper::total_msgs_received_for_service(&service),
            global_reception_count: crate::metrics_helper::total_msgs_received_for_service(
                "esmtp_listener",
            ),
            session_id: Uuid::new_v4(),
            domains: HashMap::new(),
            config_params: params,
        };

        connection_gauge().inc();

        SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
            conn_meta: server.meta.clone_inner(),
            payload: SmtpServerTraceEventPayload::Connected,
            when: DateTime::now(),
        });

        if let Err(err) = server.process().await {
            if err.downcast_ref::<WriteError>().is_none() {
                server.note_close(CloseKind::Error);
                error!("Error in SmtpServerSession: {err:#}");
                // If the underlying cause is a spool-unhealthy error,
                // surface that to the peer with the same wire shape
                // we use at the banner-level load-shed check, so the
                // remote operator gets an actionable response
                // regardless of whether the gate was observed at
                // connect time or during a mid-flight transaction.
                let (response, log_context) = if err.root_cause().is::<spool::SpoolUnhealthyError>()
                {
                    (
                        format!(
                            "4.3.2 {} the spool is not accepting writes. Try later",
                            server.params.hostname
                        ),
                        Some(format!("Error in SmtpServerSession: {err:#}")),
                    )
                } else {
                    (
                        format!("4.3.0 {} technical difficulties", server.params.hostname),
                        Some(format!("Error in SmtpServerSession: {err:#}")),
                    )
                };
                server
                    .write_response(421, response, log_context, RejectDisconnect::If421)
                    .await
                    .ok();
            }
        }
        connection_gauge().dec();

        let reason = server.close_reason.take().unwrap_or_default();
        SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
            conn_meta: server.meta.clone_inner(),
            payload: SmtpServerTraceEventPayload::Diagnostic {
                level: Level::INFO,
                message: format!("session closed: {reason}"),
            },
            when: DateTime::now(),
        });
        // The connection is gone, so a rejection is ignored
        if let Err(err) = server
            .call_callback_sig(
                &SMTP_SERVER_CONNECTION_CLOSED,
                (server.meta.clone(), reason),
            )
            .await
        {
            error!("Error in smtp_server_connection_closed: {err:#}");
        }

        SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
            conn_meta: server.meta.clone_inner(),
            payload: SmtpServerTraceEventPayload::Closed,
            when: DateTime::now(),
        });

        Ok(())
    }

    fn peer_in_cidr_list(&self, cidr: &CidrSet) -> bool {
        cidr.contains(self.peer_address.ip())
    }

    async fn lookup_listener_domain(
        &mut self,
        domain_name: &str,
    ) -> anyhow::Result<Option<EsmtpDomain>> {
        let key = DomainAndListener {
            domain: domain_name.to_string(),
            listener: self.my_address.to_string(),
        };

        if let Some(opt_dom) = self.domains.get(domain_name) {
            return Ok(opt_dom.clone());
        }

        let mut config = load_config().await?;

        let sig =
            CallbackSignature::<(String, String, ConnectionMetaData), Option<EsmtpDomain>>::new(
                "get_listener_domain",
            );
        let value: anyhow::Result<Option<EsmtpDomain>> = config
            .async_call_callback_non_default_opt(
                &sig,
                (key.domain.clone(), key.listener.clone(), self.meta.clone()),
            )
            .await;

        let value = match value {
            Ok(v) => {
                config.put();
                SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                    conn_meta: self.meta.clone_inner(),
                    payload: SmtpServerTraceEventPayload::Callback {
                        name: format!("get_listener_domain domain={domain_name}"),
                        result: serde_json::to_value(&v).ok(),
                        error: None,
                    },
                    when: DateTime::now(),
                });
                v
            }
            Err(err) => {
                SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                    conn_meta: self.meta.clone_inner(),
                    payload: SmtpServerTraceEventPayload::Callback {
                        name: format!("get_listener_domain domain={domain_name}"),
                        result: None,
                        error: Some(format!("{err:#}")),
                    },
                    when: DateTime::now(),
                });
                return Err(err);
            }
        };

        // Remember a bounded number of entries, so that an abusive
        // client can't trivially use up a lot of ram by trying a
        // lot of random domains
        while self.domains.len() > 16 {
            let key = self
                .domains
                .keys()
                .next()
                .expect("have at least one key when !empty")
                .to_string();
            self.domains.remove(&key);
        }
        self.domains.insert(domain_name.to_string(), value.clone());

        Ok(value)
    }

    async fn check_relaying(
        &mut self,
        sender: &EnvelopeAddress,
        recipient: &EnvelopeAddress,
    ) -> anyhow::Result<RelayDisposition> {
        let relay_hosts_allowed = self.peer_in_cidr_list(&self.params.relay_hosts);

        let sender_domain = sender.domain();
        let mut relay_from_allowed = false;

        if let Some(dom) = self.lookup_listener_domain(&sender_domain).await? {
            relay_from_allowed = self.peer_in_cidr_list(&dom.relay_from);
        }

        let recipient_domain = recipient.domain();
        let mut relay_to_allowed = None;
        let mut log_arf = LogReportDisposition::Ignore;
        let mut log_oob = LogReportDisposition::Ignore;

        if let Some(dom) = self.lookup_listener_domain(&recipient_domain).await? {
            relay_to_allowed.replace(dom.relay_to);
            log_arf = dom.log_arf;
            log_oob = dom.log_oob;
        }

        // Check the rules for relaying-from first; that allows
        // things like CIDR or explicit SMTP authentication to
        // take effect for a sender before we consider a "random"
        // destination domain for which relay_to will likely be
        // set to false.
        let relay = if relay_hosts_allowed || relay_from_allowed || relay_to_allowed == Some(true) {
            true
        } else {
            false
        };

        tracing::debug!(
            "check_relaying: sender={sender_domain} \
             recip={recipient_domain} relay_to_allowed={relay_to_allowed:?} \
             relay_hosts_allowed={relay_hosts_allowed} \
             relay_from_allowed={relay_from_allowed} \
             -> log_arf={log_arf:?} log_oob={log_oob:?} relay={relay}"
        );

        Ok(RelayDisposition {
            relay,
            log_arf,
            log_oob,
        })
    }

    #[instrument(skip(self))]
    async fn write_response<S: AsRef<str> + Debug>(
        &mut self,
        status: u16,
        message: S,
        command: Option<String>,
        disconnect: RejectDisconnect,
    ) -> Result<(), WriteError> {
        let message = message.as_ref().to_string();
        let (status, message) = match self
            .call_callback_sig(
                &SMTP_SERVER_REWRITE_RESPONSE,
                (status, message.clone(), command.clone(), self.meta.clone()),
            )
            .await
        {
            Ok(Ok((new_status, new_message))) => {
                (new_status.unwrap_or(status), new_message.unwrap_or(message))
            }
            Ok(Err(err)) => {
                tracing::error!("Error while calling smtp_server_message_received: {err:#}");
                // Since we are used as part of handling error propagation,
                // we can't get especially fancy here, so we just continue
                // with the original status and message
                (status, message)
            }
            Err(err) => {
                tracing::error!("Error while calling smtp_server_message_received: {err:#}");
                // Since we are used as part of handling error propagation,
                // we can't get especially fancy here, so we just continue
                // with the original status and message
                (status, message)
            }
        };

        if let Some(socket) = self.socket.as_mut() {
            if (400..600).contains(&status)
                // Don't log the shutting down message, or load shedding messages.
                // The main purpose of Rejection logging is to see what unexpected and
                // unsuccessful results are being returned to the peer.
                // If we log rejections via log hooks during a memory shortage,
                // we're increasing our memory burden instead of avoiding it.
                && !(status == 421 && message.starts_with("4.3.2 "))
            {
                let mut response = Response::with_code_and_message(status, &message);
                response.command = command;

                let mut sender = None;
                let mut recipient = None;
                if let Some(state) = &self.state {
                    sender.replace(state.sender.to_string());
                    recipient = state.recipients.last().map(|r| r.to_string());
                }

                smtp_rejected_for_service("total").inc();
                smtp_rejected_for_service(&self.my_address.to_string()).inc();
                log_rejection(LogRejection {
                    meta: self.meta.clone_inner(),
                    peer_address: ResolvedAddress {
                        name: self.said_hello.as_deref().unwrap_or("").to_string(),
                        addr: self.peer_address.ip().into(),
                        is_secure: false,
                    },
                    response,
                    sender,
                    recipient,
                    session_id: Some(self.session_id),
                })
                .await;
            }

            let mut lines = message.lines().peekable();
            while let Some(line) = lines.next() {
                let is_last = lines.peek().is_none();
                let sep = if is_last { ' ' } else { '-' };
                let text = format!("{status}{sep}{line}\r\n");

                SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                    conn_meta: self.meta.clone_inner(),
                    payload: SmtpServerTraceEventPayload::Write(text.clone()),
                    when: DateTime::now(),
                });

                tracing::trace!("writing response line: {text}");
                socket
                    .write(text.as_bytes())
                    .await
                    .map_err(|_| WriteError {})?;
            }

            let close_connection = match disconnect {
                RejectDisconnect::If421 => status == 421,
                RejectDisconnect::FollowWith421 => {
                    if status != 421 {
                        // "least effort" attempt to send a 421 before we snip
                        let hostname = &self.params.hostname;
                        let text =
                            format!("421 {hostname} disconnecting due to previous error\r\n");
                        let _ = socket.write(text.as_bytes()).await;
                    }
                    true
                }
                RejectDisconnect::ForceDisconnect => true,
            };

            socket.flush().await.map_err(|_| WriteError {})?;

            CloseReason::record_response(
                &mut self.close_reason,
                status,
                &message,
                close_connection,
            );

            if close_connection {
                if let Some(mut socket) = self.socket.take() {
                    // Do a graceful shutdown of the socket so that we can
                    // flush the 421 response through TLS to the peer
                    let _ = socket.shutdown().await;
                }
            }
        }
        Ok(())
    }

    fn check_shutdown(&self) -> bool {
        if self.read_buffer.is_empty() {
            Activity::get_opt(format!("SMTP server check_shutdown (transient)")).is_none()
        } else {
            false
        }
    }

    #[instrument(skip(self))]
    async fn read_data(&mut self) -> anyhow::Result<ReadData> {
        let mut too_big = false;
        tracing::trace!("reading data");

        static CRLFDOTCRLF: LazyLock<Finder> = LazyLock::new(|| Finder::new("\r\n.\r\n"));
        let mut data = DebugabbleReadBuffer(vec![0u8; self.params.data_buffer_size]);
        let mut next_index = 0;

        loop {
            if let Some(i) = CRLFDOTCRLF.find(&self.read_buffer[next_index..]) {
                let i = i + next_index;

                if too_big {
                    self.read_buffer.drain(0..i + 5);
                    SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                        conn_meta: self.meta.clone_inner(),
                        payload: SmtpServerTraceEventPayload::Diagnostic {
                            level: Level::ERROR,
                            message: "Data too big".to_string(),
                        },
                        when: DateTime::now(),
                    });
                    return Ok(ReadData::TooBig);
                }

                let mut tail = self.read_buffer.split_off(i + 2);
                std::mem::swap(&mut tail, &mut self.read_buffer);
                self.read_buffer.drain(0..3);

                let data = unstuff(tail);

                let split_bare_line_endings = matches!(
                    self.params.invalid_line_endings,
                    ConformanceDisposition::Allow | ConformanceDisposition::Fix
                );
                if !check_line_lengths(
                    &data,
                    self.params.line_length_hard_limit,
                    split_bare_line_endings,
                ) {
                    SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                        conn_meta: self.meta.clone_inner(),
                        payload: SmtpServerTraceEventPayload::Diagnostic {
                            level: Level::ERROR,
                            message: "Line too long".to_string(),
                        },
                        when: DateTime::now(),
                    });
                    return Ok(ReadData::TooLong);
                }

                tracing::trace!("returning ReadData::Data {:?}", DebugPrintBuffer(&data));
                return Ok(ReadData::Data(data));
            }

            tracing::trace!("read_buffer len is {}", self.read_buffer.len());
            let buf_len = self.read_buffer.len();
            next_index = buf_len.saturating_sub(5);
            if buf_len >= self.params.max_message_size {
                too_big = true;
                self.read_buffer.drain(0..next_index);
                next_index = 0;
            }

            // Didn't find terminator, fill up the buffer
            tokio::select! {
                _ = tokio::time::sleep(self.params.client_timeout) => {
                    return Ok(ReadData::TimedOut);
                }
                size = self.socket.as_mut().unwrap().read(&mut data) => {
                    match size {
                        Err(err) => {
                            tracing::trace!("error reading: {err:#}");
                            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                                conn_meta: self.meta.clone_inner(),
                                payload: SmtpServerTraceEventPayload::Diagnostic {
                                    level: Level::ERROR,
                                    message: format!("error reading: {err:#}"),
                                },
                                when: DateTime::now(),
                            });
                            return Ok(ReadData::Disconnected);
                        }
                        Ok(size) if size == 0 => {
                            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                                conn_meta: self.meta.clone_inner(),
                                payload: SmtpServerTraceEventPayload::Diagnostic {
                                    level: Level::ERROR,
                                    message: "Peer Disconnected".to_string(),
                                },
                                when: DateTime::now(),
                            });
                            return Ok(ReadData::Disconnected);
                        }
                        Ok(size) => {
                            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                                conn_meta: self.meta.clone_inner(),
                                payload: SmtpServerTraceEventPayload::Read(data[0..size].to_vec()),
                                when: DateTime::now(),
                            });
                            self.read_buffer.extend_from_slice(&data[0..size]);
                        }
                    }
                }
                _ = self.shutdown.shutting_down() => {
                    return Ok(ReadData::ShuttingDown);
                }
            };
        }
    }

    #[instrument(skip(self))]
    async fn read_line(&mut self, override_limit: Option<usize>) -> anyhow::Result<ReadLine> {
        if self.socket.is_none() {
            return Ok(ReadLine::Disconnected);
        }

        let mut too_long = false;
        tracing::trace!("reading line");

        loop {
            if let Some(i) = CRLF.find(&self.read_buffer) {
                if i > self.params.line_length_hard_limit || too_long {
                    self.read_buffer.drain(0..i + 2);
                    SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                        conn_meta: self.meta.clone_inner(),
                        payload: SmtpServerTraceEventPayload::Diagnostic {
                            level: Level::ERROR,
                            message: "Line too long".to_string(),
                        },
                        when: DateTime::now(),
                    });
                    return Ok(ReadLine::TooLong);
                }

                let line = String::from_utf8(self.read_buffer[0..i].to_vec());

                self.read_buffer.drain(0..i + 2);
                tracing::trace!("{line:?}");
                return Ok(match line {
                    Ok(line) => ReadLine::Line(line),
                    Err(_) => ReadLine::InvalidUtf8,
                });
            }
            tracing::trace!("read_buffer len is {}", self.read_buffer.len());
            if self.read_buffer.len() > override_limit.unwrap_or(self.params.line_length_hard_limit)
            {
                tracing::trace!("line is too long, clearing buffer and setting flag");
                self.read_buffer.clear();
                too_long = true;
            }

            // Didn't find a complete line, fill up the rest of the buffer
            let mut data = [0u8; 1024];
            let limit = data.len().min(self.params.line_length_hard_limit);
            let data = &mut data[0..limit];
            tokio::select! {
                _ = tokio::time::sleep(self.params.client_timeout) => {
                    return Ok(ReadLine::TimedOut);
                }
                size = self.socket.as_mut().unwrap().read(data) => {
                    match size {
                        Err(err) => {
                            tracing::trace!("error reading: {err:#}");
                            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                                conn_meta: self.meta.clone_inner(),
                                payload: SmtpServerTraceEventPayload::Diagnostic {
                                    level: Level::ERROR,
                                    message: format!("error reading: {err:#}"),
                                },
                                when: DateTime::now(),
                            });
                            return Ok(ReadLine::Disconnected);
                        }
                        Ok(size) if size == 0 => {
                            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                                conn_meta: self.meta.clone_inner(),
                                payload: SmtpServerTraceEventPayload::Diagnostic {
                                    level: Level::ERROR,
                                    message: "Peer Disconnected".to_string(),
                                },
                                when: DateTime::now(),
                            });
                            return Ok(ReadLine::Disconnected);
                        }
                        Ok(size) => {
                            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                                conn_meta: self.meta.clone_inner(),
                                payload: SmtpServerTraceEventPayload::Read(data[0..size].to_vec()),
                                when: DateTime::now(),
                            });
                            self.read_buffer.extend_from_slice(&data[0..size]);
                        }
                    }
                }
                _ = self.shutdown.shutting_down() => {
                    return Ok(ReadLine::ShuttingDown);
                }
            };
        }
    }

    fn note_close(&mut self, kind: CloseKind) {
        CloseReason::note(&mut self.close_reason, kind);
    }

    async fn call_callback_sig<
        R: FromLuaMulti + Default + serde::Serialize,
        A: IntoLuaMulti + Clone,
    >(
        &mut self,
        sig: &CallbackSignature<A, R>,
        args: A,
    ) -> anyhow::Result<Result<R, RejectError>> {
        let mut config = load_config().await?;
        let name = sig.name();
        match config.async_call_callback(sig, args).await {
            Ok(r) => {
                config.put();
                SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                    conn_meta: self.meta.clone_inner(),
                    payload: SmtpServerTraceEventPayload::Callback {
                        name: name.to_string(),
                        result: serde_json::to_value(&r).ok(),
                        error: None,
                    },
                    when: DateTime::now(),
                });

                Ok(Ok(r))
            }
            Err(err) => {
                SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                    conn_meta: self.meta.clone_inner(),
                    payload: SmtpServerTraceEventPayload::Callback {
                        name: name.to_string(),
                        result: None,
                        error: Some(format!("{err:#}")),
                    },
                    when: DateTime::now(),
                });
                if let Some(rej) = RejectError::from_anyhow(&err) {
                    Ok(Err(rej))
                } else {
                    Err(err)
                }
            }
        }
    }

    pub async fn call_callback<
        R: FromLuaMulti + Default + serde::Serialize,
        S: Into<std::borrow::Cow<'static, str>>,
        A: IntoLuaMulti + Clone,
    >(
        &mut self,
        name: S,
        args: A,
    ) -> anyhow::Result<Result<R, RejectError>> {
        let name = name.into();
        let sig = CallbackSignature::<A, R>::new(name);
        self.call_callback_sig(&sig, args).await
    }

    #[instrument(skip(self))]
    async fn process(&mut self) -> anyhow::Result<()> {
        let mut proxy_header_consumed = false;
        if self.params.tls_mode == TlsMode::ImplicitTls {
            if self.params.require_proxy_protocol {
                if let Err(err) = self.process_proxy_protocol().await {
                    tracing::error!("Error processing PROXY protocol: {err:#}");
                    self.note_close(CloseKind::ProxyFailed);
                    return Ok(());
                }
                proxy_header_consumed = true;
            }
            // Bytes read together with the PROXY header are the start of the
            // client's TLS handshake.
            let already_read: Vec<u8> = self.read_buffer.drain(..).collect();
            // The peer speaks only TLS and cannot read a cleartext 421. Treat
            // an acceptor-build failure (bad cert or key) the same as a failed
            // handshake: drop the connection silently instead of replying.
            let handshake = match self.perform_tls_handshake_after(already_read).await {
                Ok(succeeded) => succeeded,
                Err(err) => {
                    tracing::error!("TLS acceptor setup failed: {err:#}");
                    false
                }
            };
            if !handshake {
                self.note_close(CloseKind::TlsFailed);
                return Ok(());
            }
            self.meta.set_meta("tls_implicit", true);
        }

        let activity = match Activity::get_opt(format!(
            "smtp_server process client {:?} -> {:?}",
            self.peer_address, self.my_address
        )) {
            None => {
                // We don't bump the connection_denied_counter here, because
                // shutdown is not (on its own) a condition that requires
                // alerting and response.

                // Can't accept any messages while we're shutting down
                self.note_close(CloseKind::Shutdown);
                self.write_response(
                    421,
                    format!("4.3.2 {} shutting down", self.params.hostname),
                    None,
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(());
            }
            Some(a) => a,
        };
        if kumo_server_memory::get_headroom() == 0 {
            // Bump connection_denied_counter because the operator may care to
            // investigate this, and we don't otherwise log this class of rejection.
            connection_denied_counter().inc();

            // Using too much memory
            self.note_close(CloseKind::LoadShed);
            self.write_response(
                421,
                format!("4.3.2 {} load shedding. Try later", self.params.hostname),
                None,
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(());
        }
        if kumo_server_common::disk_space::is_over_limit() {
            // Bump connection_denied_counter because the operator may care to
            // investigate this, and we don't otherwise log this class of rejection.
            connection_denied_counter().inc();

            self.note_close(CloseKind::LoadShed);
            self.write_response(
                421,
                format!("4.3.2 {} disk is too full. Try later", self.params.hostname),
                None,
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(());
        }

        if !SpoolManager::get().spool_started() {
            // We don't bump the connection_denied_counter here, because
            // startup is a normal condition and doesn't require an operator
            // to respond.

            // Can't accept any messages until the spool has started
            // because we won't know where to put them.
            self.note_close(CloseKind::LoadShed);
            self.write_response(
                421,
                format!(
                    "4.3.2 {} waiting for spool startup. Try again soon!",
                    self.params.hostname
                ),
                None,
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(());
        }

        if let Some(reason) = SpoolManager::get().spool_unhealthy_reason() {
            // Bump connection_denied_counter because the operator may care to
            // investigate this, and we don't otherwise log this class of rejection.
            connection_denied_counter().inc();

            self.note_close(CloseKind::LoadShed);
            self.write_response(
                421,
                format!("4.3.2 {} {reason}. Try later", self.params.hostname),
                None,
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(());
        }

        if self.params.require_proxy_protocol && !proxy_header_consumed {
            if let Err(err) = self.process_proxy_protocol().await {
                tracing::error!("Error processing PROXY protocol: {err:#}");
                self.note_close(CloseKind::ProxyFailed);
                return Ok(());
            }
        }

        match self
            .call_callback::<GenericEsmtpListenerParams, _, _>(
                "smtp_server_get_dynamic_parameters",
                (self.my_address.to_string(), self.meta.clone()),
            )
            .await?
        {
            Ok(generic) => {
                self.params.apply_generic(
                    generic,
                    &self.my_address,
                    &self.peer_address,
                    &mut self.meta,
                );
            }
            Err(rej) => {
                self.write_response(rej.code, rej.message, None, rej.disconnect)
                    .await?;
                return Ok(());
            }
        }

        if let Err(rej) = self
            .call_callback::<(), _, _>("smtp_server_connection_accepted", self.meta.clone())
            .await?
        {
            self.write_response(rej.code, rej.message, None, rej.disconnect)
                .await?;
            return Ok(());
        }

        self.write_response(
            220,
            format!("{} {}", self.params.hostname, self.params.banner),
            None,
            RejectDisconnect::If421,
        )
        .await?;
        loop {
            if self.check_shutdown() {
                self.note_close(CloseKind::Shutdown);
                self.write_response(
                    421,
                    format!("4.3.2 {} shutting down", self.params.hostname),
                    None,
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(());
            }

            let line = match self.read_line(None).await? {
                ReadLine::Disconnected => return Ok(()),
                ReadLine::Line(line) => line,
                ReadLine::InvalidUtf8 => {
                    self.write_response(
                        501,
                        "5.5.2 Invalid UTF-8 in command",
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                    continue;
                }
                ReadLine::TimedOut => {
                    self.note_close(CloseKind::Timeout);
                    self.write_response(
                        421,
                        format!("4.3.2 {} idle too long", self.params.hostname),
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                    return Ok(());
                }
                ReadLine::ShuttingDown => {
                    self.note_close(CloseKind::Shutdown);
                    self.write_response(
                        421,
                        format!("4.3.2 {} shutting down", self.params.hostname),
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                    return Ok(());
                }
                ReadLine::TooLong => {
                    self.write_response(500, "5.2.3 line too long", None, RejectDisconnect::If421)
                        .await?;
                    continue;
                }
            };

            match Command::parse(&line) {
                Err(err) => {
                    self.write_response(
                        501,
                        format!("Syntax error in command or arguments: {err}"),
                        Some(line),
                        RejectDisconnect::If421,
                    )
                    .await?;
                }
                Ok(MaybePartialCommand::Partial {
                    reason,
                    verb,
                    remainder,
                }) => {
                    let msg = match reason {
                        PartialReason::InvalidRecipientAddress => {
                            "5.1.3 Invalid recipient address syntax"
                        }
                        PartialReason::InvalidSenderAddress => {
                            "5.1.7 Bad sender's mailbox address syntax"
                        }
                        PartialReason::Syntax => "Syntax error in command or arguments",
                    };
                    // The bytes that failed to parse can still contain the SASL
                    // initial-response of the client, the credential, when AUTH
                    // parsing only got partway through. Log a redacted stand-in
                    // instead of the raw line to keep that credential out of the
                    // Rejection log.
                    let command = if verb == CommandVerb::Auth {
                        Some(if remainder.is_empty() {
                            "AUTH".to_string()
                        } else {
                            format!("AUTH {REDACTED}")
                        })
                    } else {
                        Some(line)
                    };
                    self.write_response(501, msg, command, RejectDisconnect::If421)
                        .await?;
                }
                Ok(MaybePartialCommand::Full(Command::Quit)) => {
                    self.note_close(CloseKind::Quit);
                    self.write_response(
                        221,
                        "So long, and thanks for all the fish!",
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                    return Ok(());
                }
                Ok(MaybePartialCommand::Full(Command::StartTls)) => {
                    if self.tls_active.is_some() {
                        self.write_response(
                            501,
                            "Cannot STARTTLS as TLS is already active",
                            Some(line),
                            RejectDisconnect::If421,
                        )
                        .await?;
                        continue;
                    }
                    self.write_response(220, "Ready to Start TLS", None, RejectDisconnect::If421)
                        .await?;
                    if !self.perform_tls_handshake().await? {
                        self.note_close(CloseKind::TlsFailed);
                        return Ok(());
                    }
                }
                Ok(MaybePartialCommand::Full(Command::Auth {
                    sasl_mech,
                    initial_response,
                })) => {
                    if self.process_auth(sasl_mech, initial_response).await?
                        == CommandDisposition::Terminate
                    {
                        return Ok(());
                    }
                }
                Ok(MaybePartialCommand::Full(Command::Ehlo(domain))) => {
                    let domain = domain.to_string();

                    let mut extensions: Vec<String> =
                        ["PIPELINING", "ENHANCEDSTATUSCODES", "8BITMIME", "SMTPUTF8"]
                            .into_iter()
                            .map(String::from)
                            .collect();
                    if self.tls_active.is_none() {
                        extensions.push("STARTTLS".to_string());
                    } else if !self.params.smtp_auth_mechanisms.is_empty() {
                        let mut auth = String::from("AUTH");
                        for mech in &self.params.smtp_auth_mechanisms {
                            auth.push(' ');
                            auth.push_str(mech.as_str());
                        }
                        extensions.push(auth);
                    }
                    if self.params.allow_xclient {
                        extensions.push("XCLIENT ADDR PORT DESTADDR DESTPORT".to_string());
                    }

                    let extensions = match self
                        .call_callback::<Option<Vec<String>>, _, _>(
                            "smtp_server_ehlo",
                            (domain.clone(), self.meta.clone(), extensions.clone()),
                        )
                        .await?
                    {
                        Err(rej) => {
                            self.write_response(rej.code, rej.message, Some(line), rej.disconnect)
                                .await?;
                            continue;
                        }
                        Ok(None) => extensions.join("\n"),
                        Ok(Some(ext)) => ext.join("\n"),
                    };

                    self.write_response(
                        250,
                        format!("{} Aloha {domain}\n{extensions}", self.params.hostname,),
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;

                    self.meta.set_meta("ehlo_domain", domain.clone());
                    self.said_hello.replace(domain);
                }
                Ok(MaybePartialCommand::Full(Command::Helo(domain))) => {
                    let domain = domain.to_string();

                    if let Err(rej) = self
                        .call_callback::<(), _, _>(
                            "smtp_server_ehlo",
                            (domain.clone(), self.meta.clone()),
                        )
                        .await?
                    {
                        self.write_response(rej.code, rej.message, Some(line), rej.disconnect)
                            .await?;
                        continue;
                    }
                    self.write_response(
                        250,
                        format!("Hello {domain}!"),
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                    self.meta.set_meta("ehlo_domain", domain.clone());
                    self.said_hello.replace(domain);
                }
                Ok(MaybePartialCommand::Full(Command::MailFrom {
                    address,
                    parameters: _,
                })) => {
                    if self.state.is_some() {
                        self.write_response(
                            503,
                            "5.5.0 MAIL FROM already issued; you must RSET first",
                            Some(line),
                            RejectDisconnect::If421,
                        )
                        .await?;
                        continue;
                    }
                    let address = match EnvelopeAddress::try_from(address) {
                        Ok(address) => address,
                        Err(err) => {
                            self.write_response(
                                501,
                                format!("5.1.7 Invalid sender address syntax: {err}"),
                                Some(line),
                                RejectDisconnect::If421,
                            )
                            .await?;
                            continue;
                        }
                    };
                    if let Err(rej) = self
                        .call_callback::<(), _, _>(
                            "smtp_server_mail_from",
                            (address.clone(), self.meta.clone()),
                        )
                        .await?
                    {
                        self.write_response(rej.code, rej.message, Some(line), rej.disconnect)
                            .await?;
                        continue;
                    }

                    self.state.replace(TransactionState {
                        sender: address.clone(),
                        recipients: vec![],
                        _timer: TXN_LATENCY.start_timer(),
                    });
                    self.write_response(
                        250,
                        format!("OK {address:?}"),
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                }
                Ok(MaybePartialCommand::Full(Command::RcptTo {
                    address,
                    parameters: _,
                })) => {
                    if self.state.is_none() {
                        self.write_response(
                            503,
                            "5.5.0 MAIL FROM must be issued first",
                            Some(line),
                            RejectDisconnect::If421,
                        )
                        .await?;
                        continue;
                    }
                    let address = EnvelopeAddress::from(address);

                    let sender = self.state.as_ref().unwrap().sender.clone();
                    let relay_disposition = self.check_relaying(&sender, &address).await?;

                    if !relay_disposition.accept_rcpt_to() {
                        self.write_response(
                            550,
                            format!("5.7.1 relaying not permitted for {}", self.peer_address),
                            Some(line),
                            RejectDisconnect::If421,
                        )
                        .await?;
                        continue;
                    }

                    if let Some(state) = &self.state {
                        if state.recipients.len() == self.params.max_recipients_per_message {
                            self.write_response(
                                452,
                                "4.5.3 too many recipients",
                                Some(line),
                                RejectDisconnect::If421,
                            )
                            .await?;
                            continue;
                        }

                        if self.rcpt_count == self.params.max_messages_per_connection {
                            if state.recipients.is_empty() {
                                self.write_response(
                                    421,
                                    format!(
                                        "4.5.3 {} too many recipients on this connection",
                                        self.params.hostname
                                    ),
                                    Some(line),
                                    RejectDisconnect::If421,
                                )
                                .await?;
                                return Ok(());
                            } else {
                                self.write_response(
                                    452,
                                    "4.5.3 too many recipients on this connection",
                                    Some(line),
                                    RejectDisconnect::If421,
                                )
                                .await?;
                                continue;
                            }
                        }
                    } else {
                        self.write_response(
                            503,
                            "5.5.0 MAIL FROM must be issued first",
                            Some(line),
                            RejectDisconnect::If421,
                        )
                        .await?;
                        continue;
                    }
                    self.rcpt_count += 1;
                    if let Err(rej) = self
                        .call_callback::<(), _, _>(
                            "smtp_server_rcpt_to",
                            (address.clone(), self.meta.clone()),
                        )
                        .await?
                    {
                        self.write_response(rej.code, rej.message, Some(line), rej.disconnect)
                            .await?;
                        continue;
                    }
                    self.write_response(
                        250,
                        format!("OK {address:?}"),
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                    self.state
                        .as_mut()
                        .expect("checked state above")
                        .recipients
                        .push(address);
                }
                Ok(MaybePartialCommand::Full(Command::Data)) => {
                    if self.state.is_none() {
                        self.write_response(
                            503,
                            "5.5.0 MAIL FROM must be issued first",
                            Some(line),
                            RejectDisconnect::If421,
                        )
                        .await?;
                        continue;
                    }
                    if self
                        .state
                        .as_ref()
                        .map(|s| s.recipients.is_empty())
                        .unwrap_or(true)
                    {
                        self.write_response(
                            503,
                            "5.5.0 RCPT TO must be issued first",
                            Some(line),
                            RejectDisconnect::If421,
                        )
                        .await?;
                        continue;
                    }

                    self.write_response(
                        354,
                        "Send body; end with CRLF.CRLF",
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;

                    let read_data_timer = READ_DATA_LATENCY.start_timer();
                    let data = match self.read_data().await? {
                        ReadData::Disconnected => return Ok(()),
                        ReadData::Data(data) => data,
                        ReadData::TooBig => {
                            self.write_response(
                                552,
                                "5.3.4 message too big",
                                Some(line),
                                RejectDisconnect::If421,
                            )
                            .await?;
                            continue;
                        }
                        ReadData::TooLong => {
                            self.write_response(
                                500,
                                "5.2.3 line too long",
                                Some(line),
                                RejectDisconnect::If421,
                            )
                            .await?;
                            continue;
                        }
                        ReadData::TimedOut => {
                            self.note_close(CloseKind::Timeout);
                            self.write_response(
                                421,
                                format!("4.3.2 {} idle too long", self.params.hostname),
                                Some(line),
                                RejectDisconnect::If421,
                            )
                            .await?;
                            return Ok(());
                        }
                        ReadData::ShuttingDown => {
                            self.note_close(CloseKind::Shutdown);
                            self.write_response(
                                421,
                                format!("4.3.2 {} shutting down", self.params.hostname),
                                Some(line),
                                RejectDisconnect::If421,
                            )
                            .await?;
                            return Ok(());
                        }
                    };
                    read_data_timer.stop_and_record();

                    let _process_data_timer = PROCESS_DATA_LATENCY.start_timer();
                    Box::pin(self.process_data(data, &activity)).await?;
                }
                Ok(MaybePartialCommand::Full(Command::Rset)) => {
                    self.state.take();
                    self.write_response(250, "Reset state", None, RejectDisconnect::If421)
                        .await?;
                }
                Ok(MaybePartialCommand::Full(Command::Noop(_))) => {
                    self.write_response(
                        250,
                        "the goggles do nothing",
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                }
                Ok(MaybePartialCommand::Full(Command::XClient(params))) => {
                    self.process_xclient(&params).await?;
                }
                Ok(MaybePartialCommand::Full(
                    Command::Vrfy(_)
                    | Command::Expn(_)
                    | Command::Help(_)
                    | Command::Lhlo(_)
                    | Command::Unknown(_),
                )) => {
                    self.write_response(
                        502,
                        format!("5.5.1 Command unimplemented"),
                        Some(line),
                        RejectDisconnect::If421,
                    )
                    .await?;
                }
                Ok(MaybePartialCommand::Full(Command::DataDot)) => unreachable!(),
            }
        }
    }

    /// Perform the TLS handshake on the current socket.
    ///
    /// Returns whether the handshake succeeded. A failed handshake consumes the
    /// socket, leaving the session with none. The caller must drop the
    /// connection.
    async fn perform_tls_handshake(&mut self) -> anyhow::Result<bool> {
        self.perform_tls_handshake_after(Vec::new()).await
    }

    /// Performs the TLS handshake, first feeding it `already_read`: handshake
    /// bytes already pulled off the socket by an earlier read.
    ///
    /// Returns whether the handshake succeeded, with the same socket ownership
    /// rules as `perform_tls_handshake`.
    #[instrument(skip(self, already_read))]
    async fn perform_tls_handshake_after(&mut self, already_read: Vec<u8>) -> anyhow::Result<bool> {
        let acceptor = self.params.build_tls_acceptor().await?;
        let mut feed_error = None;
        let accept = acceptor.accept_with(self.socket.take().unwrap(), |conn| {
            let mut bytes = already_read.as_slice();
            while !bytes.is_empty() {
                match conn.read_tls(&mut bytes) {
                    Ok(0) => {
                        feed_error = Some(std::io::Error::other(
                            "TLS session accepted no buffered handshake bytes",
                        ));
                        return;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        feed_error = Some(err);
                        return;
                    }
                }
            }
            // The bytes may hold the whole ClientHello: process them now, or
            // the handshake would wait for more from the socket. An error
            // stays in the session and fails the handshake below.
            let _ = conn.process_new_packets();
        });
        if let Some(err) = feed_error {
            // The handshake is missing some of its bytes and cannot succeed.
            // Fail it.
            tracing::debug!("TLS handshake failed: buffered handshake bytes: {err:#}");
            return Ok(false);
        }
        match accept.await {
            Ok(stream) => {
                let (_io, conn) = stream.get_ref();
                let mut tls_info = TlsInformation {
                    provider_name: "rustls".to_string(),
                    cipher: match conn.negotiated_cipher_suite() {
                        Some(suite) => suite.suite().as_str().unwrap_or("UNKNOWN").to_string(),
                        None => String::new(),
                    },
                    protocol_version: match conn.protocol_version() {
                        Some(version) => version.as_str().unwrap_or("UNKNOWN").to_string(),
                        None => String::new(),
                    },
                    ..Default::default()
                };

                if let Some(certs) = conn.peer_certificates() {
                    let peer_cert = &certs[0];
                    if let Ok(cert) = X509::from_der(peer_cert.as_ref()) {
                        tls_info.subject_name = subject_name(&cert);
                    }
                }

                if !tls_info.cipher.is_empty() {
                    self.meta.set_meta("tls_cipher", tls_info.cipher.clone());
                }
                if !tls_info.protocol_version.is_empty() {
                    self.meta
                        .set_meta("tls_protocol_version", tls_info.protocol_version.clone());
                }
                if !tls_info.subject_name.is_empty() {
                    self.meta
                        .set_meta("tls_peer_subject_name", tls_info.subject_name.clone());
                }

                self.tls_active = Some(tls_info);

                self.socket
                    .replace(Box::new(stream) as BoxedAsyncReadAndWrite);
                Ok(true)
            }
            Err(err) => {
                tracing::debug!("TLS handshake failed: {err:#}");
                Ok(false)
            }
        }
    }

    #[instrument(skip(self))]
    async fn process_proxy_protocol(&mut self) -> anyhow::Result<()> {
        if self.socket.is_none() {
            anyhow::bail!("socket is none");
        }
        tracing::trace!("reading proxy protocol header");
        let header = loop {
            let mut data = [0u8; 108];
            tokio::select! {
                _ = tokio::time::sleep(self.params.client_timeout) => {
                    anyhow::bail!("timeout reading proxy protocol header");
                }
                size = self.socket.as_mut().unwrap().read(&mut data) => {
                    match size {
                        Err(err) => {
                            tracing::trace!("error reading: {err:#}");
                            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                                conn_meta: self.meta.clone_inner(),
                                payload: SmtpServerTraceEventPayload::Diagnostic {
                                    level: Level::ERROR,
                                    message: format!("error reading: {err:#}"),
                                },
                                when: DateTime::now(),
                            });
                            anyhow::bail!("error reading proxy protocol header: {err:#}");
                        }
                        Ok(size) if size == 0 => {
                            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                                conn_meta: self.meta.clone_inner(),
                                payload: SmtpServerTraceEventPayload::Diagnostic {
                                    level: Level::ERROR,
                                    message: "Peer Disconnected".to_string(),
                                },
                                when: DateTime::now(),
                            });
                            anyhow::bail!("peer disconnected while reading proxy protocol header");
                        }
                        Ok(size) => {
                            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                                conn_meta: self.meta.clone_inner(),
                                payload: SmtpServerTraceEventPayload::Read(data[0..size].to_vec()),
                                when: DateTime::now(),
                            });
                            self.read_buffer.extend_from_slice(&data[0..size]);
                        }
                    }
                }
                _ = self.shutdown.shutting_down() => {
                    anyhow::bail!("shutting down");
                }
            };
            let header = HeaderResult::parse(&self.read_buffer);
            if header.is_complete() {
                break header;
            }
        };

        let mut addr: Option<SocketAddr> = None;
        let mut dest_addr: Option<SocketAddr> = None;
        let consumed_bytes;
        match header {
            HeaderResult::V1(Ok(header)) => {
                consumed_bytes = header.header.len();
                let addresses = header.addresses;
                match addresses {
                    ppp::v1::Addresses::Tcp4(addresses) => {
                        addr.replace((addresses.source_address, addresses.source_port).into());
                        dest_addr.replace(
                            (addresses.destination_address, addresses.destination_port).into(),
                        );
                    }
                    ppp::v1::Addresses::Tcp6(addresses) => {
                        addr.replace((addresses.source_address, addresses.source_port).into());
                        dest_addr.replace(
                            (addresses.destination_address, addresses.destination_port).into(),
                        );
                    }
                    ppp::v1::Addresses::Unknown => {}
                }
            }
            HeaderResult::V2(Ok(header)) => {
                consumed_bytes = header.header.len();
                let addresses = header.addresses;
                match addresses {
                    ppp::v2::Addresses::IPv4(addresses) => {
                        addr.replace((addresses.source_address, addresses.source_port).into());
                        dest_addr.replace(
                            (addresses.destination_address, addresses.destination_port).into(),
                        );
                    }
                    ppp::v2::Addresses::IPv6(addresses) => {
                        addr.replace((addresses.source_address, addresses.source_port).into());
                        dest_addr.replace(
                            (addresses.destination_address, addresses.destination_port).into(),
                        );
                    }
                    ppp::v2::Addresses::Unspecified | ppp::v2::Addresses::Unix(_) => {}
                }
            }
            HeaderResult::V1(Err(error)) => {
                anyhow::bail!("proxy protocol v1 parsing error: {error}")
            }
            HeaderResult::V2(Err(error)) => {
                anyhow::bail!("proxy protocol v2 parsing error: {error}")
            }
        }
        self.read_buffer.drain(0..consumed_bytes);

        if let Some(addr) = addr {
            let old_peer = self.peer_address;

            self.peer_address = addr;
            self.meta
                .set_meta("orig_received_from", self.orig_peer_address.to_string());
            self.meta
                .set_meta("received_from", self.peer_address.to_string());

            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                conn_meta: self.meta.clone_inner(),
                payload: SmtpServerTraceEventPayload::Diagnostic {
                    level: Level::INFO,
                    message: format!(
                        "Proxy protocol changed received_from from {old_peer:?} -> {:?}",
                        self.peer_address
                    ),
                },
                when: DateTime::now(),
            });
        }
        if let Some(dest_addr) = dest_addr {
            let old_via = self.my_address;

            self.my_address = dest_addr;
            self.meta
                .set_meta("orig_received_via", self.orig_my_address.to_string());
            self.meta
                .set_meta("received_via", self.my_address.to_string());

            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                conn_meta: self.meta.clone_inner(),
                payload: SmtpServerTraceEventPayload::Diagnostic {
                    level: Level::INFO,
                    message: format!(
                        "Proxy protocol changed received_via from {old_via:?} -> {:?}",
                        self.my_address
                    ),
                },
                when: DateTime::now(),
            });
        }

        self.re_evaluate_listener_parameters().await?;

        Ok(())
    }

    async fn process_xclient(&mut self, params: &[XClientParameter]) -> anyhow::Result<()> {
        if !self.params.allow_xclient {
            self.write_response(
                550,
                "insufficient authorization",
                None,
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(());
        }
        if self.state.is_some() {
            self.write_response(
                503,
                "mail transaction in progress",
                None,
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(());
        }

        let mut addr: Option<IpAddr> = None;
        let mut port: Option<u16> = None;
        let mut dest_addr: Option<IpAddr> = None;
        let mut dest_port: Option<u16> = None;

        for p in params {
            if p.is_name("ADDR") {
                let Ok(ip) = p.parse::<IpAddr>() else {
                    self.write_response(
                        501,
                        format!("ADDR {} is invalid", p.value),
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                    return Ok(());
                };
                addr.replace(ip);
            } else if p.is_name("PORT") {
                let Ok(v) = p.parse::<u16>() else {
                    self.write_response(
                        501,
                        format!("PORT {} is invalid", p.value),
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                    return Ok(());
                };
                port.replace(v);
            } else if p.is_name("DESTADDR") {
                let Ok(ip) = p.parse::<IpAddr>() else {
                    self.write_response(
                        501,
                        format!("DESTADDR {} is invalid", p.value),
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                    return Ok(());
                };
                dest_addr.replace(ip);
            } else if p.is_name("DESTPORT") {
                let Ok(v) = p.parse::<u16>() else {
                    self.write_response(
                        501,
                        format!("DESTPORT {} is invalid", p.value),
                        None,
                        RejectDisconnect::If421,
                    )
                    .await?;
                    return Ok(());
                };
                dest_port.replace(v);
            } else {
                self.write_response(
                    501,
                    format!("parameter {} is not supported", p.name),
                    None,
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(());
            }
        }

        if addr.is_some() || port.is_some() {
            let old_peer = self.peer_address;

            let new_addr = addr.unwrap_or(old_peer.ip());
            let new_port = port.unwrap_or(old_peer.port());

            self.peer_address = (new_addr, new_port).into();
            self.meta.auth_info.lock().set_peer_address(Some(new_addr));
            self.meta
                .set_meta("orig_received_from", self.orig_peer_address.to_string());
            self.meta
                .set_meta("received_from", self.peer_address.to_string());

            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                conn_meta: self.meta.clone_inner(),
                payload: SmtpServerTraceEventPayload::Diagnostic {
                    level: Level::INFO,
                    message: format!(
                        "XCLIENT changed received_from from {old_peer:?} -> {:?}",
                        self.peer_address
                    ),
                },
                when: DateTime::now(),
            });
        }

        if dest_addr.is_some() || dest_port.is_some() {
            let old_via = self.my_address;

            let new_addr = dest_addr.unwrap_or(old_via.ip());
            let new_port = dest_port.unwrap_or(old_via.port());

            self.my_address = (new_addr, new_port).into();
            self.meta
                .set_meta("orig_received_via", self.orig_my_address.to_string());
            self.meta
                .set_meta("received_via", self.my_address.to_string());

            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                conn_meta: self.meta.clone_inner(),
                payload: SmtpServerTraceEventPayload::Diagnostic {
                    level: Level::INFO,
                    message: format!(
                        "XCLIENT changed received_via from {old_via:?} -> {:?}",
                        self.my_address
                    ),
                },
                when: DateTime::now(),
            });
        }

        self.re_evaluate_listener_parameters().await?;

        // and finally, re-emit the banner as the response to the successful XCLIENT command
        self.write_response(
            220,
            format!("{} {}", self.params.hostname, self.params.banner),
            None,
            RejectDisconnect::If421,
        )
        .await?;

        Ok(())
    }

    async fn re_evaluate_listener_parameters(&mut self) -> anyhow::Result<()> {
        // re-evaluate parameters based on new IP info
        self.params = Default::default();
        self.params.apply_generic(
            self.config_params.base.clone(),
            &self.my_address,
            &self.peer_address,
            &mut self.meta,
        );
        match self
            .call_callback::<GenericEsmtpListenerParams, _, _>(
                "smtp_server_get_dynamic_parameters",
                (self.my_address.to_string(), self.meta.clone()),
            )
            .await?
        {
            Ok(generic) => {
                self.params.apply_generic(
                    generic,
                    &self.my_address,
                    &self.peer_address,
                    &mut self.meta,
                );
            }
            Err(rej) => {
                self.write_response(rej.code, rej.message, None, rej.disconnect)
                    .await?;
                return Ok(());
            }
        }

        Ok(())
    }

    /// Read a single continuation line of a SASL exchange
    async fn read_auth_line(&mut self, line: &str) -> anyhow::Result<AuthStep<String>> {
        let raw = match self.read_line(Some(MAX_AUTH_LINE_LEN)).await? {
            ReadLine::Disconnected => return Ok(AuthStep::Done(CommandDisposition::Terminate)),
            ReadLine::Line(raw) => raw,
            ReadLine::InvalidUtf8 => {
                self.write_response(
                    501,
                    "5.5.2 Invalid UTF-8 in authentication exchange",
                    Some(line.to_string()),
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(AuthStep::Done(CommandDisposition::Continue));
            }
            ReadLine::TimedOut => {
                self.note_close(CloseKind::Timeout);
                self.write_response(
                    421,
                    format!("4.3.2 {} idle too long", self.params.hostname),
                    Some(line.to_string()),
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(AuthStep::Done(CommandDisposition::Terminate));
            }
            ReadLine::ShuttingDown => {
                self.note_close(CloseKind::Shutdown);
                self.write_response(
                    421,
                    format!("4.3.2 {} shutting down", self.params.hostname),
                    Some(line.to_string()),
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(AuthStep::Done(CommandDisposition::Terminate));
            }
            ReadLine::TooLong => {
                self.write_response(
                    500,
                    "5.5.6 authentication exchange line too long",
                    Some(line.to_string()),
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(AuthStep::Done(CommandDisposition::Continue));
            }
        };

        if raw == "*" {
            self.write_response(
                501,
                "5.5.0 AUTH cancelled by client",
                Some(line.to_string()),
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(AuthStep::Done(CommandDisposition::Continue));
        }

        Ok(AuthStep::Value(raw))
    }

    /// Collect the credential from an `AUTH PLAIN` exchange, a single base64
    /// response holding `[authzid] NUL authcid NUL passwd` (RFC 4616)
    async fn collect_plain_credentials(
        &mut self,
        initial_response: Option<String>,
        line: &str,
        redacted_response: &str,
    ) -> anyhow::Result<AuthStep<(String, String, String)>> {
        let raw_response = match initial_response {
            Some(raw) => raw,
            None => {
                self.write_response(334, " ", None, RejectDisconnect::If421)
                    .await?;
                match self.read_auth_line(line).await? {
                    AuthStep::Value(raw) => raw,
                    AuthStep::Done(disposition) => return Ok(AuthStep::Done(disposition)),
                }
            }
        };

        let Ok(payload) = BASE64.decode(raw_response.as_bytes()) else {
            self.write_response(
                501,
                "5.5.2 Invalid base64 response",
                Some(redacted_response.to_string()),
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(AuthStep::Done(CommandDisposition::Continue));
        };

        let mut fields = payload.split(|&b| b == 0);
        let (authz, authc, pass) =
            match (fields.next(), fields.next(), fields.next(), fields.next()) {
                (Some(authz), Some(authc), Some(pass), None) => (
                    std::str::from_utf8(authz),
                    std::str::from_utf8(authc),
                    std::str::from_utf8(pass),
                ),
                _ => {
                    self.write_response(
                        501,
                        "5.5.2 Invalid decoded PLAIN response",
                        Some(redacted_response.to_string()),
                        RejectDisconnect::If421,
                    )
                    .await?;
                    return Ok(AuthStep::Done(CommandDisposition::Continue));
                }
            };

        let (authz, authc, pass) = match (authz, authc, pass) {
            (Ok(a), Ok(b), Ok(c)) => (a, b, c),
            _ => {
                self.write_response(
                    501,
                    "5.5.2 Invalid UTF8 in decoded PLAIN response",
                    Some(redacted_response.to_string()),
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(AuthStep::Done(CommandDisposition::Continue));
            }
        };

        // If no authorization id was set, assume the same as
        // the authenticated id
        let authz = if authz.is_empty() { authc } else { authz };

        Ok(AuthStep::Value((
            authz.to_string(),
            authc.to_string(),
            pass.to_string(),
        )))
    }

    /// Collect the credential from an `AUTH LOGIN` exchange: unspecified, but
    /// de-facto a `Username:` then `Password:` pair of base64 challenges
    async fn collect_login_credentials(
        &mut self,
        initial_response: Option<String>,
        line: &str,
        redacted_response: &str,
    ) -> anyhow::Result<AuthStep<(String, String)>> {
        let raw_user = match initial_response {
            Some(raw) => raw,
            None => {
                self.write_response(
                    334,
                    BASE64.encode(b"Username:"),
                    None,
                    RejectDisconnect::If421,
                )
                .await?;
                match self.read_auth_line(line).await? {
                    AuthStep::Value(raw) => raw,
                    AuthStep::Done(disposition) => return Ok(AuthStep::Done(disposition)),
                }
            }
        };
        let user = match self
            .decode_login_field(&raw_user, redacted_response)
            .await?
        {
            AuthStep::Value(user) => user,
            AuthStep::Done(disposition) => return Ok(AuthStep::Done(disposition)),
        };

        self.write_response(
            334,
            BASE64.encode(b"Password:"),
            None,
            RejectDisconnect::If421,
        )
        .await?;
        let raw_pass = match self.read_auth_line(line).await? {
            AuthStep::Value(raw) => raw,
            AuthStep::Done(disposition) => return Ok(AuthStep::Done(disposition)),
        };
        let pass = match self
            .decode_login_field(&raw_pass, redacted_response)
            .await?
        {
            AuthStep::Value(pass) => pass,
            AuthStep::Done(disposition) => return Ok(AuthStep::Done(disposition)),
        };

        Ok(AuthStep::Value((user, pass)))
    }

    /// Decodes one base64 field of an `AUTH LOGIN` exchange, replying 501 if it
    /// is not valid base64 or does not decode to UTF-8.
    async fn decode_login_field(
        &mut self,
        raw: &str,
        redacted_response: &str,
    ) -> anyhow::Result<AuthStep<String>> {
        let Ok(payload) = BASE64.decode(raw.as_bytes()) else {
            self.write_response(
                501,
                "5.5.2 Invalid base64 response",
                Some(redacted_response.to_string()),
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(AuthStep::Done(CommandDisposition::Continue));
        };

        match String::from_utf8(payload) {
            Ok(decoded) => Ok(AuthStep::Value(decoded)),
            Err(_) => {
                self.write_response(
                    501,
                    "5.5.2 Invalid UTF8 in decoded LOGIN response",
                    Some(redacted_response.to_string()),
                    RejectDisconnect::If421,
                )
                .await?;
                Ok(AuthStep::Done(CommandDisposition::Continue))
            }
        }
    }

    async fn process_auth(
        &mut self,
        sasl_mech: String,
        initial_response: Option<String>,
    ) -> anyhow::Result<CommandDisposition> {
        let had_initial_response = initial_response.is_some();
        // Masks the credential for failures reported against this command line.
        let line = redacted_auth_command(&sasl_mech, had_initial_response);
        let redacted_response = if had_initial_response {
            line.clone()
        } else {
            REDACTED.to_string()
        };

        if self.authentication_id.is_some() {
            self.write_response(
                503,
                "5.5.1 AUTH me once, can't get authed again!",
                Some(line),
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(CommandDisposition::Continue);
        }
        if self.state.is_some() {
            self.write_response(
                503,
                "5.5.1 AUTH not permitted inside a transaction",
                Some(line),
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(CommandDisposition::Continue);
        }
        let mech = AuthMech::from_name(&sasl_mech)
            .filter(|mech| self.params.smtp_auth_mechanisms.contains(mech));
        let Some(mech) = mech else {
            self.write_response(
                504,
                format!("5.5.4 AUTH {sasl_mech} not supported"),
                Some(line),
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(CommandDisposition::Continue);
        };
        if self.tls_active.is_none() {
            self.write_response(
                524,
                format!("5.7.11 AUTH {sasl_mech} requires an encrypted channel"),
                Some(line),
                RejectDisconnect::If421,
            )
            .await?;
            return Ok(CommandDisposition::Continue);
        }

        // From here on, log the redacted stand-in, not what the client sends
        let response = redacted_response;

        let (authz, authc, pass) = match mech {
            AuthMech::Plain => match self
                .collect_plain_credentials(initial_response, &line, &response)
                .await?
            {
                AuthStep::Value(credentials) => credentials,
                AuthStep::Done(disposition) => return Ok(disposition),
            },
            AuthMech::Login => match self
                .collect_login_credentials(initial_response, &line, &response)
                .await?
            {
                // LOGIN only supplies a username and password. We reuse the
                // username as the authorization identity too.
                AuthStep::Value((authc, pass)) => (authc.clone(), authc, pass),
                AuthStep::Done(disposition) => return Ok(disposition),
            },
        };
        let (authz, authc, pass) = (authz.as_str(), authc.as_str(), pass.as_str());

        let wrapped = match self
            .call_callback_sig(
                &SMTP_SERVER_AUTH_PLAIN,
                (authz, authc, pass, self.meta.clone(), mech.as_str()),
            )
            .await?
        {
            Err(rej) => {
                self.write_response(rej.code, rej.message, Some(response), rej.disconnect)
                    .await?;
                return Ok(CommandDisposition::Continue);
            }
            Ok(wrapped) => wrapped.0,
        };

        let attempted_identity = Identity {
            identity: authc.to_string(),
            context: mech.authentication_context(),
        };

        let (success, auth_info) = match wrapped {
            AuthKindResult::Bool(false) => {
                let auth_info = self.meta.auth_info.lock().clone();
                (false, auth_info)
            }
            AuthKindResult::Bool(true) => {
                self.authorization_id.replace(authz.to_string());
                self.authentication_id.replace(authc.to_string());
                self.meta.set_meta("authz_id", authz);
                self.meta.set_meta("authn_id", authc);

                let mut auth_info = self.meta.auth_info.lock();
                match mech {
                    AuthMech::Plain => {
                        auth_info.add_identity(Identity {
                            identity: authz.to_string(),
                            context: IdentityContext::SmtpAuthPlainAuthorization,
                        });
                    }
                    // LOGIN's authz and authc are the same value. There isn't a
                    // separate identity to add here.
                    AuthMech::Login => {}
                }
                auth_info.add_identity(Identity {
                    identity: authc.to_string(),
                    context: mech.authentication_context(),
                });

                (true, auth_info.clone())
            }
            AuthKindResult::AuthInfo(info) => {
                let mut seen_authc = false;
                let mut seen_authz = false;

                if info.identities.is_empty() {
                    anyhow::bail!(
                        "smtp_server_auth_plain returned an AuthInfo \
                                with an empty identities list, which is not supported"
                    );
                }

                for ident in &info.identities {
                    match ident.context {
                        IdentityContext::SmtpAuthPlainAuthentication
                        | IdentityContext::SmtpAuthLogin => {
                            seen_authc = true;
                            self.authentication_id.replace(ident.identity.to_string());
                        }
                        IdentityContext::SmtpAuthPlainAuthorization => {
                            seen_authz = true;
                            self.authorization_id.replace(ident.identity.to_string());
                        }
                        _ => {}
                    }
                }

                // When nothing is tagged as authentication, treat the callback's
                // first identity as the one that authenticated.
                if !seen_authc {
                    self.authentication_id = info
                        .identities
                        .first()
                        .map(|ident| ident.identity.to_string());
                }

                // When no identity is tagged as authorization, the authorization
                // identity takes the value of the authentication identity.
                if !seen_authz {
                    self.authorization_id = self.authentication_id.clone();
                }

                self.meta
                    .set_meta("authz_id", self.authorization_id.clone());
                self.meta
                    .set_meta("authn_id", self.authentication_id.clone());

                let mut auth_info = self.meta.auth_info.lock();
                auth_info.merge_from(info);

                (true, auth_info.clone())
            }
        };

        if success {
            self.write_response(235, "2.7.0 AUTH OK!", None, RejectDisconnect::If421)
                .await?;
        } else {
            self.write_response(
                535,
                "5.7.8 AUTH invalid",
                Some(response),
                RejectDisconnect::If421,
            )
            .await?;
        }

        log_authn(AuthnAuditRecord {
            attempted_identity,
            success,
            auth_info,
            timestamp: DateTime::now(),
        })
        .await?;

        Ok(CommandDisposition::Continue)
    }

    async fn process_data(&mut self, mut data: Vec<u8>, activity: &Activity) -> anyhow::Result<()> {
        let deadline =
            kumo_chrono_helper::Instant::now().saturating_add(self.params.data_processing_timeout);

        self.reception_count.inc();
        self.global_reception_count.inc();
        let state = self
            .state
            .take()
            .ok_or_else(|| anyhow!("transaction state is impossibly not set!?"))?;

        tracing::trace!(?state);

        let lone_lf = mailparsing::has_lone_cr_or_lf(&data);
        if lone_lf {
            match self.params.invalid_line_endings {
                ConformanceDisposition::Deny => {
                    self.write_response(
                        552,
                        "5.6.0 message data must use CRLF for line endings",
                        Some("DATA".into()),
                        RejectDisconnect::If421,
                    )
                    .await?;
                    return Ok(());
                }
                ConformanceDisposition::Allow => {
                    SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                        conn_meta: self.meta.clone_inner(),
                        payload: SmtpServerTraceEventPayload::Diagnostic {
                            level: Level::INFO,
                            message: "Allowing invalid line endings in DATA".to_string(),
                        },
                        when: DateTime::now(),
                    });
                }
                ConformanceDisposition::Fix => {
                    SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                        conn_meta: self.meta.clone_inner(),
                        payload: SmtpServerTraceEventPayload::Diagnostic {
                            level: Level::INFO,
                            message: "Fixed line endings in DATA".to_string(),
                        },
                        when: DateTime::now(),
                    });

                    data = mailparsing::normalize_crlf(&data);
                }
            }
        }

        // Create a message to dispatch to the smtp_server_data event.
        // This allows a policy to do any initial processing on the "raw"
        // data input prior to breaking it into batches
        let base_message = Message::new_dirty(
            SpoolId::new(),
            state.sender.clone(),
            state.recipients.clone(),
            self.meta.clone_inner(),
            Arc::new(data.clone().into_boxed_slice()),
        )?;
        drop(data);

        match timeout_at(
            deadline.into(),
            Box::pin(
                self.call_callback_sig(
                    &SMTP_SERVER_DATA,
                    (base_message.clone(), self.meta.clone()),
                ),
            ),
        )
        .await
        {
            Ok(Ok(Ok(_))) => {}
            Err(_) => {
                self.write_response(
                    451,
                    "4.4.5 data_processing_timeout exceeded (rx)",
                    Some("DATA".into()),
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(());
            }
            Ok(Ok(Err(rej))) => {
                // Explicity kumo.reject'ed.
                // Rejecting any one message from a batch in
                // smtp_server_message_received will reject the
                // entire batch
                self.write_response(rej.code, rej.message, Some("DATA".into()), rej.disconnect)
                    .await?;
                return Ok(());
            }
            Ok(Err(err)) => {
                // Let the technical difficulties handler deal with
                // the response for this
                return Err(err);
            }
        }

        let mut ids = vec![];

        // If anything decides to reject at this phase, it needs to apply to
        // the entire batch, so we make a first pass to accumulate the messages
        // here. If anything rejects, we return before we've committed to doing
        // any real work
        let mut accepted_messages = vec![];

        let datestamp = mailparsing::format_rfc2822_date(DateTime::now());

        // For multiple recipient messages, `batches` holds how we will
        // split and track delivery.
        // We allow the user to perform advanced batching via the
        // SMTP_SERVER_SPLIT_TXN event, but we also have the simpler
        // and more common cases handled by the BatchHandling enum

        let mut batches: Vec<Vec<EnvelopeAddress>> = vec![];

        match timeout_at(
            deadline.into(),
            Box::pin(self.call_callback_sig(
                &SMTP_SERVER_SPLIT_TXN,
                (base_message.clone(), self.meta.clone()),
            )),
        )
        .await
        {
            Ok(Ok(Ok(Some(batch_result)))) => {
                // Definitively returned a list of recipients,
                // which may be empty!
                batches = batch_result;
            }
            Ok(Ok(Ok(None))) => {
                // No handler defined, or it returned, explicitly
                // or implicitly, nil.
                // In this case, fall back to batch_handling.
                // This is likely the common path for the majority
                // of messages entering the system
                match self.params.batch_handling {
                    BatchHandling::BifurcateAlways => {
                        for recip in base_message.recipient_list().await? {
                            batches.push(vec![recip]);
                        }
                    }
                    BatchHandling::BatchByDomain => {
                        let mut by_domain: HashMap<String, Vec<EnvelopeAddress>> = HashMap::new();
                        for recip in base_message.recipient_list().await? {
                            by_domain
                                .entry(recip.domain().to_lowercase())
                                .or_default()
                                .push(recip);
                        }

                        batches = by_domain.into_values().collect();
                    }
                }
            }
            Err(_) => {
                self.write_response(
                    451,
                    "4.4.5 data_processing_timeout exceeded (rx)",
                    Some("DATA".into()),
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(());
            }
            Ok(Ok(Err(rej))) => {
                // Explicity kumo.reject'ed.
                self.write_response(rej.code, rej.message, Some("DATA".into()), rej.disconnect)
                    .await?;
                return Ok(());
            }
            Ok(Err(err)) => {
                // Let the technical difficulties handler deal with
                // the response for this
                return Err(err);
            }
        }

        for recip_list in batches {
            let id = SpoolId::new();
            let body = if self.params.trace_headers.received_header {
                let received = {
                    let protocol = match (&self.authentication_id, &self.tls_active) {
                        (Some(_auth), Some(_tls)) => "ESMTPSA",
                        (Some(_auth), None) => "ESMTP", // There is no ESMTPA
                        (None, Some(_tls)) => "ESMTPS",
                        (None, None) => "ESMTP",
                    };

                    let tls_info = match &self.tls_active {
                        Some(info) => format!(" ({}:{}) ", info.protocol_version, info.cipher),
                        None => String::new(),
                    };

                    let from_domain = self.said_hello.as_deref().unwrap_or("unspecified");
                    let peer_address = self.peer_address.ip();
                    let my_address = self.my_address.ip();
                    let hostname = &self.params.hostname;
                    // RFC 5321 section 4.4: If the FOR clause appears,
                    // it MUST contain exactly one <path> entry, even
                    // when multiple RCPT commands have been given.
                    let recip = recip_list[0].to_string();
                    format!(
                        "Received: from {from_domain} ({peer_address})\r\n  \
                            by {hostname} (KumoMTA {my_address}) \r\n  \
                            with {protocol}{tls_info} id {id} for <{recip}>;\r\n  \
                            {datestamp}\r\n"
                    )
                };

                let data = base_message.data().await?;
                let mut body = Vec::with_capacity(data.len() + received.len());
                body.extend_from_slice(received.as_bytes());
                body.extend_from_slice(&data);
                Arc::new(body.into_boxed_slice())
            } else {
                base_message.data().await?
            };

            let message = Message::new_dirty(
                id,
                state.sender.clone(),
                recip_list,
                base_message.get_meta_obj().await?,
                body,
            )?;

            if self.params.deferred_queue {
                message.set_meta("queue", DEFERRED_QUEUE_NAME).await?;
            } else {
                match timeout_at(
                    deadline.into(),
                    Box::pin(self.call_callback_sig(
                        &SMTP_SERVER_MSG_RX,
                        (message.clone(), self.meta.clone()),
                    )),
                )
                .await
                {
                    Ok(Ok(Ok(_))) => {}
                    Err(_) => {
                        self.write_response(
                            451,
                            "4.4.5 data_processing_timeout exceeded (rx)",
                            Some("DATA".into()),
                            RejectDisconnect::If421,
                        )
                        .await?;
                        return Ok(());
                    }
                    Ok(Ok(Err(rej))) => {
                        // Explicity kumo.reject'ed.
                        // Rejecting any one message from a batch in
                        // smtp_server_message_received will reject the
                        // entire batch
                        self.write_response(
                            rej.code,
                            rej.message,
                            Some("DATA".into()),
                            rej.disconnect,
                        )
                        .await?;
                        return Ok(());
                    }
                    Ok(Err(err)) => {
                        // Let the technical difficulties handler deal with
                        // the response for this
                        return Err(err);
                    }
                }
            }
            accepted_messages.push(message);
        }

        // At this point we've nominally accepted the batch; let's
        // get to work on logging and injecting into the queues

        let mut was_arf_or_oob = false;
        let mut black_holed = false;

        // pre-resolve any queues; there can be DNS and other async components
        // to resolution that can cause this to take a non-trivial amount of time,
        // so let's get that out of the way before we start writing to spool,
        // to make it less complex to unwind if we exceed the allowed time.
        for message in &accepted_messages {
            let queue_name = message.get_queue_name().await?;
            match timeout_at(deadline.into(), QueueManager::resolve(&queue_name)).await {
                Err(_) => {
                    self.write_response(
                        451,
                        "4.4.5 data_processing_timeout exceeded (resolve)",
                        Some("DATA".into()),
                        RejectDisconnect::If421,
                    )
                    .await?;
                    return Ok(());
                }
                Ok(Err(error)) => {
                    let err = format!("{error:#}");

                    if activity.is_shutting_down() && ShuttingDownError::is_shutting_down(&error) {
                        self.note_close(CloseKind::Shutdown);
                        self.write_response(
                            421,
                            format!("4.3.2 {} shutting down", self.params.hostname),
                            None,
                            RejectDisconnect::If421,
                        )
                        .await?;
                        return Ok(());
                    }

                    anyhow::bail!("QueueManager::resolve({queue_name}) failed: {err}");
                }
                Ok(Ok(_handle)) => {}
            }
        }

        let mut messages: Vec<(/* queue_name */ String, Message)> = vec![];
        for message in accepted_messages {
            self.params
                .trace_headers
                .apply_supplemental(&message)
                .await?;

            ids.push(message.id().to_string());

            let queue_name = message.get_queue_name().await?;

            // Assumption: that the relayability of the recipient list in a
            // message is represented fully by the first recipient in that list.
            // If you have different relaying requirements per recipient, they
            // must not be in the same batch.
            let relay_disposition = self
                .check_relaying(&message.sender().await?, &message.first_recipient().await?)
                .await?;

            let mut relay_this_one = relay_disposition.relay;

            if relay_disposition.log_arf.should_log()
                && matches!(message.parse_rfc5965().await, Ok(Some(_)))
            {
                was_arf_or_oob = true;
                relay_this_one = relay_disposition.log_arf.should_relay();
            } else if relay_disposition.log_oob.should_log()
                && matches!(message.parse_rfc3464().await, Ok(Some(_)))
            {
                was_arf_or_oob = true;
                relay_this_one = relay_disposition.log_oob.should_relay();
            }

            let sender = message
                .sender()
                .await
                .map(|s| s.to_string())
                .unwrap_or_else(|_| String::new());
            let recipient = message
                .recipient_list_string()
                .await
                .unwrap_or_else(|_| Vec::new());
            let meta_obj = message
                .get_meta_obj()
                .await
                .unwrap_or(serde_json::Value::Null);

            SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                conn_meta: self.meta.clone_inner(),
                payload: SmtpServerTraceEventPayload::MessageDisposition {
                    relay: relay_disposition.relay,
                    log_arf: relay_disposition.log_arf,
                    log_oob: relay_disposition.log_oob,
                    will_enqueue: relay_this_one,
                    was_arf_or_oob,
                    queue: queue_name.clone(),
                    meta: meta_obj,
                    sender,
                    recipient,
                    id: *message.id(),
                },
                when: DateTime::now(),
            });

            if relay_this_one && queue_name != "null" && !self.params.deferred_spool {
                match message.save(Some(deadline)).await {
                    Err(err) => {
                        // Assume that any other saves that we try right now
                        // are likely to fail for similar reasons, and since
                        // SMTP doesn't provide a means for reporting a partial
                        // failure, we have to unwind any other messages that
                        // we just spooled as part of this same "transaction".
                        for (_queue_name, prior) in messages {
                            SpoolManager::remove_from_spool(*prior.id()).await.ok();
                            log_disposition(LogDisposition {
                                kind: RecordType::Bounce,
                                msg: prior.clone(),
                                site: "",
                                peer_address: None,
                                response: Response {
                                    code: 500,
                                    enhanced_code: None,
                                    command: None,
                                    content: format!(
                                        "KumoMTA internal: Message::save failed for other \
                                        messages in the same batch during reception: {err:#}"
                                    ),
                                },
                                egress_source: None,
                                egress_pool: None,
                                relay_disposition: None,
                                delivery_protocol: None,
                                tls_info: None,
                                source_address: None,
                                provider: None,
                                session_id: None,
                                recipient_list: None,
                            })
                            .await;
                        }

                        // The rocksdb spool layer owns the timeout
                        // for its own writes and produces a typed
                        // error per source (caller vs spool's
                        // internal backpressure deadline).  Other
                        // Spool implementations (current or future)
                        // may surface a raw `Elapsed` instead, which
                        // we treat the same as the typed caller
                        // deadline error: both mean the caller's
                        // deadline elapsed during the save.
                        let root = err.root_cause();
                        if root.is::<spool::SpoolCallerDeadlineExceeded>()
                            || root.is::<tokio::time::error::Elapsed>()
                        {
                            self.write_response(
                                451,
                                "4.4.5 data_processing_timeout exceeded (spool)",
                                Some("DATA".into()),
                                RejectDisconnect::If421,
                            )
                            .await?;
                            return Ok(());
                        }
                        if root.is::<spool::SpoolBackpressureTimeout>() {
                            self.write_response(
                                451,
                                "4.4.5 spool write timed out",
                                Some("DATA".into()),
                                RejectDisconnect::If421,
                            )
                            .await?;
                            return Ok(());
                        }
                        return Err(err);
                    }
                    Ok(_) => {}
                }
            }

            log_disposition(LogDisposition {
                kind: RecordType::Reception,
                msg: message.clone(),
                site: "",
                peer_address: Some(&ResolvedAddress {
                    name: self.said_hello.as_deref().unwrap_or("").to_string(),
                    addr: self.peer_address.ip().into(),
                    is_secure: false,
                }),
                response: Response {
                    code: 250,
                    enhanced_code: None,
                    command: None,
                    content: "".to_string(),
                },
                egress_pool: None,
                egress_source: None,
                relay_disposition: Some(relay_disposition),
                delivery_protocol: None,
                tls_info: self.tls_active.as_ref(),
                source_address: None,
                provider: None,
                session_id: Some(self.session_id),
                recipient_list: None,
            })
            .await;
            if queue_name != "null" {
                if relay_this_one {
                    messages.push((queue_name, message));
                }
            } else {
                black_holed = true;
            }
        }

        let relayed_any = !messages.is_empty();
        let mut failed = vec![];
        let mut expired_count = 0;

        for (queue_name, msg) in messages {
            let id = *msg.id();
            if let Err(err) = QueueManager::insert_or_unwind(
                &queue_name,
                msg.clone(),
                self.params.deferred_spool,
                Some(deadline),
            )
            .await
            {
                // Record the error message for later reporting
                failed.push(format!("{id}: {err:#}"));

                // And a diagnostic for the tracer, if any.
                SmtpServerTraceManager::submit(|| SmtpServerTraceEvent {
                    conn_meta: self.meta.clone_inner(),
                    payload: SmtpServerTraceEventPayload::Diagnostic {
                        level: Level::ERROR,
                        message: format!("QueueManager::insert failed for {}: {err:#}", msg.id()),
                    },
                    when: DateTime::now(),
                });

                if err.root_cause().is::<tokio::time::error::Elapsed>() {
                    expired_count += 1;
                }
            }
        }

        if !black_holed && !relayed_any && !was_arf_or_oob {
            self.write_response(
                550,
                "5.7.1 relaying not permitted",
                Some("DATA".into()),
                RejectDisconnect::If421,
            )
            .await?;
        } else if !failed.is_empty() && failed.len() == ids.len() {
            // All potentials failed, report error.

            if expired_count == failed.len() {
                // They were all timeout errors
                self.write_response(
                    451,
                    "4.4.5 data_processing_timeout exceeded (insert)",
                    Some("DATA".into()),
                    RejectDisconnect::If421,
                )
                .await?;
                return Ok(());
            }

            // This will map to a 421 and get traced and logged appropriately
            anyhow::bail!(
                "QueueManager::insert failed for {} messages: {}",
                failed.len(),
                failed.join(", ")
            );
        } else {
            let disposition = if !failed.is_empty() { "PARTIAL" } else { "OK" };

            let ids = ids.join(" ");
            self.write_response(
                250,
                format!("{disposition} ids={ids}"),
                Some("DATA".into()),
                RejectDisconnect::If421,
            )
            .await?;
        }

        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct ConnectionMetaData {
    map: Arc<Mutex<serde_json::Value>>,
    auth_info: Arc<Mutex<AuthInfo>>,
}

impl ConnectionMetaData {
    pub fn new() -> Self {
        Self {
            map: Arc::new(Mutex::new(json!({}))),
            auth_info: Arc::new(Mutex::new(AuthInfo::default())),
        }
    }

    pub fn set_meta<N: Into<String>, V: Into<serde_json::Value>>(&mut self, name: N, value: V) {
        let mut map = self.map.lock();
        let meta = map.as_object_mut().expect("map is always an object");
        meta.insert(name.into(), value.into());
    }

    pub fn get_meta<N: AsRef<str>>(&self, name: N) -> Option<serde_json::Value> {
        let map = self.map.lock();
        let meta = map.as_object().expect("map is always an object");
        meta.get(name.as_ref()).cloned()
    }

    pub fn get_meta_string<N: AsRef<str>>(&self, name: N) -> Option<String> {
        self.get_meta(name)
            .and_then(|v| v.as_str().map(|s| s.to_string()))
    }

    pub fn clone_inner(&self) -> serde_json::Value {
        self.map.lock().clone()
    }
}

impl UserData for ConnectionMetaData {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut(
            "set_meta",
            move |_, this, (name, value): (String, mlua::Value)| {
                let value = serde_json::value::to_value(value).map_err(any_err)?;
                this.set_meta(name, value);
                Ok(())
            },
        );

        methods.add_method("get_meta", move |lua, this, name: String| {
            match this.get_meta(name) {
                Some(value) => Ok(lua.to_value_with(&value, serialize_options())?),
                None => Ok(mlua::Value::Nil),
            }
        });

        methods.add_method("auth_info", move |_lua, this, ()| {
            Ok(SerdeWrappedValue(this.auth_info.lock().clone()))
        });
    }
}

#[derive(Error, Debug)]
#[error("Error writing to client")]
struct WriteError;

/// The maximum line length defined by the SMTP RFCs.
/// This does not include the CRLF.
const MAX_LINE_LEN: usize = 998;

/// The maximum length of a SASL response line during `AUTH`. These lines are
/// not SMTP commands and may exceed `MAX_LINE_LEN`. RFC 4954 section 4
/// considers 12288 octets enough for deployed mechanisms.
const MAX_AUTH_LINE_LEN: usize = 16384;

#[derive(PartialEq)]
enum ReadLine {
    Line(String),
    InvalidUtf8,
    TooLong,
    ShuttingDown,
    TimedOut,
    Disconnected,
}

#[derive(PartialEq)]
enum ReadData {
    Data(Vec<u8>),
    TooLong,
    TooBig,
    ShuttingDown,
    TimedOut,
    Disconnected,
}

fn unstuff(data: Vec<u8>) -> Vec<u8> {
    static CRLFDOTDOT: LazyLock<Finder> = LazyLock::new(|| Finder::new("\r\n.."));
    let mut stuffing_finder = CRLFDOTDOT.find_iter(&data);
    if let Some(stuffed) = stuffing_finder.next() {
        let mut unstuffed = Vec::with_capacity(data.len());
        unstuffed.extend_from_slice(&data[0..stuffed + 3]);
        let mut last_pos = stuffed + 4;
        while let Some(stuffed) = stuffing_finder.next() {
            unstuffed.extend_from_slice(&data[last_pos..stuffed + 3]);
            last_pos = stuffed + 4;
        }
        unstuffed.extend_from_slice(&data[last_pos..]);
        return unstuffed;
    }
    data
}

/// Check that every line in `data` is within `limit` bytes, excluding the line
/// terminator.
///
/// When `split_bare_line_endings` is false, only CRLF terminates a line. When
/// true, a bare CR or LF also terminates a line. Without that, a message using
/// bare LF between lines looks like one oversized line to the CRLF-only scan.
fn check_line_lengths(data: &[u8], limit: usize, split_bare_line_endings: bool) -> bool {
    let mut last_index = 0;
    if split_bare_line_endings {
        // A CRLF yields a zero-length segment between the CR and the LF, which
        // is within any limit, so treating each byte as a terminator measures
        // CRLF, bare CR, and bare LF lines alike.
        for idx in memchr::memchr2_iter(b'\r', b'\n', data) {
            if idx - last_index > limit {
                return false;
            }
            last_index = idx + 1;
        }
    } else {
        for idx in CRLF.find_iter(data) {
            if idx - last_index > limit {
                return false;
            }
            last_index = idx + 2 /* CRLF */;
        }
    }
    data.len() - last_index <= limit
}

pub fn make_deferred_queue_config() -> anyhow::Result<QueueConfig> {
    Ok(QueueConfig {
        protocol: DeliveryProto::DeferredSmtpInjection,
        retry_interval: NonZeroDuration::from_secs::<60>(),
        ..QueueConfig::default()
    })
}

#[derive(Debug)]
pub struct DeferredSmtpInjectionDispatcher {
    connection: Option<MetricsWrappedConnection<()>>,
}

impl DeferredSmtpInjectionDispatcher {
    pub fn new() -> Self {
        Self { connection: None }
    }
}

#[async_trait]
impl QueueDispatcher for DeferredSmtpInjectionDispatcher {
    async fn close_connection(&mut self, _dispatcher: &mut Dispatcher) -> anyhow::Result<bool> {
        match self.connection.take() {
            Some(_) => Ok(true),
            None => Ok(false),
        }
    }

    async fn attempt_connection(
        &mut self,
        dispatcher: &mut Dispatcher,
    ) -> anyhow::Result<AttemptConnectionDisposition> {
        if self.connection.is_none() {
            self.connection
                .replace(dispatcher.metrics.wrap_connection(()));
            Ok(AttemptConnectionDisposition::ConnectedNew)
        } else {
            Ok(AttemptConnectionDisposition::ReusedExisting)
        }
    }

    async fn have_more_connection_candidates(&mut self, _dispatcher: &mut Dispatcher) -> bool {
        false
    }

    async fn deliver_message(
        &mut self,
        mut msgs: Vec<Message>,
        dispatcher: &mut Dispatcher,
    ) -> anyhow::Result<()> {
        // parse out the inject payload and run it
        anyhow::ensure!(
            msgs.len() == 1,
            "DeferredSmtpInjectionDispatcher only supports a batch size of 1"
        );
        let msg = msgs.pop().expect("just verified that there is one");
        dispatcher.set_detail("deferred_smtp_inject");

        msg.set_meta("queue", serde_json::Value::Null).await?;

        let mut auth_info = AuthInfo::default();
        auth_info.set_peer_address(
            msg.get_meta_string("received_from")
                .await?
                .and_then(|s| s.parse().ok()),
        );
        if let Some(identity) = msg.get_meta_string("authn_id").await? {
            auth_info.add_identity(Identity {
                identity,
                context: IdentityContext::SmtpAuthPlainAuthentication,
            });
        }
        if let Some(identity) = msg.get_meta_string("authz_id").await? {
            auth_info.add_identity(Identity {
                identity,
                context: IdentityContext::SmtpAuthPlainAuthorization,
            });
        }

        let meta = ConnectionMetaData {
            map: Arc::new(msg.get_meta_obj().await?.into()),
            auth_info: Arc::new(Mutex::new(auth_info)),
        };

        let mut config = load_config().await?;

        let mut response = match config
            .async_call_callback(&DEFERRED_SMTP_SERVER_MSG_INJECT, (msg.clone(), meta))
            .await
        {
            Ok(_) => {
                config.put();
                Response {
                    code: 250,
                    enhanced_code: None,
                    content: "ok".to_string(),
                    command: None,
                }
            }
            Err(err) => {
                if let Some(rej) = RejectError::from_anyhow(&err) {
                    Response {
                        code: rej.code,
                        enhanced_code: None,
                        content: rej.message,
                        command: None,
                    }
                } else {
                    Response {
                        code: 450,
                        enhanced_code: None,
                        content: format!("{err:#}"),
                        command: None,
                    }
                }
            }
        };

        if response.code == 250 {
            msg.set_due(None).await?;
            let queue_name = msg.get_queue_name().await?;
            if let Err(err) =
                QueueManager::insert(&queue_name, msg.clone(), InsertReason::Received.into()).await
            {
                response = Response {
                    code: 450,
                    enhanced_code: None,
                    content: format!("{err:#}"),
                    command: None,
                };
            }
        }

        let code = response.code;
        let kind = if code == 250 {
            RecordType::DeferredInjectionRebind
        } else if code >= 500 {
            RecordType::Bounce
        } else {
            RecordType::TransientFailure
        };

        log_disposition(LogDisposition {
            kind,
            msg: msg.clone(),
            site: &dispatcher.name,
            peer_address: None,
            response: response.clone(),
            egress_pool: None,
            egress_source: None,
            relay_disposition: None,
            delivery_protocol: Some("DeferredSmtpInjection"),
            tls_info: None,
            source_address: None,
            provider: None,
            session_id: None,
            recipient_list: None,
        })
        .await;

        if code == 250 {
            // Message has been re-queued
            let _ = dispatcher.msgs.pop();
            dispatcher.metrics.inc_delivered();
        } else if code >= 500 {
            // Policy decided to permanently fail it
            SpoolManager::remove_from_spool(*msg.id()).await?;
            let _ = dispatcher.msgs.pop();
            dispatcher.metrics.inc_fail();
        } else {
            dispatcher.metrics.inc_transfail();

            // Ensure that we get another crack at it later
            msg.set_meta("queue", DEFERRED_QUEUE_NAME).await?;
            let _ = dispatcher.msgs.pop();
            spawn(
                "requeue message".to_string(),
                QueueManager::requeue_message(
                    msg,
                    IncrementAttempts::Yes,
                    None,
                    response,
                    InsertReason::LoggedTransientFailure.into(),
                ),
            )?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn close_reason_first_wins() {
        let mut slot = None;
        CloseReason::note(&mut slot, CloseKind::Timeout);
        CloseReason::note(&mut slot, CloseKind::PeerDisconnected);
        CloseReason::record_response(&mut slot, 421, "4.3.2 idle too long", true);
        CloseReason::record_response(&mut slot, 421, "later", true);
        k9::assert_equal!(
            slot,
            Some(CloseReason {
                kind: CloseKind::Timeout,
                code: Some(421),
                response: Some("4.3.2 idle too long".to_string()),
            })
        );
    }

    #[test]
    fn close_reason_response_without_note() {
        // A response that keeps the connection open records nothing
        let mut slot = None;
        CloseReason::record_response(&mut slot, 550, "no", false);
        k9::assert_equal!(slot, None);

        // A response that closes the connection is a rejection
        CloseReason::record_response(&mut slot, 421, "bye", true);
        k9::assert_equal!(
            slot,
            Some(CloseReason {
                kind: CloseKind::Rejected,
                code: Some(421),
                response: Some("bye".to_string()),
            })
        );
    }

    #[test]
    fn close_reason_into_lua() {
        let lua = mlua::Lua::new();
        let reason = CloseReason {
            kind: CloseKind::Quit,
            code: Some(221),
            response: Some("bye".to_string()),
        };
        let table = match mlua::IntoLua::into_lua(reason, &lua).unwrap() {
            mlua::Value::Table(t) => t,
            v => panic!("expected table, got {v:?}"),
        };
        k9::assert_equal!(table.get::<String>("kind").unwrap(), "quit");
        k9::assert_equal!(table.get::<Option<u16>>("code").unwrap(), Some(221));
        k9::assert_equal!(table.get::<String>("response").unwrap(), "bye");

        let table = match mlua::IntoLua::into_lua(CloseReason::default(), &lua).unwrap() {
            mlua::Value::Table(t) => t,
            v => panic!("expected table, got {v:?}"),
        };
        k9::assert_equal!(table.get::<String>("kind").unwrap(), "peer_disconnected");
        k9::assert_equal!(table.get::<Option<u16>>("code").unwrap(), None);
    }

    #[test]
    fn unstuffer() {
        let stuffed = b"hello\r\n..dot\r\nthere\r\n..more dot".to_vec();
        assert_eq!(
            unstuff(stuffed).as_slice(),
            b"hello\r\n.dot\r\nthere\r\n.more dot"
        );

        let stuffed = b"hello".to_vec();
        assert_eq!(unstuff(stuffed).as_slice(), b"hello");
    }

    #[test]
    fn line_lengths() {
        assert!(check_line_lengths(b"hello", 78, false));
        assert!(check_line_lengths(b"hello", 5, false));
        assert!(!check_line_lengths(b"hello", 4, false));

        assert!(check_line_lengths(
            b"hello there\r\nanother line over there\r\n",
            78,
            false
        ));
        assert!(!check_line_lengths(
            b"hello there\r\nanother line over there\r\n",
            12,
            false
        ));
        assert!(check_line_lengths(
            b"hello there\r\nhello there\r\n",
            12,
            false
        ));

        // With the CRLF-only scan, bare-LF lines read as one long line and are
        // rejected. Splitting on bare line endings measures them per line.
        assert!(!check_line_lengths(
            b"hello there\nhello there\n",
            12,
            false
        ));
        assert!(check_line_lengths(b"hello there\nhello there\n", 12, true));
        // A truly long line is still rejected in both modes.
        assert!(!check_line_lengths(b"hello there\nhello there\n", 4, true));
        // Bare CR is a line terminator when splitting.
        assert!(check_line_lengths(b"hello there\rhello there\r", 12, true));
    }

    #[test]
    fn smtp_auth_mechanisms_config() {
        let params: GenericEsmtpListenerParams =
            serde_json::from_str(r#"{"smtp_auth_mechanisms": ["LOGIN", "PLAIN"]}"#).unwrap();
        k9::assert_equal!(
            params.smtp_auth_mechanisms,
            Some(smallvec![AuthMech::Login, AuthMech::Plain])
        );

        let params: GenericEsmtpListenerParams =
            serde_json::from_str(r#"{"smtp_auth_mechanisms": {}}"#).unwrap();
        k9::assert_equal!(params.smtp_auth_mechanisms, Some(smallvec![]));

        serde_json::from_str::<GenericEsmtpListenerParams>(
            r#"{"smtp_auth_mechanisms": ["CRAM-MD5"]}"#,
        )
        .unwrap_err();

        let err = serde_json::from_str::<GenericEsmtpListenerParams>(
            r#"{"smtp_auth_mechanisms": ["PLAIN", "LOGIN", "PLAIN"]}"#,
        )
        .unwrap_err();
        k9::assert_equal!(
            err.to_string(),
            "smtp_auth_mechanisms lists PLAIN more than once at line 1 column 53"
        );
    }
}
