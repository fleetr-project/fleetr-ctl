//! CLI library behind 'fleetr ctl': apply, get, delete, logs, audit.
//!
//! Sans-IO: [`run`] takes parsed arguments, a [`Client`] and a file reader, and
//! returns the text to print. The `fleetr` binary owns stdin/stdout and the network.
//! Manifests are KCL files (`*.k`, evaluated against the generated `fleetr.k`
//! schema, see [`kcl`]) or JSON objects (or an array of them) in the canonical
//! resource form plus a top-level `kind` field. The server re-validates both.

pub mod client;
pub mod kcl;

pub use client::{Client, InProcess};
use fleetr_api::api::{Audit, Error as ApiError, Event, EventType};
use fleetr_api::types::Kind;
use serde_json::{json, Value};
use std::fmt;

#[derive(clap::Parser, Debug)]
#[command(name = "ctl", about = "Command-line client")]
pub struct Cli {
    /// Who is making the change (recorded in the audit log).
    // shortcut: the actor is self-declared; take it from the mTLS client
    // certificate once the HTTPS transport exists (fleetr-api#3).
    #[arg(long = "as", global = true, default_value = "anonymous")]
    pub actor: String,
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
        /// Manifest path ("-" for stdin, read as JSON).
        #[arg(short, long)]
        file: String,
        /// KCL option, readable with `option("NAME")` (repeatable).
        #[arg(short = 'D', value_name = "NAME=VALUE")]
        define: Vec<String>,
        /// Why (recorded in the audit log).
        #[arg(long)]
        reason: Option<String>,
    },
    /// Show one object, or all objects of a kind.
    Get {
        #[arg(value_parser = parse_kind)]
        kind: Kind,
        name: Option<String>,
        /// Read the state as of this revision (time travel).
        #[arg(long)]
        at_rev: Option<u64>,
    },
    /// Delete an object.
    Delete {
        #[arg(value_parser = parse_kind)]
        kind: Kind,
        name: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Show a Pod's container output.
    Logs { pod: String },
    /// Show who changed what and why.
    Audit {
        /// Only writes after this revision.
        #[arg(long)]
        from_rev: Option<u64>,
        /// Hide events whose reason is exactly this (repeatable), e.g. `lease`.
        #[arg(long = "exclude-reason", value_name = "REASON")]
        exclude_reason: Vec<String>,
    },
}

