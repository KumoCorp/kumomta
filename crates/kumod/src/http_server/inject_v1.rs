use crate::delivery_metrics::MetricsWrappedConnection;
use crate::logging::disposition::{log_disposition, LogDisposition, RecordType};
use crate::queue::{DeliveryProto, QueueConfig, QueueManager};
use crate::ready_queue::{AttemptConnectionDisposition, Dispatcher, QueueDispatcher};
use crate::smtp_server::{default_hostname, TraceHeaders};
use crate::spool::SpoolManager;
use anyhow::Context;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Json, Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::HeaderMap;
use axum_client_ip::ClientIp;
use config::{any_err, get_or_create_sub_module, load_config, LuaConfig, SerdeWrappedValue};
use kumo_api_types::InjectV1Response;
use kumo_chrono_helper::{DateTime, Instant, NonZeroDuration};
use kumo_log_types::ResolvedAddress;
use kumo_prometheus::prometheus::{Histogram, HistogramTimer, DEFAULT_BUCKETS};
use kumo_prometheus::{declare_metric, AtomicCounter};
use kumo_server_common::authn_authz::AuthInfo;
use kumo_server_common::http_server::{AppError, AppState};
use kumo_server_lifecycle::Activity;
use kumo_server_runtime::{Runtime, RUNTIME};
use kumo_template::{CompileError, Template, TemplateDialect, TemplateEngine};
use mailparsing::{
    is_address_header_name, AddrSpec, Address, EncodeHeaderValue, Mailbox, MessageBuilder,
    MimePart, ParsedHeader,
};
use message::Message;
use mlua::{Lua, LuaSerdeExt};
use reqwest::StatusCode;
use rfc5321::parser::EnvelopeAddress;
use rfc5321::Response;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use spool::SpoolId;
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use throttle::ThrottleSpec;
use tokio::sync::Semaphore;
use utoipa::ToSchema;

config::declare_event! {
static HTTP_MESSAGE_GENERATED: Single(
    "http_message_generated",
    message: Message,
    auth_info: SerdeWrappedValue<AuthInfo>,
) -> ();
}

pub const GENERATOR_QUEUE_NAME: &str = "generator.kumomta.internal";

static MSGS_RECVD: LazyLock<AtomicCounter> =
    LazyLock::new(|| crate::metrics_helper::total_msgs_received_for_service("http_listener"));

static HTTPINJECT: LazyLock<Runtime> =
    LazyLock::new(|| Runtime::new("httpinject", |cpus| cpus * 3 / 8, &HTTPINJECT_THREADS).unwrap());

static HTTPINJECT_THREADS: AtomicUsize = AtomicUsize::new(0);
static LIMIT: LazyLock<ArcSwap<Option<ThrottleSpec>>> = LazyLock::new(ArcSwap::default);

/// Default ceiling on the number of injection requests processed concurrently.
const DEFAULT_HTTPINJECT_CONCURRENCY_LIMIT: usize = 32 * 1024;
/// Bounds the number of injection requests processed concurrently.
static HTTPINJECT_CONCURRENCY: LazyLock<ArcSwap<Semaphore>> =
    LazyLock::new(|| ArcSwap::from_pointee(Semaphore::new(DEFAULT_HTTPINJECT_CONCURRENCY_LIMIT)));

declare_metric! {
/// The number of HTTP injection requests currently being served.
///
/// {{since('2026.12.14-73ab3827')}}
static HTTPINJECT_IN_FLIGHT: IntGauge("httpinject_requests_in_flight");
}

declare_metric! {
/// Total number of HTTP injection requests rejected for exceeding the
/// concurrency limit set by
/// [kumo.set_httpinject_concurrency_limit](../../kumo/set_httpinject_concurrency_limit.md).
///
/// {{since('2026.12.14-73ab3827')}}
static HTTPINJECT_REJECTED: IntCounter("httpinject_requests_rejected_total");
}

fn stage_duration_buckets() -> Vec<f64> {
    vec![
        0.0001, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
        10.0,
    ]
}

fn request_duration_buckets() -> Vec<f64> {
    let mut buckets = DEFAULT_BUCKETS.to_vec();
    buckets.extend([30.0, 60.0]);
    buckets
}

declare_metric! {
/// Total time, in seconds, to handle an incoming HTTP injection request.
///
/// Covers body reading (including any HTTP decompression), JSON parsing,
/// rate-limit and thread-pool dispatch wait, template compilation,
/// per-recipient message generation, Lua hook execution, spooling, and
/// enqueuing.
///
/// {{since('dev')}}
static HTTPINJECT_REQUEST_DURATION: Histogram(
    "httpinject_request_duration",
    request_duration_buckets()
);
}

declare_metric! {
/// How long, in seconds, it takes to read an HTTP injection request body.
///
/// Includes reading bytes from the HTTP connection, any streaming request
/// decompression applied by the HTTP listener middleware, and body-limit
/// enforcement.
///
/// {{since('dev')}}
static HTTPINJECT_READ_BODY_DURATION: Histogram(
    "httpinject_read_body_duration",
    stage_duration_buckets()
);
}

declare_metric! {
/// How long, in seconds, it takes to deserialize an HTTP injection request
/// JSON body.
///
/// {{since('dev')}}
static HTTPINJECT_PARSE_DURATION: Histogram(
    "httpinject_parse_duration",
    stage_duration_buckets()
);
}

declare_metric! {
/// How long, in seconds, an HTTP injection request waits in the worker
/// thread pool queue before execution begins.
///
/// High values indicate saturation of the `httpinject` (or main runtime, for
/// `deferred_generation`) thread pool.
///
/// {{since('dev')}}
static HTTPINJECT_DISPATCH_WAIT_DURATION: Histogram(
    "httpinject_dispatch_wait_duration",
    stage_duration_buckets()
);
}

declare_metric! {
/// How long, in seconds, it takes to compile templates, attachments, and
/// static headers for an HTTP injection request.
///
/// Labeled by `dialect` (`jinja`, `handlebars`, or `static`). Includes
/// lookups into the `compiled_templates` cache.
///
/// {{since('dev')}}
static HTTPINJECT_COMPILE_DURATION: HistogramVec(
    "httpinject_compile_duration",
    &["dialect"],
    stage_duration_buckets()
);
}

declare_metric! {
/// How long, in seconds, it takes to prepare substitution context and render
/// templates for a single HTTP injection recipient.
///
/// Labeled by `dialect` (`jinja`, `handlebars`, or `static`).
///
/// {{since('dev')}}
static HTTPINJECT_RENDER_DURATION: HistogramVec(
    "httpinject_render_duration",
    &["dialect"],
    stage_duration_buckets()
);
}

declare_metric! {
/// How long, in seconds, it takes to build, normalize, and initialize the
/// MIME message for a single HTTP injection recipient after template
/// rendering.
///
/// {{since('dev')}}
static HTTPINJECT_MIME_BUILD_DURATION: Histogram(
    "httpinject_mime_build_duration",
    stage_duration_buckets()
);
}

fn compile_histogram(dialect: TemplateDialect) -> &'static Histogram {
    static JINJA: LazyLock<Histogram> =
        LazyLock::new(|| HTTPINJECT_COMPILE_DURATION.with_label_values(&["jinja"]));
    static HANDLEBARS: LazyLock<Histogram> =
        LazyLock::new(|| HTTPINJECT_COMPILE_DURATION.with_label_values(&["handlebars"]));
    static STATIC: LazyLock<Histogram> =
        LazyLock::new(|| HTTPINJECT_COMPILE_DURATION.with_label_values(&["static"]));
    match dialect {
        TemplateDialect::Jinja => &JINJA,
        TemplateDialect::Handlebars => &HANDLEBARS,
        TemplateDialect::Static => &STATIC,
    }
}

fn render_histogram(dialect: TemplateDialect) -> &'static Histogram {
    static JINJA: LazyLock<Histogram> =
        LazyLock::new(|| HTTPINJECT_RENDER_DURATION.with_label_values(&["jinja"]));
    static HANDLEBARS: LazyLock<Histogram> =
        LazyLock::new(|| HTTPINJECT_RENDER_DURATION.with_label_values(&["handlebars"]));
    static STATIC: LazyLock<Histogram> =
        LazyLock::new(|| HTTPINJECT_RENDER_DURATION.with_label_values(&["static"]));
    match dialect {
        TemplateDialect::Jinja => &JINJA,
        TemplateDialect::Handlebars => &HANDLEBARS,
        TemplateDialect::Static => &STATIC,
    }
}

fn is_http_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(
                    b,
                    b'(' | b')'
                        | b'<'
                        | b'>'
                        | b'@'
                        | b','
                        | b';'
                        | b':'
                        | b'\\'
                        | b'"'
                        | b'/'
                        | b'['
                        | b']'
                        | b'?'
                        | b'='
                )
        })
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(content_type) = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let essence = content_type.split(';').next().unwrap_or("").trim();
    let Some((ty, sub)) = essence.split_once('/') else {
        return false;
    };
    if !is_http_token(ty) || !is_http_token(sub) {
        return false;
    }
    ty.eq_ignore_ascii_case("application")
        && (sub.eq_ignore_ascii_case("json")
            || sub
                .rsplit_once('+')
                .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("json")))
}

/// Extracts a JSON request body while timing body reading (including any
/// middleware decompression), JSON deserialization, and total request latency.
pub(crate) struct TimedJson<T> {
    pub value: T,
    pub request_timer: HistogramTimer,
}

impl<T, S> FromRequest<S> for TimedJson<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = JsonRejection;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let request_timer = HTTPINJECT_REQUEST_DURATION.start_timer();

        if !is_json_content_type(req.headers()) {
            // Delegate to Axum's Json extractor so MissingJsonContentType
            // preserves the exact status code and error body without reading the body.
            let Json(value) = Json::<T>::from_request(req, state).await?;
            return Ok(Self {
                value,
                request_timer,
            });
        }

        let read_timer = HTTPINJECT_READ_BODY_DURATION.start_timer();
        let bytes = Bytes::from_request(req, state).await?;
        read_timer.stop_and_record();

        let parse_timer = HTTPINJECT_PARSE_DURATION.start_timer();
        let Json(value) = Json::<T>::from_bytes(&bytes)?;
        parse_timer.stop_and_record();

        Ok(Self {
            value,
            request_timer,
        })
    }
}

pub fn set_httpinject_recipient_rate_limit(spec: Option<ThrottleSpec>) {
    let spec = Arc::new(spec);
    LIMIT.store(spec);
}

pub fn set_httpinject_threads(n: usize) {
    HTTPINJECT_THREADS.store(n, Ordering::SeqCst);
}

/// Set the maximum number of concurrent in-flight injection requests.
pub fn set_httpinject_concurrency_limit(n: usize) -> anyhow::Result<()> {
    anyhow::ensure!(n >= 1, "concurrency limit must be at least 1");
    HTTPINJECT_CONCURRENCY.store(Arc::new(Semaphore::new(n)));
    Ok(())
}

