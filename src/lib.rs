//! CLI library behind 'fleetr ctl': apply, get, delete, logs, audit, describe, top.
//!
//! Sans-IO: [`run`] takes parsed arguments, a [`Client`] and a file reader, and
//! returns the text to print. The `fleetr` binary owns stdin/stdout and the network.
//! The one exception is KCL evaluation (see [`kcl`]): the evaluator reads sibling
//! packages imported beside a manifest from disk and materialises the generated
//! schema package in a cache directory (and, for an un-imported manifest
//! importing siblings, a temporary package directory linking them).
//! Manifests are KCL files (`*.k`, evaluated against the generated `fleetr.k`
//! schema, see [`kcl`]; several `-f` files evaluate as one program, a file
//! may `import fleetr` instead of using the schema names unqualified, and
//! either form may import sibling packages beside the manifest) or one
//! JSON object (or an array of them) in the canonical resource form plus a
//! top-level `kind` field. The server re-validates both.

pub mod client;
pub mod config;
pub mod kcl;
mod stream;

pub use client::{Client, InProcess};
use fleetr_api::api::{Audit, Error as ApiError, Event, EventType};
use fleetr_api::http::{LogQuery, MetricsQuery, MetricsReport};
use fleetr_api::types::Kind;
use serde_json::{json, Value};
use std::fmt;
pub use stream::{is_streaming, stream, Flow};

#[derive(clap::Parser, Debug)]
#[command(
    name = "ctl",
    about = "Command-line client",
    after_long_help = "Connection settings (server, credentials, identity) resolve per field, highest first:\n  1. explicit flags (--server, --creds, --identity)\n  2. environment: FLEETR_SERVER (comma-separated), FLEETR_CREDS, FLEETR_IDENTITY, FLEETR_CONTEXT, FLEETR_CONFIG\n  3. the selected context of the config file\n  4. built-in defaults (identity `admin`)\n\nThe config file is TOML at $XDG_CONFIG_HOME/fleetr/config.toml (else ~/.config/fleetr/config.toml), or --config / FLEETR_CONFIG. It holds paths and addresses only, never secrets. The context is --context, else FLEETR_CONTEXT, else `current-context` in the file. The audit actor of a write is the certificate identity (`--identity`): the server stamps it from the mTLS client certificate, so there is no self-declared actor flag."
)]
pub struct Cli {
    /// Who is making the change (recorded in the audit log): the certificate
    /// identity the caller acts as, set by the caller (see
    /// [`config::Settings::apply_to`]), never a user flag. The live server stamps
    /// the same identity from the mTLS client certificate and ignores any
    /// client-supplied actor, so a self-declared `--as` could only mislead
    /// (fleetr-project/fleetr#73). `None` records `anonymous` (in-process only).
    #[arg(skip)]
    pub actor: Option<String>,
    /// Named connection context from the config file (see `config`). Resolution is
    /// done by the caller with [`config::resolve`]; `run` does not read it.
    // Until the `fleetr` binary calls `config::resolve` (companion Issue in
    // fleetr-project/fleetr), `--context` and `--config` have no effect there.
    #[arg(long, global = true, value_name = "NAME")]
    pub context: Option<String>,
    /// Config file path (default: `$XDG_CONFIG_HOME/fleetr/config.toml`).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<String>,
    /// Output format.
    #[arg(short, long, global = true, value_enum, default_value_t = Output::Table)]
    pub output: Output,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    Table,
    Json,
}