#[derive(Debug)]
pub enum Error {
    Api(ApiError),
    /// The manifest (or a file read) is unusable.
    Manifest(String),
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
                ApiError::MissingActor => write!(f, "an actor is required (--as)"),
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
                ApiError::Corrupt(m) => write!(f, "corrupt stored object: {m}"),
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
        "lease" | "leases" => Ok(Kind::Lease),
        "volume" | "volumes" | "vol" => Ok(Kind::Volume),
        "volumeclaim" | "volumeclaims" | "pvc" => Ok(Kind::VolumeClaim),
        _ => Err(format!(
            "unknown kind {s:?} (expected node, pod, deployment, lease, volume or volumeclaim)"
        )),
    }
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
    let audit = |reason: Option<String>| Audit::new(&cli.actor, reason.as_deref());
    match cli.command {
        Command::Apply {
            ref file,
            ref define,
            ref reason,
        } => {
            let text = read_file(file).map_err(|e| Error::Manifest(format!("{file}: {e}")))?;
            let items = if file.ends_with(".k") {
                kcl::eval(file, &text, define)?
            } else if !define.is_empty() {
                return Err(Error::Manifest(
                    "-D only applies to KCL (*.k) manifests".into(),
                ));
            } else {
                match serde_json::from_str(&text).map_err(|e| Error::Manifest(e.to_string()))? {
                    Value::Array(items) => items,
                    obj => vec![obj],
                }
            };
            apply(client, items, audit(reason.clone()))
        }
        Command::Get { kind, name, at_rev } => {
            let objs = match &name {
                Some(n) => vec![client.get(kind, n, at_rev)?],
                None => client.list(kind, at_rev)?,
            };
            Ok(match (cli.output, name) {
                (Output::Json, Some(_)) => pretty(&objs[0]),
                (Output::Json, None) => pretty(&Value::Array(objs)),
                (Output::Table, _) => object_table(kind, &objs),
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
        Command::Logs { ref pod } => client.logs(pod),
        Command::Audit {
            from_rev,
            ref exclude_reason,
        } => {
            let mut events = client.audit(from_rev)?;
            // Client-side filter; the API does not need to change for this.
            events.retain(|e| {
                e.audit
                    .reason
                    .as_deref()
                    .is_none_or(|r| !exclude_reason.iter().any(|x| x == r))
            });
            Ok(match cli.output {
                Output::Json => pretty(&Value::Array(events.iter().map(event_json).collect())),
                Output::Table => audit_table(&events),
            })
        }
    }
}

/// Create missing objects, update changed ones (keeping their server-set status).
fn apply(client: &mut dyn Client, items: Vec<Value>, audit: Audit) -> Result<String, Error> {
    // Only parse errors are atomic: they are found before the first write. A later write
    // can still be rejected by the server (validation, conflict), so earlier objects may
    // already be written; that case is reported through `Error::Partial`.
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
                // Kinds without a status (Lease) have none to keep.
                if let Some(status) = existing.get("status") {
                    obj["status"] = status.clone();
                }
                // The scheduler binds a Pod by setting spec.nodeName; a manifest that leaves
                // it unset must not unbind the Pod. A manifest naming a node overwrites it.
                if kind == Kind::Pod && obj["spec"]["nodeName"].is_null() {
                    obj["spec"]["nodeName"] = existing["spec"]["nodeName"].clone();
                }
                // A manifest without a resourceVersion overwrites the latest version.
                if obj["metadata"]["resourceVersion"] == 0 {
                    obj["metadata"]["resourceVersion"] =
                        existing["metadata"]["resourceVersion"].clone();
                }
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

fn object_table(kind: Kind, objs: &[Value]) -> String {
    let cols: &[(&str, &str)] = match kind {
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
    };
    let rows = objs
        .iter()
        .map(|o| cols.iter().map(|(_, p)| cell(o, p)).collect())
        .collect();
    table(&cols.iter().map(|(h, _)| *h).collect::<Vec<_>>(), rows)
}

fn event_type(e: &Event) -> &'static str {
    match e.event_type {
        EventType::Put => "put",
        EventType::Delete => "delete",
    }
}

fn event_json(e: &Event) -> Value {
    json!({
        "rev": e.rev,
        "type": event_type(e),
        "kind": kind_name(e.kind),
        "name": e.name,
        "actor": e.audit.actor,
        "reason": e.audit.reason,
    })
}

fn audit_table(events: &[Event]) -> String {
    let rows = events
        .iter()
        .map(|e| {
            vec![
                e.rev.to_string(),
                event_type(e).into(),
                format!("{}/{}", kind_name(e.kind), e.name),
                e.audit.actor.clone(),
                e.audit.reason.clone().unwrap_or_default(),
            ]
        })
        .collect();
    table(&["REV", "TYPE", "OBJECT", "ACTOR", "REASON"], rows)
}

/// Left-aligned columns separated by two spaces.
fn table(header: &[&str], rows: Vec<Vec<String>>) -> String {
    let mut width: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for row in &rows {
        for (w, c) in width.iter_mut().zip(row) {
            *w = (*w).max(c.len());
        }
    }
    let header = header.iter().map(|h| h.to_string()).collect();
    let mut out = String::new();
    for row in std::iter::once(header).chain(rows) {
        let line: Vec<_> = row
            .iter()
            .zip(&width)
            .map(|(c, w)| format!("{c:w$}"))
            .collect();
        out += line.join("  ").trim_end();
        out += "\n";
    }
    out
}

#[cfg(test)]
mod tests;