/// Holds a concurrency slot for an in-flight injection request. It owns the
/// semaphore permit and keeps the in-flight gauge in step, decrementing it when
/// the request completes.
struct InjectionSlot {
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl InjectionSlot {
    /// Reserve a slot, or return `None` when the limit is already reached.
    fn acquire() -> Option<Self> {
        let permit = HTTPINJECT_CONCURRENCY
            .load_full()
            .try_acquire_owned()
            .ok()?;
        HTTPINJECT_IN_FLIGHT.inc();
        Some(Self { _permit: permit })
    }
}

impl Drop for InjectionSlot {
    fn drop(&mut self) {
        HTTPINJECT_IN_FLIGHT.dec();
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct HttpTraceHeaders(TraceHeaders);

impl std::ops::Deref for HttpTraceHeaders {
    type Target = TraceHeaders;
    fn deref(&self) -> &TraceHeaders {
        &self.0
    }
}

impl Default for HttpTraceHeaders {
    fn default() -> Self {
        Self(TraceHeaders {
            // We don't include the Received header by default
            // because most users will want to mask their injector
            // IP addresses
            received_header: false,
            ..TraceHeaders::default()
        })
    }
}

#[derive(Serialize, Deserialize, Debug, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FromHeader {
    /// The email address of the sender
    #[schema(example = "sales@sender-example.com", format = "email")]
    pub email: String,
    /// The displayable name of the sender
    #[serde(default)]
    #[schema(example = "Sales")]
    pub name: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Recipient {
    /// The email address of the recipient
    #[schema(example = "john.smith@mailbox-example.com", format = "email")]
    pub email: String,

    /// The optional displayable name of the recipient.
    /// This field will be set as the `name` field when
    /// processing template expansion.
    #[serde(default)]
    #[schema(example = "John Smith")]
    pub name: Option<String>,

    /// When using templating, this is the map of placeholder
    /// name to replacement value that should be used by the
    /// templating engine when processing just this recipient.
    ///
    /// The following substitutions are pre-defined:
    ///
    /// |Name|Value|Version|
    /// |----|-----|-------|
    /// |email|Populated from the recipient `email` field|Always|
    /// |name|Populated from the recipient `name` field|Always|
    /// |to_header|A suitable value for use in a `To:` header, constructed from the recipient `email` and `name` fields. eg: `"John Smith" <john.smith@mailbox-example.com>`|{{since('2026.04.09-ea3b2a9b', inline=True)}}|
    #[serde(default)]
    #[schema(additional_properties, example=json!({
        "age": 42,
        "gender": "male",
    }))]
    pub substitutions: HashMap<String, Value>,

    /// Per-recipient metadata key-value pairs. When non-empty, these are
    /// stored on the resulting message under the `extra` metadata key,
    /// accessible from Lua hooks via `msg:get_meta('extra')`.
    #[serde(default)]
    #[schema(additional_properties, example=json!({
        "campaign_id": "promo-2026-q2",
        "user_segment": "premium",
    }))]
    pub metadata: HashMap<String, Value>,
}

#[derive(Serialize, Deserialize, Debug, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InjectV1Request {
    /// Specify the envelope sender that will be sent in the
    /// MAIL FROM portion of SMTP.
    #[schema(example = "some.id@bounces.sender-example.com", format = "email")]
    pub envelope_sender: String,

    /// Specifies the list of recipients to which message(s) will be sent.
    /// When generating the message for the recipient, a suitable `To` header will be
    /// constructed using the provided fields.
    ///
    /// If you also set a `To` header using the `headers` field, then the behavior
    /// depends on the version of kumomta:
    ///
    /// |Behavior|Version|
    /// |--------|-------|
    /// |The per-recipient `To` header will not be generated|{{since('2026.03.04-bb93ecb1', inline=True)}}|
    /// |Two `To` headers will be generated|All previous versions|
    pub recipients: Vec<Recipient>,

    /// Specifies the message content. It can either be a string value or
    /// a JSON object describing how to build a the message.
    ///
    /// If a simple string is provided, it must be an RFC822 compliant
    /// message.  If template substitutions are used in the request, then
    /// the entire RFC822 message string is used as-is for the template;
    /// no message parsing or decoding is performed as part of template
    /// expansion.
    ///
    /// Alternatively the content can be specified as a JSON object as
    /// demonstrated in the docs for the `Content` type.
    ///
    /// When building a message, template substitutions are
    /// applied to the `text_body`, `html_body`,
    /// `amp_html_body` and `headers` fields.
    ///
    /// Attachments are not subject to template substitution.
    pub content: Content,

    /// When using templating, this is the map of placeholder
    /// name to replacement value that should be used by
    /// the templating engine.  This map applies to all
    /// recipients, with the per-recipient substitutions
    /// taking precedence.
    #[serde(default)]
    #[schema(additional_properties, example=json!({
        "campaign_title": "Fall Campaign",
    }))]
    pub substitutions: HashMap<String, Value>,

    /// {{since('2024.11.08-d383b033', inline=True)}}
    ///
    /// !!! danger
    ///     Enabling deferred spooling may result in loss
    ///     of accountability for messages.  You should satisfy
    ///     yourself that your system is able to recognize and
    ///     deal with that scenario if/when it arises.
    ///
    /// When set to `true`, the generated message(s) will
    /// not be written to the spool until it encounters its
    /// first transient failure.  This can improve injection
    /// rate but introduces the risk of loss of
    /// accountability for the message if the system were to
    /// crash before the message is delivered or written to
    /// spool, so use with caution!
    ///
    /// When used in conjunction with `deferred_generation`,
    /// both the queued generation request and the messages
    /// which it produces are subject to deferred spooling.
    #[serde(default)]
    #[schema(default = false)]
    pub deferred_spool: bool,

    /// {{since('2024.11.08-d383b033', inline=True)}}
    ///
    /// When set to true, the injection request will be queued
    /// and the actual generation and substitution will happen
    /// asynchronously with respect to the injection request.
    /// The default mode of operation is to respond to the injection request only
    /// once every message in the request has been enqueued to the internal queue
    /// system. This provides *back pressure* to the injection system and prevents
    /// the service from being overwhelmed if the rate of ingress exceeds the
    /// maximum rate of egress.
    ///
    /// The result of this back pressure is that the latency of the injection request
    /// depends on the load of the system.
    ///
    /// Setting `deferred_generation: true` in the request alters the processing flow:
    /// instead of immediately expanding the request into the desired number of
    /// messages and queueing them up, the injection request is itself queued up and
    /// processed asynchronously with respect to the incoming request.
    ///
    /// This `deferred_generation` submission is typically several orders of magnitude
    /// faster than the immediate generation mode, so it is possible to very very quickly
    /// queue up large batches of messages this way.
    ///
    /// The deferred generation requests are queued internally to a special queue
    /// named `generator.kumomta.internal` that will process them by spawning each
    /// request into the `httpinject` thread pool.
    ///
    /// You will likely want and need to configure shaping to accomodate this queue
    /// for best performance:
    ///
    /// ```lua
    /// -- Locate this before any other helpers or modules that define
    /// -- `get_egress_path_config` event handlers in order for it to take effect
    /// kumo.on(
    ///   'get_egress_path_config',
    ///   function(routing_domain, egress_source, site_name)
    ///     if routing_domain == 'generator.kumomta.internal' then
    ///       return kumo.make_egress_path {
    ///         -- This is a good place to start, but you may want to
    ///         -- experiment with 1/2, 3/4, or 1.5 times this to find
    ///         -- what works best in your environment
    ///         connection_limit = kumo.available_parallelism(),
    ///         refresh_strategy = 'Epoch',
    ///         max_ready = 80000,
    ///       }
    ///     end
    ///   end
    /// )
    /// ```
    ///
    /// !!! note
    ///     It is possible to very quickly generate millions of queued messages when
    ///     using `deferred_generation: true`. You may wish to look into configuring
    ///     a rate limit to constrain the system appropriately for your environment.
    ///     <https://docs.kumomta.com/reference/kumo/set_httpinject_recipient_rate_limit/>
    ///     can be used for this purpose.
    #[serde(default)]
    #[schema(default = false)]
    pub deferred_generation: bool,

    /// {{since('2024.11.08-d383b033', inline=True)}}
    ///
    /// Controls the addition of tracing headers to received messages.
    ///
    /// KumoMTA can add two different headers to aid in later tracing:
    ///
    /// * The standard `"Received"` header which captures SMTP relay
    ///   hops on their path to the inbox
    ///
    /// * A supplemental header which can be used to match feedback
    ///   reports back to the originating mailing
    ///
    /// Prior to triggering the
    /// <https://docs.kumomta.com/reference/events/http_message_generated/>
    /// event the standard `"Received"` header will be added to the
    /// message.  Then, once the event completes and your policy has had the
    /// opportunity to alter the meta data associated with the message, the
    /// supplemental header will be added.
    ///
    /// ```json
    /// {
    ///   "trace_headers": {
    ///     // this is the default: do NOT add the Received: header
    ///     "received_header": false,
    ///
    ///     // this is the default: add the supplemental header
    ///     "supplemental_header": true,
    ///
    ///     // this is the default: the name of the supplemental header
    ///     "header_name": "X-KumoRef",
    ///
    ///     // names of additional meta data fields
    ///     // to include in the header. TAKE CARE! The header will be
    ///     // base64 encoded to prevent casual introspection, but the
    ///     // header is NOT encrypted and the values of the meta data
    ///     // fields included here should be considered to be public.
    ///     // The default is not to add any meta data fields, but you
    ///     // might consider setting something like:
    ///     // "include_meta_names": { "tenant", "campaign" },
    ///     "include_meta_names": {},
    ///   },
    /// }
    /// ```
    ///
    /// Here's an example of a supplemental header from a message:
    ///
    /// ```
    /// X-KumoRef: eyJfQF8iOiJcXF8vIiwicmVjaXBpZW50IjoidGVzdEBleGFtcGxlLmNvbSJ9
    /// ```
    ///
    /// the decoded payload contains a magic marker key as well as the recipient of the
    /// original message:
    ///
    /// ```json
    /// {"_@_":"\\_/","recipient":"test@example.com"}
    /// ```
    ///
    /// Any meta data fields that were listed in `include_meta_names`, if the corresponding
    /// meta data was set in the message, would also be captured in the decoded payload.
    ///
    /// KumoMTA will automatically extract this supplemental trace header information
    /// from any `X-` header that is successfully parsed and has the magic marker key
    /// when processing the original message payload of an incoming ARF report.
    #[serde(default)]
    pub trace_headers: HttpTraceHeaders,

    /// {{since('2025.12.02-67ee9e96', inline=True)}}
    ///
    /// It is now possible to specify which template engine will be
    /// used for template expansion via the `template_dialect` field.
    /// It can have one of the following values:
    ///
    ///  * `Jinja` - this is the implied default.  The Mini Jinja
    ///    template dialect will be parsed and evaluated.
    ///  * `Static` - The content is treated as a static string and
    ///    no template expansion will be performed
    ///  * `Handlebars` - The content will be evaluated by a handlebars
    ///    compatible template engine.
    #[serde(default)]
    #[schema(default = "Jinja")]
    pub template_dialect: TemplateDialectWithSchema,
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, ToSchema)]
pub enum TemplateDialectWithSchema {
    /// This is the implied default.  The Mini Jinja
    /// template dialect will be parsed and evaluated.
    #[default]
    Jinja,
    /// The content will be treated as a static string and
    /// *NO* template expansion will be performed.
    Static,
    /// The content will be evaluated by a handlebars
    /// compatible template engine.
    Handlebars,
}