#[derive(clap::Subcommand, Debug)]
pub enum Command {
    /// Create or update the objects in a manifest (KCL `*.k`, otherwise JSON).
    Apply {
        /// Manifest path ("-" for stdin, read as JSON). Repeat `-f` to
        /// evaluate several KCL (`*.k`) files as one manifest.
        #[arg(short, long, required = true)]
        file: Vec<String>,
        /// KCL option, readable with `option("NAME")` (repeatable).
        #[arg(short = 'D', value_name = "NAME=VALUE")]
        define: Vec<String>,
        /// Why (recorded in the audit log).
        #[arg(long)]
        reason: Option<String>,
        /// Show what would be created, updated or left unchanged, with a field-level diff
        /// for updates, and write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Check a manifest (KCL `*.k`, otherwise JSON) without a cluster or credentials.
    ///
    /// Evaluates the manifest and applies the client-side checks `apply` makes before
    /// writing (known kind, known fields, the resource's own validation rules), then
    /// prints one `kind/name ok` line per object. Every invalid object is reported.
    /// This checks the manifest only: rules that need the cluster (cross-object
    /// checks, admission, conflicts) are still enforced by the server at `apply`.
    Validate {
        /// Manifest path ("-" for stdin, read as JSON). Repeat `-f` to
        /// evaluate several KCL (`*.k`) files as one manifest.
        #[arg(short, long, required = true)]
        file: Vec<String>,
        /// KCL option, readable with `option("NAME")` (repeatable).
        #[arg(short = 'D', value_name = "NAME=VALUE")]
        define: Vec<String>,
    },
    /// Print the canonical objects a manifest produces, without a cluster or credentials.
    ///
    /// Prints the objects exactly as `apply` would send them (defaults filled, `kind`
    /// included) as one JSON array with sorted keys, so the output can be diffed in CI
    /// and fed back to `apply -f -`. `-o` has no effect: the output is always JSON.
    /// Runs the same checks as `validate` first, and fails the same way. Manifest-side only: the server still validates at `apply`.
    Render {
        /// Manifest path ("-" for stdin, read as JSON). Repeat `-f` to
        /// evaluate several KCL (`*.k`) files as one manifest.
        #[arg(short, long, required = true)]
        file: Vec<String>,
        /// KCL option, readable with `option("NAME")` (repeatable).
        #[arg(short = 'D', value_name = "NAME=VALUE")]
        define: Vec<String>,
    },
    /// Show one object, or all objects of a kind.
    Get {
        #[arg(value_parser = parse_kind)]
        kind: Kind,
        name: Option<String>,
        /// Read the state as of this revision (time travel).
        #[arg(long, conflicts_with = "at_time")]
        at_rev: Option<u64>,
        /// Read the state as of this wall-clock time: RFC 3339 (`2026-12-14T03:00:00Z`,
        /// `...+09:00`) or epoch milliseconds.
        #[arg(long, value_name = "TIME", value_parser = parse_time)]
        at_time: Option<u64>,
        /// After the current state, keep printing every change (one line each, tagged
        /// with its revision) until interrupted. `-o json` prints JSON lines.
        #[arg(short = 'w', long, conflicts_with_all = ["at_rev", "at_time"])]
        watch: bool,
    },
    /// Delete an object.
    Delete {
        #[arg(value_parser = parse_kind)]
        kind: Kind,
        name: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Set a Deployment's replica count (`scale deployment/web --replicas 3`; the
    /// `deployment web` form works too). Only Deployments can be scaled; 0 is allowed.
    Scale {
        /// `deployment/<name>`, or the kind alone when the name follows.
        target: String,
        /// The name, when `target` is only the kind.
        name: Option<String>,
        #[arg(long, allow_negative_numbers = true)]
        replicas: i64,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Stop new Pods from being scheduled onto a node (running Pods are not evicted).
    Cordon {
        node: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Allow scheduling onto a node again.
    Uncordon {
        node: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Show one object with the audit history that led to its state.
    Describe {
        #[arg(value_parser = parse_kind)]
        kind: Kind,
        name: String,
        /// Show only the last N events.
        #[arg(long, value_name = "N", default_value_t = DEFAULT_DESCRIBE_EVENTS, conflicts_with = "all_events")]
        events: usize,
        /// Show every event instead of the last `--events`.
        #[arg(long)]
        all_events: bool,
        /// Hide events whose reason is exactly this (repeatable), e.g. `lease`.
        #[arg(long = "exclude-reason", value_name = "REASON")]
        exclude_reason: Vec<String>,
        /// After the current state, re-print the object and its history on every
        /// change (each re-print headed by the revision that caused it) until
        /// interrupted or the object is deleted. `-o json` prints JSON lines.
        #[arg(short = 'w', long)]
        watch: bool,
    },
    /// Show a Pod's container output. With `--since`/`--until`/`-l` this is a
    /// historical query over the stored logs (time range and label selector):
    /// it also answers for a deleted Pod, and prints nothing when nothing
    /// matches. Without them it is the live output, and `-f` follows it.
    Logs {
        pod: String,
        /// After the existing output, keep printing new output until interrupted.
        /// `-o json` prints one JSON object per line. Live only: cannot be
        /// combined with `--since`, `--until` or `-l`.
        #[arg(short = 'f', long, conflicts_with_all = ["since", "until", "selector"])]
        follow: bool,
        /// Show only the last N lines of the output (N >= 1). With `-f` this
        /// trims the initial snapshot (and any resync re-show); lines arriving
        /// after that print as they come.
        #[arg(long, value_name = "N")]
        tail: Option<usize>,
        /// Stored logs at or after this time: RFC 3339
        /// (`2026-12-14T03:00:00Z`, `...+09:00`) or epoch milliseconds.
        #[arg(long, value_name = "TIME", value_parser = parse_time)]
        since: Option<u64>,
        /// Stored logs at or before this time (same formats as `--since`).
        #[arg(long, value_name = "TIME", value_parser = parse_time)]
        until: Option<u64>,
        /// Label selector pair `key=value` the stored logs must carry
        /// (repeatable; every pair must match).
        #[arg(short = 'l', long = "selector", value_name = "KEY=VALUE")]
        selector: Vec<String>,
    },
    /// Show current Pod or Node usage (CPU, memory) over a trailing window.
    /// Missing measurements render `-`, never 0; a stale sample is marked
    /// `STALE` with its age, and Nodes that could not be reached are listed
    /// as unavailable after the table.
    Top {
        /// What to show (default: pods).
        #[arg(value_enum, default_value_t = TopTarget::Pods)]
        target: TopTarget,
        /// Trailing window in seconds (1..=3600).
        #[arg(long, value_name = "SECONDS", default_value_t = 60)]
        window: u64,
    },
    /// Show who changed what and why.
    Audit {
        /// Only writes after this revision.
        #[arg(long)]
        from_rev: Option<u64>,
        /// Hide events whose reason is exactly this (repeatable), e.g. `lease`.
        #[arg(long = "exclude-reason", value_name = "REASON")]
        exclude_reason: Vec<String>,
        /// After the existing events, keep printing new ones until interrupted.
        /// `-o json` prints JSON lines.
        #[arg(long)]
        follow: bool,
    },
    /// Inspect or switch the connection contexts in the config file. Runs offline:
    /// no server or credentials are needed. The file is `--config`, else
    /// `FLEETR_CONFIG`, else `$XDG_CONFIG_HOME/fleetr/config.toml` (the caller
    /// resolves the path into `--config`; see [`config::config_path`]).
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },
}

/// What `config` does.
#[derive(clap::Subcommand, Debug)]
pub enum ConfigCommand {
    /// Print the config file path, the current context and each context's
    /// server/creds/identity (known fields only, never secrets).
    View,
    /// Set `current-context` in the config file, preserving the rest of the file
    /// (comments included) byte-for-byte.
    UseContext {
        /// The context to switch to; must be defined in the file.
        name: String,
    },
}

/// What `top` lists.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopTarget {
    Pods,
    Nodes,
}

/// How many audit events `describe` shows unless told otherwise.
const DEFAULT_DESCRIBE_EVENTS: usize = 20;

#[derive(Debug)]
pub enum Error {
    Api(ApiError),
    /// The manifest (or a file read) is unusable.
    Manifest(String),
    /// The config file is unusable; the message already carries its `config:` prefix.
    Config(String),
    /// A write failed after earlier objects of the same `apply` were written.
    Partial {
        /// The result lines of the objects already written.
        written: String,
        cause: Box<Error>,
    },
}

impl From<ApiError> for Error {
    fn from(e: ApiError) -> Self {
        Error::Api(e)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Manifest(m) => write!(f, "manifest: {m}"),
            Error::Config(m) => write!(f, "{m}"),
            Error::Partial { written, cause } => write!(f, "{written}{cause}"),
            Error::Api(e) => match e {
                ApiError::NotFound => write!(f, "not found"),
                ApiError::AlreadyExists => write!(f, "already exists"),
                ApiError::Conflict { actual } => {
                    write!(f, "conflict: the object changed (resourceVersion is now {actual}); re-read and retry")
                }
                ApiError::Invalid(errs) => {
                    let errs: Vec<_> = errs.iter().map(ToString::to_string).collect();
                    write!(f, "invalid: {}", errs.join("; "))
                }
                ApiError::MissingActor => write!(f, "an actor is required (empty certificate identity)"),
                ApiError::TooOld { compacted } => {
                    write!(
                        f,
                        "revision compacted; the oldest readable revision is {compacted}"
                    )
                }
                ApiError::FutureRevision { current } => {
                    write!(
                        f,
                        "revision is in the future; the current revision is {current}"
                    )
                }
                ApiError::OutcomeUnknown => write!(
                    f,
                    "outcome unknown: the write may or may not have applied; re-read the object and retry if needed"
                ),
                ApiError::Expired => write!(
                    f,
                    "timed out: the write may or may not have applied; re-read the object and retry if needed"
                ),
                ApiError::Io(m) => write!(f, "io error: {m}"),
                ApiError::Corrupt(m) => write!(f, "corrupt stored object: {m}"),
                ApiError::Rejected(m) => write!(f, "rejected by the server: {m}"),
                // Already the stable `forbidden: identity ...` shape.
                ApiError::Forbidden(m) => write!(f, "{m}"),
            },
        }
    }
}

impl std::error::Error for Error {}

/// `node`, `nodes`, `Node`, ... -> [`Kind`].
pub fn parse_kind(s: &str) -> Result<Kind, String> {
    match s.to_ascii_lowercase().as_str() {
        "node" | "nodes" | "no" => Ok(Kind::Node),
        "pod" | "pods" | "po" => Ok(Kind::Pod),
        "deployment" | "deployments" | "deploy" => Ok(Kind::Deployment),
        "service" | "services" | "svc" => Ok(Kind::Service),
        "ingress" | "ingresses" | "ing" => Ok(Kind::Ingress),
        "lease" | "leases" => Ok(Kind::Lease),
        "volume" | "volumes" | "vol" => Ok(Kind::Volume),
        "volumeclaim" | "volumeclaims" | "pvc" => Ok(Kind::VolumeClaim),
        "role" | "roles" => Ok(Kind::Role),
        "binding" | "bindings" => Ok(Kind::Binding),
        _ => Err(format!(
            "unknown kind {s:?} (expected node, pod, deployment, service, ingress, lease, volume, volumeclaim, role or binding)"
        )),
    }
}

const TIME_FORMATS: &str = "expected RFC 3339 with an explicit offset (e.g. 2026-12-14T03:00:00Z or 2026-12-14T12:00:00+09:00) or epoch milliseconds";

/// `--at-time` value -> epoch milliseconds. A bare integer is epoch milliseconds; anything
/// else must be RFC 3339 with `Z` or a numeric offset (naive datetimes are rejected, never
/// guessed).
pub fn parse_time(s: &str) -> Result<u64, String> {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().map_err(|_| {
            format!("invalid time {s:?}: epoch milliseconds out of range; {TIME_FORMATS}")
        });
    }
    parse_rfc3339(s).ok_or_else(|| format!("invalid time {s:?}: {TIME_FORMATS}"))
}

/// Reject `--tail 0` before any client call, like the `top --window` range
/// check, so a typo never reaches the server as a different query.
pub(crate) fn check_tail(tail: Option<usize>) -> Result<(), Error> {
    if tail == Some(0) {
        return Err(Error::Manifest("--tail must be at least 1 (got 0)".into()));
    }
    Ok(())
}

/// The last `tail` lines of `text` (all of it when `tail` is `None` or covers
/// every line). A final partial line counts as a line, and the trailing-newline
/// shape is preserved: the result is always a suffix of `text`, so trimmed
/// output ends with a newline exactly when the fetched text did.
pub(crate) fn tail_lines(text: &str, tail: Option<usize>) -> &str {
    let Some(tail) = tail else { return text };
    if tail == 0 {
        return "";
    }
    let newlines = text.bytes().filter(|&b| b == b'\n').count();
    // A trailing newline terminates the last line instead of starting a new
    // one; without it, the partial final line is a line of its own.
    let lines = if text.is_empty() || text.ends_with('\n') {
        newlines
    } else {
        newlines + 1
    };
    if tail >= lines {
        return text;
    }
    // The kept lines start just after the (lines - tail)-th newline.
    let skip = lines - tail;
    match text.match_indices('\n').nth(skip - 1) {
        Some((i, _)) => &text[i + 1..],
        None => text,
    }
}

/// `--since`/`--until`/`-l` values -> the historical [`LogQuery`], rejecting
/// a malformed selector, a repeated key, and an inverted window before any
/// client call, so a typo never reaches the server as a different query.
fn log_query(
    since: Option<u64>,
    until: Option<u64>,
    selector: &[String],
) -> Result<LogQuery, Error> {
    let mut labels = std::collections::BTreeMap::new();
    for pair in selector {
        let (key, value) = pair.split_once('=').ok_or_else(|| {
            Error::Manifest(format!("invalid selector {pair:?}: expected key=value"))
        })?;
        if key.is_empty() {
            return Err(Error::Manifest(format!(
                "invalid selector {pair:?}: empty key"
            )));
        }
        if labels.insert(key.to_string(), value.to_string()).is_some() {
            return Err(Error::Manifest(format!(
                "invalid selector: key {key:?} given twice"
            )));
        }
    }
    let query = LogQuery {
        since_ms: since,
        until_ms: until,
        labels,
    };
    query.validate().map_err(|e| match e {
        fleetr_api::http::ClientError::BadRequest(m) => Error::Manifest(m),
        other => Error::Manifest(format!("{other:?}")),
    })?;
    Ok(query)
}

fn parse_rfc3339(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let d = b.get(from..from + len)?;
        d.iter()
            .all(u8::is_ascii_digit)
            .then(|| d.iter().fold(0i64, |a, c| a * 10 + i64::from(c - b'0')))
    };
    let sep = |i: usize, c: u8| b.get(i) == Some(&c);
    if !(sep(4, b'-')
        && sep(7, b'-')
        && (sep(10, b'T') || sep(10, b't'))
        && sep(13, b':')
        && sep(16, b':'))
    {
        return None;
    }
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (h, mi, sec) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    let mut i = 19;
    let mut millis = 0;
    if sep(i, b'.') {
        let start = i + 1;
        let mut end = start;
        while b.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end == start {
            return None;
        }
        // Sub-millisecond digits are truncated.
        for k in 0..3 {
            millis = millis * 10
                + b.get(start + k)
                    .filter(|_| start + k < end)
                    .map_or(0, |c| i64::from(c - b'0'));
        }
        i = end;
    }
    let offset_min = match b.get(i)? {
        b'Z' | b'z' if i + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if i + 6 == b.len() && sep(i + 3, b':') => {
            let (oh, om) = (num(i + 1, 2)?, num(i + 4, 2)?);
            if oh > 23 || om > 59 {
                return None;
            }
            let m = oh * 60 + om;
            if *sign == b'+' {
                m
            } else {
                -m
            }
        }
        _ => return None,
    };
    let dim = match mo {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        _ => return None,
    };
    if d < 1 || d > dim || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    // Days since 1970-01-01 (Howard Hinnant's civil-from-days inverse).
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset_min * 60;
    u64::try_from(secs * 1000 + millis).ok()
}

