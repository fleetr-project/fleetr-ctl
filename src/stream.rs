//! Streaming commands: `get -w` and `audit --follow`.
//!
//! Still sans-IO: [`stream`] never prints, sleeps or reads signals. The caller passes
//!
//! * `emit`, called once per output line (with its trailing newline); returning
//!   [`Flow::Stop`] ends the stream cleanly. The binary returns `Stop` when stdout is
//!   closed (SIGPIPE / `EPIPE`, e.g. `| head`), and flushes after each line.
//! * `idle`, called after every poll; the binary sleeps for the poll interval there and
//!   returns [`Flow::Stop`] once Ctrl-C was seen. Tests use it to drive writes between
//!   polls, so no sleeps or threads are involved.
//!
//! One-shot commands do not go through here: [`crate::run`] is unchanged and returns one
//! `String`. A stream is the initial state followed by every later change, resumed from the
//! revision of the initial read, so nothing is missed or repeated in between. If the cursor
//! is compacted away (the consumer fell behind), the stream ends with the `TooOld` error
//! naming the oldest readable revision; it never resyncs silently.

use crate::{audit_table, cell, object_table, Client};
use crate::{columns, event_json, event_type, kind_name, Cli, Command, Error, Output};
use fleetr_api::api::{Error as ApiError, Event};
use fleetr_api::types::Kind;
use serde_json::{json, Value};

/// Whether the stream should go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Stop,
}

/// True for the commands that must go through [`stream`] instead of [`crate::run`].
pub fn is_streaming(cli: &Cli) -> bool {
    matches!(
        cli.command,
        Command::Get { watch: true, .. } | Command::Audit { follow: true, .. }
    )
}

/// Run a streaming command until `emit` or `idle` says [`Flow::Stop`], or an error occurs.
pub fn stream(
    cli: Cli,
    client: &dyn Client,
    emit: &mut dyn FnMut(&str) -> Flow,
    idle: &mut dyn FnMut() -> Flow,
) -> Result<(), Error> {
    match cli.command {
        Command::Get {
            kind,
            ref name,
            watch: true,
            ..
        } => watch_objects(client, kind, name.as_deref(), cli.output, emit, idle),
        Command::Audit {
            from_rev,
            ref exclude_reason,
            follow: true,
        } => follow_audit(client, from_rev, exclude_reason, cli.output, emit, idle),
        _ => Err(Error::Manifest(
            "this command does not stream; use `run`".into(),
        )),
    }
}

/// Poll loop shared by both commands: `print` renders the events of one poll.
fn follow(
    client: &dyn Client,
    kind: Option<Kind>,
    mut cursor: u64,
    emit: &mut dyn FnMut(&str) -> Flow,
    idle: &mut dyn FnMut() -> Flow,
    mut keep: impl FnMut(&Event) -> bool,
    mut render: impl FnMut(&Event) -> String,
) -> Result<(), Error> {
    loop {
        let (events, next) = client.events_after(kind, Some(cursor))?;
        cursor = next;
        for e in events.iter().filter(|e| keep(e)) {
            if emit(&render(e)) == Flow::Stop {
                return Ok(());
            }
        }
        if idle() == Flow::Stop {
            return Ok(());
        }
    }
}

fn watch_objects(
    client: &dyn Client,
    kind: Kind,
    name: Option<&str>,
    output: Output,
    emit: &mut dyn FnMut(&str) -> Flow,
    idle: &mut dyn FnMut() -> Flow,
) -> Result<(), Error> {
    let (mut objs, rev) = client.list_with_rev(kind)?;
    if let Some(n) = name {
        objs.retain(|o| o["metadata"]["name"] == n);
        if objs.is_empty() {
            return Err(Error::Api(ApiError::NotFound));
        }
    }
    match output {
        Output::Table => {
            if emit(&object_table(kind, &objs)) == Flow::Stop {
                return Ok(());
            }
        }
        Output::Json => {
            for o in &objs {
                let line = json!({
                    "type": "snapshot",
                    "rev": o["metadata"]["resourceVersion"],
                    "kind": kind_name(kind),
                    "name": o["metadata"]["name"],
                    "object": o,
                });
                if emit(&jsonl(&line)) == Flow::Stop {
                    return Ok(());
                }
            }
        }
    }
    follow(
        client,
        Some(kind),
        rev,
        emit,
        idle,
        |e| name.is_none_or(|n| e.name == n),
        |e| match output {
            Output::Table => change_line(kind, e),
            Output::Json => jsonl(&json!({
                "type": event_type(e),
                "rev": e.rev,
                "kind": kind_name(e.kind),
                "name": e.name,
                "object": event_object(e),
            })),
        },
    )
}

/// The event's object as JSON (`null` for deletes; the API guarantees valid JSON).
fn event_object(e: &Event) -> Option<Value> {
    e.object
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
}

/// `rev 7 put pod/web-1 PHASE=Running READY=true NODE=n1` / `rev 8 delete pod/web-1`.
fn change_line(kind: Kind, e: &Event) -> String {
    let mut line = format!(
        "rev {} {} {}/{}",
        e.rev,
        event_type(e),
        kind_name(kind),
        e.name
    );
    if let Some(obj) = event_object(e) {
        let obj = &obj;
        for (head, pointer) in columns(kind) {
            if !matches!(*head, "NAME" | "REV") {
                line += &format!(" {head}={}", cell(obj, pointer));
            }
        }
    }
    line + "\n"
}

fn follow_audit(
    client: &dyn Client,
    from_rev: Option<u64>,
    exclude_reason: &[String],
    output: Output,
    emit: &mut dyn FnMut(&str) -> Flow,
    idle: &mut dyn FnMut() -> Flow,
) -> Result<(), Error> {
    let keep = |e: &Event| {
        e.audit
            .reason
            .as_deref()
            .is_none_or(|r| !exclude_reason.iter().any(|x| x == r))
    };
    // The cursor comes from the same read as the first batch, so no event falls between.
    let (events, cursor) = client.events_after(None, from_rev)?;
    let events: Vec<Event> = events.into_iter().filter(|e| keep(e)).collect();
    let first = match output {
        Output::Table => audit_table(&events),
        Output::Json => events.iter().map(|e| jsonl(&event_json(e))).collect(),
    };
    if emit(&first) == Flow::Stop {
        return Ok(());
    }
    follow(client, None, cursor, emit, idle, keep, |e| match output {
        Output::Table => format!(
            "{}  {}  {}/{}  {}  {}\n",
            e.rev,
            event_type(e),
            kind_name(e.kind),
            e.name,
            e.audit.actor,
            e.audit.reason.as_deref().unwrap_or_default()
        )
        .replace("  \n", "\n"),
        Output::Json => jsonl(&event_json(e)),
    })
}

fn jsonl(v: &Value) -> String {
    v.to_string() + "\n"
}