impl From<TemplateDialectWithSchema> for TemplateDialect {
    fn from(val: TemplateDialectWithSchema) -> Self {
        match val {
            TemplateDialectWithSchema::Jinja => TemplateDialect::Jinja,
            TemplateDialectWithSchema::Static => TemplateDialect::Static,
            TemplateDialectWithSchema::Handlebars => TemplateDialect::Handlebars,
        }
    }
}

/// The message content.
/// Can either be a fully formed MIME message, or a json
/// object describing the MIME structure that should be created.
#[derive(Serialize, Deserialize, Debug, ToSchema)]
#[serde(deny_unknown_fields)]
#[serde(untagged)]
pub enum Content {
    /// A complete MIME message string
    #[schema(example = "From: user@example.com\nSubject: Hello\n\nHello there")]
    Rfc822(String),
    /// Describe the MIME structure to be created
    Builder {
        /// If set, will be used to create a text/plain part
        #[serde(default)]
        #[schema(example = "This is the plain text part")]
        text_body: Option<String>,

        /// If set, will be used to create a text/html part
        #[serde(default)]
        #[schema(example = "<p>This is the <b>HTML</b> part</p>")]
        html_body: Option<String>,

        /// If set, will be used to create a text/x-amp-html part.
        /// This is available {{since('2026.03.04-bb93ecb1', inline=True)}}
        #[serde(default)]
        #[schema(example = "<!doctype html><html amp4email>...</html>")]
        amp_html_body: Option<String>,

        /// Optional list of attachments.
        #[serde(default)]
        attachments: Vec<Attachment>,

        /// Optional map of headers to include in the message.
        /// This is a map of header name to header value
        #[serde(default)]
        #[schema(example=json!({
            "X-Tenant": "MyTenant"
        }))]
        headers: BTreeMap<String, String>,

        /// Set the From: header
        #[serde(default)]
        from: Option<FromHeader>,

        /// Set the Subject: header
        #[serde(default)]
        subject: Option<String>,

        /// Set the Reply-To: header
        #[serde(default)]
        reply_to: Option<FromHeader>,
    },
}

#[derive(Serialize, Deserialize, Debug, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(examples(
    json!({
        "data": "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7",
        "base64": true,
        "content_type": "image/gif",
        "content_id": "my-image",
        "file_name": "pixel.gif"
    })
))]
pub struct Attachment {
    /// The content of the payload.
    /// This is interpreted as UTF-8 text unless the
    /// `base64` field is set to `true`.
    data: String,
    /// The MIME `Content-Type` header that should be
    /// set for this attachment.
    content_type: String,
    /// Optional `Content-ID` header for this attachment.
    /// If specified, this attachment will be added as an
    /// inline attachment and a multipart/related MIME
    /// container will be generated in the message to hold
    /// it and the textual content.
    #[serde(default)]
    content_id: Option<String>,
    /// The the preferred filename for the attachment
    #[serde(default)]
    file_name: Option<String>,
    /// If true, the `data` field must be encoded as base64
    #[serde(default)]
    base64: bool,
}

enum CompiledHeader {
    /// A header whose value has no template markers. It is built once at
    /// compile time and cloned into each recipient's message unchanged.
    Static(mailparsing::Header<'static>),
    /// A header whose value is a template, evaluated per recipient.
    Dynamic { name: String, template: Template },
}

/// Builds a message header from an already-expanded value, applying the
/// address-aware encoding that a given header name requires.
fn make_header(
    name: &str,
    expanded: &str,
    constructed_addresses: &BTreeMap<String, AddrSpec>,
) -> anyhow::Result<mailparsing::Header<'static>> {
    let header = if let Some(address) = constructed_addresses.get(name) {
        // Encode the mailbox after substitution to escape the
        // rendered name as a display name rather than parse it
        // as address syntax.
        let mailbox = Mailbox {
            name: (!expanded.is_empty()).then(|| expanded.to_string()),
            address: address.clone(),
        };
        mailparsing::Header::new(name.to_string(), Address::Mailbox(mailbox))
    } else if is_address_header_name(name.as_bytes())
        // ParsedHeader::structured below requires at least one address in
        // the value.
        && !expanded.trim().is_empty()
    {
        // Parsing as a structured address encodes a non-ASCII display name as a
        // separate encoded-word and leaves the addr-spec in parser-readable
        // form.
        let parsed = ParsedHeader::structured(name.as_bytes(), expanded.as_bytes())
            .with_context(|| format!("parsing {name} header value {expanded:?}"))?;
        mailparsing::Header::new(name.to_string(), parsed)
    } else {
        // A blank value reaches here instead of the structured branch above,
        // since that branch requires at least one address.
        mailparsing::Header::new_unstructured(name.to_string(), expanded.to_string())
    };
    Ok(header)
}

/// The templated message body of a request.
enum CompiledBody {
    /// A complete MIME message rendered from one template.
    Rfc822(Template),
    /// The body parts of a `Content::Builder`.
    Builder {
        text_body: Option<Template>,
        html_body: Option<Template>,
        amp_html_body: Option<Template>,
    },
}

/// Compiles the optional body part `source` under the template name `name`,
/// reporting a syntax error against the request field `field`.
async fn compile_body_part(
    engine: &TemplateEngine,
    name: &str,
    source: Option<&str>,
    field: &str,
) -> anyhow::Result<Option<Template>> {
    match source {
        Some(source) => {
            Ok(Some(engine.compile(name, source).await.with_context(
                || format!("failed parsing field '{field}' as template"),
            )?))
        }
        None => Ok(None),
    }
}

struct Compiled<'a> {
    engine: TemplateEngine,
    body: CompiledBody,
    attached: Vec<MimePart<'a>>,
    /// Validated addr-specs for the headers whose display name is templated
    /// and encoded per recipient (content.from, content.reply_to), keyed by
    /// the header name the name template is stored under.
    constructed_addresses: BTreeMap<String, AddrSpec>,
    /// Every custom header in request order
    headers: Vec<CompiledHeader>,
}

enum RenderedBody {
    Rfc822(String),
    Builder {
        text_body: Option<String>,
        html_body: Option<String>,
        amp_html_body: Option<String>,
        /// Expanded values for each `CompiledHeader::Dynamic`, in request order.
        dynamic_headers: Vec<String>,
    },
}

struct RenderedMessage {
    to_mailbox: Address,
    body: RenderedBody,
}

impl<'a> Compiled<'a> {
    fn render_for_recip(
        &self,
        recip: &Recipient,
        global_subst: &HashMap<String, Value>,
    ) -> anyhow::Result<RenderedMessage> {
        let _render_timer = render_histogram(self.engine.dialect()).start_timer();

        let mut subst = serde_json::Map::new();
        for (k, v) in global_subst {
            subst.insert(k.clone(), v.clone());
        }
        subst.insert("email".to_string(), recip.email.to_string().into());
        if let Some(name) = &recip.name {
            subst.insert("name".to_string(), name.to_string().into());
        }

        let to_mailbox = Address::Mailbox(Mailbox {
            name: recip.name.clone(),
            address: AddrSpec::parse(&recip.email)?,
        });
        subst.insert(
            "to_header".to_string(),
            to_mailbox.encode_value().to_string().into(),
        );

        for (k, v) in &recip.substitutions {
            subst.insert(k.clone(), v.clone());
        }

        let subst = serde_json::Value::Object(subst);
        let prepared = self.engine.prepare_context(&subst)?;

        let body = match &self.body {
            CompiledBody::Rfc822(template) => {
                RenderedBody::Rfc822(template.render_prepared(&prepared)?)
            }
            CompiledBody::Builder {
                text_body,
                html_body,
                amp_html_body,
            } => {
                let text_body = text_body
                    .as_ref()
                    .map(|template| template.render_prepared(&prepared))
                    .transpose()?;
                let html_body = html_body
                    .as_ref()
                    .map(|template| template.render_prepared(&prepared))
                    .transpose()?;
                let amp_html_body = amp_html_body
                    .as_ref()
                    .map(|template| template.render_prepared(&prepared))
                    .transpose()?;

                let mut dynamic_headers = Vec::new();
                for entry in &self.headers {
                    if let CompiledHeader::Dynamic { template, .. } = entry {
                        dynamic_headers.push(template.render_prepared(&prepared)?);
                    }
                }

                RenderedBody::Builder {
                    text_body,
                    html_body,
                    amp_html_body,
                    dynamic_headers,
                }
            }
        };

        Ok(RenderedMessage { to_mailbox, body })
    }

    fn build_mime(&self, rendered: RenderedMessage) -> anyhow::Result<String> {
        match rendered.body {
            RenderedBody::Rfc822(content) => {
                let mut msg = MimePart::parse(&*content)
                    .with_context(|| format!("failed to parse content: {content}"))?
                    .rebuild(None)
                    .with_context(|| format!("failed to rebuild content {content}"))?;

                if msg.headers().mime_version()?.is_none() {
                    msg.headers_mut().set_mime_version("1.0")?;
                }

                Ok(String::from_utf8(msg.to_message_bytes()?)?)
            }
            RenderedBody::Builder {
                text_body,
                html_body,
                amp_html_body,
                dynamic_headers,
            } => {
                let mut builder = MessageBuilder::new();

                if let Some(text) = text_body {
                    builder.text_plain(&text);
                }
                if let Some(html) = html_body {
                    builder.text_html(&html);
                }
                if let Some(amp_html) = amp_html_body {
                    builder.text_amp_html(&amp_html);
                }

                let mut need_to = true;
                let mut dynamic_headers = dynamic_headers.into_iter();

                for entry in &self.headers {
                    match entry {
                        CompiledHeader::Static(header) => {
                            if need_to && header.get_name().eq_ignore_ascii_case(b"to") {
                                need_to = false;
                            }
                            builder.push(header.clone());
                        }
                        CompiledHeader::Dynamic { name, .. } => {
                            if need_to && name.eq_ignore_ascii_case("to") {
                                need_to = false;
                            }
                            let expanded = dynamic_headers
                                .next()
                                .expect("dynamic_headers matches CompiledHeader::Dynamic entries");
                            let header = make_header(name, &expanded, &self.constructed_addresses)?;
                            builder.push(header);
                        }
                    }
                }

                if need_to {
                    builder.set_to(rendered.to_mailbox)?;
                }

                for part in &self.attached {
                    builder.attach_part(part.clone());
                }

                Ok(String::from_utf8(builder.build()?.to_message_bytes()?)?)
            }
        }
    }