fn kind_name(kind: Kind) -> String {
    format!("{kind:?}").to_ascii_lowercase()
}

/// Execute one command; returns the text to print on success.
pub fn run(
    cli: Cli,
    client: &mut dyn Client,
    read_file: &mut dyn FnMut(&str) -> std::io::Result<String>,
) -> Result<String, Error> {
    let audit = |reason: Option<String>| {
        Audit::new(
            // No identity stated by the caller: in-process only, since the live
            // server stamps the certificate identity itself.
            cli.actor.as_deref().unwrap_or("anonymous"),
            reason.as_deref(),
        )
    };
    if is_offline(&cli) {
        // `run` has no file writer, so `config use-context` through here can view
        // but not switch; the binary calls `run_offline` with a real writer.
        return run_offline(&cli, read_file, &mut |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "writing the config file is not available through `run`; \
                 call `run_offline` with a writer",
            ))
        });
    }
    match cli.command {
        Command::Validate { .. } | Command::Render { .. } | Command::Config { .. } => {
            unreachable!("handled offline")
        }
        Command::Apply {
            ref file,
            ref define,
            ref reason,
            dry_run,
        } => {
            let items = load_manifest(file, define, read_file)?;
            if dry_run {
                return plan_apply(client, items, &audit(reason.clone()), cli.output);
            }
            apply(client, items, audit(reason.clone()))
        }
        Command::Get {
            kind,
            name,
            at_rev,
            at_time,
            watch,
        } => {
            if watch {
                return Err(streaming_only("get -w"));
            }
            // The time is resolved to a revision first, so everything below (and the
            // output) is identical to `--at-rev`; API errors are surfaced unchanged.
            let at_rev = match at_time {
                Some(ms) => Some(client.revision_at_time(ms)?),
                None => at_rev,
            };
            let objs = match &name {
                Some(n) => vec![client.get(kind, n, at_rev)?],
                None => client.list(kind, at_rev)?,
            };
            Ok(match (cli.output, name) {
                (Output::Json, Some(_)) => pretty(&objs[0]),
                (Output::Json, None) => pretty(&Value::Array(objs)),
                (Output::Table, _) => {
                    let mut out = object_table(kind, &objs);
                    // An opted-in Deployment no Service selects can never
                    // sleep (docs/scale-to-zero.md sections 2 and 6); say
                    // so instead of silently staying awake. Best effort:
                    // an identity that may not list Services still gets
                    // the table, just without the notes.
                    if kind == Kind::Deployment && objs.iter().any(opted_in) {
                        if let Ok(services) = client.list(Kind::Service, at_rev) {
                            for note in scale_to_zero_notes(&objs, &services) {
                                out += &note;
                                out += "\n";
                            }
                        }
                    }
                    out
                }
            })
        }
        Command::Delete {
            kind,
            ref name,
            ref reason,
        } => {
            client.delete(kind, name, audit(reason.clone()))?;
            Ok(format!("{}/{name} deleted\n", kind_name(kind)))
        }
        Command::Scale {
            ref target,
            ref name,
            replicas,
            ref reason,
        } => {
            let (kind, name) = scale_target(target, name.as_deref())?;
            if kind != Kind::Deployment {
                return Err(Error::Manifest(format!(
                    "cannot scale {}: only deployments can be scaled",
                    kind_name(kind)
                )));
            }
            if replicas < 0 {
                return Err(Error::Manifest(format!(
                    "--replicas must not be negative (got {replicas})"
                )));
            }
            let reason = reason.clone().unwrap_or_else(|| "scale".into());
            let changed = mutate_field(
                client,
                kind,
                &name,
                "/spec/replicas",
                json!(replicas),
                audit(Some(reason)),
            )?;
            Ok(if changed {
                format!("deployment/{name} scaled to {replicas}\n")
            } else {
                format!("deployment/{name} unchanged\n")
            })
        }
        Command::Cordon {
            ref node,
            ref reason,
        }
        | Command::Uncordon {
            ref node,
            ref reason,
        } => {
            let cordon = matches!(cli.command, Command::Cordon { .. });
            let (verb, past) = if cordon {
                ("cordon", "cordoned")
            } else {
                ("uncordon", "uncordoned")
            };
            let reason = reason.clone().unwrap_or_else(|| verb.into());
            let changed = mutate_field(
                client,
                Kind::Node,
                node,
                "/spec/unschedulable",
                json!(cordon),
                audit(Some(reason)),
            )?;
            Ok(if changed {
                format!("node/{node} {past}\n")
            } else {
                format!("node/{node} unchanged\n")
            })
        }
        Command::Describe {
            kind,
            ref name,
            events,
            all_events,
            ref exclude_reason,
            watch,
        } => {
            if watch {
                return Err(streaming_only("describe -w"));
            }
            let obj = match client.get(kind, name, None) {
                Ok(o) => Some(o),
                Err(Error::Api(ApiError::NotFound)) => None,
                Err(e) => return Err(e),
            };
            let mut history = client.audit(None)?;
            history.retain(|e| e.kind == Some(kind) && e.name == *name);
            // A gone object with no history is a plain NotFound; with history, the
            // history is the answer (that is when describe is most useful).
            if obj.is_none() && history.is_empty() {
                return Err(Error::Api(ApiError::NotFound));
            }
            Ok(describe_render(
                kind,
                name,
                obj.as_ref(),
                &history,
                events,
                all_events,
                exclude_reason,
                cli.output,
            ))
        }
        Command::Logs {
            ref pod,
            follow,
            tail,
            since,
            until,
            ref selector,
        } => {
            check_tail(tail)?;
            if follow {
                return Err(streaming_only("logs -f"));
            }
            // Trim the fetched text itself, so `-o json` (which wraps that
            // text) is trimmed the same way as the plain form.
            let text = client.logs(pod, &log_query(since, until, selector)?)?;
            Ok(tail_lines(&text, tail).to_string())
        }
        Command::Top { target, window } => {
            // Reject an out-of-range window before calling the client, so a
            // typo never reaches the server as a different query.
            if !(1..=3600).contains(&window) {
                return Err(Error::Manifest(format!(
                    "--window must be between 1 and 3600 seconds (got {window})"
                )));
            }
            let query = MetricsQuery {
                window_ms: window * 1000,
            };
            query.validate().map_err(|e| match e {
                fleetr_api::http::ClientError::BadRequest(m) => Error::Manifest(m),
                other => Error::Manifest(format!("{other:?}")),
            })?;
            let report = client.top(&query)?;
            Ok(match cli.output {
                Output::Json => pretty(
                    &serde_json::to_value(&report).expect("metrics report always serializes"),
                ),
                Output::Table => top_table(target, &report),
            })
        }
        Command::Audit {
            from_rev,
            ref exclude_reason,
            follow,
        } => {
            if follow {
                return Err(streaming_only("audit --follow"));
            }
            let mut events = client.audit(from_rev)?;
            // Client-side filter; the API does not need to change for this.
            drop_excluded(&mut events, exclude_reason);
            Ok(match cli.output {
                Output::Json => pretty(&Value::Array(events.iter().map(event_json).collect())),
                Output::Table => audit_table(&events),
            })
        }
    }
}

