//! The API surface `ctl` talks to, as a trait over JSON objects, plus an in-process
//! implementation on top of [`fleetr_api::api::Api`] (used by tests and later by
//! `fleetr dev`). A network client implements the same trait later.

use crate::Error;
use fleetr_api::api::{Api, Audit, Event, Resource};
use fleetr_api::http::{LogQuery, MetricsQuery, MetricsReport};
use fleetr_api::types::{
    Binding, Deployment, Ingress, Kind, Lease, Node, Pod, Reason, Role, Service, ValidationError,
    Volume, VolumeClaim,
};
use serde_json::Value;
use std::collections::BTreeMap;

/// Server operations `ctl` needs. Objects travel as JSON (`kind` not included).
pub trait Client {
    fn get(&self, kind: Kind, name: &str, at: Option<u64>) -> Result<Value, Error>;
    fn list(&self, kind: Kind, at: Option<u64>) -> Result<Vec<Value>, Error>;
    fn create(&mut self, kind: Kind, obj: Value, audit: Audit) -> Result<Value, Error>;
    /// Replace; `metadata.resourceVersion` must match the stored object.
    fn update(&mut self, kind: Kind, obj: Value, audit: Audit) -> Result<Value, Error>;
    fn delete(&mut self, kind: Kind, name: &str, audit: Audit) -> Result<u64, Error>;
    /// The revision that was current at wall-clock time `at_ms` (epoch milliseconds).
    fn revision_at_time(&self, at_ms: u64) -> Result<u64, Error>;
    /// Every write after `from` (from the oldest retained revision when `None`).
    fn audit(&self, from: Option<u64>) -> Result<Vec<Event>, Error>;
    /// The Pod's container output; a non-empty `query` is a historical
    /// stored-log query (time range + label selector, fleetr#145) that also
    /// answers for a deleted Pod, empty when nothing matches.
    fn logs(&self, pod: &str, query: &LogQuery) -> Result<String, Error>;
    /// Pod/Node usage over the query window (fleetr#147). Missing
    /// measurements stay `None` and unreachable Nodes are named in
    /// `unavailable`; neither is fabricated as zero or dropped.
    fn top(&self, query: &MetricsQuery) -> Result<MetricsReport, Error>;
    /// The objects of `kind` now, with the revision they were read at. Watching from that
    /// revision with [`Client::events_after`] misses nothing and repeats nothing.
    // shortcut: only `InProcess` streams; the network client (fleetr `NetClient`) needs a
    // list-with-revision call and a watch/poll route on the API HTTP server first.
    fn list_with_rev(&self, _kind: Kind) -> Result<(Vec<Value>, u64), Error> {
        Err(no_streaming())
    }
    /// Every write to `kind` (all kinds when `None`) after revision `after` (after the
    /// oldest retained revision when `None`), and the revision to resume from. Fails with
    /// `TooOld` when `after` was compacted away.
    fn events_after(
        &self,
        _kind: Option<Kind>,
        _after: Option<u64>,
    ) -> Result<(Vec<Event>, u64), Error> {
        Err(no_streaming())
    }
}

fn no_streaming() -> Error {
    Error::Manifest("watching is not supported by this transport yet".into())
}

/// Run `$body` with `$t` bound to the Rust type of `$kind`.
macro_rules! by_kind {
    ($kind:expr, $t:ident => $body:expr) => {
        match $kind {
            Kind::Node => {
                type $t = Node;
                $body
            }
            Kind::Pod => {
                type $t = Pod;
                $body
            }
            Kind::Deployment => {
                type $t = Deployment;
                $body
            }
            Kind::Service => {
                type $t = Service;
                $body
            }
            Kind::Ingress => {
                type $t = Ingress;
                $body
            }
            Kind::Lease => {
                type $t = Lease;
                $body
            }
            Kind::Volume => {
                type $t = Volume;
                $body
            }
            Kind::VolumeClaim => {
                type $t = VolumeClaim;
                $body
            }
            Kind::Role => {
                type $t = Role;
                $body
            }
            Kind::Binding => {
                type $t = Binding;
                $body
            }
        }
    };
}

fn to_value<T: serde::Serialize>(obj: &T) -> Value {
    serde_json::to_value(obj).expect("resource types always serialize")
}

fn from_value<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, Error> {
    serde_json::from_value(v).map_err(|e| Error::Manifest(e.to_string()))
}

/// Parse `obj` as `kind` and re-serialize it: fills defaults, rejects unknown fields.
pub fn normalize(kind: Kind, obj: Value) -> Result<Value, Error> {
    by_kind!(kind, T => Ok(to_value(&from_value::<T>(obj)?)))
}

/// Check `obj` against the resource's own validation rules, without writing anything.
/// Reports the same `Invalid` error a write of that object would.
pub fn validate(kind: Kind, obj: &Value) -> Result<(), Error> {
    by_kind!(kind, T => from_value::<T>(obj.clone())?.validate().map_err(|e| Error::Api(fleetr_api::api::Error::Invalid(e))))
}