    #[cfg(test)]
    pub fn expand_for_recip(
        &self,
        recip: &Recipient,
        global_subst: &HashMap<String, Value>,
    ) -> anyhow::Result<String> {
        let rendered = self.render_for_recip(recip, global_subst)?;
        let _mime_build_timer = HTTPINJECT_MIME_BUILD_DURATION.start_timer();
        self.build_mime(rendered)
    }
}

impl InjectV1Request {
    /// Apply the from/subject/reply_to header shortcuts to the more
    /// general headers map to make the compile/expand phases
    fn normalize(&mut self) -> anyhow::Result<()> {
        match &mut self.content {
            Content::Builder {
                text_body: _,
                html_body: _,
                amp_html_body: _,
                attachments: _,
                headers,
                from,
                subject,
                reply_to,
            } => {
                // Store the raw, unencoded display name so template
                // substitution runs before it is encoded. compile() pairs it
                // with the parsed address.
                if let Some(from) = from {
                    headers.insert("From".to_string(), from.name.clone().unwrap_or_default());
                }
                if let Some(reply_to) = reply_to {
                    headers.insert(
                        "Reply-To".to_string(),
                        reply_to.name.clone().unwrap_or_default(),
                    );
                }
                if let Some(v) = subject {
                    headers.insert("Subject".to_string(), v.to_string());
                }

                Ok(())
            }
            _ => Ok(()),
        }
    }

    async fn compile(&'_ self) -> anyhow::Result<Compiled<'_>> {
        let dialect: TemplateDialect = self.template_dialect.into();
        let _compile_timer = compile_histogram(dialect).start_timer();
        let engine = TemplateEngine::with_dialect(dialect);

        let body = match &self.content {
            Content::Rfc822(text) => CompiledBody::Rfc822(
                engine
                    .compile("content", text)
                    .await
                    .context("failed parsing field 'content' as template")?,
            ),
            Content::Builder {
                text_body: None,
                html_body: None,
                ..
            } => anyhow::bail!("at least one of text_body and/or html_body must be given"),
            Content::Builder {
                text_body,
                html_body,
                amp_html_body,
                ..
            } => CompiledBody::Builder {
                text_body: compile_body_part(
                    &engine,
                    "text_body.txt",
                    text_body.as_deref(),
                    "content.text_body",
                )
                .await?,
                // The filename extension is needed to enable auto-escaping
                html_body: compile_body_part(
                    &engine,
                    "html_body.html",
                    html_body.as_deref(),
                    "content.html_body",
                )
                .await?,
                // The filename extension is needed to enable auto-escaping
                amp_html_body: compile_body_part(
                    &engine,
                    "amp_html_body.html",
                    amp_html_body.as_deref(),
                    "content.amp_html_body",
                )
                .await?,
            },
        };

        let attached = self.attachment_data()?;

        let mut constructed_addresses = BTreeMap::new();
        if let Content::Builder { from, reply_to, .. } = &self.content {
            if let Some(from) = from {
                constructed_addresses.insert(
                    "From".to_string(),
                    AddrSpec::parse(&from.email).context("failed parsing content.from")?,
                );
            }
            if let Some(reply_to) = reply_to {
                constructed_addresses.insert(
                    "Reply-To".to_string(),
                    AddrSpec::parse(&reply_to.email).context("failed parsing content.reply_to")?,
                );
            }
        }

        // "Precompile" truly static headers to avoid per-recipient overhead later
        let mut compiled_headers = vec![];
        if let Content::Builder { headers, .. } = &self.content {
            for (header_name, value) in headers.iter() {
                let template = engine
                    .compile(&format!("headers[{header_name}]"), value)
                    .await
                    .with_context(|| {
                        format!("failed parsing field headers['{header_name}'] as template")
                    })?;
                if template.is_static() {
                    let expanded = template.render(&Value::Null)?;
                    let header = make_header(header_name, &expanded, &constructed_addresses)?;
                    compiled_headers.push(CompiledHeader::Static(header));
                } else {
                    compiled_headers.push(CompiledHeader::Dynamic {
                        name: header_name.clone(),
                        template,
                    });
                }
            }
        }

        Ok(Compiled {
            engine,
            body,
            attached,
            constructed_addresses,
            headers: compiled_headers,
        })
    }

    fn attachment_data(&'_ self) -> anyhow::Result<Vec<MimePart<'_>>> {
        match &self.content {
            Content::Rfc822(_) => Ok(vec![]),
            Content::Builder { attachments, .. } => {
                let mut attached = vec![];
                for a in attachments {
                    let opts = mailparsing::AttachmentOptions {
                        file_name: a.file_name.clone().map(|s| s.into()),
                        inline: a.content_id.is_some(),
                        content_id: a.content_id.clone().map(Into::into),
                    };

                    let decoded_data;

                    let part = MimePart::new_binary(
                        &a.content_type,
                        if a.base64 {
                            decoded_data = data_encoding::BASE64.decode(a.data.as_bytes())?;
                            &decoded_data
                        } else {
                            a.data.as_bytes()
                        },
                        Some(&opts),
                    )?;

                    attached.push(part);
                }
                Ok(attached)
            }
        }
    }
}

async fn make_message<'a>(
    sender: &EnvelopeAddress,
    peer_address: IpAddr,
    recip: &Recipient,
    request: &'a InjectV1Request,
    compiled: &Compiled<'a>,
    auth: &AuthInfo,
    via_address: &Option<IpAddr>,
    hostname: &Option<String>,
) -> anyhow::Result<Message> {
    let recip_addr = EnvelopeAddress::parse(&recip.email)
        .with_context(|| format!("recipient email {}", recip.email))?;

    let rendered = compiled.render_for_recip(recip, &request.substitutions)?;

    let _mime_build_timer = HTTPINJECT_MIME_BUILD_DURATION.start_timer();
    let generated = compiled.build_mime(rendered)?;

    // build into a Message
    let id = SpoolId::new();

    let generated = if request.trace_headers.received_header {
        let datestamp = mailparsing::format_rfc2822_date(DateTime::now());
        let from_domain = sender.domain();
        let recip = &recip.email;
        // I can see someone wanting more control over the hostname that
        // we use here. Right now the solution for them is to disable
        // the automatic received header and for them to prepend their
        // own in http_message_generated.
        let hostname = default_hostname();
        format!(
            "Received: from {from_domain} ({peer_address})\r\n  \
            by {hostname} (KumoMTA)\r\n  \
            with HTTP id {id} for <{recip}>;\r\n  \
            {datestamp}\r\n{generated}"
        )
    } else {
        generated
    };

    // Ensure that there are no bare LF in the message, as that will
    // confuse SMTP delivery!
    let normalized = mailparsing::normalize_crlf(generated.as_bytes());

    let message = Message::new_dirty(
        id,
        sender.clone(),
        vec![recip_addr],
        serde_json::json!({}),
        Arc::new(normalized.into_boxed_slice()),
    )?;

    message
        .set_meta("http_auth", auth.summarize_for_http_auth())
        .await?;
    message.set_meta("reception_protocol", "HTTP").await?;
    message
        .set_meta("received_from", peer_address.to_string())
        .await?;
    if let Some(via) = via_address {
        message.set_meta("received_via", via.to_string()).await?;
    }
    if let Some(hostname) = hostname {
        message.set_meta("hostname", hostname.to_string()).await?;
    }
    if !recip.metadata.is_empty() {
        message
            .set_meta(
                "extra",
                serde_json::Value::Object(recip.metadata.clone().into_iter().collect()),
            )
            .await?;
    }
    Ok(message)
}

async fn process_recipient<'a>(
    config: &mut LuaConfig,
    sender: &EnvelopeAddress,
    peer_address: IpAddr,
    recip: &Recipient,
    request: &'a InjectV1Request,
    compiled: &Compiled<'a>,
    auth: &AuthInfo,
    via_address: &Option<IpAddr>,
    hostname: &Option<String>,
) -> anyhow::Result<()> {
    MSGS_RECVD.inc();

    let message = make_message(
        sender,
        peer_address,
        recip,
        request,
        compiled,
        auth,
        via_address,
        hostname,
    )
    .await?;

    // call callback to assign to queue
    config
        .async_call_callback(
            &HTTP_MESSAGE_GENERATED,
            (message.clone(), SerdeWrappedValue(auth.clone())),
        )
        .await?;

    // spool and insert to queue
    let queue_name = message.get_queue_name().await?;

    if queue_name != "null" {
        request.trace_headers.apply_supplemental(&message).await?;

        if !request.deferred_spool {
            message.save(None).await?;
        }
        log_disposition(LogDisposition {
            kind: RecordType::Reception,
            msg: message.clone(),
            site: "",
            peer_address: Some(&ResolvedAddress {
                name: "".to_string(),
                addr: peer_address.into(),
                is_secure: false,
            }),
            response: Response {
                code: 250,
                enhanced_code: None,
                command: None,
                content: "".to_string(),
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
        QueueManager::insert_or_unwind(&queue_name, message.clone(), request.deferred_spool, None)
            .await?;
    }

    Ok(())
}

async fn queue_deferred(
    auth: AuthInfo,
    sender: EnvelopeAddress,
    peer_address: IpAddr,
    mut request: InjectV1Request,
) -> anyhow::Result<InjectV1Response> {
    request.deferred_generation = false;
    // build into a Message
    let id = SpoolId::new();
    let payload: Vec<u8> = serde_json::to_string(&request)?.into();
    let message = message::Message::new_dirty(
        id,
        sender.clone(),
        vec![EnvelopeAddress::null_sender()],
        serde_json::json!({}),
        Arc::new(payload.into_boxed_slice()),
    )?;

    message
        .set_meta("auth_info", serde_json::to_value(&auth)?)
        .await?;
    message
        .set_meta("http_auth", auth.summarize_for_http_auth())
        .await?;
    message.set_meta("reception_protocol", "HTTP").await?;
    message
        .set_meta("received_from", peer_address.to_string())
        .await?;
    message.set_meta("queue", GENERATOR_QUEUE_NAME).await?;
    if !request.deferred_spool {
        message.save(None).await?;
    }
    log_disposition(LogDisposition {
        kind: RecordType::Reception,
        msg: message.clone(),
        site: "",
        peer_address: Some(&ResolvedAddress {
            name: "".to_string(),
            addr: peer_address.into(),
            is_secure: false,
        }),
        response: Response {
            code: 250,
            enhanced_code: None,
            command: None,
            content: "".to_string(),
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
    QueueManager::insert_or_unwind(GENERATOR_QUEUE_NAME, message, request.deferred_spool, None)
        .await?;
    Ok(InjectV1Response {
        success_count: 0,
        fail_count: 0,
        failed_recipients: vec![],
        errors: vec![],
    })
}

/// Maps a failure of `InjectV1Request::compile` to a response.
/// Critically, we want cache infrastructure errors to be considered
/// potentially retryable.
fn compile_err(err: anyhow::Error) -> AppError {
    match err.downcast_ref::<CompileError>() {
        Some(CompileError::Cache(_)) => {
            AppError::new(StatusCode::SERVICE_UNAVAILABLE, format!("{err:#}"))
        }
        _ => content_syntax_err(err),
    }
}

fn content_syntax_err(err: anyhow::Error) -> AppError {
    // UNPROCESSABLE_ENTITY is the label assigned by reqwest for a 422
    // error response, but the spec refers to it as Unprocessable Content:
    // <https://datatracker.ietf.org/doc/html/rfc9110#section-15.5.21>
    // The JSON in the request is well-formed, but the template
    // content has syntax errors
    AppError::new(StatusCode::UNPROCESSABLE_ENTITY, format!("{err:#}"))
}

async fn inject_v1_impl(
    auth: AuthInfo,
    sender: EnvelopeAddress,
    peer_address: IpAddr,
    mut request: InjectV1Request,
    via_address: Option<IpAddr>,
    hostname: Option<String>,
) -> Result<Json<InjectV1Response>, AppError> {
    request.normalize().map_err(content_syntax_err)?;

    let compiled = request.compile().await.map_err(compile_err)?;

    if request.deferred_generation {
        return Ok(Json(
            queue_deferred(auth, sender, peer_address, request).await?,
        ));
    }

    let mut success_count = 0;
    let mut fail_count = 0;
    let mut errors = vec![];
    let mut failed_recipients = vec![];
    let mut config = load_config().await?;
    for recip in &request.recipients {
        match process_recipient(
            &mut config,
            &sender,
            peer_address,
            recip,
            &request,
            &compiled,
            &auth,
            &via_address,
            &hostname,
        )
        .await
        {
            Ok(()) => {
                success_count += 1;
            }
            Err(err) => {
                fail_count += 1;
                failed_recipients.push(recip.email.to_string());
                errors.push(format!("{}: {err:#}", recip.email));
            }
        }
    }
    config.put();

    Ok(Json(InjectV1Response {
        success_count,
        fail_count,
        failed_recipients,
        errors,
    }))
}

async fn build_from_v1_injection_request(
    auth: AuthInfo,
    sender: EnvelopeAddress,
    peer_address: IpAddr,
    mut request: InjectV1Request,
) -> anyhow::Result<Vec<Message>> {
    request.normalize()?;
    let compiled = request.compile().await?;
    let mut result = vec![];
    for recip in &request.recipients {
        let msg = make_message(
            &sender,
            peer_address,
            recip,
            &request,
            &compiled,
            &auth,
            &None,
            &None,
        )
        .await?;
        result.push(msg);
    }

    Ok(result)
}

pub fn make_generate_queue_config() -> anyhow::Result<QueueConfig> {
    Ok(QueueConfig {
        protocol: DeliveryProto::HttpInjectionGenerator,
        retry_interval: NonZeroDuration::from_secs::<10>(),
        ..QueueConfig::default()
    })
}

pub fn register(lua: &Lua) -> anyhow::Result<()> {
    let module = get_or_create_sub_module(lua, "api.inject")?;

    module.set(
        "inject_v1",
        lua.create_async_function(|lua, request: mlua::Value| async move {
            let request: InjectV1Request = lua.from_value(request)?;
            let sender = EnvelopeAddress::parse(&request.envelope_sender)
                .context("envelope_sender")
                .map_err(any_err)?;
            let my_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
            let result = inject_v1_impl(
                AuthInfo::new_local_system(),
                sender,
                my_ip,
                request,
                None,
                None,
            )
            .await
            .map_err(|err| any_err(err.err))?;

            lua.to_value(&result.0)
        })?,
    )?;

    module.set(
        "build_v1",
        lua.create_async_function(move |lua, request: mlua::Value| async move {
            let request: InjectV1Request = lua.from_value(request)?;
            let sender = EnvelopeAddress::parse(&request.envelope_sender)
                .context("envelope_sender")
                .map_err(any_err)?;
            let my_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

            build_from_v1_injection_request(AuthInfo::new_local_system(), sender, my_ip, request)
                .await
                .map_err(any_err)
        })?,
    )?;

    Ok(())
}

/// Grab an Activity handle for an HTTP injection task.
/// It will generate 503 errors if the service hasn't fully started,
/// is shutting down, memory is low, or the disk is too full.
pub fn activity_for_peer(
    label: &str,
    peer_address: impl std::fmt::Debug,
) -> Result<Activity, AppError> {
    let Some(activity) = Activity::get_opt(format!("{label} for {peer_address:?}")) else {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "shutting down",
        ));
    };

    if kumo_server_memory::get_headroom() == 0 {
        // Using too much memory
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "load shedding",
        ));
    }
    if kumo_server_common::disk_space::is_over_limit() {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "disk is too full",
        ));
    }
    if !SpoolManager::get().spool_started() {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "waiting for spool startup",
        ));
    }
    if let Some(reason) = SpoolManager::get().spool_unhealthy_reason() {
        return Err(AppError::new(StatusCode::SERVICE_UNAVAILABLE, reason));
    }

    Ok(activity)
}