/// The events `describe` shows: `history` (oldest first, unfiltered) minus the
/// excluded reasons, capped to the last `events` unless `all_events`, plus how
/// many were omitted by the cap. Who deleted the object comes from the whole
/// history, before any filter or cap.
fn describe_shown<'a>(
    history: &'a [Event],
    events: usize,
    all_events: bool,
    exclude_reason: &[String],
) -> (Vec<&'a Event>, usize, Option<(u64, String)>) {
    let deleted = history
        .last()
        .filter(|e| e.event_type == EventType::Delete)
        .map(|e| (e.rev, e.audit.actor.clone()));
    let kept: Vec<&Event> = history
        .iter()
        .filter(|e| {
            e.audit
                .reason
                .as_deref()
                .is_none_or(|r| !exclude_reason.iter().any(|x| x == r))
        })
        .collect();
    let shown = if all_events {
        kept.len()
    } else {
        events.min(kept.len())
    };
    let omitted = kept.len() - shown;
    (kept[omitted..].to_vec(), omitted, deleted)
}

/// One `describe` print (table, or pretty JSON for the one-shot form), shared by
/// `run` and the `--watch` stream in [`crate::stream`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn describe_render(
    kind: Kind,
    name: &str,
    obj: Option<&Value>,
    history: &[Event],
    events: usize,
    all_events: bool,
    exclude_reason: &[String],
    output: Output,
) -> String {
    match output {
        Output::Json => pretty(&describe_value(
            kind,
            name,
            obj,
            history,
            events,
            all_events,
            exclude_reason,
        )),
        Output::Table => {
            let (shown, omitted, deleted) =
                describe_shown(history, events, all_events, exclude_reason);
            describe_table(kind, name, obj, deleted, &shown, omitted)
        }
    }
}

/// The JSON form of one `describe` print; the watch stream adds `type`/`rev`
/// and emits it as one line per print.
pub(crate) fn describe_value(
    kind: Kind,
    name: &str,
    obj: Option<&Value>,
    history: &[Event],
    events: usize,
    all_events: bool,
    exclude_reason: &[String],
) -> Value {
    let (shown, omitted, _) = describe_shown(history, events, all_events, exclude_reason);
    json!({
        "kind": kind_name(kind),
        "name": name,
        "found": obj.is_some(),
        "object": obj,
        "events": shown.iter().map(|e| event_json(e)).collect::<Vec<_>>(),
        "eventsOmitted": omitted,
    })
}

/// Remove events whose reason is exactly one of `exclude` (shared by `audit` and `describe`).
fn drop_excluded(events: &mut Vec<Event>, exclude: &[String]) {
    events.retain(|e| {
        e.audit
            .reason
            .as_deref()
            .is_none_or(|r| !exclude.iter().any(|x| x == r))
    });
}

fn streaming_only(what: &str) -> Error {
    Error::Manifest(format!(
        "`{what}` streams its output; call `stream` instead of `run` (see `is_streaming`)"
    ))
}

/// `deployment/web` or (`deployment`, `web`) -> (kind, name).
fn scale_target(target: &str, name: Option<&str>) -> Result<(Kind, String), Error> {
    let (kind, name) = match (target.split_once('/'), name) {
        (Some((k, n)), None) => (k, n),
        (None, Some(n)) => (target, n),
        _ => {
            return Err(Error::Manifest(
                "expected `deployment/<name>` or `deployment <name>`".into(),
            ))
        }
    };
    if name.is_empty() {
        return Err(Error::Manifest("the object name is empty".into()));
    }
    Ok((parse_kind(kind).map_err(Error::Manifest)?, name.to_string()))
}