/// Check an update of `existing` to `obj` against the server's immutable-field rules,
/// without writing anything: a Pod's `spec.nodeName` (only `bind` may set it), a
/// Deployment's `spec.selector`, and `metadata.owner` on every kind. Reports the same
/// `Invalid` error `Api::update` would.
pub fn validate_update(kind: Kind, obj: &Value, existing: &Value) -> Result<(), Error> {
    by_kind!(kind, T => {
        let new = from_value::<T>(obj.clone())?;
        let stored = from_value::<T>(existing.clone())?;
        // Reuse the server's per-kind rules so they cannot drift from `Api::update`.
        let mut errs = new.immutable_changes(&stored);
        // shortcut: mirrors the `metadata.owner` check in fleetr-api's `merge_update`
        // (pub(crate) there, unlike `immutable_changes`); call it once fleetr-api
        // exposes a dry-run or validate-update path for the whole update.
        if new.meta().owner != stored.meta().owner {
            errs.push(ValidationError {
                path: "metadata.owner".into(),
                reason: Reason::Immutable,
            });
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(Error::Api(fleetr_api::api::Error::Invalid(errs)))
        }
    })
}

/// In-process server. `logs` stands in for the agent's per-Pod log segments.
// shortcut: logs are a plain map until fleetr-agent#2 defines log segments; replace
// with a reader over those segments then.
#[derive(Default)]
pub struct InProcess {
    pub api: Api,
    pub logs: BTreeMap<String, String>,
    /// Seeded metrics report `top` answers with; `None` means no metrics
    /// source, which `top` reports as an error rather than empty usage.
    pub metrics: Option<MetricsReport>,
}

impl Client for InProcess {
    fn get(&self, kind: Kind, name: &str, at: Option<u64>) -> Result<Value, Error> {
        by_kind!(kind, T => Ok(to_value(&self.api.get::<T>(name, at)?)))
    }

    fn list(&self, kind: Kind, at: Option<u64>) -> Result<Vec<Value>, Error> {
        by_kind!(kind, T => Ok(self.api.list::<T>(at)?.0.iter().map(to_value).collect()))
    }

    fn create(&mut self, kind: Kind, obj: Value, audit: Audit) -> Result<Value, Error> {
        by_kind!(kind, T => Ok(to_value(&self.api.create::<T>(from_value(obj)?, audit)?)))
    }

    fn update(&mut self, kind: Kind, obj: Value, audit: Audit) -> Result<Value, Error> {
        by_kind!(kind, T => Ok(to_value(&self.api.update::<T>(from_value(obj)?, audit)?)))
    }

    fn delete(&mut self, kind: Kind, name: &str, audit: Audit) -> Result<u64, Error> {
        by_kind!(kind, T => Ok(self.api.delete::<T>(name, None, audit)?))
    }

    fn revision_at_time(&self, at_ms: u64) -> Result<u64, Error> {
        Ok(self.api.revision_at_time(at_ms)?)
    }

    fn audit(&self, from: Option<u64>) -> Result<Vec<Event>, Error> {
        // Audit records directly, not a watch poll: denial records
        // (fleetr#139) are audit events but never watch events.
        // As before, a cursorless audit starts at the compaction point:
        // archived records of compacted revisions are not replayed here.
        Ok(self
            .api
            .audit_events(from.or(Some(self.api.compacted_revision())))?)
    }

    fn list_with_rev(&self, kind: Kind) -> Result<(Vec<Value>, u64), Error> {
        by_kind!(kind, T => {
            let (objs, rev) = self.api.list::<T>(None)?;
            Ok((objs.iter().map(to_value).collect(), rev))
        })
    }

    fn events_after(
        &self,
        kind: Option<Kind>,
        after: Option<u64>,
    ) -> Result<(Vec<Event>, u64), Error> {
        let from = after.unwrap_or(self.api.compacted_revision());
        let mut w = self.api.watch(kind, from)?;
        let events = self.api.poll(&mut w)?;
        Ok((events, w.last))
    }

    fn logs(&self, pod: &str, query: &LogQuery) -> Result<String, Error> {
        if !query.is_empty() {
            // The in-process fake holds no stored history (no timestamps or
            // label snapshots), so a historical query matches nothing; it
            // still answers for a deleted Pod, like the real route.
            return Ok(String::new());
        }
        self.api.get::<Pod>(pod, None)?;
        Ok(self.logs.get(pod).cloned().unwrap_or_default())
    }

    fn top(&self, query: &MetricsQuery) -> Result<MetricsReport, Error> {
        let mut report = self.metrics.clone().ok_or_else(|| {
            Error::Manifest("metrics are not available from this transport yet".into())
        })?;
        // Echo the queried window, as the metrics route does.
        report.window_ms = query.window_ms;
        Ok(report)
    }
}