/// Inject a message using a given message body, with template expansion,
/// to a list of recipients.
/// Both message assembly and templating are supported, and multiple recipients
/// and template substitutions can be passed in a single request.
///
/// The body of the post request must be a JSON object; here's a very basic
/// example:
///
/// ```json
/// {
///     "envelope_sender": "noreply@example.com",
///     "content": "Subject: hello\n\nHello there",
///     "recipients": [
///         {
///             "email": "recipient@example.com",
///         }
///     ]
/// }
/// ```
///
/// The response will look something like:
///
/// ```json
/// {
///     "success_count": 1,
///     "fail_count": 0,
///     "failed_recipients": [],
///     "errors": []
/// }
/// ```
///
/// !!! note
///     The `success_count` will always be reported as `0` when using `deferred_generation: true`.
///
/// ## Template Substitution
///
/// The injection API embeds the Mini Jinja templating engine, with
/// some supplemental extensions.  The syntax and extensions are
/// [documented here](../../template/index.md).  You may use the
/// `template_dialect` field to specify an alternative templating
/// engine, or disable templating by setting the dialect to `"Static"`.
///
/// For each recipient, the set of variables pre-defined in the template are:
///
/// * The set of global substitutions defined by `request.substitutions`
///
/// * The set of per-recipient substitutions, if any are defined in
///   `request.recipients[].substitutions`, are overlaid and take precedence over
///   any global substitutions
///
/// * The recipient `name` and `email` fields are assigned to the `"name"` and
///   `"email"` variables respectively.
///
/// !!! note
///     Both sets of *substitutions* can use any JSON value for the values of
///     the variables; they don't have to be strings.
///
/// A very basic example of using templating:
///
/// ```json
/// {
///     "envelope_sender": "noreply@example.com",
///     "content": "To: \"{{ name }}\" <{{ email }}>\nSubject: hello\n\nHello {{ name }}!",
///     "recipients": [
///         {
///             "email": "recipient@example.com",
///             "name": "John Smith"
///         }
///     ]
/// }
/// ```
///
/// would result in a message with the following content:
///
/// ```
/// To: "John Smith" <recipient@example.com>
/// Subject: hello
///
/// Hello John Smith!
/// ```
#[utoipa::path(
    post,
    tag="inject",
    path="/api/inject/v1",
    request_body=InjectV1Request,
    responses(
        (status = 200, description = "Message(s) injected successfully", body=InjectV1Response),
        (status = 422, description = "One or more fields in the content section have syntax errors"),
    ),
)]
pub async fn inject_v1(
    auth: AuthInfo,
    ClientIp(peer_address): ClientIp,
    State(app_state): State<AppState>,
    // Note: TimedJson<> must be last in the param list
    TimedJson {
        value: request,
        request_timer: _request_timer,
    }: TimedJson<InjectV1Request>,
) -> Result<Json<InjectV1Response>, AppError> {
    let activity = activity_for_peer("inject_v1", peer_address)?;

    let _slot = InjectionSlot::acquire().ok_or_else(|| {
        HTTPINJECT_REJECTED.inc();
        AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many concurrent injection requests",
        )
    })?;

    let limit = LIMIT.load();
    if let Some(limit) = limit.as_ref() {
        loop {
            let result = limit
                .throttle_quantity(
                    "kumomta.httpinject.ratelimit",
                    request.recipients.len() as u64,
                )
                .await?;
            if let Some(delay) = result.retry_after {
                tokio::time::sleep(delay).await;
                continue;
            } else {
                break;
            }
        }
    }

    let sender = EnvelopeAddress::parse(&request.envelope_sender).context("envelope_sender")?;

    // Bounce to the thread pool where we can run async lua
    let pool = if request.deferred_generation {
        &*RUNTIME
    } else {
        &*HTTPINJECT
    };

    let via_address = Some(app_state.local_addr().ip());
    let hostname = Some(app_state.params().hostname.to_string());

    let spawned_at = Instant::now();
    pool.spawn(format!("http inject_v1 for {peer_address:?}"), async move {
        HTTPINJECT_DISPATCH_WAIT_DURATION.observe(spawned_at.saturating_elapsed().as_secs_f64());
        let result =
            inject_v1_impl(auth, sender, peer_address, request, via_address, hostname).await;
        drop(activity);
        result
    })?
    .await?
}

#[derive(Debug)]
pub struct HttpInjectionGeneratorDispatcher {
    connection: Option<MetricsWrappedConnection<()>>,
}

impl HttpInjectionGeneratorDispatcher {
    pub fn new() -> Self {
        Self { connection: None }
    }

    async fn try_send(&self, msg: Message) -> anyhow::Result<()> {
        HTTPINJECT
            .spawn("http inject_v1".to_string(), async move {
                let data = msg.data().await?;
                let request: InjectV1Request = serde_json::from_slice(&data)?;
                let peer_address = msg
                    .get_meta_string("received_from")
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("received_from metadata is missing!?"))?
                    .parse()?;

                let auth_info: AuthInfo = match msg.get_meta("auth_info").await? {
                    obj @ serde_json::Value::Object(_) => serde_json::from_value(obj)
                        .context("auth_info should be the json repr of AuthInfo")?,
                    serde_json::Value::Null => {
                        // We might not have auth_info serialized in the metadata
                        // if we are upgrading from a prior version that did not
                        // support AuthInfo, so default it to something approximating
                        // the AuthInfo it would probably have
                        let mut auth_info = AuthInfo::default();
                        auth_info.set_peer_address(Some(peer_address));
                        auth_info
                    }
                    other => {
                        anyhow::bail!("expected optional `auth_info` object, but got {other:?}")
                    }
                };

                let via_address = match msg.get_meta_string("received_via").await {
                    Ok(Some(v)) => v.parse().ok(),
                    _ => None,
                };
                let hostname: Option<String> =
                    msg.get_meta_string("hostname").await.unwrap_or_default();

                let sender = msg.sender().await?;

                let _ = inject_v1_impl(
                    auth_info,
                    sender,
                    peer_address,
                    request,
                    via_address,
                    hostname,
                )
                .await
                .map_err(|err| err.err)?;

                Ok(())
            })?
            .await?
    }
}