/// Read-modify-write of one field. The object keeps its `resourceVersion`, so a concurrent
/// write surfaces as `Conflict` (no silent retry). Returns false, writing nothing, when the
/// field already has the value.
fn mutate_field(
    client: &mut dyn Client,
    kind: Kind,
    name: &str,
    pointer: &str,
    value: Value,
    audit: Audit,
) -> Result<bool, Error> {
    let mut obj = client.get(kind, name, None)?;
    let field = obj
        .pointer_mut(pointer)
        .ok_or_else(|| Error::Manifest(format!("{}/{name} has no {pointer}", kind_name(kind))))?;
    if *field == value {
        return Ok(false);
    }
    *field = value;
    client.update(kind, obj, audit)?;
    Ok(true)
}

/// Read and evaluate a manifest: KCL `*.k` files (several evaluate as one
/// program) with `-D` defines, otherwise one JSON object or an array of them.
/// Shared by `apply`, `validate` and `render`.
fn load_manifest(
    files: &[String],
    define: &[String],
    read_file: &mut dyn FnMut(&str) -> std::io::Result<String>,
) -> Result<Vec<Value>, Error> {
    if files.iter().all(|f| f.ends_with(".k")) {
        let mut texts = Vec::new();
        for file in files {
            texts.push(read_file(file).map_err(|e| Error::Manifest(format!("{file}: {e}")))?);
        }
        // The reader supplies the text; the real path travels with it so
        // sibling package imports resolve beside the manifest and error
        // locations name the files as given.
        let sources: Vec<(&std::path::Path, &str)> = files
            .iter()
            .map(|f| std::path::Path::new(f.as_str()))
            .zip(texts.iter().map(String::as_str))
            .collect();
        return kcl::eval_named_files(&sources, define);
    }
    if files.len() != 1 {
        return Err(Error::Manifest(
            "several -f files must all be KCL (*.k) manifests".into(),
        ));
    }
    if !define.is_empty() {
        return Err(Error::Manifest(
            "-D only applies to KCL (*.k) manifests".into(),
        ));
    }
    let file = &files[0];
    let text = read_file(file).map_err(|e| Error::Manifest(format!("{file}: {e}")))?;
    Ok(
        match serde_json::from_str(&text).map_err(|e| Error::Manifest(e.to_string()))? {
            Value::Array(items) => items,
            obj => vec![obj],
        },
    )
}

/// [`load_manifest`], but a manifest that yields no objects is an error (KCL already is;
/// this covers `[]` in JSON). `apply` keeps treating an empty JSON array as a no-op.
fn load_manifest_nonempty(
    files: &[String],
    define: &[String],
    read_file: &mut dyn FnMut(&str) -> std::io::Result<String>,
) -> Result<Vec<Value>, Error> {
    let items = load_manifest(files, define, read_file)?;
    if items.is_empty() {
        return Err(Error::Manifest(format!(
            "{}: the manifest has no objects",
            files.join(", ")
        )));
    }
    Ok(items)
}

/// True for commands that never need a server: the caller must not build a [`Client`]
/// (or look for credentials) for them and should call [`run_offline`] instead.
pub fn is_offline(cli: &Cli) -> bool {
    matches!(
        cli.command,
        Command::Validate { .. } | Command::Render { .. } | Command::Config { .. }
    )
}

/// Run `validate`, `render` or `config`. Takes no [`Client`], so it cannot touch the
/// network. `write_file` is only called by `config use-context`, with the config
/// path and its new full text. Any other command is an error.
///
/// For `config`, the caller resolves the config file path (see
/// [`config::config_path`]) into `cli.config` first; without one the command fails
/// asking for `--config`.
pub fn run_offline(
    cli: &Cli,
    read_file: &mut dyn FnMut(&str) -> std::io::Result<String>,
    write_file: &mut dyn FnMut(&str, &str) -> std::io::Result<()>,
) -> Result<String, Error> {
    match &cli.command {
        Command::Validate { file, define } => {
            let items = load_manifest_nonempty(file, define, read_file)?;
            validate_items(items)
        }
        Command::Render { file, define } => {
            let items = load_manifest_nonempty(file, define, read_file)?;
            // Same checks as `validate`, so a manifest it rejects never renders.
            validate_items(items.clone())?;
            let objs = parse_objects(items)?;
            let rendered: Vec<Value> = objs
                .into_iter()
                .map(|(kind, mut obj)| {
                    obj["kind"] = Value::String(format!("{kind:?}"));
                    obj
                })
                .collect();
            Ok(pretty(&Value::Array(rendered)))
        }
        Command::Config { action } => run_config(cli, action, read_file, write_file),
        _ => Err(Error::Manifest(
            "this command needs a server connection".into(),
        )),
    }
}

/// Run `config view` / `config use-context` against `cli.config`.
fn run_config(
    cli: &Cli,
    action: &ConfigCommand,
    read_file: &mut dyn FnMut(&str) -> std::io::Result<String>,
    write_file: &mut dyn FnMut(&str, &str) -> std::io::Result<()>,
) -> Result<String, Error> {
    let path = cli.config.as_deref().ok_or_else(|| {
        Error::Config(
            "config: no config file path known; pass --config PATH \
             (or set FLEETR_CONFIG / HOME so the default path can be derived)"
                .into(),
        )
    })?;
    let text = match read_file(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::Config(format!("config {path}: {e}"))),
    };
    match action {
        ConfigCommand::View => {
            config::view(path, text.as_deref()).map_err(|e| Error::Config(e.to_string()))
        }
        ConfigCommand::UseContext { name } => {
            let Some(text) = text else {
                return Err(Error::Config(format!(
                    "config: no config file at {path}; no contexts are defined, \
                     cannot switch to `{name}`"
                )));
            };
            // On error nothing is written, so the file stays unchanged.
            let new_text =
                config::use_context(&text, name).map_err(|e| Error::Config(e.to_string()))?;
            write_file(path, &new_text)
                .map_err(|e| Error::Config(format!("config {path}: {e}")))?;
            Ok(format!("current-context set to \"{name}\" in {path}\n"))
        }
    }
}

/// Check every object the way `apply --dry-run` does, but keep going after a failure so
/// one run reports all of them.
fn validate_items(items: Vec<Value>) -> Result<String, Error> {
    let mut out = String::new();
    let mut failures = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        let label = match (item.get("kind"), item.pointer("/metadata/name")) {
            (Some(Value::String(k)), Some(Value::String(n))) => {
                format!("{}/{n}", k.to_ascii_lowercase())
            }
            _ => format!("object {i}"),
        };
        let checked = parse_objects(vec![item]).and_then(|objs| {
            objs.iter()
                .try_for_each(|(kind, obj)| client::validate(*kind, obj))
        });
        match checked {
            Ok(()) => out += &format!("{label} ok\n"),
            Err(e) => failures.push(format!("{label}: {e}")),
        }
    }
    if failures.is_empty() {
        return Ok(out);
    }
    Err(Error::Manifest(format!(
        "{} invalid object(s):\n  {}",
        failures.len(),
        failures.join("\n  ")
    )))
}

/// Create missing objects, update changed ones (keeping their server-set status).
fn apply(client: &mut dyn Client, items: Vec<Value>, audit: Audit) -> Result<String, Error> {
    // Only parse errors are atomic: they are found before the first write. A later write
    // can still be rejected by the server (validation, conflict), so earlier objects may
    // already be written; that case is reported through `Error::Partial`.
    let objs = parse_objects(items)?;
    let mut out = String::new();
    for (kind, obj) in objs {
        match apply_one(client, kind, obj, &audit) {
            Ok(line) => out += &line,
            Err(e) if out.is_empty() => return Err(e),
            Err(e) => {
                return Err(Error::Partial {
                    written: out,
                    cause: Box::new(e),
                })
            }
        }
    }
    Ok(out)
}

/// Split each manifest object into its kind and the normalized object (shared by `apply`
/// and `apply --dry-run`, so both reject the same manifests the same way).
fn parse_objects(items: Vec<Value>) -> Result<Vec<(Kind, Value)>, Error> {
    let mut objs = Vec::new();
    for mut obj in items {
        let kind = match obj.as_object_mut().and_then(|o| o.remove("kind")) {
            Some(Value::String(k)) => parse_kind(&k).map_err(Error::Manifest)?,
            _ => {
                return Err(Error::Manifest(
                    "every object needs a string \"kind\"".into(),
                ))
            }
        };
        objs.push((kind, client::normalize(kind, obj)?));
    }
    Ok(objs)
}

/// Carry server-owned state of `existing` into the manifest object `obj`, so applying an
/// unchanged manifest is a no-op.
fn merge_existing(kind: Kind, obj: &mut Value, existing: &Value) {
    // Kinds without a status (Lease) have none to keep.
    if let Some(status) = existing.get("status") {
        obj["status"] = status.clone();
    }
    // The scheduler binds a Pod by setting spec.nodeName; a manifest that leaves
    // it unset must not unbind the Pod. A manifest naming a different node is rejected
    // by the server (spec.nodeName changes only through bind).
    if kind == Kind::Pod && obj["spec"]["nodeName"].is_null() {
        obj["spec"]["nodeName"] = existing["spec"]["nodeName"].clone();
    }
    // A manifest without a resourceVersion overwrites the latest version.
    if obj["metadata"]["resourceVersion"] == 0 {
        obj["metadata"]["resourceVersion"] = existing["metadata"]["resourceVersion"].clone();
    }
    // createRevision is server-owned (fleetr-project/fleetr-api#62): the stored
    // object carries it, a manifest normally does not, and writer values are
    // ignored, so carry the stored value or every re-apply looks like a change.
    obj["metadata"]["createRevision"] = existing["metadata"]["createRevision"].clone();
    // uid is likewise server-assigned (fleetr-project/fleetr-api#111): carry the
    // stored value so an unchanged manifest does not look like it clears the uid.
    obj["metadata"]["uid"] = existing["metadata"]["uid"].clone();
}

/// Write one object; returns its result line.
fn apply_one(
    client: &mut dyn Client,
    kind: Kind,
    mut obj: Value,
    audit: &Audit,
) -> Result<String, Error> {
    {
        let name = obj["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let verb = match client.get(kind, &name, None) {
            Err(Error::Api(ApiError::NotFound)) => {
                client.create(kind, obj, audit.clone())?;
                "created"
            }
            Err(e) => return Err(e),
            Ok(existing) => {
                merge_existing(kind, &mut obj, &existing);
                if obj == existing {
                    "unchanged"
                } else {
                    client.update(kind, obj, audit.clone())?;
                    "configured"
                }
            }
        };
        Ok(format!("{}/{name} {verb}\n", kind_name(kind)))
    }
}

/// One field-level difference between the stored object and the manifest's.
#[derive(Debug, PartialEq)]
struct Change {
    path: String,
    old: Option<Value>,
    new: Option<Value>,
}

/// Field-level diff (objects are walked key by key; arrays and scalars are compared
/// whole). Paths are JSON Pointers (RFC 6901): segments joined with `/`, `~` escaped
/// as `~0` and `/` as `~1`, so a map key that itself contains `.` or `/` (label keys
/// such as `app.kubernetes.io/name`) stays unambiguous.
fn diff(path: &str, old: Option<&Value>, new: Option<&Value>, out: &mut Vec<Change>) {
    match (old, new) {
        (Some(Value::Object(a)), Some(Value::Object(b))) => {
            let keys: std::collections::BTreeSet<_> = a.keys().chain(b.keys()).collect();
            for k in keys {
                // `~` first: escaping `/` first would double-escape its `~1`.
                let segment = k.replace('~', "~0").replace('/', "~1");
                diff(&format!("{path}/{segment}"), a.get(k), b.get(k), out);
            }
        }
        (a, b) if a == b => {}
        (a, b) => out.push(Change {
            path: path.to_string(),
            old: a.cloned(),
            new: b.cloned(),
        }),
    }
}