#[async_trait]
impl QueueDispatcher for HttpInjectionGeneratorDispatcher {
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
            "smtp_dispatcher only supports a batch size of 1"
        );
        let msg = msgs.pop().expect("just verified that there is one");
        dispatcher.set_detail("http_inject: try_send");

        let response = match self.try_send(msg).await {
            Ok(()) => Response {
                code: 250,
                enhanced_code: None,
                content: "ok".to_string(),
                command: None,
            },
            Err(err) => Response {
                code: 500,
                enhanced_code: None,
                content: format!("{err:#}"),
                command: None,
            },
        };

        tracing::debug!("Delivered OK! {response:?}");
        let was_ok = response.code == 250;

        if let Some(msg) = dispatcher.msgs.pop() {
            log_disposition(LogDisposition {
                kind: if was_ok {
                    RecordType::Delivery
                } else {
                    RecordType::Bounce
                },
                msg: msg.clone(),
                site: &dispatcher.name,
                peer_address: None,
                response,
                egress_pool: None,
                egress_source: None,
                relay_disposition: None,
                delivery_protocol: Some("HttpInjectionGenerator"),
                tls_info: None,
                source_address: None,
                provider: dispatcher.path_config.borrow().provider_name.as_deref(),
                session_id: None,
                recipient_list: None,
            })
            .await;
            SpoolManager::remove_from_spool(*msg.id()).await?;
        }
        if was_ok {
            dispatcher.metrics.inc_delivered();
        } else {
            dispatcher.metrics.inc_fail();
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[tokio::test]
    async fn test_generate_basic() {
        let input = r#"From: Me <me@example.com>
Subject: A test 🛳️
To: "{{ name }}" <{{ email }}>

This is a test message to {{ name }}, with some 👻🍉💩 emoji!
"#;
        let request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Rfc822(input.to_string()),
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: Default::default(),
        };

        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();
        k9::snapshot!(
            generated,
            r#"
Content-Type: text/plain;\r
\tcharset="utf-8"\r
Content-Transfer-Encoding: quoted-printable\r
From: Me <me@example.com>\r
Subject: =?UTF-8?q?A_test_=F0=9F=9B=B3=EF=B8=8F?=\r
To: "James Smythe" <user@example.com>\r
MIME-Version: 1.0\r
\r
This is a test message to James Smythe, with some =F0=9F=91=BB=F0=9F=8D=89=\r
=F0=9F=92=A9 emoji!\r

"#
        );
    }

    #[tokio::test]
    async fn test_generate_basic_alt() {
        let input = r#"From: Me <me@example.com>
Subject: =?UTF-8?q?=D8=AA=D8=B3=D8=AA_=DB=8C=DA=A9_=D8=AF=D9=88_=D8=B3=D9=87?=
To: "{{ name }}" <{{ email }}>

This is a test message to {{ name }}, with some 👻🍉💩 emoji!
"#;
        let request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Rfc822(input.to_string()),
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: Default::default(),
        };

        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();
        k9::snapshot!(
            generated,
            r#"
Content-Type: text/plain;\r
\tcharset="utf-8"\r
Content-Transfer-Encoding: quoted-printable\r
From: Me <me@example.com>\r
Subject: =?UTF-8?q?=D8=AA=D8=B3=D8=AA_=DB=8C=DA=A9_=D8=AF=D9=88_=D8=B3=D9=87?=\r
To: "James Smythe" <user@example.com>\r
MIME-Version: 1.0\r
\r
This is a test message to James Smythe, with some =F0=9F=91=BB=F0=9F=8D=89=\r
=F0=9F=92=A9 emoji!\r

"#
        );
    }

    #[tokio::test]
    async fn test_generate_builder() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("I am the plain text, {{ name }}. 😀".to_string()),
                amp_html_body: None,
                html_body: Some(
                    "I am the <b>html</b> text, {{ name }}. 👾 <img src=\"cid:my-image\"/>"
                        .to_string(),
                ),
                attachments: vec![Attachment {
                    data: "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7".to_string(),
                    base64: true,
                    content_type: "image/gif".to_string(),
                    content_id: Some("my-image".to_string()),
                    file_name: None,
                }],
                subject: Some("hello {{ name }} 👫".to_string()),
                from: None,
                reply_to: None,
                headers: Default::default(),
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: Default::default(),
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();

        println!("{generated}");
        let parsed = MimePart::parse(generated.as_str()).unwrap();
        println!("{parsed:#?}");

        assert!(parsed.headers().mime_version().unwrap().is_some());

        let structure = parsed.simplified_structure().unwrap();
        eprintln!("{structure:?}");

        k9::snapshot!(
            structure.html,
            r#"
Some(
    "I am the <b>html</b> text, James Smythe. 👾 <img src="cid:my-image"/>\r
",
)
"#
        );
        k9::snapshot!(
            structure.text,
            r#"
Some(
    "I am the plain text, James Smythe. 😀\r
",
)
"#
        );

        k9::snapshot!(
            structure.headers.subject().unwrap(),
            r#"
Some(
    "hello James Smythe 👫",
)
"#
        );

        k9::assert_equal!(structure.attachments.len(), 1);
    }

    /// The HTTP inject API `recipients[].name` flows into
    /// `builder.set_to(...)`. A stray CRLF in the name is rewritten to a space
    /// during encoding, so it cannot split the header line and add a spurious
    /// header to the generated message (no `Notes` header appears).
    #[tokio::test]
    async fn test_crlf_injection_via_recipient_name() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("Ada Lovelace\r\nNotes: imported".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("hi".to_string()),
                amp_html_body: None,
                html_body: None,
                subject: None,
                from: None,
                reply_to: None,
                headers: Default::default(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: Default::default(),
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();
        println!("{generated}");
        let parsed = MimePart::parse(generated.as_str()).unwrap();
        let names: Vec<String> = parsed
            .headers()
            .iter()
            .map(|h| h.get_name().to_string())
            .collect();
        k9::snapshot!(
            names,
            r#"
[
    "Content-Type",
    "To",
    "MIME-Version",
    "Date",
]
"#
        );
    }

    #[tokio::test]
    async fn test_to_from_builder() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("I am the plain text, {{ name }}. 😀".to_string()),
                amp_html_body: None,
                html_body: Some(
                    "I am the <b>html</b> text, {{ name }}. 👾 <img src=\"cid:my-image\"/>"
                        .to_string(),
                ),
                subject: Some("hello {{ name }}".to_string()),
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("Sender Name".to_string()),
                }),
                reply_to: None,
                headers: Default::default(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: Default::default(),
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();

        println!("{generated}");
        let parsed = MimePart::parse(generated.as_str()).unwrap();
        println!("{parsed:?}");

        k9::snapshot!(
            parsed.headers().to(),
            r#"
Ok(
    Some(
        AddressList(
            [
                Mailbox(
                    Mailbox {
                        name: Some(
                            "James Smythe",
                        ),
                        address: AddrSpec {
                            local_part: "user",
                            domain: "example.com",
                        },
                    },
                ),
            ],
        ),
    ),
)
"#
        );

        k9::snapshot!(
            parsed.headers().from(),
            r#"
Ok(
    Some(
        MailboxList(
            [
                Mailbox {
                    name: Some(
                        "Sender Name",
                    ),
                    address: AddrSpec {
                        local_part: "from",
                        domain: "example.com",
                    },
                },
            ],
        ),
    ),
)
"#
        );
    }

    /// content.from and content.reply_to's display names undergo per-recipient
    /// template substitution.
    #[tokio::test]
    async fn test_from_reply_to_are_templated() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("Hello".to_string()),
                amp_html_body: None,
                html_body: None,
                subject: None,
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("Greetings {{ name }}".to_string()),
                }),
                reply_to: Some(FromHeader {
                    email: "reply@example.com".to_string(),
                    name: Some("{{ name }} Support".to_string()),
                }),
                headers: Default::default(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: Default::default(),
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();

        let parsed = MimePart::parse(generated.as_str()).unwrap();

        let from = parsed.headers().from().unwrap().expect("From present");
        k9::assert_equal!(from[0].name.as_deref(), Some("Greetings James Smythe"));

        let reply_to = parsed
            .headers()
            .reply_to()
            .unwrap()
            .expect("Reply-To present");
        k9::assert_equal!(
            reply_to
                .extract_first_mailbox()
                .expect("Reply-To mailbox")
                .name
                .as_deref(),
            Some("James Smythe Support")
        );
    }

    /// Verifies that a non-ASCII literal in an authored display name
    /// substitutes correctly. The name is templated as raw text and encoded
    /// only afterwards. Encoding first would turn the non-ASCII literal into an
    /// RFC 2047 encoded-word, hiding the `{{ name }}` placeholder inside it so
    /// the template engine could no longer find and substitute it.
    #[tokio::test]
    async fn test_from_non_ascii_literal_name_substitutes() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("\u{592a}\u{90ce}".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("Hello".to_string()),
                amp_html_body: None,
                html_body: None,
                subject: None,
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("\u{5c71}\u{7530} {{ name }}".to_string()),
                }),
                reply_to: None,
                headers: Default::default(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: Default::default(),
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();

        let parsed = MimePart::parse(generated.as_str()).unwrap();
        k9::snapshot!(
            parsed.headers().from(),
            r#"
Ok(
    Some(
        MailboxList(
            [
                Mailbox {
                    name: Some(
                        "山田 太郎",
                    ),
                    address: AddrSpec {
                        local_part: "from",
                        domain: "example.com",
                    },
                },
            ],
        ),
    ),
)
"#
        );
    }

    /// Verifies that a substituted recipient name containing address-list
    /// punctuation (`"`, `<`, `>`, `,`) is encoded as the literal display name
    /// text of one mailbox, rather than being able to terminate the quoting of
    /// that mailbox and introduce a second one.
    #[tokio::test]
    async fn test_from_substituted_name_cannot_splice_address() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("Ada Lovelace <ada@example.com>, Bob".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("Hello".to_string()),
                amp_html_body: None,
                html_body: None,
                subject: None,
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("{{ name }}".to_string()),
                }),
                reply_to: None,
                headers: Default::default(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: Default::default(),
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();

        let parsed = MimePart::parse(generated.as_str()).unwrap();
        // One mailbox whose display name holds the punctuation verbatim. No
        // second mailbox was spliced in.
        k9::snapshot!(
            parsed.headers().from(),
            r#"
Ok(
    Some(
        MailboxList(
            [
                Mailbox {
                    name: Some(
                        "Ada Lovelace <ada@example.com>, Bob",
                    ),
                    address: AddrSpec {
                        local_part: "from",
                        domain: "example.com",
                    },
                },
            ],
        ),
    ),
)
"#
        );
    }

    /// A cache failure maps to 503 and a compile failure to 422, even when
    /// `compile` has wrapped the error in field context.
    #[test]
    fn compile_err_status_follows_error_kind() {
        let cache =
            anyhow::Error::from(CompileError::Cache(Arc::new(anyhow::anyhow!("timed out"))))
                .context("failed parsing field 'content' as template");
        let app_err = compile_err(cache);
        k9::assert_equal!(app_err.code, StatusCode::SERVICE_UNAVAILABLE);
        k9::assert_equal!(
            app_err.err.to_string(),
            "failed parsing field 'content' as template: timed out"
        );

        let compile = anyhow::Error::from(CompileError::Compile(Arc::new(anyhow::anyhow!(
            "syntax error"
        ))))
        .context("failed parsing field 'content' as template");
        let app_err = compile_err(compile);
        k9::assert_equal!(app_err.code, StatusCode::UNPROCESSABLE_ENTITY);
        k9::assert_equal!(
            app_err.err.to_string(),
            "failed parsing field 'content' as template: syntax error"
        );
    }

    /// Generate the message for a recipient named `recip_name` with `header`
    /// set to `value` in content.headers.
    async fn generate_with_header(
        recip_name: Option<&str>,
        header: &str,
        value: &str,
    ) -> anyhow::Result<String> {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: recip_name.map(str::to_string),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("Hello".to_string()),
                amp_html_body: None,
                html_body: None,
                subject: None,
                from: None,
                reply_to: None,
                headers: [(header.to_string(), value.to_string())]
                    .into_iter()
                    .collect(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: Default::default(),
        };
        request.normalize()?;
        let compiled = request.compile().await?;
        compiled.expand_for_recip(&request.recipients[0], &request.substitutions)
    }

    /// Verifies that a user-supplied address header in the generic headers map
    /// is emitted through the address grammar: a non-ASCII display name is an
    /// encoded-word around only the name, and the header re-parses as an
    /// address list.
    #[tokio::test]
    async fn test_user_address_header_is_parseable() {
        let generated = generate_with_header(
            Some("\u{5c71}\u{7530}"),
            "Cc",
            "\"{{ name }}\" <cc@example.com>",
        )
        .await
        .unwrap();
        let parsed = MimePart::parse(generated.as_str()).unwrap();
        k9::snapshot!(
            parsed.headers().cc(),
            r#"
Ok(
    Some(
        AddressList(
            [
                Mailbox(
                    Mailbox {
                        name: Some(
                            "山田",
                        ),
                        address: AddrSpec {
                            local_part: "cc",
                            domain: "example.com",
                        },
                    },
                ),
            ],
        ),
    ),
)
"#
        );
    }

    /// Verifies that a user-supplied address header whose rendered value is not
    /// a valid address fails with a per-recipient error naming the header,
    /// rather than being emitted as corrupt free text.
    #[tokio::test]
    async fn test_user_address_header_malformed_errors() {
        let err = generate_with_header(None, "Cc", "this is not an address")
            .await
            .unwrap_err();
        k9::assert_equal!(
            err.to_string(),
            "parsing Cc header value \"this is not an address\""
        );
    }

    /// Verifies that a user-supplied address header whose rendered value is
    /// blank (e.g. a conditionally-empty substitution) does not fail
    /// expand_for_recip.
    #[tokio::test]
    async fn test_user_address_header_empty_value_is_not_an_error() {
        let generated = generate_with_header(None, "Cc", "").await.unwrap();
        let parsed = MimePart::parse(generated.as_str()).unwrap();
        let raw = parsed
            .headers()
            .get_first("Cc")
            .expect("Cc header present")
            .get_raw_value()
            .to_string();
        k9::assert_equal!(raw.trim(), "");
    }

    #[tokio::test]
    async fn test_builder_static_dialect() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("I am the plain text, {{ name }}. 😀".to_string()),
                html_body: Some(
                    "I am the <b>html</b> text, {{ name }}. 👾 <img src=\"cid:my-image\"/>"
                        .to_string(),
                ),
                amp_html_body: None,
                subject: Some("hello {{ name }}".to_string()),
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("Sender Name".to_string()),
                }),
                reply_to: None,
                headers: Default::default(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: TemplateDialectWithSchema::Static,
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();

        println!("{generated}");
        let parsed = MimePart::parse(generated.as_str()).unwrap();
        println!("{parsed:?}");
        let structure = parsed.simplified_structure().unwrap();
        eprintln!("{structure:?}");

        k9::snapshot!(
            structure.html,
            r#"
Some(
    "I am the <b>html</b> text, {{ name }}. 👾 <img src="cid:my-image"/>\r
",
)
"#
        );
        k9::snapshot!(
            structure.text,
            r#"
Some(
    "I am the plain text, {{ name }}. 😀\r
",
)
"#
        );

        k9::snapshot!(
            structure.headers.subject().unwrap(),
            r#"
Some(
    "hello {{ name }}",
)
"#
        );
        k9::snapshot!(
            structure.headers.to().unwrap(),
            r#"
Some(
    AddressList(
        [
            Mailbox(
                Mailbox {
                    name: Some(
                        "James Smythe",
                    ),
                    address: AddrSpec {
                        local_part: "user",
                        domain: "example.com",
                    },
                },
            ),
        ],
    ),
)
"#
        );
    }

    #[tokio::test]
    async fn test_builder_to_header() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("I am the plain text, {{ name }}. 😀".to_string()),
                amp_html_body: None,
                html_body: None,
                subject: Some("hello {{ name }}".to_string()),
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("Sender Name".to_string()),
                }),
                reply_to: None,
                headers: [("To".to_string(), "someone.else@example.com".to_string())]
                    .into_iter()
                    .collect(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: TemplateDialectWithSchema::Handlebars,
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();

        println!("{generated}");
        let parsed = MimePart::parse(generated.as_str()).unwrap();
        println!("{parsed:?}");
        let structure = parsed.simplified_structure().unwrap();
        eprintln!("{structure:?}");

        k9::snapshot!(
            structure.headers.to().unwrap(),
            r#"
Some(
    AddressList(
        [
            Mailbox(
                Mailbox {
                    name: None,
                    address: AddrSpec {
                        local_part: "someone.else",
                        domain: "example.com",
                    },
                },
            ),
        ],
    ),
)
"#
        );
    }

    #[tokio::test]
    async fn test_builder_default_to_header_per_recipient() {
        // Tests that when no To header is provided in content.headers,
        // a per-recipient To is generated from email+name.
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("I am the plain text, {{ name }}. 😀".to_string()),
                amp_html_body: None,
                html_body: None,
                subject: Some("hello {{ name }}".to_string()),
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("Sender Name".to_string()),
                }),
                reply_to: None,
                headers: BTreeMap::new(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: TemplateDialectWithSchema::Handlebars,
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();

        // Recipient: gets default To from their own email+name
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();
        let parsed = MimePart::parse(generated.as_str()).unwrap();
        let structure = parsed.simplified_structure().unwrap();

        k9::snapshot!(
            structure.headers.to().unwrap(),
            r#"
Some(
    AddressList(
        [
            Mailbox(
                Mailbox {
                    name: Some(
                        "James Smythe",
                    ),
                    address: AddrSpec {
                        local_part: "user",
                        domain: "example.com",
                    },
                },
            ),
        ],
    ),
)
"#
        );
    }

    #[tokio::test]
    async fn test_builder_to_header_substitution_override() {
        // Tests explicit `To: {{ to_header }}` in content.headers where:
        // - Recipient 0: no override, gets the pre-defined default
        // - Recipient 1: overrides `to_header` via substitutions
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![
                Recipient {
                    email: "user@example.com".to_string(),
                    name: Some("James Smythe".to_string()),
                    substitutions: HashMap::new(),
                    metadata: HashMap::new(),
                },
                Recipient {
                    email: "second@example.com".to_string(),
                    name: Some("Second User".to_string()),
                    substitutions: [(
                        "to_header".to_string(),
                        Value::String("custom.to@example.com".to_string()),
                    )]
                    .into_iter()
                    .collect(),
                    metadata: HashMap::new(),
                },
            ],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("I am the plain text, {{ name }}. 😀".to_string()),
                amp_html_body: None,
                html_body: None,
                subject: Some("hello {{ name }}".to_string()),
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("Sender Name".to_string()),
                }),
                reply_to: None,
                headers: [("To".to_string(), "{{ to_header }}".to_string())]
                    .into_iter()
                    .collect(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: TemplateDialectWithSchema::Handlebars,
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();

        // Recipient 0: no override, to_header renders to pre-defined default
        let generated0 = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();
        let parsed0 = MimePart::parse(generated0.as_str()).unwrap();
        let structure0 = parsed0.simplified_structure().unwrap();

        k9::snapshot!(
            structure0.headers.to().unwrap(),
            r#"
Some(
    AddressList(
        [
            Mailbox(
                Mailbox {
                    name: Some(
                        "James Smythe",
                    ),
                    address: AddrSpec {
                        local_part: "user",
                        domain: "example.com",
                    },
                },
            ),
        ],
    ),
)
"#
        );

        // Recipient 1: overrides to_header with custom value
        let generated1 = compiled
            .expand_for_recip(&request.recipients[1], &request.substitutions)
            .unwrap();
        let parsed1 = MimePart::parse(generated1.as_str()).unwrap();
        let structure1 = parsed1.simplified_structure().unwrap();

        k9::snapshot!(
            structure1.headers.to().unwrap(),
            r#"
Some(
    AddressList(
        [
            Mailbox(
                Mailbox {
                    name: None,
                    address: AddrSpec {
                        local_part: "custom.to",
                        domain: "example.com",
                    },
                },
            ),
        ],
    ),
)
"#
        );
    }

    #[tokio::test]
    async fn test_builder_handlebars_dialect() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("I am the plain text, {{ name }}. 😀".to_string()),
                amp_html_body: None,
                html_body: Some(
                    "I am the <b>html</b> text, {{ name }}. 👾 <img src=\"cid:my-image\"/>"
                        .to_string(),
                ),
                subject: Some("hello {{ name }}".to_string()),
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("Sender Name".to_string()),
                }),
                reply_to: None,
                headers: Default::default(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: TemplateDialectWithSchema::Handlebars,
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();

        println!("{generated}");
        let parsed = MimePart::parse(generated.as_str()).unwrap();
        println!("{parsed:?}");
        let structure = parsed.simplified_structure().unwrap();
        eprintln!("{structure:?}");

        k9::snapshot!(
            structure.html,
            r#"
Some(
    "I am the <b>html</b> text, James Smythe. 👾 <img src="cid:my-image"/>\r
",
)
"#
        );
        k9::snapshot!(
            structure.text,
            r#"
Some(
    "I am the plain text, James Smythe. 😀\r
",
)
"#
        );

        k9::snapshot!(
            structure.headers.subject().unwrap(),
            r#"
Some(
    "hello James Smythe",
)
"#
        );
    }

    #[tokio::test]
    async fn test_builder_handlebars_dialect_with_amp() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("I am the plain text, {{ name }}. 😀".to_string()),
                html_body: Some(
                    "I am the <b>html</b> text, {{ name }}. 👾 <img src=\"cid:my-image\"/>"
                        .to_string(),
                ),
                amp_html_body: Some(
                    r#"<!doctype html>
<html ⚡4email>
<head>
  <meta charset="utf-8">
  <style amp4email-boilerplate>body{visibility:hidden}</style>
  <script async src="https://cdn.ampproject.org/v0.js"></script>
</head>
<body>
Hello in AMP, {{ name }}!
{{{{raw}}}}
Don't expand in here {{ name }}
{{{{/raw}}}}
</body>
</html>
"#
                    .replace("\n", "\r\n"),
                ),
                subject: Some("hello {{ name }}".to_string()),
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("Sender Name".to_string()),
                }),
                reply_to: None,
                headers: Default::default(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: TemplateDialectWithSchema::Handlebars,
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();
        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();

        println!("Generated: {generated}");
        let parsed = MimePart::parse(generated.as_str()).unwrap();
        println!("Parsed: {parsed:?}");
        let structure = parsed.simplified_structure().unwrap();
        eprintln!("Structure: {structure:?}");

        k9::snapshot!(
            structure.amp_html,
            r#"
Some(
    "<!doctype html>\r
<html ⚡4email>\r
<head>\r
  <meta charset="utf-8">\r
  <style amp4email-boilerplate>body{visibility:hidden}</style>\r
  <script async src="https://cdn.ampproject.org/v0.js"></script>\r
</head>\r
<body>\r
Hello in AMP, James Smythe!\r
Don't expand in here {{ name }}\r
</body>\r
</html>\r
",
)
"#
        );
        k9::snapshot!(
            structure.html,
            r#"
Some(
    "I am the <b>html</b> text, James Smythe. 👾 <img src="cid:my-image"/>\r
",
)
"#
        );
        k9::snapshot!(
            structure.text,
            r#"
Some(
    "I am the plain text, James Smythe. 😀\r
",
)
"#
        );

        k9::snapshot!(
            structure.headers.subject().unwrap(),
            r#"
Some(
    "hello James Smythe",
)
"#
        );
    }

    /// Verifies that marker-free headers are compiled as static, templated
    /// headers stay dynamic, and both expand to the correct values and header
    /// order for a recipient.
    #[tokio::test]
    async fn test_builder_static_and_dynamic_headers() {
        let mut request = InjectV1Request {
            envelope_sender: "noreply@example.com".to_string(),
            recipients: vec![Recipient {
                email: "user@example.com".to_string(),
                name: Some("James Smythe".to_string()),
                substitutions: HashMap::new(),
                metadata: HashMap::new(),
            }],
            substitutions: HashMap::new(),
            content: Content::Builder {
                text_body: Some("Hello {{ name }}".to_string()),
                amp_html_body: None,
                html_body: None,
                subject: Some("Test Subject".to_string()),
                from: Some(FromHeader {
                    email: "from@example.com".to_string(),
                    name: Some("Sender".to_string()),
                }),
                reply_to: None,
                headers: [
                    ("X-Static-1".to_string(), "static-val-1".to_string()),
                    ("X-Dynamic".to_string(), "hello {{ name }}".to_string()),
                    ("X-Static-2".to_string(), "static-val-2".to_string()),
                    (
                        "Cc".to_string(),
                        "\"Static CC\" <static.cc@example.com>".to_string(),
                    ),
                    ("To".to_string(), "{{ to_header }}".to_string()),
                ]
                .into_iter()
                .collect(),
                attachments: vec![],
            },
            deferred_spool: true,
            deferred_generation: false,
            trace_headers: Default::default(),
            template_dialect: TemplateDialectWithSchema::Handlebars,
        };

        request.normalize().unwrap();
        let compiled = request.compile().await.unwrap();

        // Static (marker-free values): X-Static-1, X-Static-2, Cc, From, and
        // Subject (the latter two copied verbatim into the header map by
        // normalize()). Dynamic (values containing template markers): X-Dynamic
        // and the templated To.
        let static_count = compiled
            .headers
            .iter()
            .filter(|h| matches!(h, CompiledHeader::Static(_)))
            .count();
        let dynamic_count = compiled
            .headers
            .iter()
            .filter(|h| matches!(h, CompiledHeader::Dynamic { .. }))
            .count();
        k9::assert_equal!(static_count, 5);
        k9::assert_equal!(dynamic_count, 2);

        let generated = compiled
            .expand_for_recip(&request.recipients[0], &request.substitutions)
            .unwrap();

        let parsed = MimePart::parse(generated.as_str()).unwrap();

        k9::assert_equal!(
            parsed
                .headers()
                .get_first("X-Static-1")
                .unwrap()
                .as_unstructured()
                .unwrap(),
            "static-val-1".to_string()
        );
        k9::assert_equal!(
            parsed
                .headers()
                .get_first("X-Dynamic")
                .unwrap()
                .as_unstructured()
                .unwrap(),
            "hello James Smythe".to_string()
        );
        k9::assert_equal!(
            parsed
                .headers()
                .get_first("X-Static-2")
                .unwrap()
                .as_unstructured()
                .unwrap(),
            "static-val-2".to_string()
        );

        let to = parsed.headers().to().unwrap().unwrap().0;
        k9::assert_equal!(to.len(), 1);
        let to_mb = match &to[0] {
            Address::Mailbox(mb) => mb,
            other => panic!("expected mailbox, got {other:?}"),
        };
        k9::assert_equal!(to_mb.name.as_deref(), Some("James Smythe"));
        k9::assert_equal!(to_mb.address.local_part, "user".to_string());
        k9::assert_equal!(to_mb.address.domain, "example.com".to_string());

        // The static Cc address header parses back to its mailbox.
        let cc = parsed.headers().cc().unwrap().unwrap().0;
        k9::assert_equal!(cc.len(), 1);
        let cc_mb = match &cc[0] {
            Address::Mailbox(mb) => mb,
            other => panic!("expected mailbox, got {other:?}"),
        };
        k9::assert_equal!(cc_mb.name.as_deref(), Some("Static CC"));
        k9::assert_equal!(cc_mb.address.local_part, "static.cc".to_string());
        k9::assert_equal!(cc_mb.address.domain, "example.com".to_string());
    }

    #[test]
    fn test_is_json_content_type() {
        let check = |value: Option<&str>| {
            let mut headers = HeaderMap::new();
            if let Some(v) = value {
                headers.insert(CONTENT_TYPE, v.parse().unwrap());
            }
            is_json_content_type(&headers)
        };

        assert!(check(Some("application/json")));
        assert!(check(Some("application/json; charset=utf-8")));
        assert!(check(Some("Application/JSON; charset=UTF-8")));
        assert!(check(Some("application/problem+json")));
        assert!(check(Some("application/vnd.api+json; charset=utf-8")));

        assert!(!check(None));
        assert!(!check(Some("text/plain")));
        assert!(!check(Some("application/cbor")));
        assert!(!check(Some("application/json+xml")));
        assert!(!check(Some("application / json")));
        assert!(!check(Some("application/foo bar+json")));
    }

    #[tokio::test]
    async fn test_timed_json_preserves_rejections() {
        use axum::body::Body;
        use axum::response::IntoResponse;

        // Valid JSON with charset succeeds.
        let req = Request::builder()
            .header(CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Body::from(r#"{"a": 1}"#))
            .unwrap();
        let extracted = TimedJson::<serde_json::Value>::from_request(req, &())
            .await
            .unwrap();
        k9::assert_equal!(extracted.value, serde_json::json!({"a": 1}));
        drop(extracted.request_timer);

        // Wrong Content-Type returns 415 Unsupported Media Type.
        let req = Request::builder()
            .header(CONTENT_TYPE, "text/plain")
            .body(Body::from(r#"{"a": 1}"#))
            .unwrap();
        let err = TimedJson::<serde_json::Value>::from_request(req, &())
            .await
            .err()
            .expect("should reject text/plain");
        k9::assert_equal!(
            err.into_response().status(),
            axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE
        );

        // Malformed JSON returns 400 Bad Request.
        let req = Request::builder()
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from("{not json"))
            .unwrap();
        let err = TimedJson::<serde_json::Value>::from_request(req, &())
            .await
            .err()
            .expect("should reject malformed json");
        k9::assert_equal!(
            err.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn test_stage_metrics_metadata() {
        let metadata = kumo_prometheus::export_metadata();
        let find = |name: &str| {
            metadata
                .iter()
                .find(|m| m.name == name)
                .unwrap_or_else(|| panic!("metric {name} missing from metadata"))
        };

        let req = find("httpinject_request_duration");
        k9::assert_equal!(req.label_names, Vec::<String>::new());
        k9::assert_equal!(req.buckets, request_duration_buckets());

        for name in [
            "httpinject_read_body_duration",
            "httpinject_parse_duration",
            "httpinject_dispatch_wait_duration",
            "httpinject_mime_build_duration",
        ] {
            let m = find(name);
            k9::assert_equal!(m.label_names, Vec::<String>::new());
            k9::assert_equal!(m.buckets, stage_duration_buckets());
        }

        for name in ["httpinject_compile_duration", "httpinject_render_duration"] {
            let m = find(name);
            k9::assert_equal!(m.label_names, vec!["dialect".to_string()]);
            k9::assert_equal!(m.buckets, stage_duration_buckets());
        }
    }

    #[tokio::test]
    async fn test_stage_metrics_observed_by_dialect() {
        for (schema_dialect, dialect) in [
            (TemplateDialectWithSchema::Jinja, TemplateDialect::Jinja),
            (
                TemplateDialectWithSchema::Handlebars,
                TemplateDialect::Handlebars,
            ),
            (TemplateDialectWithSchema::Static, TemplateDialect::Static),
        ] {
            let compile_before = compile_histogram(dialect).get_sample_count();
            let render_before = render_histogram(dialect).get_sample_count();
            let mime_before = HTTPINJECT_MIME_BUILD_DURATION.get_sample_count();

            let mut request = InjectV1Request {
                envelope_sender: "noreply@example.com".to_string(),
                recipients: vec![Recipient {
                    email: "user@example.com".to_string(),
                    name: Some("Tester".to_string()),
                    substitutions: HashMap::new(),
                    metadata: HashMap::new(),
                }],
                substitutions: HashMap::new(),
                content: Content::Builder {
                    text_body: Some("Hello {{ name }}".to_string()),
                    amp_html_body: None,
                    html_body: None,
                    subject: Some("Hi {{ name }}".to_string()),
                    from: None,
                    reply_to: None,
                    headers: Default::default(),
                    attachments: vec![],
                },
                deferred_spool: true,
                deferred_generation: false,
                trace_headers: Default::default(),
                template_dialect: schema_dialect,
            };

            request.normalize().unwrap();
            let compiled = request.compile().await.unwrap();
            let _ = compiled
                .expand_for_recip(&request.recipients[0], &request.substitutions)
                .unwrap();

            assert!(compile_histogram(dialect).get_sample_count() > compile_before);
            assert!(render_histogram(dialect).get_sample_count() > render_before);
            assert!(HTTPINJECT_MIME_BUILD_DURATION.get_sample_count() > mime_before);
        }
    }
}