/// `apply --dry-run`: what `apply` would do, computed from reads only. Nothing is written,
/// so no revision is consumed and no audit row is added.
///
/// Unlike a real apply, which can fail midway with `Error::Partial`, a dry run reports the
/// first invalid object as a plain error, since nothing was written.
fn plan_apply(
    client: &mut dyn Client,
    items: Vec<Value>,
    audit: &Audit,
    output: Output,
) -> Result<String, Error> {
    // A real write is refused without an actor, so a dry run must be too; run
    // the server's own audit check so the rule cannot drift (fleetr-api#115).
    fleetr_api::api::check_audit(audit)?;
    let objs = parse_objects(items)?;
    // Validate everything first: a real apply rejects an invalid object at its write, and a
    // dry run must not report success for a manifest the server would refuse.
    for (kind, obj) in &objs {
        client::validate(*kind, obj)?;
    }
    // Objects named twice behave as in a real apply: the later one sees the earlier one.
    let mut planned: std::collections::BTreeMap<(String, String), Value> = Default::default();
    let mut rows = Vec::new();
    for (kind, mut obj) in objs {
        let name = obj["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let key = (kind_name(kind), name.clone());
        let existing = match planned.get(&key) {
            Some(v) => Some(v.clone()),
            None => match client.get(kind, &name, None) {
                Ok(v) => Some(v),
                Err(Error::Api(ApiError::NotFound)) => None,
                Err(e) => return Err(e),
            },
        };
        let (action, changes) = match existing {
            None => ("create", Vec::new()),
            Some(existing) => {
                merge_existing(kind, &mut obj, &existing);
                // Same outcome as the write: a stale resourceVersion is a conflict.
                if obj["metadata"]["resourceVersion"] != existing["metadata"]["resourceVersion"] {
                    return Err(Error::Api(ApiError::Conflict {
                        actual: existing["metadata"]["resourceVersion"]
                            .as_u64()
                            .unwrap_or_default(),
                    }));
                }
                // Checked after the conflict, as in `Api::update`: a stale write is a
                // conflict even when it also changes an immutable field. Without this a
                // dry run would promise an update the real apply rejects (for example a
                // manifest naming a different node for a bound Pod).
                client::validate_update(kind, &obj, &existing)?;
                let mut changes = Vec::new();
                diff("", Some(&existing), Some(&obj), &mut changes);
                (
                    if changes.is_empty() {
                        "unchanged"
                    } else {
                        "update"
                    },
                    changes,
                )
            }
        };
        planned.insert(key, obj);
        rows.push((kind, name, action, changes));
    }
    Ok(match output {
        Output::Json => pretty(&Value::Array(
            rows.iter()
                .map(|(kind, name, action, changes)| {
                    json!({
                        "kind": kind_name(*kind),
                        "name": name,
                        "action": action,
                        "changes": changes.iter().map(|c| json!({
                            "path": c.path, "old": c.old, "new": c.new,
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect(),
        )),
        Output::Table => {
            let mut out = String::new();
            for (kind, name, action, changes) in &rows {
                let what = match *action {
                    "create" => "would be created",
                    "update" => "would be updated",
                    _ => "unchanged",
                };
                out += &format!("{}/{name} {what}\n", kind_name(*kind));
                for c in changes {
                    let show = |v: &Value| v.to_string();
                    out += &match (&c.old, &c.new) {
                        (Some(a), Some(b)) => format!("  {}: {} -> {}\n", c.path, show(a), show(b)),
                        (None, Some(b)) => format!("  {}: (added) {}\n", c.path, show(b)),
                        (Some(a), None) => format!("  {}: {} (removed)\n", c.path, show(a)),
                        (None, None) => continue,
                    };
                }
            }
            out
        }
    })
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).expect("JSON values always serialize") + "\n"
}

fn cell(v: &Value, pointer: &str) -> String {
    match v.pointer(pointer) {
        None | Some(Value::Null) => "<none>".into(),
        Some(Value::String(s)) => s.clone(),
        Some(x) => x.to_string(),
    }
}

/// Table columns (header, JSON pointer) shown for each kind.
fn columns(kind: Kind) -> &'static [(&'static str, &'static str)] {
    match kind {
        Kind::Node => &[
            ("NAME", "/metadata/name"),
            ("READY", "/status/ready"),
            ("CPU", "/spec/capacity/cpuMillis"),
            ("MEMORY", "/spec/capacity/memoryBytes"),
            ("REV", "/metadata/resourceVersion"),
        ],
        Kind::Pod => &[
            ("NAME", "/metadata/name"),
            ("PHASE", "/status/phase"),
            ("READY", "/status/ready"),
            ("NODE", "/spec/nodeName"),
            ("REV", "/metadata/resourceVersion"),
        ],
        Kind::Deployment => &[
            ("NAME", "/metadata/name"),
            ("REPLICAS", "/spec/replicas"),
            ("READY", "/status/readyReplicas"),
            // Computed, not a JSON pointer: see `deployment_state`.
            ("STATE", ""),
            ("REV", "/metadata/resourceVersion"),
        ],
        Kind::Service => &[
            ("NAME", "/metadata/name"),
            ("CLUSTER-IP", "/status/clusterIp"),
            ("REV", "/metadata/resourceVersion"),
        ],
        Kind::Ingress => &[
            ("NAME", "/metadata/name"),
            ("REV", "/metadata/resourceVersion"),
        ],
        Kind::Lease => &[
            ("NAME", "/metadata/name"),
            ("RENEW-TIME-MS", "/spec/renewTimeMs"),
        ],
        Kind::Volume => &[
            ("NAME", "/metadata/name"),
            ("SIZE-BYTES", "/spec/sizeBytes"),
            ("REPLICAS", "/spec/replicas"),
            ("ACCESS-MODE", "/spec/accessMode"),
            ("REV", "/metadata/resourceVersion"),
        ],
        Kind::VolumeClaim => &[
            ("NAME", "/metadata/name"),
            ("SIZE-BYTES", "/spec/sizeBytes"),
            ("ACCESS-MODE", "/spec/accessMode"),
            ("VOLUME", "/spec/volumeName"),
            ("REV", "/metadata/resourceVersion"),
        ],
        Kind::Role => &[
            ("NAME", "/metadata/name"),
            ("REV", "/metadata/resourceVersion"),
        ],
        Kind::Binding => &[
            ("NAME", "/metadata/name"),
            ("SUBJECT", "/spec/subject"),
            ("REV", "/metadata/resourceVersion"),
        ],
    }
}

fn object_table(kind: Kind, objs: &[Value]) -> String {
    let cols = columns(kind);
    let rows = objs
        .iter()
        .map(|o| cols.iter().map(|(h, p)| column_cell(h, p, o)).collect())
        .collect();
    table(&cols.iter().map(|(h, _)| *h).collect::<Vec<_>>(), rows)
}

/// One table/watch cell: the JSON pointer's value, except the
/// computed Deployment STATE column (empty pointer).
pub(crate) fn column_cell(head: &str, pointer: &str, o: &Value) -> String {
    if head == "STATE" {
        deployment_state(o)
    } else {
        cell(o, pointer)
    }
}

/// Whether a Deployment JSON object opted in to scale-to-zero. The
/// field serializes as `null` when absent, so presence is not enough.
fn opted_in(o: &Value) -> bool {
    o.pointer("/spec/scaleToZero").is_some_and(|v| !v.is_null())
}

/// The scale-to-zero state of a Deployment for the STATE column
/// (docs/scale-to-zero.md section 6): `ASLEEP` distinguishes a
/// Deployment sleeping at 0/0 from a broken one at 0/0, and the idle
/// window rides along so the operator sees when it would sleep.
fn deployment_state(o: &Value) -> String {
    let Some(idle) = o.pointer("/spec/scaleToZero/idleAfterSeconds") else {
        return "-".into();
    };
    let state = if o.pointer("/status/scaledToZero") == Some(&Value::Bool(true)) {
        "ASLEEP"
    } else {
        "AWAKE"
    };
    format!("{state} (idle {idle}s)")
}

/// One note per opted-in Deployment that can never sleep because no
/// Service selector is a subset of its template labels: nothing could
/// wake it, so it stays awake (docs/scale-to-zero.md section 2).
fn scale_to_zero_notes(deployments: &[Value], services: &[Value]) -> Vec<String> {
    deployments
        .iter()
        .filter(|d| opted_in(d))
        .filter(|d| {
            let labels = d.pointer("/spec/template/labels");
            !services.iter().any(|svc| {
                svc.pointer("/spec/selector")
                    .and_then(Value::as_object)
                    .is_some_and(|selector| {
                        selector
                            .iter()
                            .all(|(k, v)| labels.and_then(|l| l.get(k)) == Some(v))
                    })
            })
        })
        .map(|d| {
            format!(
                "deployment/{}: scaleToZero is set but no Service selects it; \
                 it will never sleep",
                cell(d, "/metadata/name")
            )
        })
        .collect()
}

pub(crate) fn event_type(e: &Event) -> &'static str {
    match e.event_type {
        EventType::Put => "put",
        EventType::Delete => "delete",
        EventType::Denied => "denied",
    }
}

/// One-line summary of a denial event for the audit REASON column
/// (fleetr#139): what was refused, why, the coalesced count, and the
/// policy revision that decided.
pub(crate) fn denial_summary(e: &Event) -> Option<String> {
    let d = e.denial.as_ref()?;
    let target = match (&d.kind, &d.name) {
        (Some(kind), Some(name)) => format!(" {kind}/{name}"),
        (Some(kind), None) => format!(" {kind}"),
        _ => String::new(),
    };
    let count = if d.count > 1 {
        format!(" x{}", d.count)
    } else {
        String::new()
    };
    let policy = match d.policy_revision {
        Some(rev) => format!(", policy rev {rev}"),
        None => String::new(),
    };
    Some(format!(
        "denied {}{target} ({}){count}{policy}",
        d.verb, d.reason
    ))
}

fn event_json(e: &Event) -> Value {
    let mut v = json!({
        "rev": e.rev,
        "type": event_type(e),
        "kind": e.kind.map(kind_name),
        "name": e.name,
        "actor": e.audit.actor,
        "reason": e.audit.reason,
    });
    if let Some(d) = &e.denial {
        v["denial"] = json!({
            "verb": d.verb,
            "kind": d.kind,
            "name": d.name,
            "reason": d.reason,
            "policyRevision": d.policy_revision,
            "count": d.count,
        });
    }
    v
}

/// `describe` as text: header, the kind's table columns (minus name and revision, which the
/// header carries) one per line, then the events oldest-first.
fn describe_table(
    kind: Kind,
    name: &str,
    obj: Option<&Value>,
    deleted: Option<(u64, String)>,
    events: &[&Event],
    omitted: usize,
) -> String {
    let id = format!("{}/{name}", kind_name(kind));
    let mut out = match obj {
        Some(o) => format!(
            "{id}  (resourceVersion {})\n",
            cell(o, "/metadata/resourceVersion")
        ),
        None => match deleted {
            Some((rev, actor)) => {
                format!("{id}  (deleted at revision {rev} by {actor}; showing history)\n")
            }
            None => format!("{id}  (not found; showing history)\n"),
        },
    };
    if let Some(o) = obj {
        for (head, ptr) in columns(kind) {
            if !matches!(*ptr, "/metadata/name" | "/metadata/resourceVersion") {
                out += &format!("{head}: {}\n", cell(o, ptr));
            }
        }
    }
    out += "Events:\n";
    if omitted > 0 {
        out += &format!("  ({omitted} older events not shown; use --events N or --all-events)\n");
    }
    if events.is_empty() && omitted == 0 {
        out += "  <none> (no audit history: written before auditing, compacted, or filtered out)\n";
        return out;
    }
    let rows = events
        .iter()
        .map(|e| {
            vec![
                e.rev.to_string(),
                event_type(e).into(),
                e.audit.actor.clone(),
                denial_summary(e)
                    .or_else(|| e.audit.reason.clone())
                    .unwrap_or_default(),
            ]
        })
        .collect();
    for line in table(&["REV", "TYPE", "ACTOR", "REASON"], rows).lines() {
        out += &format!("  {line}\n");
    }
    out
}

const AUDIT_HEADER: [&str; 5] = ["REV", "TYPE", "OBJECT", "ACTOR", "REASON"];

fn audit_row(e: &Event) -> Vec<String> {
    vec![
        e.rev.to_string(),
        event_type(e).into(),
        match e.kind {
            Some(kind) if !e.name.is_empty() => format!("{}/{}", kind_name(kind), e.name),
            Some(kind) => kind_name(kind).to_string(),
            None => "-".to_string(),
        },
        e.audit.actor.clone(),
        denial_summary(e)
            .or_else(|| e.audit.reason.clone())
            .unwrap_or_default(),
    ]
}

/// One `top` table plus the unavailable Nodes, listed after it so a
/// partial report never looks complete.
fn top_table(target: TopTarget, report: &MetricsReport) -> String {
    let mut out = match target {
        TopTarget::Pods => {
            let mut pods: Vec<_> = report.pods.iter().collect();
            // Highest CPU first; a missing measurement sorts last, never as
            // zero. Name breaks ties so the order is deterministic.
            pods.sort_by(|a, b| {
                let key = |p: &&fleetr_api::http::PodUsage| p.cpu_millis.filter(|v| v.is_finite());
                match (key(a), key(b)) {
                    (Some(x), Some(y)) => y
                        .partial_cmp(&x)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.pod.cmp(&b.pod)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => a.pod.cmp(&b.pod),
                }
            });
            let rows = pods
                .iter()
                .map(|p| {
                    vec![
                        p.pod.clone(),
                        p.node.clone(),
                        fmt_num(p.cpu_millis),
                        fmt_mem(p.memory_bytes),
                        fmt_mem(p.memory_mean_bytes),
                        fmt_num(p.restarts),
                        fmt_age(p.sample_age_ms, p.stale),
                    ]
                })
                .collect();
            table(
                &[
                    "POD",
                    "NODE",
                    "CPU(m)",
                    "MEMORY",
                    "MEMORY-MEAN",
                    "RESTARTS",
                    "AGE",
                ],
                rows,
            )
        }
        TopTarget::Nodes => {
            let mut nodes: Vec<_> = report.nodes.iter().collect();
            nodes.sort_by(|a, b| a.node.cmp(&b.node));
            let rows = nodes
                .iter()
                .map(|n| {
                    vec![
                        n.node.clone(),
                        fmt_num(n.cpu_capacity_millis),
                        fmt_mem(n.memory_bytes),
                        fmt_mem(n.memory_capacity_bytes),
                        fmt_num(n.pods_running),
                        fmt_age(n.sample_age_ms, n.stale),
                    ]
                })
                .collect();
            table(
                &[
                    "NODE",
                    "CPU-CAPACITY(m)",
                    "MEMORY",
                    "MEMORY-CAPACITY",
                    "PODS",
                    "AGE",
                ],
                rows,
            )
        }
    };
    for node in &report.unavailable {
        out += &format!("unavailable: {node}\n");
    }
    out
}

/// A measurement, or `-` when it was not reported (never a fabricated 0).
fn fmt_num(v: Option<f64>) -> String {
    match v {
        Some(v) if v.is_finite() => {
            if v.fract() == 0.0 {
                format!("{v:.0}")
            } else {
                format!("{v:.1}")
            }
        }
        _ => "-".into(),
    }
}

/// Memory bytes humanized in binary units (Ki/Mi/Gi/Ti), or `-` when not
/// reported.
fn fmt_mem(v: Option<f64>) -> String {
    let Some(v) = v.filter(|v| v.is_finite() && *v >= 0.0) else {
        return "-".into();
    };
    const UNITS: [&str; 5] = ["B", "Ki", "Mi", "Gi", "Ti"];
    let mut value = v;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let text = format!("{value:.1}");
    format!(
        "{}{}",
        text.strip_suffix(".0").unwrap_or(&text),
        UNITS[unit]
    )
}

/// Sample age humanized (s/m/h). A stale sample is marked `STALE` with its
/// age so it is never read as current; a missing age is `-`.
fn fmt_age(age_ms: Option<u64>, stale: bool) -> String {
    let age = match age_ms {
        Some(ms) => {
            let secs = ms / 1000;
            if secs < 60 {
                format!("{secs}s")
            } else if secs < 3600 {
                format!("{}m", secs / 60)
            } else {
                format!("{}h", secs / 3600)
            }
        }
        None => "-".into(),
    };
    if stale {
        format!("STALE {age}")
    } else {
        age
    }
}

fn audit_table(events: &[Event]) -> String {
    let rows = events.iter().map(audit_row).collect();
    table(&AUDIT_HEADER, rows)
}

/// Column widths of the audit table for `events` (header included), so
/// `audit --follow` can format streamed rows with the same widths as the
/// initial batch instead of narrower fixed spacing.
pub(crate) fn audit_widths(events: &[Event]) -> Vec<usize> {
    let rows: Vec<Vec<String>> = events.iter().map(audit_row).collect();
    column_widths(&AUDIT_HEADER, &rows)
}

/// One streamed audit row at the established `widths`. A cell longer than its
/// column widens that column for this and later rows (rows already printed
/// cannot move), so the common case stays aligned with the initial batch.
pub(crate) fn audit_line(e: &Event, widths: &mut [usize]) -> String {
    let row = audit_row(e);
    for (w, c) in widths.iter_mut().zip(&row) {
        *w = (*w).max(c.len());
    }
    format_row(&row, widths)
}

/// Left-aligned columns separated by two spaces.
fn table(header: &[&str], rows: Vec<Vec<String>>) -> String {
    let width = column_widths(header, &rows);
    let header = header.iter().map(|h| h.to_string()).collect();
    let mut out = String::new();
    for row in std::iter::once(header).chain(rows) {
        out += &format_row(&row, &width);
    }
    out
}

fn column_widths(header: &[&str], rows: &[Vec<String>]) -> Vec<usize> {
    let mut width: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for row in rows {
        for (w, c) in width.iter_mut().zip(row) {
            *w = (*w).max(c.len());
        }
    }
    width
}

fn format_row(row: &[String], width: &[usize]) -> String {
    let line: Vec<_> = row
        .iter()
        .zip(width)
        .map(|(c, w)| format!("{c:w$}"))
        .collect();
    line.join("  ").trim_end().to_string() + "\n"
}

#[cfg(test)]
mod tests;
