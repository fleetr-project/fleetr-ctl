use super::*;
use clap::{CommandFactory, Parser};
use fleetr_api::types::{Deployment, Pod, PodPhase};

const DEPLOY: &str = r#"{"kind":"Deployment","metadata":{"name":"web"},
  "spec":{"replicas":2,"selector":{"app":"web"},
  "template":{"labels":{"app":"web"},"spec":{"containers":[{"name":"app","image":"oci:/img"}]}}}}"#;

/// Run `args` against `c`; the manifest file "m" holds `manifest`.
///
/// `--as NAME` in `args` is test shorthand for the caller stating the certificate
/// identity it acts as (`Cli.actor`, set by the binary from the resolved identity):
/// the flag itself was removed, since the live server stamps the identity from the
/// mTLS certificate (fleetr-project/fleetr#73).
fn ctl(c: &mut InProcess, args: &str, manifest: &str) -> Result<String, Error> {
    let mut actor = None;
    let mut words = Vec::new();
    let mut it = args.split_whitespace();
    while let Some(w) = it.next() {
        match w {
            "--as" => actor = it.next().map(String::from),
            _ if w.starts_with("--as=") => actor = Some(w["--as=".len()..].to_string()),
            _ => words.push(w),
        }
    }
    let mut cli = Cli::try_parse_from(std::iter::once("ctl").chain(words))
        .map_err(|e| Error::Manifest(e.to_string()))?;
    cli.actor = actor;
    run(cli, c, &mut |path: &str| {
        assert!(path == "m" || path == "m.k", "unexpected path {path}");
        Ok(manifest.to_string())
    })
}

fn ok(c: &mut InProcess, args: &str, manifest: &str) -> String {
    ctl(c, args, manifest).unwrap_or_else(|e| panic!("ctl {args}: {e}"))
}

#[test]
fn cli_is_valid() {
    Cli::command().debug_assert();
}

#[test]
fn apply_creates_then_is_idempotent_then_updates_keeping_status() {
    let mut c = InProcess::default();
    assert_eq!(ok(&mut c, "apply -f m", DEPLOY), "deployment/web created\n");
    assert_eq!(
        ok(&mut c, "apply -f m", DEPLOY),
        "deployment/web unchanged\n"
    );
    assert_eq!(
        c.api.current_revision(),
        1,
        "unchanged apply must not write"
    );

    // A controller sets status; a later apply must not wipe it.
    let mut d: Deployment = c.api.get("web", None).unwrap();
    d.status.ready_replicas = 2;
    c.api.update_status(d, Audit::new("ctrl", None)).unwrap();
    assert_eq!(
        ok(&mut c, "apply -f m", DEPLOY),
        "deployment/web unchanged\n"
    );

    let bigger = DEPLOY.replace("\"replicas\":2", "\"replicas\":3");
    assert_eq!(
        ok(&mut c, "apply -f m", &bigger),
        "deployment/web configured\n"
    );
    let d: Deployment = c.api.get("web", None).unwrap();
    assert_eq!((d.spec.replicas, d.status.ready_replicas), (3, 2));
}

#[test]
fn apply_with_stale_resource_version_conflicts() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    ok(&mut c, "apply -f m", &DEPLOY.replace(":2,", ":3,"));
    let stale = DEPLOY.replace(r#""name":"web""#, r#""name":"web","resourceVersion":1"#);
    let err = ctl(&mut c, "apply -f m", &stale).unwrap_err();
    assert!(
        matches!(err, Error::Api(ApiError::Conflict { actual: 2 })),
        "{err:?}"
    );
}

#[test]
fn bad_manifests_write_nothing() {
    let mut c = InProcess::default();
    let no_kind = DEPLOY.replace(r#""kind":"Deployment","#, "");
    let unknown_field = DEPLOY.replace(r#""replicas""#, r#""replica":1,"replicas""#);
    let bad_kind = DEPLOY.replace("Deployment", "Service");
    for m in [no_kind, unknown_field, bad_kind, "not json".into()] {
        let err = ctl(&mut c, "apply -f m", &m).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{m}: {err:?}");
    }
    // The good first object of an array is not written when a later one is bad.
    let arr = format!(
        r#"[{DEPLOY}, {{"kind":"Pod","metadata":{{"name":"p"}},"spec":{{"containers":[]}},"x":1}}]"#
    );
    assert!(ctl(&mut c, "apply -f m", &arr).is_err());
    assert_eq!(c.api.current_revision(), 0);
    // Server-side validation errors are reported with their path.
    let invalid = DEPLOY.replace("\"replicas\":2", "\"replicas\":-1");
    let msg = ctl(&mut c, "apply -f m", &invalid).unwrap_err().to_string();
    assert!(
        msg.starts_with("invalid: ") && msg.contains("spec.replicas"),
        "{msg}"
    );
}

#[test]
fn partial_apply_reports_written_objects() {
    let mut c = InProcess::default();
    let bad = DEPLOY
        .replace("\"web\"},", "\"web2\"},")
        .replace("\"replicas\":2", "\"replicas\":-1");
    let arr = format!("[{DEPLOY}, {bad}]");
    let msg = ctl(&mut c, "apply -f m", &arr).unwrap_err().to_string();
    assert!(msg.starts_with("deployment/web created\n"), "{msg}");
    assert!(msg.contains("spec.replicas"), "{msg}");
    assert_eq!(c.api.current_revision(), 1, "the first object is written");
}

#[test]
fn get_table_json_and_time_travel() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    ok(&mut c, "apply -f m", &DEPLOY.replace(":2,", ":5,"));
    assert_eq!(
        ok(&mut c, "get deploy", ""),
        "NAME  REPLICAS  READY  STATE  REV\nweb   5         0      -      2\n"
    );
    assert_eq!(
        ok(&mut c, "get deployments web --at-rev 1", ""),
        "NAME  REPLICAS  READY  STATE  REV\nweb   2         0      -      1\n"
    );
    let one: Value = serde_json::from_str(&ok(&mut c, "get deployment web -o json", "")).unwrap();
    assert_eq!(one["spec"]["replicas"], 5);
    let all: Value = serde_json::from_str(&ok(&mut c, "-o json get deployment", "")).unwrap();
    assert_eq!(all.as_array().map(Vec::len), Some(1));
    assert_eq!(
        ok(&mut c, "get pods", ""),
        "NAME  PHASE  READY  NODE  REV\n"
    );

    c.api.compact(2).unwrap();
    let msg = ctl(&mut c, "get deploy web --at-rev 1", "")
        .unwrap_err()
        .to_string();
    assert_eq!(msg, "revision compacted; the oldest readable revision is 2");
    let msg = ctl(&mut c, "get deploy web --at-rev 9", "")
        .unwrap_err()
        .to_string();
    assert!(msg.contains("future"), "{msg}");
    assert_eq!(
        ctl(&mut c, "get deploy nope", "").unwrap_err().to_string(),
        "not found"
    );
    assert!(ctl(&mut c, "get banana", "").is_err());
}

const LEASE: &str = r#"{"kind":"Lease","metadata":{"name":"node-a"},"spec":{"renewTimeMs":1500}}"#;

#[test]
fn lease_apply_and_get_round_trip() {
    let mut c = InProcess::default();
    assert_eq!(ok(&mut c, "apply -f m", LEASE), "lease/node-a created\n");
    assert_eq!(ok(&mut c, "apply -f m", LEASE), "lease/node-a unchanged\n");
    let l: fleetr_api::types::Lease = c.api.get("node-a", None).unwrap();
    assert_eq!(l.spec.renew_time_ms, 1500);

    // Plural and singular kind names, table columns, and an in-place update.
    let want = "NAME    RENEW-TIME-MS\nnode-a  1500\n";
    assert_eq!(ok(&mut c, "get leases", ""), want);
    assert_eq!(ok(&mut c, "get lease node-a", ""), want);
    assert_eq!(
        ok(&mut c, "apply -f m", &LEASE.replace("1500", "2500")),
        "lease/node-a configured\n"
    );
    assert_eq!(
        ok(&mut c, "get lease node-a", ""),
        "NAME    RENEW-TIME-MS\nnode-a  2500\n"
    );
    let one: Value = serde_json::from_str(&ok(&mut c, "get lease node-a -o json", "")).unwrap();
    assert_eq!(one["spec"]["renewTimeMs"], 2500);
    assert_eq!(
        ok(&mut c, "delete lease node-a", ""),
        "lease/node-a deleted\n"
    );
    assert!(ctl(&mut c, "get lease node-a", "").is_err());
}

const VOLUME: &str = r#"{"kind":"Volume","metadata":{"name":"data"},
  "spec":{"sizeBytes":1048576,"accessMode":"ReadWriteMany"}}"#;
const CLAIM: &str = r#"{"kind":"VolumeClaim","metadata":{"name":"data-claim"},
  "spec":{"sizeBytes":4096,"accessMode":"ReadWriteOnce","volumeName":"data"}}"#;

#[test]
fn volume_and_claim_apply_get_delete_round_trip() {
    let mut c = InProcess::default();
    assert_eq!(ok(&mut c, "apply -f m", VOLUME), "volume/data created\n");
    assert_eq!(ok(&mut c, "apply -f m", VOLUME), "volume/data unchanged\n");
    assert_eq!(
        ok(&mut c, "apply -f m", CLAIM),
        "volumeclaim/data-claim created\n"
    );
    let v: fleetr_api::types::Volume = c.api.get("data", None).unwrap();
    assert_eq!(v.spec.size_bytes, 1048576);
    assert_eq!(v.spec.replicas, 3);
    let q: fleetr_api::types::VolumeClaim = c.api.get("data-claim", None).unwrap();
    assert_eq!(q.spec.volume_name.as_deref(), Some("data"));

    assert_eq!(
        ok(&mut c, "get volumes", ""),
        "NAME  SIZE-BYTES  REPLICAS  ACCESS-MODE    REV\n\
         data  1048576     3         ReadWriteMany  1\n"
    );
    assert_eq!(
        ok(&mut c, "get pvc", ""),
        "NAME        SIZE-BYTES  ACCESS-MODE    VOLUME  REV\n\
         data-claim  4096        ReadWriteOnce  data    2\n"
    );
    let one: Value = serde_json::from_str(&ok(&mut c, "get volume data -o json", "")).unwrap();
    assert_eq!(one["spec"]["accessMode"], "ReadWriteMany");

    // An in-place update goes through the same kind routing.
    assert_eq!(
        ok(&mut c, "apply -f m", &VOLUME.replace("1048576", "2097152")),
        "volume/data configured\n"
    );
    assert_eq!(
        ok(&mut c, "delete volume data", ""),
        "volume/data deleted\n"
    );
    assert_eq!(
        ok(&mut c, "delete volumeclaim data-claim", ""),
        "volumeclaim/data-claim deleted\n"
    );
    assert!(ctl(&mut c, "get volume data", "").is_err());
    assert!(ctl(&mut c, "get volumeclaim data-claim", "").is_err());
    // A bad field is rejected by the kind's own type.
    assert!(ctl(&mut c, "apply -f m", &VOLUME.replace("sizeBytes", "size")).is_err());
}

const SERVICE: &str = r#"{"kind":"Service","metadata":{"name":"web"},
  "spec":{"selector":{"app":"web"},"ports":[{"name":"http","port":80,"targetPort":8080}]}}"#;

#[test]
fn service_apply_get_delete_round_trip() {
    let mut c = InProcess::default();
    assert_eq!(ok(&mut c, "apply -f m", SERVICE), "service/web created\n");
    assert_eq!(ok(&mut c, "apply -f m", SERVICE), "service/web unchanged\n");
    // The controller allocates the cluster IP into status; re-applying the
    // manifest (which has no status) must stay a no-op, not clear it.
    let mut svc: fleetr_api::types::Service = c.api.get("web", None).unwrap();
    assert_eq!(svc.status.cluster_ip, None);
    svc.status.cluster_ip = Some("10.96.0.1".into());
    c.api
        .update_status(svc, fleetr_api::api::Audit::new("ctrl", None))
        .unwrap();
    assert_eq!(ok(&mut c, "apply -f m", SERVICE), "service/web unchanged\n");
    assert_eq!(
        ok(&mut c, "get svc", ""),
        "NAME  CLUSTER-IP  REV\nweb   10.96.0.1   2\n"
    );
    let one: Value = serde_json::from_str(&ok(&mut c, "get service web -o json", "")).unwrap();
    assert_eq!(one["spec"]["ports"][0]["protocol"], "Tcp");
    assert_eq!(one["status"]["clusterIp"], "10.96.0.1");
    // A UDP port is rejected by the kind's own validation, not silently kept.
    assert!(ctl(
        &mut c,
        "apply -f m",
        &SERVICE.replace(
            r#""targetPort":8080"#,
            r#""targetPort":8080,"protocol":"Udp""#
        )
    )
    .is_err());
    assert_eq!(
        ok(&mut c, "delete service web", ""),
        "service/web deleted\n"
    );
    assert!(ctl(&mut c, "get service web", "").is_err());
}

const INGRESS: &str = r#"{"kind":"Ingress","metadata":{"name":"shop"},
  "spec":{"rules":[{"host":"shop.example.com","path":"/api","backendService":"api","backendPort":8080}]}}"#;

#[test]
fn ingress_apply_get_delete_round_trip() {
    let mut c = InProcess::default();
    assert_eq!(ok(&mut c, "apply -f m", INGRESS), "ingress/shop created\n");
    assert_eq!(
        ok(&mut c, "apply -f m", INGRESS),
        "ingress/shop unchanged\n"
    );
    assert_eq!(ok(&mut c, "get ing", ""), "NAME  REV\nshop  1\n");
    let one: Value = serde_json::from_str(&ok(&mut c, "get ingress shop -o json", "")).unwrap();
    assert_eq!(one["spec"]["rules"][0]["backendService"], "api");
    assert_eq!(one["spec"]["rules"][0]["backendPort"], 8080);
    // A wildcard host is rejected by the kind's own validation.
    assert!(ctl(
        &mut c,
        "apply -f m",
        &INGRESS.replace("shop.example.com", "*.example.com")
    )
    .is_err());
    assert_eq!(
        ok(&mut c, "delete ingress shop", ""),
        "ingress/shop deleted\n"
    );
    assert!(ctl(&mut c, "get ingress shop", "").is_err());
}

#[test]
fn delete_and_audit_record_actor_and_reason() {
    let mut c = InProcess::default();
    ok(&mut c, "--as alice apply -f m --reason launch", DEPLOY);
    assert_eq!(
        ok(
            &mut c,
            "delete deployment web --as bob --reason cleanup",
            ""
        ),
        "deployment/web deleted\n"
    );
    assert!(ctl(&mut c, "delete deployment web", "").is_err());
    assert_eq!(
        ok(&mut c, "audit", ""),
        "REV  TYPE    OBJECT          ACTOR  REASON\n\
         1    put     deployment/web  alice  launch\n\
         2    delete  deployment/web  bob    cleanup\n"
    );
    let j: Value = serde_json::from_str(&ok(&mut c, "audit --from-rev 1 -o json", "")).unwrap();
    assert_eq!(
        j,
        json!([{"rev":2,"type":"delete","kind":"deployment","name":"web","actor":"bob","reason":"cleanup"}])
    );
}

#[test]
fn audit_shows_denial_records_with_what_was_refused() {
    let mut c = InProcess::default();
    ok(&mut c, "--as alice apply -f m --reason launch", DEPLOY);
    c.api
        .record_denial(&fleetr_api::policy::DenialRecord {
            identity: "mallory".into(),
            verb: fleetr_api::policy::Verb::Delete,
            kind: Some(fleetr_api::policy::PolicyKind::Deployment),
            name: Some("web".into()),
            reason: "no matching rule".into(),
            policy_revision: Some(1),
            count: 3,
        })
        .unwrap();
    c.api
        .record_denial(&fleetr_api::policy::DenialRecord {
            identity: "mallory".into(),
            verb: fleetr_api::policy::Verb::Audit,
            kind: None,
            name: None,
            reason: "no matching rule".into(),
            policy_revision: Some(1),
            count: 1,
        })
        .unwrap();
    let table = ok(&mut c, "audit", "");
    assert!(
        table.contains("denied") && table.contains("deployment/web") && table.contains("mallory"),
        "{table}"
    );
    assert!(
        table.contains("denied delete Deployment/web (no matching rule) x3, policy rev 1"),
        "{table}"
    );
    assert!(
        table.contains("denied audit (no matching rule), policy rev 1"),
        "{table}"
    );
    let j: Value = serde_json::from_str(&ok(&mut c, "audit --from-rev 1 -o json", "")).unwrap();
    assert_eq!(j[0]["type"], "denied");
    assert_eq!(j[0]["denial"]["verb"], "delete");
    assert_eq!(j[0]["denial"]["count"], 3);
    assert_eq!(j[1]["kind"], Value::Null);
}

#[test]
fn audit_exclude_reason_filters_table_and_json_and_composes() {
    let mut c = InProcess::default();
    ok(&mut c, "--as alice apply -f m --reason launch", DEPLOY);
    for reason in [
        Some("lease"),
        Some("heartbeat"),
        None,
        Some("release"),
        Some("lease-renew"),
    ] {
        let mut d: Deployment = c.api.get("web", None).unwrap();
        d.status.ready_replicas += 1;
        c.api
            .update_status(d, Audit::new("agent-a", reason))
            .unwrap();
    }
    ok(
        &mut c,
        "delete deployment web --as bob --reason cleanup",
        "",
    );

    let all = ok(&mut c, "audit", "");
    assert_eq!(all.lines().count(), 1 + 7);
    assert_eq!(ok(&mut c, "audit --exclude-reason nomatch", ""), all);

    let t = ok(&mut c, "audit --exclude-reason lease", "");
    // Exact match only: "release" and "lease-renew" stay, and a prefix hides nothing.
    assert!(t.contains("release") && t.contains("lease-renew") && t.contains("heartbeat"));
    assert_eq!(t.lines().count(), 1 + 6);
    assert_eq!(ok(&mut c, "audit --exclude-reason leas", ""), all);

    let j: Value = serde_json::from_str(&ok(
        &mut c,
        "audit --exclude-reason lease --exclude-reason heartbeat -o json",
        "",
    ))
    .unwrap();
    let reasons: Vec<_> = j
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["reason"].clone())
        .collect();
    assert_eq!(
        reasons,
        vec![
            json!("launch"),
            Value::Null,
            json!("release"),
            json!("lease-renew"),
            json!("cleanup")
        ]
    );
}

#[test]
fn logs_need_an_existing_pod() {
    let mut c = InProcess::default();
    assert_eq!(
        ctl(&mut c, "logs p", "").unwrap_err().to_string(),
        "not found"
    );
    let pod = r#"{"kind":"Pod","metadata":{"name":"p"},"spec":{"containers":[{"name":"a","image":"oci:/i"}]}}"#;
    ok(&mut c, "apply -f m", pod);
    assert_eq!(ok(&mut c, "logs p", ""), "");
    c.logs.insert("p".into(), "hello\n".into());
    assert_eq!(ok(&mut c, "logs p", ""), "hello\n");
    assert_eq!(
        ok(&mut c, "get pod", ""),
        format!(
            "NAME  PHASE    READY  NODE    REV\np     {:?}  false  <none>  1\n",
            PodPhase::Pending
        )
    );
}

#[test]
fn logs_historical_query_flags_build_the_exact_query() {
    // Epoch ms and RFC 3339 both parse; selectors accumulate.
    let q = log_query(
        Some(parse_time("2026-12-14T03:00:00Z").unwrap()),
        Some(2_000_000_000_000),
        &["app=web".to_string(), "tier=".to_string()],
    )
    .unwrap();
    assert_eq!(q.since_ms, Some(1_797_217_200_000));
    assert_eq!(q.until_ms, Some(2_000_000_000_000));
    assert_eq!(q.labels["app"], "web");
    assert_eq!(q.labels["tier"], "");
    // Malformed selector, repeated key and inverted window never reach a client.
    for (since, until, selector) in [
        (None, None, vec!["app".to_string()]),
        (None, None, vec!["=web".to_string()]),
        (
            None,
            None,
            vec!["app=web".to_string(), "app=db".to_string()],
        ),
        (Some(2_000), Some(1_000), vec![]),
    ] {
        assert!(log_query(since, until, &selector).is_err(), "{selector:?}");
    }
    // End to end over the in-process fake: a historical query answers (empty)
    // for a deleted Pod where plain logs is NotFound, and -f refuses query flags.
    let mut c = InProcess::default();
    assert_eq!(ok(&mut c, "logs gone --since 1000 -l app=web", ""), "");
    assert!(ctl(&mut c, "logs gone", "").is_err());
    assert!(ctl(&mut c, "logs gone -f --since 1000", "").is_err());
    assert!(ctl(&mut c, "logs gone -l app", "").is_err());
    assert!(ctl(&mut c, "logs gone --since 2000 --until 1000", "").is_err());
}

#[test]
fn logs_tail_keeps_exactly_the_last_n_lines() {
    // Trailing newline: the trimmed text keeps it, and the last line is the
    // one it terminates (not an empty line after it).
    let mut c = pod_with_logs("one\ntwo\nthree\n");
    assert_eq!(ok(&mut c, "logs p --tail 2", ""), "two\nthree\n");
    assert_eq!(ok(&mut c, "logs p --tail 1", ""), "three\n");
    // `-o json` wraps the fetched text, so it is trimmed the same way.
    assert_eq!(ok(&mut c, "logs p --tail 2 -o json", ""), "two\nthree\n");
    // A final partial line counts as a line and stays partial.
    let mut c = pod_with_logs("one\ntwo\nthree");
    assert_eq!(ok(&mut c, "logs p --tail 2", ""), "two\nthree");
    assert_eq!(ok(&mut c, "logs p --tail 1", ""), "three");
    // Blank lines are lines too.
    let mut c = pod_with_logs("one\n\nthree\n");
    assert_eq!(ok(&mut c, "logs p --tail 2", ""), "\nthree\n");
    // N covering every line (or more) returns the input byte-identical,
    // with or without a trailing newline; empty output stays empty.
    for text in ["one\ntwo\n", "one\ntwo", "only\n", "only", ""] {
        let mut c = pod_with_logs(text);
        assert_eq!(ok(&mut c, "logs p --tail 99", ""), text, "{text:?}");
        assert_eq!(ok(&mut c, "logs p", ""), text, "{text:?}");
    }
    // `--tail 0` is rejected before the client is called: a missing Pod
    // would otherwise answer NotFound first.
    let mut c = InProcess::default();
    let err = ctl(&mut c, "logs gone --tail 0", "")
        .unwrap_err()
        .to_string();
    assert!(err.contains("--tail must be at least 1"), "{err}");
}

#[test]
fn logs_tail_trims_the_historical_query_result() {
    // The in-process fake holds no stored history, so a fake client stands in
    // for the stored-log route and returns a canned query result.
    struct StoredLogs;
    impl Client for StoredLogs {
        fn get(&self, _: Kind, _: &str, _: Option<u64>) -> Result<Value, Error> {
            unimplemented!()
        }
        fn list(&self, _: Kind, _: Option<u64>) -> Result<Vec<Value>, Error> {
            unimplemented!()
        }
        fn create(&mut self, _: Kind, _: Value, _: Audit) -> Result<Value, Error> {
            unimplemented!()
        }
        fn update(&mut self, _: Kind, _: Value, _: Audit) -> Result<Value, Error> {
            unimplemented!()
        }
        fn delete(&mut self, _: Kind, _: &str, _: Audit) -> Result<u64, Error> {
            unimplemented!()
        }
        fn revision_at_time(&self, _: u64) -> Result<u64, Error> {
            unimplemented!()
        }
        fn audit(&self, _: Option<u64>) -> Result<Vec<Event>, Error> {
            unimplemented!()
        }
        fn logs(&self, pod: &str, q: &fleetr_api::http::LogQuery) -> Result<String, Error> {
            assert_eq!(pod, "gone");
            assert_eq!(q.since_ms, Some(1000));
            assert_eq!(q.labels["app"], "web");
            Ok("old\nmid\nnew\n".into())
        }
        fn top(
            &self,
            _: &fleetr_api::http::MetricsQuery,
        ) -> Result<fleetr_api::http::MetricsReport, Error> {
            unimplemented!()
        }
    }
    let cli = Cli::try_parse_from([
        "ctl", "logs", "gone", "--since", "1000", "-l", "app=web", "--tail", "2",
    ])
    .unwrap();
    let out = run(cli, &mut StoredLogs, &mut |_| unreachable!()).unwrap();
    assert_eq!(out, "mid\nnew\n");
}

#[test]
fn logs_tail_with_follow_trims_the_initial_snapshot_only() {
    // The initial snapshot is trimmed to the last N lines; lines arriving
    // after that print as they come (the full snapshot still aligns polls,
    // so nothing already shown repeats).
    let c = pod_with_logs("one\ntwo\nthree\n");
    let steps: Vec<Step> = vec![append_logs("four\n"), append_logs("five\n")];
    let (out, r) = streamed(c, "logs p -f --tail 2", steps);
    r.unwrap();
    assert_eq!(out.concat(), "two\nthree\nfour\nfive\n");
    // A resync re-show is a snapshot too, so it is trimmed the same way.
    let c = pod_with_logs("one\ntwo\nthree\n");
    let steps: Vec<Step> = vec![Box::new(|c: &mut InProcess| {
        c.logs.insert("p".into(), "boot\nready\nserving\n".into());
    })];
    let (out, r) = streamed(c, "logs p -f --tail 1", steps);
    r.unwrap();
    let text = out.concat();
    assert!(text.starts_with("three\n[fleetr: "), "{text}");
    assert!(text.ends_with("serving\n"), "{text}");
    assert!(!text.contains("boot"), "{text}");
    // `--tail 0` with `-f` is rejected before the client is called.
    let c = InProcess::default();
    let (_, r) = streamed(c, "logs gone -f --tail 0", vec![]);
    let err = r.unwrap_err().to_string();
    assert!(err.contains("--tail must be at least 1"), "{err}");
}

const BARE_POD: &str = r#"{"kind":"Pod","metadata":{"name":"p"},"spec":{"containers":[{"name":"a","image":"oci:/i"}]}}"#;

#[test]
fn reapply_keeps_bound_node() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", BARE_POD);
    // The scheduler binds the Pod.
    ok(&mut c, "apply -f m", NODE);
    let p: Pod = c.api.get("p", None).unwrap();
    let n: fleetr_api::types::Node = c.api.get("a", None).unwrap();
    c.api
        .bind(
            "p",
            p.metadata.resource_version,
            "a",
            n.metadata.resource_version,
            Audit::new("sched", None),
        )
        .unwrap();
    let rev = c.api.current_revision();

    assert_eq!(ok(&mut c, "apply -f m", BARE_POD), "pod/p unchanged\n");
    assert_eq!(
        c.api.current_revision(),
        rev,
        "unchanged apply must not write"
    );
    let p: Pod = c.api.get("p", None).unwrap();
    assert_eq!(p.spec.node_name.as_deref(), Some("a"));

    // A manifest that names a different node is rejected (nodeName changes only by bind)
    // and the error says so; the binding is untouched.
    let other = BARE_POD.replace(r#""spec":{"#, r#""spec":{"nodeName":"n2","#);
    let err = ctl(&mut c, "apply -f m", &other).unwrap_err().to_string();
    assert!(
        err.contains("spec.nodeName") && err.contains("Immutable"),
        "{err}"
    );
    let p: Pod = c.api.get("p", None).unwrap();
    assert_eq!(p.spec.node_name.as_deref(), Some("a"));
}

/// `examples/shop.k` from the integration repo (keep the copy in sync).
const SHOP: &str = include_str!("../fixtures/shop.k");

#[test]
fn apply_kcl_evaluates_options_and_submits_canonical_objects() {
    let mut c = InProcess::default();
    let out = ok(&mut c, "apply -f m.k -D env=prod", SHOP);
    assert_eq!(out, "deployment/api created\ndeployment/db created\n");
    let api: Deployment = c.api.get("api", None).unwrap();
    assert_eq!(api.spec.replicas, 3, "-D env=prod must reach option()");
    assert_eq!(api.metadata.depends_on[0].name, "db");
    let probe = &api.spec.template.spec.containers[0].readiness;
    assert!(matches!(
        probe,
        Some(fleetr_api::types::Probe::Http { port: 8080, .. })
    ));

    // Without -D the default branch applies; only `api` changes.
    let out = ok(&mut c, "apply -f m.k", SHOP);
    assert_eq!(out, "deployment/api configured\ndeployment/db unchanged\n");
    let api: Deployment = c.api.get("api", None).unwrap();
    assert_eq!(api.spec.replicas, 1);
}

#[test]
fn apply_kcl_reports_located_type_errors_and_writes_nothing() {
    let mut c = InProcess::default();
    let bad = SHOP.replace("replicas = 1\n", "replicas = \"1\"\n");
    let err = ctl(&mut c, "apply -f m.k", &bad).unwrap_err().to_string();
    let line = SHOP
        .lines()
        .position(|l| l.trim() == "replicas = 1")
        .unwrap()
        + 1;
    assert!(err.contains("expected int"), "{err}");
    assert!(
        err.contains(&format!("m.k:{line}:")),
        "no m.k:{line}:col in {err}"
    );
    assert_eq!(c.api.current_revision(), 0);
}

#[test]
fn apply_kcl_reports_failed_schema_checks() {
    let mut c = InProcess::default();
    let bad = SHOP.replace("cpuMillis = 500", "cpuMillis = -1");
    let err = ctl(&mut c, "apply -f m.k", &bad).unwrap_err().to_string();
    assert!(err.contains("m.k:"), "{err}");
    assert_eq!(c.api.current_revision(), 0);
}

#[test]
fn apply_kcl_output_is_still_validated_by_the_server() {
    let mut c = InProcess::default();
    // Well-typed KCL, but an empty image is a fleetr-api validation error.
    let bad = SHOP.replace("\"oci:/var/lib/fleetr/images/db\"", "\"\"");
    let err = ctl(&mut c, "apply -f m.k", &bad).unwrap_err();
    // `api` sorts before `db` and was already written, so the error is a `Partial`.
    match &err {
        Error::Partial { written, cause } => {
            assert_eq!(written, "deployment/api created\n");
            assert!(matches!(**cause, Error::Api(ApiError::Invalid(_))), "{err}");
        }
        other => panic!("expected a partial apply, got {other}"),
    }
}

#[test]
fn apply_kcl_rejects_a_list_that_is_partly_manifests() {
    let mut c = InProcess::default();
    let bad = SHOP.replace("\napi = Deployment", "\n_api = Deployment")
        + "\nitems = [_api, {name = \"oops\"}]\n";
    let err = ctl(&mut c, "apply -f m.k", &bad).unwrap_err().to_string();
    assert!(err.contains("`items`"), "{err}");
    assert!(err.contains("item 1"), "{err}");
    assert_eq!(c.api.current_revision(), 0, "nothing may be written");

    // A fully-kinded list and a helper list without any `kind` stay fine.
    let good = SHOP.replace("\napi = Deployment", "\n_api = Deployment")
        + "\nitems = [_api]\nhelper = [{name = \"x\"}, 1]\n";
    let out = ok(&mut c, "apply -f m.k", &good);
    assert!(out.contains("deployment/api created"), "{out}");
}

/// SHOP with both Deployments private, so only a list can reach them.
fn shop_private() -> String {
    SHOP.replace("\ndb = Deployment", "\n_db = Deployment")
        .replace("\napi = Deployment", "\n_api = Deployment")
        .replace("db.metadata.name", "_db.metadata.name")
}

#[test]
fn apply_kcl_applies_objects_reachable_only_through_a_top_level_list() {
    let mut c = InProcess::default();
    let m = shop_private() + "\nitems = [_db, _api]\n";
    let out = ok(&mut c, "apply -f m.k", &m);
    assert_eq!(out, "deployment/db created\ndeployment/api created\n");
    assert_eq!(c.api.current_revision(), 2, "both objects must be written");
}

#[test]
fn apply_kcl_applies_an_object_named_twice_only_once() {
    let mut c = InProcess::default();
    // `db` and `api` are top-level objects and are listed again in `items`.
    let m = SHOP.to_string() + "\nitems = [db, api]\n";
    let out = ok(&mut c, "apply -f m.k", &m);
    assert_eq!(out.matches("deployment/db created").count(), 1, "{out}");
    assert_eq!(out.matches("deployment/api created").count(), 1, "{out}");
    // A duplicate would be applied a second time and reported as unchanged.
    assert_eq!(out.lines().count(), 2, "{out}");
    assert_eq!(c.api.current_revision(), 2, "no duplicate write");
}

#[test]
fn apply_kcl_drops_none_instead_of_sending_null() {
    let mut c = InProcess::default();
    // `env` is a plain map in the API types: a `null` would be rejected.
    let m = SHOP.replace(
        "readiness = {tcp.port = 5432}",
        "readiness = {tcp.port = 5432}\n                env = None",
    );
    let out = ok(&mut c, "apply -f m.k", &m);
    assert!(out.contains("deployment/db created"), "{out}");
}

#[test]
fn apply_kcl_without_objects_is_an_error() {
    let mut c = InProcess::default();
    let err = ctl(&mut c, "apply -f m.k", "_x = 1\nhelper = {a = 1}\n").unwrap_err();
    assert!(err.to_string().contains("no objects"), "{err}");
    assert_eq!(c.api.current_revision(), 0);
}

#[test]
fn apply_rejects_bad_defines() {
    let mut c = InProcess::default();
    let err = ctl(&mut c, "apply -f m.k -D env", SHOP).unwrap_err();
    assert!(err.to_string().contains("NAME=VALUE"), "{err}");
    let err = ctl(&mut c, "apply -f m -D env=prod", DEPLOY).unwrap_err();
    assert!(err.to_string().contains("only applies to KCL"), "{err}");
}

#[test]
fn outcome_unknown_tells_the_user_to_re_read() {
    let msg = Error::Api(ApiError::OutcomeUnknown).to_string();
    assert!(msg.contains("outcome unknown"), "{msg}");
    assert!(msg.contains("re-read"), "{msg}");
}

#[test]
fn expired_write_tells_the_user_to_re_read() {
    let msg = Error::Api(ApiError::Expired).to_string();
    assert!(msg.contains("timed out"), "{msg}");
    assert!(msg.contains("re-read"), "{msg}");
}

#[test]
fn io_error_shows_the_underlying_message() {
    let msg = Error::Api(ApiError::Io("audit segment: disk full".to_string())).to_string();
    assert_eq!(msg, "io error: audit segment: disk full");
}

/// Evaluate `text` under the real path of a file that exists on disk, as
/// `fleetr ctl apply -f m.k` does. The current directory is not changed.
fn eval_real_file(text: &str) -> Result<Vec<serde_json::Value>, Error> {
    // One folder per call: tests run in parallel.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("fleetr-ctl-real-path-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("m.k");
    std::fs::write(&path, text).unwrap();
    let on_disk = std::fs::read_to_string(&path).unwrap();
    let res = kcl::eval(path.to_str().unwrap(), &on_disk, &["env=prod".to_string()]);
    std::fs::remove_dir_all(&dir).ok();
    res
}

#[test]
fn real_path_manifest_is_evaluated_like_a_virtual_one() {
    let objs = eval_real_file(SHOP).unwrap();
    assert_eq!(objs.len(), 2, "{objs:?}");
}

#[test]
fn real_path_manifest_reports_type_errors() {
    let err = eval_real_file("x = Deployment {metadata.name = 5}\n").unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("m.k:1"), "error names the real file: {msg}");
    assert!(!msg.contains("no objects"), "{msg}");
    assert!(!msg.contains("fleetr-virtual"), "{msg}");
}

#[test]
fn real_path_schema_file_in_cwd_does_not_shadow_the_generated_schema() {
    // Only test that changes the process working directory; the lock keeps it so.
    static CWD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = CWD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("fleetr-ctl-schema-cwd-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("fleetr.k"), "# not the generated schema\n").unwrap();
    let old = std::env::current_dir().unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let res = kcl::eval("m.k", SHOP, &["env=prod".to_string()]);
    // A manifest that is itself called fleetr.k must not collide with the schema.
    let same = kcl::eval("fleetr.k", SHOP, &["env=prod".to_string()]);
    let res2 = kcl::eval("m.k", "x = Deployment {metadata.name = 5}\n", &[]);
    std::env::set_current_dir(old).unwrap();
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(res.unwrap().len(), 2);
    assert_eq!(same.unwrap().len(), 2);
    let msg = res2.unwrap_err().to_string();
    assert!(!msg.contains("fleetr-virtual"), "{msg}");
}

/// A Deployment `web` with the schema names unqualified (in-scope form).
const WEB_IN_SCOPE: &str = r#"web = Deployment {
    metadata = {name = "web", labels = {app = "web"}}
    spec = {
        replicas = 2
        selector = {app = "web"}
        template = {
            labels = {app = "web"}
            spec = {containers = [Container {name = "app", image = "oci:/img"}]}
        }
    }
}
"#;

/// The same Deployment through `import fleetr`.
const WEB_IMPORTED: &str = r#"import fleetr

web = fleetr.Deployment {
    metadata = {name = "web", labels = {app = "web"}}
    spec = {
        replicas = 2
        selector = {app = "web"}
        template = {
            labels = {app = "web"}
            spec = {containers = [fleetr.Container {name = "app", image = "oci:/img"}]}
        }
    }
}
"#;

#[test]
fn import_form_equals_in_scope_form() {
    let imported = kcl::eval("main.k", WEB_IMPORTED, &[]).unwrap();
    let in_scope = kcl::eval("main.k", WEB_IN_SCOPE, &[]).unwrap();
    assert_eq!(imported, in_scope);
    assert_eq!(imported.len(), 1);
    assert_eq!(imported[0]["kind"], "Deployment");
    assert_eq!(imported[0]["spec"]["replicas"], 2);
}

#[test]
fn un_imported_manifest_still_works() {
    // A commented-out import must not switch the manifest to the import form:
    // the unqualified schema names would then be undefined.
    let code = format!("# import fleetr\n{WEB_IN_SCOPE}");
    let objs = kcl::eval("main.k", &code, &[]).unwrap();
    assert_eq!(objs.len(), 1);
    assert_eq!(objs[0]["metadata"]["name"], "web");
}

/// A scratch directory for real manifest files, removed by the caller.
fn manifest_dir(tag: &str) -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("fleetr-ctl-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const COMMON_K: &str = "labels = {app = \"web\"}\nreplicas = 3\nimage = \"oci:/img\"\n";

fn objects_k(replicas: &str) -> String {
    format!(
        r#"import fleetr

web = fleetr.Deployment {{
    metadata = {{name = "web", labels = labels}}
    spec = {{
        replicas = {replicas}
        selector = labels
        template = {{
            labels = labels
            spec = {{containers = [fleetr.Container {{name = "app", image = image}}]}}
        }}
    }}
}}
"#
    )
}

#[test]
fn two_file_manifest_evaluates_as_one_program() {
    let dir = manifest_dir("two-file");
    let common = dir.join("common.k");
    let objects = dir.join("objects.k");
    std::fs::write(&common, COMMON_K).unwrap();
    std::fs::write(&objects, objects_k("replicas")).unwrap();
    let objs = kcl::eval_files(&[&common, &objects], &[]);
    std::fs::remove_dir_all(&dir).ok();
    let objs = objs.unwrap();
    assert_eq!(objs.len(), 1, "{objs:?}");
    // Values come from common.k: the files share one top-level scope.
    assert_eq!(objs[0]["spec"]["replicas"], 3);
    assert_eq!(objs[0]["metadata"]["labels"]["app"], "web");
    assert_eq!(
        objs[0]["spec"]["template"]["spec"]["containers"][0]["image"],
        "oci:/img"
    );
}

#[test]
fn type_error_is_located_in_the_second_file() {
    let dir = manifest_dir("two-file-err");
    let common = dir.join("common.k");
    let objects = dir.join("objects.k");
    std::fs::write(&common, COMMON_K).unwrap();
    std::fs::write(&objects, objects_k("\"two\"")).unwrap();
    let err = kcl::eval_files(&[&common, &objects], &[]).unwrap_err();
    std::fs::remove_dir_all(&dir).ok();
    let msg = err.to_string();
    assert!(msg.contains("expected int"), "{msg}");
    assert!(
        msg.contains("objects.k:"),
        "error must name the second file: {msg}"
    );
    assert!(
        !msg.contains("common.k:"),
        "error must not blame the first file: {msg}"
    );
}

#[test]
fn apply_evaluates_several_kcl_files_as_one_manifest() {
    let mut c = InProcess::default();
    let cli = Cli::try_parse_from(["ctl", "apply", "-f", "common.k", "-f", "objects.k"]).unwrap();
    let objects = objects_k("replicas");
    let out = run(cli, &mut c, &mut |path: &str| match path {
        "common.k" => Ok(COMMON_K.to_string()),
        "objects.k" => Ok(objects.clone()),
        other => panic!("unexpected path {other}"),
    })
    .unwrap();
    assert_eq!(out, "deployment/web created\n");
    let web: Deployment = c.api.get("web", None).unwrap();
    assert_eq!(web.spec.replicas, 3);

    // Mixing JSON into a multi-file manifest is rejected, writing nothing.
    let cli = Cli::try_parse_from(["ctl", "apply", "-f", "objects.k", "-f", "m"]).unwrap();
    let err = run(cli, &mut c, &mut |_| Ok(objects.clone())).unwrap_err();
    assert!(err.to_string().contains("all be KCL"), "{err}");
    assert_eq!(c.api.current_revision(), 1);
}

/// A manifest importing `fleetr` and a sibling `helper` package.
fn sibling_manifest() -> String {
    WEB_IMPORTED
        .replace("import fleetr\n", "import fleetr\nimport helper\n")
        .replace("replicas = 2", "replicas = helper.replicas")
}

#[test]
fn apply_resolves_sibling_package_imports_beside_the_manifest() {
    let dir = manifest_dir("sibling");
    std::fs::create_dir_all(dir.join("helper")).unwrap();
    std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
    let main = dir.join("main.k");
    // The reader supplies the manifest text; what is on disk at the path is
    // never evaluated, but the path anchors the sibling import.
    std::fs::write(&main, "this is not evaluated\n").unwrap();
    let text = sibling_manifest();
    let mut c = InProcess::default();
    let cli = Cli::try_parse_from(["ctl", "apply", "-f", main.to_str().unwrap()]).unwrap();
    let out = run(cli, &mut c, &mut |path: &str| {
        assert_eq!(path, main.to_str().unwrap());
        Ok(text.clone())
    });
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(out.unwrap(), "deployment/web created\n");
    let web: Deployment = c.api.get("web", None).unwrap();
    assert_eq!(web.spec.replicas, 7, "replicas come from helper/helper.k");
}

/// A scratch directory under `target/` (cargo runs tests with the crate
/// root as cwd), so a manifest inside it has a plain relative path with no
/// `../` — the spelling whose sibling imports used to miss.
fn relative_manifest_dir(tag: &str) -> (std::path::PathBuf, String) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let rel = format!("target/fleetr-ctl-{tag}-{}-{n}", std::process::id());
    let dir = std::path::PathBuf::from(&rel);
    std::fs::create_dir_all(&dir).unwrap();
    (dir, rel)
}

#[test]
fn apply_resolves_sibling_package_imports_for_a_relative_manifest_path() {
    // The canonical CLI spelling is relative (`-f main.k`,
    // `-f manifests/main.k`); the evaluator anchors a relative filename at
    // its work_dir (the schema package cache), not the cwd, so the path
    // must be absolutised before evaluation. No chdir: tests run in
    // parallel, and a `../`-laden path would resolve from the cache
    // directory by depth coincidence and pin nothing.
    let (dir, rel_dir) = relative_manifest_dir("sibling-relative");
    std::fs::create_dir_all(dir.join("helper")).unwrap();
    std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
    std::fs::write(dir.join("main.k"), "this is not evaluated\n").unwrap();
    let rel = format!("{rel_dir}/main.k");
    let text = sibling_manifest();
    let mut c = InProcess::default();
    let cli = Cli::try_parse_from(["ctl", "apply", "-f", &rel]).unwrap();
    let out = run(cli, &mut c, &mut |path: &str| {
        assert_eq!(path, rel);
        Ok(text.clone())
    });
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(out.unwrap(), "deployment/web created\n");
    let web: Deployment = c.api.get("web", None).unwrap();
    assert_eq!(web.spec.replicas, 7, "replicas come from helper/helper.k");
}

#[test]
fn validate_with_a_missing_sibling_names_the_relative_path_as_given() {
    // Absolutising for the evaluator must not leak the absolute form into
    // error locations: they name the file as given on the command line.
    let (dir, rel_dir) = relative_manifest_dir("sibling-relative-missing");
    std::fs::write(dir.join("main.k"), sibling_manifest()).unwrap();
    let rel = format!("{rel_dir}/main.k");
    let cli = Cli::try_parse_from(["ctl", "validate", "-f", &rel]).unwrap();
    let err = run_offline(
        &cli,
        &mut |path: &str| std::fs::read_to_string(path),
        &mut |_, _| Ok(()),
    );
    std::fs::remove_dir_all(&dir).ok();
    let msg = err.unwrap_err().to_string();
    assert!(msg.contains("helper"), "error names the package: {msg}");
    assert!(msg.contains(&rel), "error names the path as given: {msg}");
    let abs = std::env::current_dir().unwrap().join(&rel);
    assert!(
        !msg.contains(abs.to_str().unwrap()),
        "error must not leak the absolutised path: {msg}"
    );
}

#[test]
fn validate_with_a_missing_sibling_package_fails_with_a_located_error() {
    let dir = manifest_dir("sibling-missing");
    let main = dir.join("main.k");
    std::fs::write(&main, sibling_manifest()).unwrap();
    let cli = Cli::try_parse_from(["ctl", "validate", "-f", main.to_str().unwrap()]).unwrap();
    let err = run_offline(
        &cli,
        &mut |path: &str| std::fs::read_to_string(path),
        &mut |_, _| Ok(()),
    );
    std::fs::remove_dir_all(&dir).ok();
    let msg = err.unwrap_err().to_string();
    assert!(msg.contains("helper"), "error names the package: {msg}");
    assert!(msg.contains("main.k"), "error names the manifest: {msg}");
    assert!(
        !msg.contains("sibling package imports resolve beside"),
        "no hint when the path is real: {msg}"
    );
    assert!(!msg.contains("fleetr-virtual"), "{msg}");
}

#[test]
fn editor_layout_beside_the_manifest_does_not_duplicate_the_fleetr_package() {
    // The editor-completion layout (fleetr-schema docs/kcl-ergonomics.md
    // section 3): `kcl.mod` plus `fleetr/fleetr.k` beside the manifest.
    // The local copy here is stale on purpose (it defines nothing), so
    // evaluation must use ctl's embedded schema: neither fail with the
    // `fleetr` module "found multiple times" nor resolve against the
    // stale copy. Sibling packages beside it keep resolving, in both
    // forms.
    let unimported_sibling = format!(
        "import helper\n{}",
        WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
    );
    for (tag, text, replicas) in [
        ("editor-import", WEB_IMPORTED.to_string(), 2),
        ("editor-import-sibling", sibling_manifest(), 7),
        ("editor-unimported-sibling", unimported_sibling, 7),
    ] {
        let dir = manifest_dir(tag);
        std::fs::write(
            dir.join("kcl.mod"),
            "[package]\nname = \"manifests\"\nedition = \"v0.13.3\"\nversion = \"0.0.1\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("fleetr")).unwrap();
        std::fs::write(dir.join("fleetr/fleetr.k"), "# stale editor copy\n").unwrap();
        std::fs::create_dir_all(dir.join("helper")).unwrap();
        std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
        let main = dir.join("main.k");
        std::fs::write(&main, &text).unwrap();
        let objs = kcl::eval_files(&[&main], &[]);
        // Anchored in-memory texts beside the same layout resolve too.
        let anchored = kcl::eval_sources_anchored(&dir, &[("main.k", &text)], &[]);
        std::fs::remove_dir_all(&dir).ok();
        let objs = objs.unwrap_or_else(|e| panic!("{tag}: {e}"));
        assert_eq!(objs.len(), 1, "{tag}: {objs:?}");
        assert_eq!(objs[0]["spec"]["replicas"], replicas, "{tag}");
        let anchored = anchored.unwrap_or_else(|e| panic!("{tag} anchored: {e}"));
        assert_eq!(anchored[0]["spec"]["replicas"], replicas, "{tag} anchored");
    }
    // A flat `fleetr.k` beside the manifest (no `fleetr/` directory) must
    // not duplicate the package either.
    let dir = manifest_dir("editor-flat");
    std::fs::write(dir.join("fleetr.k"), "# stale editor copy\n").unwrap();
    let main = dir.join("main.k");
    std::fs::write(&main, WEB_IMPORTED).unwrap();
    let objs = kcl::eval_files(&[&main], &[]);
    std::fs::remove_dir_all(&dir).ok();
    let objs = objs.unwrap_or_else(|e| panic!("flat fleetr.k: {e}"));
    assert_eq!(objs[0]["spec"]["replicas"], 2);
}

#[test]
fn sibling_import_without_import_fleetr_resolves_beside_the_manifest() {
    // Plain and relative sibling imports evaluate in the un-imported form
    // when the manifest has a real path, with the schema names still
    // unqualified. A bogus `fleetr.k` beside the manifest must not shadow
    // the generated schema, and the supplied text is what evaluates.
    for import in ["import helper", "import .helper"] {
        let dir = manifest_dir("sibling-unimported");
        std::fs::create_dir_all(dir.join("helper")).unwrap();
        std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
        std::fs::write(dir.join("fleetr.k"), "Deployment = {}\n").unwrap();
        let main = dir.join("main.k");
        std::fs::write(&main, "this is not evaluated\n").unwrap();
        let text = format!(
            "{import}\n{}",
            WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
        );
        let objs = kcl::eval_named_files(&[(&main, &text)], &[]);
        std::fs::remove_dir_all(&dir).ok();
        let objs = objs.unwrap_or_else(|e| panic!("{import}: {e}"));
        assert_eq!(objs.len(), 1, "{import}: {objs:?}");
        assert_eq!(objs[0]["spec"]["replicas"], 7, "{import}: from helper");
    }
}

#[test]
fn single_file_and_nested_sibling_imports_resolve_without_import_fleetr() {
    // A single-file `helper.k` sibling, and a sibling package whose own
    // plain import of a further sibling must resolve from the package root.
    let dir = manifest_dir("sibling-unimported-nested");
    std::fs::write(dir.join("helper.k"), "replicas = 7\n").unwrap();
    let main = dir.join("main.k");
    let text = format!(
        "import helper\n{}",
        WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
    );
    std::fs::write(&main, &text).unwrap();
    let objs = kcl::eval_files(&[&main], &[]);
    std::fs::remove_file(dir.join("helper.k")).unwrap();
    std::fs::create_dir_all(dir.join("helper")).unwrap();
    std::fs::create_dir_all(dir.join("other")).unwrap();
    std::fs::write(dir.join("other/other.k"), "base = 7\n").unwrap();
    std::fs::write(
        dir.join("helper/helper.k"),
        "import other\nreplicas = other.base\n",
    )
    .unwrap();
    let nested = kcl::eval_files(&[&main], &[]);
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(objs.unwrap()[0]["spec"]["replicas"], 7);
    assert_eq!(nested.unwrap()[0]["spec"]["replicas"], 7);
}

#[test]
fn type_error_inside_a_sibling_reports_the_sibling_file() {
    // The sibling is reached through a temporary package directory; its
    // errors must name the real sibling file as given, never the
    // temporary directory.
    let (dir, rel_dir) = relative_manifest_dir("sibling-unimported-err");
    std::fs::create_dir_all(dir.join("helper")).unwrap();
    std::fs::write(dir.join("helper/helper.k"), "replicas: int = \"seven\"\n").unwrap();
    let text = format!(
        "import helper\n{}",
        WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
    );
    std::fs::write(dir.join("main.k"), &text).unwrap();
    let rel = format!("{rel_dir}/main.k");
    let err = kcl::eval_named_files(&[(std::path::Path::new(&rel), &text)], &[]);
    std::fs::remove_dir_all(&dir).ok();
    let msg = err.unwrap_err().to_string();
    assert!(msg.contains("expected int"), "{msg}");
    assert!(
        msg.contains(&format!("{rel_dir}/helper/helper.k:")),
        "error names the sibling file as given: {msg}"
    );
    assert!(
        !msg.contains("fleetr-manifest-"),
        "no temporary name: {msg}"
    );
    assert!(!msg.contains("fleetr-virtual"), "{msg}");
}

#[test]
fn missing_sibling_without_import_fleetr_is_a_plain_located_error() {
    // With a real path the sibling would resolve if it existed, so a
    // missing one is a plain missing package: no `import fleetr` hint, and
    // locations name the manifest as given.
    let (dir, rel_dir) = relative_manifest_dir("sibling-unimported-missing");
    let text = format!(
        "import .helper\n{}",
        WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
    );
    std::fs::write(dir.join("main.k"), &text).unwrap();
    let rel = format!("{rel_dir}/main.k");
    let err = kcl::eval_named_files(&[(std::path::Path::new(&rel), &text)], &[]);
    std::fs::remove_dir_all(&dir).ok();
    let msg = err.unwrap_err().to_string();
    assert!(msg.contains("helper"), "error names the package: {msg}");
    assert!(msg.contains(&rel), "error names the path as given: {msg}");
    assert!(
        !msg.contains("sibling package imports require"),
        "no hint when the path is real: {msg}"
    );
    assert!(
        !msg.contains("fleetr-manifest-"),
        "no temporary name: {msg}"
    );
    assert!(!msg.contains("fleetr-virtual"), "{msg}");
}

#[test]
fn sibling_import_without_a_real_path_gets_an_actionable_hint() {
    // An in-memory source has no directory to resolve siblings against;
    // the error keeps the evaluator's own text and appends the real-path
    // hint, for plain and relative imports alike.
    for import in ["import helper", "import .helper"] {
        let text = format!(
            "{import}\n{}",
            WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
        );
        let msg = kcl::eval("main.k", &text, &[]).unwrap_err().to_string();
        assert!(
            msg.contains("helper"),
            "{import}: original error kept: {msg}"
        );
        assert!(
            msg.contains("main.k"),
            "{import}: names the manifest: {msg}"
        );
        assert!(
            msg.contains("sibling package imports resolve beside a manifest file on disk"),
            "{import}: hint appended: {msg}"
        );
        assert!(!msg.contains("fleetr-virtual"), "{import}: {msg}");
    }
}

#[test]
fn sibling_import_from_an_in_memory_source_fails_in_the_import_form_too() {
    // Adding `import fleetr` does not rescue an in-memory source: it still
    // evaluates under virtual names with no directory to resolve siblings
    // against. Only a real path (either form) resolves them, and the error
    // carries the same real-path hint as the un-imported form.
    let text = "import fleetr\nimport helper\n".to_string()
        + &WEB_IN_SCOPE
            .replace("Deployment", "fleetr.Deployment")
            .replace("replicas = 2", "replicas = helper.replicas");
    let msg = kcl::eval("main.k", &text, &[]).unwrap_err().to_string();
    assert!(msg.contains("helper"), "names the sibling: {msg}");
    assert!(
        msg.contains("sibling package imports resolve beside a manifest file on disk"),
        "hint appended: {msg}"
    );
    assert!(!msg.contains("fleetr-virtual"), "{msg}");
}

#[test]
fn anchored_in_memory_sources_resolve_siblings_in_both_forms() {
    // A caller holding manifest text anchors it at the directory its
    // sibling packages live beside: siblings resolve in the import form
    // and the un-imported form (plain and relative), and the supplied text
    // is evaluated even when a different, valid file with the display name
    // sits in the anchor directory.
    let forms: Vec<(&str, String)> = vec![
        ("import fleetr", sibling_manifest()),
        (
            "un-imported",
            format!(
                "import helper\n{}",
                WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
            ),
        ),
        (
            "un-imported relative",
            format!(
                "import .helper\n{}",
                WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
            ),
        ),
    ];
    for (form, text) in forms {
        let dir = manifest_dir("sibling-anchored");
        std::fs::create_dir_all(dir.join("helper")).unwrap();
        std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
        // A valid manifest with the display name, replicas 99: evaluating
        // the file on disk instead of the supplied text would show 99.
        std::fs::write(
            dir.join("main.k"),
            WEB_IN_SCOPE.replace("replicas = 2", "replicas = 99"),
        )
        .unwrap();
        let objs = kcl::eval_sources_anchored(&dir, &[("main.k", &text)], &[]);
        std::fs::remove_dir_all(&dir).ok();
        let objs = objs.unwrap_or_else(|e| panic!("{form}: {e}"));
        assert_eq!(objs.len(), 1, "{form}: {objs:?}");
        assert_eq!(
            objs[0]["spec"]["replicas"], 7,
            "{form}: supplied text and helper win over the file on disk"
        );
    }
    // Several anchored texts evaluate as one program, and an anchored
    // text with no sibling imports evaluates as before.
    let dir = manifest_dir("sibling-anchored-multi");
    std::fs::create_dir_all(dir.join("helper")).unwrap();
    std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
    let main = WEB_IMPORTED.replace("replicas = 2", "replicas = replicas");
    let objs = kcl::eval_sources_anchored(
        &dir,
        &[
            ("common.k", "import helper\nreplicas = helper.replicas\n"),
            ("main.k", &main),
        ],
        &[],
    );
    let plain = kcl::eval_sources_anchored(&dir, &[("main.k", WEB_IN_SCOPE)], &[]);
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(objs.unwrap()[0]["spec"]["replicas"], 7);
    assert_eq!(plain.unwrap()[0]["spec"]["replicas"], 2);
}

#[test]
fn anchored_errors_keep_display_names_and_sibling_real_paths() {
    // Error locations keep the caller-supplied display name, and an error
    // inside a sibling package names its real path under the anchor.
    let dir = manifest_dir("sibling-anchored-err");
    std::fs::create_dir_all(dir.join("helper")).unwrap();
    std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
    let bad = "import helper\nx = Deployment {metadata.name = 5}\n";
    let msg = kcl::eval_sources_anchored(&dir, &[("buffer-1", bad)], &[])
        .unwrap_err()
        .to_string();
    assert!(msg.contains("buffer-1"), "display name kept: {msg}");
    assert!(
        !msg.contains("fleetr-manifest-"),
        "no temporary name: {msg}"
    );
    assert!(!msg.contains("fleetr-virtual"), "{msg}");

    std::fs::write(dir.join("helper/helper.k"), "replicas: int = \"seven\"\n").unwrap();
    let text = format!(
        "import helper\n{}",
        WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
    );
    let msg = kcl::eval_sources_anchored(&dir, &[("buffer-1", &text)], &[])
        .unwrap_err()
        .to_string();
    let sibling = dir.join("helper/helper.k");
    std::fs::remove_dir_all(&dir).ok();
    assert!(
        msg.contains(&format!("{}:", sibling.display())),
        "error names the sibling real path: {msg}"
    );
    assert!(
        !msg.contains("fleetr-manifest-"),
        "no temporary name: {msg}"
    );
}

#[test]
fn anchored_missing_sibling_errors_without_the_unanchored_hint() {
    // With an anchor the sibling would resolve if it existed, so a missing
    // one is a plain missing package in either form: no hint. The same
    // text unanchored still gets the hint.
    for (form, text) in [
        ("import fleetr", sibling_manifest()),
        (
            "un-imported",
            format!(
                "import helper\n{}",
                WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
            ),
        ),
    ] {
        let dir = manifest_dir("sibling-anchored-missing");
        let msg = kcl::eval_sources_anchored(&dir, &[("main.k", &text)], &[])
            .unwrap_err()
            .to_string();
        std::fs::remove_dir_all(&dir).ok();
        assert!(msg.contains("helper"), "{form}: names the package: {msg}");
        assert!(msg.contains("main.k"), "{form}: names the manifest: {msg}");
        assert!(
            !msg.contains("sibling package imports resolve beside"),
            "{form}: no hint when anchored: {msg}"
        );
        assert!(!msg.contains("fleetr-manifest-"), "{form}: {msg}");
        assert!(!msg.contains("fleetr-virtual"), "{form}: {msg}");

        let msg = kcl::eval("main.k", &text, &[]).unwrap_err().to_string();
        assert!(
            msg.contains("sibling package imports resolve beside a manifest file on disk"),
            "{form}: unanchored hint unchanged: {msg}"
        );
    }

    // An anchor directory that does not exist is named in the error, with
    // no hint: the anchor was given, it is just wrong.
    let dir = manifest_dir("sibling-anchored-no-dir");
    let missing = dir.join("nope");
    let msg = kcl::eval_sources_anchored(&missing, &[("main.k", &sibling_manifest())], &[])
        .unwrap_err()
        .to_string();
    std::fs::remove_dir_all(&dir).ok();
    assert!(
        msg.contains(&missing.display().to_string()),
        "error names the anchor: {msg}"
    );
    assert!(
        !msg.contains("sibling package imports resolve beside"),
        "no hint when anchored: {msg}"
    );
}

#[test]
fn unanchored_source_named_with_its_directory_resolves_siblings_in_both_forms() {
    // No anchor argument and no real path: the directory carried by the
    // in-memory source's name is where its sibling packages live, so both
    // forms resolve them through the temporary package, exactly as an
    // anchored source does. The supplied text is evaluated, never a
    // same-named file in that directory.
    let forms: Vec<(&str, String)> = vec![
        ("import fleetr", sibling_manifest()),
        (
            "un-imported",
            format!(
                "import helper\n{}",
                WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
            ),
        ),
        (
            "un-imported relative",
            format!(
                "import .helper\n{}",
                WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
            ),
        ),
    ];
    for (form, text) in forms {
        let dir = manifest_dir("sibling-unanchored-named");
        std::fs::create_dir_all(dir.join("helper")).unwrap();
        std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
        // A valid manifest at the named path, replicas 99: evaluating the
        // file on disk instead of the supplied text would show 99. A flat
        // editor-copy schema beside it must not shadow the generated one.
        std::fs::write(
            dir.join("main.k"),
            WEB_IN_SCOPE.replace("replicas = 2", "replicas = 99"),
        )
        .unwrap();
        std::fs::write(dir.join("fleetr.k"), "bogus\n").unwrap();
        let name = dir.join("main.k").display().to_string();
        let objs = kcl::eval_sources(&[(&name, &text)], &[]);
        std::fs::remove_dir_all(&dir).ok();
        let objs = objs.unwrap_or_else(|e| panic!("{form}: {e}"));
        assert_eq!(objs.len(), 1, "{form}: {objs:?}");
        assert_eq!(
            objs[0]["spec"]["replicas"], 7,
            "{form}: supplied text and helper win over the file on disk"
        );
    }

    // Error locations still name the real source as given, and an error
    // inside the sibling names its real path under that directory.
    let dir = manifest_dir("sibling-unanchored-named-err");
    std::fs::create_dir_all(dir.join("helper")).unwrap();
    std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
    let name = dir.join("buffer.k").display().to_string();
    let bad = "import helper\nx = Deployment {metadata.name = 5}\n";
    let msg = kcl::eval_sources(&[(&name, bad)], &[])
        .unwrap_err()
        .to_string();
    assert!(msg.contains(&name), "real source named: {msg}");
    assert!(
        !msg.contains("fleetr-manifest-") && !msg.contains("fleetr-virtual"),
        "no temporary or virtual name: {msg}"
    );

    std::fs::write(dir.join("helper/helper.k"), "replicas: int = \"seven\"\n").unwrap();
    let text = format!(
        "import helper\n{}",
        WEB_IN_SCOPE.replace("replicas = 2", "replicas = helper.replicas")
    );
    let msg = kcl::eval_sources(&[(&name, &text)], &[])
        .unwrap_err()
        .to_string();
    let sibling = dir.join("helper/helper.k");
    std::fs::remove_dir_all(&dir).ok();
    assert!(
        msg.contains(&format!("{}:", sibling.display())),
        "error names the sibling real path: {msg}"
    );
    assert!(
        !msg.contains("fleetr-manifest-") && !msg.contains("fleetr-virtual"),
        "no temporary or virtual name: {msg}"
    );
}

#[test]
fn type_error_without_import_fleetr_has_no_sibling_hint() {
    // A plain type error is unrelated to imports: no hint, whether or not
    // the manifest imports something resolvable or mentions a sibling
    // import only in a comment.
    for code in [
        "x = Deployment {metadata.name = 5}\n",
        "import math\nx = Deployment {metadata.name = 5}\n",
        "# import helper\nx = Deployment {metadata.name = 5}\n",
    ] {
        let msg = kcl::eval("main.k", code, &[]).unwrap_err().to_string();
        assert!(msg.contains("main.k"), "{msg}");
        assert!(
            !msg.contains("sibling package imports require"),
            "no hint for {code:?}: {msg}"
        );
    }
}

#[test]
fn stdlib_attribute_error_without_import_fleetr_has_no_sibling_hint() {
    // `math` is a KCL system module that resolves fine in the un-imported
    // form, so an attribute error naming it is unrelated to sibling
    // imports and must not get the hint, even though its wording
    // ("attribute ... not found in 'module 'math''") matches the shape of
    // an unresolved sibling import.
    let msg = kcl::eval("main.k", "import math\nx = math.nope_not_found\n", &[])
        .unwrap_err()
        .to_string();
    assert!(msg.contains("nope_not_found"), "original error kept: {msg}");
    assert!(msg.contains("main.k"), "{msg}");
    assert!(
        !msg.contains("sibling package imports require"),
        "no hint for a resolvable stdlib import: {msg}"
    );
    assert!(!msg.contains("fleetr-virtual"), "{msg}");
}

/// Deployment `web` written at 1000 ms (replicas 2) and again at 2000 ms (replicas 5).
fn timed() -> InProcess {
    let mut c = InProcess::default();
    c.api.set_time(1000);
    ok(&mut c, "apply -f m", DEPLOY);
    c.api.set_time(2000);
    ok(&mut c, "apply -f m", &DEPLOY.replace(":2,", ":5,"));
    c
}

#[test]
fn at_time_matches_at_rev_for_get_list_and_json() {
    let mut c = timed();
    for (time, rev) in [("1500", 1), ("2000", 2), ("2500", 2)] {
        for cmd in [
            "get deployment web",
            "get deployment",
            "-o json get deployment web",
        ] {
            let by_time = ok(&mut c, &format!("{cmd} --at-time {time}"), "");
            let by_rev = ok(&mut c, &format!("{cmd} --at-rev {rev}"), "");
            assert_eq!(by_time, by_rev, "{cmd} at {time}");
        }
    }
    assert!(
        ok(&mut c, "get deployment web --at-time 1500", "").contains("2         0      -      1")
    );
    assert!(
        ok(&mut c, "get deployment web --at-time 2000", "").contains("5         0      -      2")
    );
    // Before the first write nothing existed.
    assert_eq!(
        ctl(&mut c, "get deployment web --at-time 999", "")
            .unwrap_err()
            .to_string(),
        "not found"
    );
    assert_eq!(
        ok(&mut c, "get deployment --at-time 999", ""),
        "NAME  REPLICAS  READY  STATE  REV\n"
    );
}

#[test]
fn at_time_rfc3339_forms_agree_with_epoch_ms() {
    let mut c = timed();
    // 1970-01-01T00:00:01.500Z == 1500 ms; the same instant with an offset.
    for t in [
        "1970-01-01T00:00:01.500Z",
        "1970-01-01T09:00:01.5+09:00",
        "1969-12-31T19:00:01.500-05:00",
    ] {
        assert_eq!(parse_time(t), Ok(1500), "{t}");
        assert!(ok(&mut c, &format!("get deployment web --at-time {t}"), "")
            .contains("2         0      -      1"));
    }
    // Known fixed point: 2026-12-14T03:00:00+09:00 == 2026-12-13T18:00:00Z.
    assert_eq!(parse_time("2026-12-13T18:00:00Z"), Ok(1_797_184_800_000));
    assert_eq!(
        parse_time("2026-12-14T03:00:00+09:00"),
        Ok(1_797_184_800_000)
    );
    assert_eq!(parse_time("1797184800000"), Ok(1_797_184_800_000));
    // Leap day and non-leap century.
    assert_eq!(parse_time("2024-02-29T00:00:00Z"), Ok(1_709_164_800_000));
    assert!(parse_time("2100-02-29T00:00:00Z").is_err());
    assert_eq!(parse_time("2000-02-29T00:00:00Z"), Ok(951_782_400_000));
}

#[test]
fn at_time_rejects_bad_input_before_touching_the_client() {
    let mut c = timed();
    let rev = c.api.current_revision();
    for bad in [
        "2026-12-14T03:00:00",
        "2026-12-14",
        "yesterday",
        "-5m",
        "2026-13-01T00:00:00Z",
        "2026-12-14T24:00:00Z",
        "2026-12-14T03:00:00+9:00",
        "2026-12-14T03:00:00+24:00",
        "2026-12-14T03:00:00+09:60",
        "2026-12-00T00:00:00Z",
        "1970-01-01T00:00:01.Z",
        "18446744073709551616",
        "",
    ] {
        let flag = format!("--at-time={bad}");
        let args = ["ctl", "get", "deployment", flag.as_str()];
        let err = Cli::try_parse_from(args).unwrap_err().to_string();
        assert!(
            err.contains("RFC 3339") && err.contains("epoch milliseconds"),
            "{bad}: {err}"
        );
    }
    let msg = ctl(&mut c, "get deployment web --at-time 1 --at-rev 1", "")
        .unwrap_err()
        .to_string();
    assert!(msg.contains("cannot be used with"), "{msg}");
    assert_eq!(c.api.current_revision(), rev);
}

#[test]
fn at_time_surfaces_compaction_unchanged() {
    let mut c = timed();
    c.api.compact(2).unwrap();
    let by_rev = ctl(&mut c, "get deployment web --at-rev 1", "")
        .unwrap_err()
        .to_string();
    let by_time = ctl(&mut c, "get deployment web --at-time 1500", "")
        .unwrap_err()
        .to_string();
    assert_eq!(by_time, by_rev);
    assert!(by_time.contains("compacted"), "{by_time}");
}

const NODE: &str = r#"{"kind":"Node","metadata":{"name":"a"},
  "spec":{"capacity":{"cpuMillis":1000,"memoryBytes":1048576}}}"#;

fn events(c: &mut InProcess) -> Value {
    serde_json::from_str(&ok(c, "audit -o json", "")).unwrap()
}

#[test]
fn scale_changes_only_replicas_and_keeps_status() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    let mut d: Deployment = c.api.get("web", None).unwrap();
    d.status.ready_replicas = 2;
    c.api.update_status(d, Audit::new("ctrl", None)).unwrap();
    let before: Value =
        serde_json::from_str(&ok(&mut c, "get deployment web -o json", "")).unwrap();

    assert_eq!(
        ok(
            &mut c,
            "scale deployment/web --replicas 5 --as al --reason burst",
            ""
        ),
        "deployment/web scaled to 5\n"
    );
    let mut after: Value =
        serde_json::from_str(&ok(&mut c, "get deployment web -o json", "")).unwrap();
    assert_eq!(after["spec"]["replicas"], 5);
    assert_eq!(after["status"]["readyReplicas"], 2);
    // Everything except replicas and the new resourceVersion is byte-identical.
    after["spec"]["replicas"] = before["spec"]["replicas"].clone();
    after["metadata"]["resourceVersion"] = before["metadata"]["resourceVersion"].clone();
    assert_eq!(after, before);

    // Scale to zero, in the two-word form.
    assert_eq!(
        ok(&mut c, "scale deployment web --replicas 0", ""),
        "deployment/web scaled to 0\n"
    );
    let d: Deployment = c.api.get("web", None).unwrap();
    assert_eq!((d.spec.replicas, d.status.ready_replicas), (0, 2));

    let ev = events(&mut c);
    let last = &ev[ev.as_array().unwrap().len() - 2];
    assert_eq!(
        (last["actor"].as_str(), last["reason"].as_str()),
        (Some("al"), Some("burst"))
    );
    let last = ev.as_array().unwrap().last().unwrap();
    assert_eq!(last["reason"], "scale", "default reason");
}

#[test]
fn scale_to_current_count_writes_nothing() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    let rev = c.api.current_revision();
    assert_eq!(
        ok(&mut c, "scale deployment/web --replicas 2", ""),
        "deployment/web unchanged\n"
    );
    assert_eq!(c.api.current_revision(), rev);
}

#[test]
fn scale_rejects_bad_targets_and_writes_nothing() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    ok(&mut c, "apply -f m", NODE);
    let rev = c.api.current_revision();
    for (args, want) in [
        ("scale node/a --replicas 1", "only deployments"),
        ("scale pod x --replicas 1", "only deployments"),
        ("scale deployment/web --replicas -1", "negative"),
        ("scale deployment --replicas 1", "expected"),
        ("scale deployment/web extra --replicas 1", "expected"),
        ("scale deployment/ --replicas 1", "empty"),
        ("scale widget/web --replicas 1", "unknown kind"),
    ] {
        let err = ctl(&mut c, args, "").unwrap_err().to_string();
        assert!(err.contains(want), "{args}: {err}");
    }
    let err = ctl(&mut c, "scale deployment/nope --replicas 1", "").unwrap_err();
    assert!(matches!(err, Error::Api(ApiError::NotFound)), "{err:?}");
    assert_eq!(c.api.current_revision(), rev);
}

#[test]
fn cordon_and_uncordon_flip_unschedulable_and_noop_when_repeated() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", NODE);
    let rev = c.api.current_revision();

    assert_eq!(ok(&mut c, "uncordon a", ""), "node/a unchanged\n");
    assert_eq!(
        c.api.current_revision(),
        rev,
        "uncordon of a schedulable node writes nothing"
    );

    assert_eq!(
        ok(&mut c, "cordon a --as al --reason maint", ""),
        "node/a cordoned\n"
    );
    let n: fleetr_api::types::Node = c.api.get("a", None).unwrap();
    assert!(n.spec.unschedulable);
    let rev = c.api.current_revision();
    assert_eq!(ok(&mut c, "cordon a", ""), "node/a unchanged\n");
    assert_eq!(c.api.current_revision(), rev);

    assert_eq!(ok(&mut c, "uncordon a", ""), "node/a uncordoned\n");
    let n: fleetr_api::types::Node = c.api.get("a", None).unwrap();
    assert!(!n.spec.unschedulable);
    assert_eq!(n.spec.capacity.cpu_millis, 1000, "other fields untouched");

    let ev = events(&mut c);
    let ev = ev.as_array().unwrap();
    assert_eq!(
        (ev[1]["actor"].as_str(), ev[1]["reason"].as_str()),
        (Some("al"), Some("maint"))
    );
    assert_eq!(ev[2]["reason"], "uncordon", "default reason");

    let err = ctl(&mut c, "cordon missing", "").unwrap_err();
    assert!(matches!(err, Error::Api(ApiError::NotFound)), "{err:?}");
}

/// A client whose `get` returns a stale snapshot: the update must surface `Conflict`
/// instead of silently retrying.
#[test]
fn scale_surfaces_a_concurrent_write_as_conflict() {
    struct Racy(InProcess);
    impl Client for Racy {
        fn get(&self, k: Kind, n: &str, at: Option<u64>) -> Result<Value, Error> {
            self.0.get(k, n, at)
        }
        fn list(&self, k: Kind, at: Option<u64>) -> Result<Vec<Value>, Error> {
            self.0.list(k, at)
        }
        fn create(&mut self, k: Kind, o: Value, a: Audit) -> Result<Value, Error> {
            self.0.create(k, o, a)
        }
        fn update(&mut self, k: Kind, o: Value, a: Audit) -> Result<Value, Error> {
            // Someone else writes between our read and our write.
            let mut other = o.clone();
            other["spec"]["replicas"] = json!(9);
            self.0.update(k, other, Audit::new("other", None))?;
            self.0.update(k, o, a)
        }
        fn delete(&mut self, k: Kind, n: &str, a: Audit) -> Result<u64, Error> {
            self.0.delete(k, n, a)
        }
        fn revision_at_time(&self, ms: u64) -> Result<u64, Error> {
            self.0.revision_at_time(ms)
        }
        fn audit(&self, f: Option<u64>) -> Result<Vec<Event>, Error> {
            self.0.audit(f)
        }
        fn logs(&self, p: &str, q: &fleetr_api::http::LogQuery) -> Result<String, Error> {
            self.0.logs(p, q)
        }
        fn top(
            &self,
            q: &fleetr_api::http::MetricsQuery,
        ) -> Result<fleetr_api::http::MetricsReport, Error> {
            self.0.top(q)
        }
    }
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    let mut r = Racy(c);
    let cli = Cli::try_parse_from(["ctl", "scale", "deployment/web", "--replicas", "3"]).unwrap();
    let err = run(cli, &mut r, &mut |_| unreachable!()).unwrap_err();
    assert!(
        matches!(err, Error::Api(ApiError::Conflict { actual: 2 })),
        "{err:?}"
    );
    let d: Deployment = r.0.api.get("web", None).unwrap();
    assert_eq!(d.spec.replicas, 9, "our write did not land");
}

fn audit_rows(c: &mut InProcess) -> usize {
    ok(c, "audit", "").lines().count() - 1
}

#[test]
fn dry_run_on_a_fresh_manifest_reports_creates_and_writes_nothing() {
    let mut c = InProcess::default();
    let out = ok(&mut c, "apply -f m --dry-run", DEPLOY);
    assert_eq!(out, "deployment/web would be created\n");
    assert_eq!(c.api.current_revision(), 0, "no revision consumed");
    assert_eq!(audit_rows(&mut c), 0, "no audit row");
    assert!(c.api.get::<Deployment>("web", None).is_err());
}

#[test]
fn dry_run_shows_the_exact_diff_and_leaves_the_object_untouched() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    let rev = c.api.current_revision();
    let rows = audit_rows(&mut c);
    let changed = DEPLOY
        .replace("\"replicas\":2", "\"replicas\":5")
        .replace("oci:/img", "oci:/img2")
        .replace(
            r#""name":"web"}"#,
            r#""name":"web","labels":{"tier":"front"}}"#,
        );
    let out = ok(&mut c, "apply -f m --dry-run", &changed);
    let lines: Vec<_> = out.lines().collect();
    assert_eq!(lines[0], "deployment/web would be updated", "{out}");
    assert!(lines.contains(&"  /spec/replicas: 2 -> 5"), "{out}");
    assert!(out.contains("/metadata/labels/tier"), "{out}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("/spec/template/spec/containers")),
        "{out}"
    );
    // Paths are sorted and server-owned fields never show up.
    let paths: Vec<_> = lines[1..]
        .iter()
        .map(|l| l.trim().split(':').next().unwrap())
        .collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted, "{out}");
    assert!(
        !out.contains("status") && !out.contains("resourceVersion"),
        "{out}"
    );

    assert_eq!(c.api.current_revision(), rev);
    assert_eq!(audit_rows(&mut c), rows);
    let d: Deployment = c.api.get("web", None).unwrap();
    assert_eq!(d.spec.replicas, 2, "stored object untouched");
    // The same manifest really applied is the change the dry run described.
    assert_eq!(
        ok(&mut c, "apply -f m", &changed),
        "deployment/web configured\n"
    );
}

#[test]
fn dry_run_of_an_unchanged_manifest_reports_unchanged_even_with_server_status() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    let mut d: Deployment = c.api.get("web", None).unwrap();
    d.status.ready_replicas = 2;
    c.api.update_status(d, Audit::new("ctrl", None)).unwrap();
    assert_eq!(
        ok(&mut c, "apply -f m --dry-run", DEPLOY),
        "deployment/web unchanged\n"
    );
}

#[test]
fn dry_run_with_an_invalid_object_errors_like_apply_and_writes_nothing() {
    let mut c = InProcess::default();
    let bad = DEPLOY.replace("\"replicas\":2", "\"replicas\":-1");
    let arr = format!(r#"[{}, {}]"#, DEPLOY.replace("web", "good"), bad);
    let dry = ctl(&mut c, "apply -f m --dry-run", &arr)
        .unwrap_err()
        .to_string();
    let real = ctl(&mut c, "apply -f m", &bad).unwrap_err().to_string();
    assert_eq!(dry, real);
    assert!(
        dry.starts_with("invalid: ") && dry.contains("spec.replicas"),
        "{dry}"
    );
    assert_eq!(c.api.current_revision(), 0);
    // Parse errors are identical too.
    let unknown = DEPLOY.replace(r#""replicas""#, r#""replica":1,"replicas""#);
    assert_eq!(
        ctl(&mut c, "apply -f m --dry-run", &unknown)
            .unwrap_err()
            .to_string(),
        ctl(&mut c, "apply -f m", &unknown).unwrap_err().to_string()
    );
}

#[test]
fn dry_run_reports_a_stale_resource_version_as_a_conflict() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    ok(
        &mut c,
        "apply -f m",
        &DEPLOY.replace("\"replicas\":2", "\"replicas\":3"),
    );
    let stale = DEPLOY.replace(r#""name":"web""#, r#""name":"web","resourceVersion":1"#);
    let dry = ctl(&mut c, "apply -f m --dry-run", &stale)
        .unwrap_err()
        .to_string();
    let real = ctl(&mut c, "apply -f m", &stale).unwrap_err().to_string();
    assert_eq!(dry, real);
    assert!(dry.starts_with("conflict"), "{dry}");
}

#[test]
fn dry_run_reports_a_bound_pods_node_name_change_like_apply() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", BARE_POD);
    ok(&mut c, "apply -f m", NODE);
    let p: Pod = c.api.get("p", None).unwrap();
    let n: fleetr_api::types::Node = c.api.get("a", None).unwrap();
    c.api
        .bind(
            "p",
            p.metadata.resource_version,
            "a",
            n.metadata.resource_version,
            Audit::new("sched", None),
        )
        .unwrap();
    let rev = c.api.current_revision();

    // Leaving nodeName unset, or repeating the bound node, is unchanged.
    assert_eq!(
        ok(&mut c, "apply -f m --dry-run", BARE_POD),
        "pod/p unchanged\n"
    );
    let same = BARE_POD.replace(r#""spec":{"#, r#""spec":{"nodeName":"a","#);
    assert_eq!(
        ok(&mut c, "apply -f m --dry-run", &same),
        "pod/p unchanged\n"
    );

    // Naming a different node errors exactly as the real apply does, and writes nothing.
    let other = BARE_POD.replace(r#""spec":{"#, r#""spec":{"nodeName":"n2","#);
    let dry = ctl(&mut c, "apply -f m --dry-run", &other)
        .unwrap_err()
        .to_string();
    let real = ctl(&mut c, "apply -f m", &other).unwrap_err().to_string();
    assert_eq!(dry, real);
    assert!(
        dry.contains("spec.nodeName") && dry.contains("Immutable"),
        "{dry}"
    );
    assert_eq!(c.api.current_revision(), rev, "dry run writes nothing");
    let p: Pod = c.api.get("p", None).unwrap();
    assert_eq!(p.spec.node_name.as_deref(), Some("a"));
}

#[test]
fn dry_run_reports_immutable_selector_and_owner_changes_like_apply() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    let rev = c.api.current_revision();

    // A changed selector (with its template label, so the object itself is valid)
    // errors exactly as the real apply does.
    let reselected = DEPLOY.replace(r#""app":"web""#, r#""app":"api""#);
    let dry = ctl(&mut c, "apply -f m --dry-run", &reselected)
        .unwrap_err()
        .to_string();
    let real = ctl(&mut c, "apply -f m", &reselected)
        .unwrap_err()
        .to_string();
    assert_eq!(dry, real);
    assert!(
        dry.contains("spec.selector") && dry.contains("Immutable"),
        "{dry}"
    );

    // So does adding an owner the stored object does not have.
    let owned = DEPLOY.replace(
        r#""name":"web"}"#,
        r#""name":"web","owner":{"kind":"Deployment","name":"parent","incarnation":1}}"#,
    );
    let dry = ctl(&mut c, "apply -f m --dry-run", &owned)
        .unwrap_err()
        .to_string();
    let real = ctl(&mut c, "apply -f m", &owned).unwrap_err().to_string();
    assert_eq!(dry, real);
    assert!(
        dry.contains("metadata.owner") && dry.contains("Immutable"),
        "{dry}"
    );
    assert_eq!(c.api.current_revision(), rev, "dry run writes nothing");

    // A stale resourceVersion still wins over the immutable-field error, as in apply.
    ok(
        &mut c,
        "apply -f m",
        &DEPLOY.replace("\"replicas\":2", "\"replicas\":3"),
    );
    let stale = reselected.replace(r#""name":"web""#, r#""name":"web","resourceVersion":1"#);
    let dry = ctl(&mut c, "apply -f m --dry-run", &stale)
        .unwrap_err()
        .to_string();
    let real = ctl(&mut c, "apply -f m", &stale).unwrap_err().to_string();
    assert_eq!(dry, real);
    assert!(dry.starts_with("conflict"), "{dry}");
}

#[test]
fn dry_run_json_shape_is_pinned() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    let both = format!(
        "[{}, {}]",
        DEPLOY.replace("\"replicas\":2", "\"replicas\":5"),
        DEPLOY.replace("web", "api")
    );
    let out = ok(&mut c, "-o json apply -f m --dry-run", &both);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v,
        json!([
            {"kind": "deployment", "name": "web", "action": "update",
             "changes": [{"path": "/spec/replicas", "old": 2, "new": 5}]},
            {"kind": "deployment", "name": "api", "action": "create", "changes": []},
        ])
    );
}

#[test]
fn dry_run_works_for_kcl_manifests_with_defines_and_rejects_defines_on_json() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m.k", SHOP);
    let out = ok(&mut c, "apply -f m.k -D env=prod --dry-run", SHOP);
    assert_eq!(
        out.lines().next(),
        Some("deployment/api would be updated"),
        "{out}"
    );
    assert!(out.contains("  /spec/replicas: 1 -> 3"), "{out}");
    assert!(out.contains("deployment/db unchanged"), "{out}");
    let err = ctl(&mut c, "apply -f m --dry-run -D a=b", DEPLOY).unwrap_err();
    assert!(matches!(err, Error::Manifest(_)));
}

#[test]
fn dry_run_sees_an_object_named_twice_like_apply_does() {
    let mut c = InProcess::default();
    let twice = format!(
        "[{DEPLOY}, {}]",
        DEPLOY.replace("\"replicas\":2", "\"replicas\":4")
    );
    let out = ok(&mut c, "apply -f m --dry-run", &twice);
    assert!(
        out.starts_with("deployment/web would be created\ndeployment/web would be updated\n  /spec/replicas: 2 -> 4"),
        "{out}"
    );
    assert_eq!(c.api.current_revision(), 0);
}

#[test]
fn dry_run_requires_an_actor_like_apply() {
    let mut c = InProcess::default();
    for actor in ["", " "] {
        let cli = |extra: &str| {
            let mut args = vec!["ctl".to_string(), "apply".into(), "-f".into(), "m".into()];
            args.extend(extra.split_whitespace().map(String::from));
            let mut cli = Cli::try_parse_from(args).unwrap();
            cli.actor = Some(actor.to_string());
            cli
        };
        let mut read = |_: &str| Ok(DEPLOY.to_string());
        let dry = run(cli("--dry-run"), &mut c, &mut read)
            .unwrap_err()
            .to_string();
        let real = run(cli(""), &mut c, &mut read).unwrap_err().to_string();
        assert_eq!(dry, real);
        assert!(dry.contains("actor is required"), "{dry}");
    }
    assert_eq!(c.api.current_revision(), 0);
}

#[test]
fn dry_run_pins_added_and_removed_field_rendering() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    let labelled = DEPLOY.replace(
        r#""name":"web"}"#,
        r#""name":"web","labels":{"tier":"front"}}"#,
    );
    assert_eq!(
        ok(&mut c, "apply -f m --dry-run", &labelled),
        "deployment/web would be updated\n  /metadata/labels/tier: (added) \"front\"\n"
    );
    ok(&mut c, "apply -f m", &labelled);
    assert_eq!(
        ok(&mut c, "apply -f m --dry-run", DEPLOY),
        "deployment/web would be updated\n  /metadata/labels/tier: \"front\" (removed)\n"
    );
    let v: Value =
        serde_json::from_str(&ok(&mut c, "-o json apply -f m --dry-run", DEPLOY)).unwrap();
    assert_eq!(
        v[0]["changes"],
        json!([{"path": "/metadata/labels/tier", "old": "front", "new": null}])
    );
}

#[test]
fn diff_paths_are_json_pointers_so_dotted_keys_stay_unambiguous() {
    let paths = |old: Value, new: Value| {
        let mut changes = Vec::new();
        diff("", Some(&old), Some(&new), &mut changes);
        changes.into_iter().map(|c| c.path).collect::<Vec<_>>()
    };
    // Nested keys join with `/`.
    assert_eq!(
        paths(json!({"a": {"b": 1}}), json!({"a": {"b": 2}})),
        ["/a/b"]
    );
    // A single key literally named `a.b` is a different path from `a` then `b`.
    assert_eq!(paths(json!({"a.b": 1}), json!({"a.b": 2})), ["/a.b"]);
    // `/` escapes as `~1` and a literal `~` as `~0` (label keys contain both).
    assert_eq!(
        paths(
            json!({"app.kubernetes.io/name": "web", "a~b": 1}),
            json!({"app.kubernetes.io/name": "api", "a~b": 2}),
        ),
        ["/app.kubernetes.io~1name", "/a~0b"]
    );
    // The escaped path resolves back to the changed value.
    let new = json!({"app.kubernetes.io/name": "api"});
    assert_eq!(new.pointer("/app.kubernetes.io~1name"), Some(&json!("api")));
}

// ---- streaming: get -w and audit --follow ----

/// Lets `idle` write to the same server the stream reads from.
struct Shared(std::cell::RefCell<InProcess>);

impl Client for Shared {
    fn get(&self, _: Kind, _: &str, _: Option<u64>) -> Result<Value, Error> {
        unimplemented!()
    }
    fn list(&self, _: Kind, _: Option<u64>) -> Result<Vec<Value>, Error> {
        unimplemented!()
    }
    fn create(&mut self, _: Kind, _: Value, _: Audit) -> Result<Value, Error> {
        unimplemented!()
    }
    fn update(&mut self, _: Kind, _: Value, _: Audit) -> Result<Value, Error> {
        unimplemented!()
    }
    fn delete(&mut self, _: Kind, _: &str, _: Audit) -> Result<u64, Error> {
        unimplemented!()
    }
    fn revision_at_time(&self, _: u64) -> Result<u64, Error> {
        unimplemented!()
    }
    fn audit(&self, _: Option<u64>) -> Result<Vec<Event>, Error> {
        unimplemented!()
    }
    fn logs(&self, pod: &str, q: &fleetr_api::http::LogQuery) -> Result<String, Error> {
        self.0.borrow().logs(pod, q)
    }
    fn top(
        &self,
        q: &fleetr_api::http::MetricsQuery,
    ) -> Result<fleetr_api::http::MetricsReport, Error> {
        self.0.borrow().top(q)
    }
    fn list_with_rev(&self, kind: Kind) -> Result<(Vec<Value>, u64), Error> {
        self.0.borrow().list_with_rev(kind)
    }
    fn events_after(&self, k: Option<Kind>, a: Option<u64>) -> Result<(Vec<Event>, u64), Error> {
        self.0.borrow().events_after(k, a)
    }
}

type Step<'a> = Box<dyn FnMut(&mut InProcess) + 'a>;

/// Stream `args`; after each poll the next step runs (a write), and the stream stops once
/// the steps are used up. Returns every emitted chunk and the result.
fn streamed(c: InProcess, args: &str, steps: Vec<Step>) -> (Vec<String>, Result<(), Error>) {
    let cli = Cli::try_parse_from(std::iter::once("ctl").chain(args.split_whitespace())).unwrap();
    assert!(is_streaming(&cli));
    let shared = Shared(std::cell::RefCell::new(c));
    let mut out = Vec::new();
    let mut steps = steps.into_iter();
    let r = stream(
        cli,
        &shared,
        &mut |s| {
            out.push(s.to_string());
            Flow::Continue
        },
        &mut || match steps.next() {
            Some(mut step) => {
                step(&mut shared.0.borrow_mut());
                Flow::Continue
            }
            None => Flow::Stop,
        },
    );
    (out, r)
}

fn put_deploy(replicas: u32, name: &str) -> impl FnMut(&mut InProcess) + '_ {
    move |c| {
        let m = DEPLOY
            .replace("\"web\"", &format!("\"{name}\""))
            .replace(":2,", &format!(":{replicas},"));
        ok(c, "apply -f m --as t --reason r", &m);
    }
}

#[test]
fn get_watch_prints_snapshot_then_each_change_in_revision_order() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as t", DEPLOY); // rev 1
    let steps: Vec<Step> = vec![
        Box::new(put_deploy(5, "web")),  // rev 2
        Box::new(put_deploy(1, "web2")), // rev 3
        Box::new(|c| {
            ok(c, "delete deployment web --as t", "");
        }), // rev 4
    ];
    let (out, r) = streamed(c, "get deployment -w", steps);
    r.unwrap();
    assert_eq!(
        out,
        [
            "NAME  REPLICAS  READY  STATE  REV\nweb   2         0      -      1\n",
            "rev 2 put deployment/web REPLICAS=5 READY=0 STATE=-\n",
            "rev 3 put deployment/web2 REPLICAS=1 READY=0 STATE=-\n",
            "rev 4 delete deployment/web\n",
        ]
    );
}

#[test]
fn get_watch_of_one_name_ignores_other_objects_and_missing_name_errors() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as t", DEPLOY);
    let steps: Vec<Step> = vec![
        Box::new(put_deploy(1, "other")),
        Box::new(put_deploy(7, "web")),
    ];
    let (out, r) = streamed(c, "get deployment web -w", steps);
    r.unwrap();
    assert_eq!(out.len(), 2, "{out:?}");
    assert_eq!(
        out[1],
        "rev 3 put deployment/web REPLICAS=7 READY=0 STATE=-\n"
    );

    let (out, r) = streamed(InProcess::default(), "get deployment web -w", vec![]);
    assert!(matches!(r, Err(Error::Api(ApiError::NotFound))), "{r:?}");
    assert!(out.is_empty());
}

#[test]
fn get_watch_json_is_one_valid_object_per_line() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as t", DEPLOY);
    let steps: Vec<Step> = vec![
        Box::new(put_deploy(3, "web")),
        Box::new(|c| {
            ok(c, "delete deployment web --as t", "");
        }),
    ];
    let (out, r) = streamed(c, "get deployment -w -o json", steps);
    r.unwrap();
    let lines: Vec<Value> = out
        .iter()
        .map(|l| {
            assert!(
                l.ends_with('\n') && !l[..l.len() - 1].contains('\n'),
                "{l:?}"
            );
            serde_json::from_str(l).unwrap()
        })
        .collect();
    let summary: Vec<_> = lines
        .iter()
        .map(|l| (l["type"].as_str().unwrap(), l["rev"].as_u64().unwrap()))
        .collect();
    assert_eq!(summary, [("snapshot", 1), ("put", 2), ("delete", 3)]);
    assert_eq!(lines[1]["object"]["spec"]["replicas"], 3);
    assert!(lines[2]["object"].is_null());
    assert_eq!(lines[2]["name"], "web");
}

#[test]
fn describe_watch_reprints_on_change_ignores_others_and_exits_on_delete() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as alice --reason launch", DEPLOY); // rev 1
    let steps: Vec<Step> = vec![
        Box::new(|c| {
            ok(
                c,
                "scale deployment web --replicas 5 --as bob --reason scale-up",
                "",
            );
        }), // rev 2
        Box::new(put_deploy(1, "other")), // rev 3: not web, no re-print
        Box::new(|c| {
            ok(c, "delete deployment web --as carol", "");
        }), // rev 4: printed, then the stream ends
        Box::new(put_deploy(9, "web")),   // recreation must not be watched
    ];
    let (out, r) = streamed(c, "describe deployment web -w", steps);
    r.unwrap();
    assert_eq!(out.len(), 3, "{out:?}");
    assert!(
        out[0].starts_with("deployment/web  (resourceVersion 1)\n"),
        "{}",
        out[0]
    );
    assert!(out[0].contains("REPLICAS: 2\n"), "{}", out[0]);
    assert!(out[0].contains("launch"), "{}", out[0]);
    assert!(out[1].starts_with("--- rev 2 ---\n"), "{}", out[1]);
    assert!(out[1].contains("REPLICAS: 5\n"), "{}", out[1]);
    // The re-print carries the grown history, not only the change.
    assert!(
        out[1].contains("launch") && out[1].contains("scale-up"),
        "{}",
        out[1]
    );
    assert!(out[2].starts_with("--- rev 4 ---\n"), "{}", out[2]);
    assert!(
        out[2].contains("(deleted at revision 4 by carol; showing history)"),
        "{}",
        out[2]
    );
}

#[test]
fn describe_watch_ends_at_delete_even_when_recreated_in_the_same_poll() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as alice --reason launch", DEPLOY); // rev 1
    let steps: Vec<Step> = vec![
        // Delete and recreate between two polls: both events land in one batch.
        Box::new(|c| {
            ok(c, "delete deployment web --as carol", ""); // rev 2
            put_deploy(9, "web")(c); // rev 3: a new object, not watched
        }),
        Box::new(put_deploy(7, "web")), // rev 4: must never be printed
    ];
    let (out, r) = streamed(c, "describe deployment web -w", steps);
    r.unwrap();
    assert_eq!(out.len(), 2, "{out:?}");
    assert!(out[1].starts_with("--- rev 2 ---\n"), "{}", out[1]);
    assert!(
        out[1].contains("(deleted at revision 2 by carol; showing history)"),
        "{}",
        out[1]
    );
    assert!(!out[1].contains("REPLICAS: 9"), "{}", out[1]);
}

#[test]
fn describe_watch_json_is_one_object_per_print_and_missing_or_deleted_ends() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as alice --reason launch", DEPLOY); // rev 1
    let steps: Vec<Step> = vec![Box::new(put_deploy(3, "web"))]; // rev 2
    let (out, r) = streamed(c, "describe deployment web --watch -o json", steps);
    r.unwrap();
    let lines: Vec<Value> = out
        .iter()
        .map(|l| {
            assert!(
                l.ends_with('\n') && !l[..l.len() - 1].contains('\n'),
                "{l:?}"
            );
            serde_json::from_str(l).unwrap()
        })
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["type"], "describe");
    assert_eq!(lines[0]["rev"], 1);
    assert_eq!(lines[0]["found"], true);
    assert_eq!(lines[0]["object"]["spec"]["replicas"], 2);
    assert_eq!(lines[1]["rev"], 2);
    assert_eq!(lines[1]["object"]["spec"]["replicas"], 3);
    assert_eq!(lines[1]["events"].as_array().unwrap().len(), 2);

    // Never existed: NotFound and nothing printed, like the one-shot form.
    let (out, r) = streamed(InProcess::default(), "describe deployment ghost -w", vec![]);
    assert!(matches!(r, Err(Error::Api(ApiError::NotFound))), "{r:?}");
    assert!(out.is_empty());

    // Already deleted: history printed once, then the stream ends even though a
    // recreation step is waiting.
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as alice", DEPLOY);
    ok(&mut c, "delete deployment web --as bob", "");
    let steps: Vec<Step> = vec![Box::new(put_deploy(9, "web"))];
    let (out, r) = streamed(c, "describe deployment web -w", steps);
    r.unwrap();
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(
        out[0].contains("(deleted at revision 2 by bob; showing history)"),
        "{}",
        out[0]
    );
}

#[test]
fn describe_watch_reprints_even_when_the_change_reason_is_excluded() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as alice --reason launch", DEPLOY); // rev 1
    let steps: Vec<Step> = vec![Box::new(|c| {
        ok(
            c,
            "scale deployment web --replicas 5 --as bob --reason tick",
            "",
        );
    })]; // rev 2, excluded from the history but still a change
    let (out, r) = streamed(c, "describe deployment web -w --exclude-reason tick", steps);
    r.unwrap();
    assert_eq!(out.len(), 2, "{out:?}");
    assert!(out[1].starts_with("--- rev 2 ---\n"), "{}", out[1]);
    assert!(out[1].contains("REPLICAS: 5\n"), "{}", out[1]);
    assert!(
        out[1].contains("launch") && !out[1].contains("tick"),
        "{}",
        out[1]
    );
}

#[test]
fn watch_stops_cleanly_when_the_sink_is_closed() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as t", DEPLOY);
    let cli = Cli::try_parse_from(["ctl", "get", "deployment", "-w"]).unwrap();
    let shared = Shared(std::cell::RefCell::new(c));
    let mut emitted = 0;
    let mut idles = 0;
    let r = stream(
        cli,
        &shared,
        &mut |_| {
            emitted += 1;
            Flow::Stop // as if stdout were a closed pipe
        },
        &mut || {
            idles += 1;
            Flow::Continue
        },
    );
    r.unwrap();
    assert_eq!((emitted, idles), (1, 0));
}

#[test]
fn watch_that_falls_behind_compaction_errors_with_the_oldest_revision() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as t", DEPLOY); // rev 1, snapshot
    let steps: Vec<Step> = vec![
        // Two writes while the consumer is away, then compaction past its cursor (rev 1).
        Box::new(|c| {
            put_deploy(3, "web")(c); // rev 2
            put_deploy(4, "web")(c); // rev 3
            c.api.compact(3).unwrap();
        }),
    ];
    // The first poll after the step sees cursor 1 < compacted 3. The stream errors rather
    // than silently resyncing, and nothing from the lost range is printed.
    let (out, r) = streamed(c, "get deployment -w", steps);
    let msg = r.unwrap_err().to_string();
    assert_eq!(msg, "revision compacted; the oldest readable revision is 3");
    assert_eq!(out.len(), 1, "only the snapshot was printed: {out:?}");
}

#[test]
fn audit_follow_dumps_history_then_only_new_rows_without_excluded_reasons() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as alice --reason first", DEPLOY); // rev 1
    ok(
        &mut c,
        "apply -f m --as bob --reason lease",
        &DEPLOY.replace(":2,", ":3,"),
    ); // rev 2
    let steps: Vec<Step> = vec![
        Box::new(|c| {
            ok(
                c,
                "apply -f m --as carol --reason lease",
                &DEPLOY.replace(":2,", ":4,"),
            ); // rev 3, excluded
        }),
        Box::new(|c| {
            ok(
                c,
                "scale deployment web --replicas 9 --as dave --reason grow",
                "",
            );
        }), // rev 4
        Box::new(|c| {
            ok(c, "delete deployment web --as erin", ""); // rev 5, no reason
        }),
    ];
    let (out, r) = streamed(c, "audit --follow --exclude-reason lease", steps);
    r.unwrap();
    assert_eq!(
        out,
        [
            "REV  TYPE  OBJECT          ACTOR  REASON\n1    put   deployment/web  alice  first\n",
            "4    put   deployment/web  dave   grow\n",
            // `delete` is wider than the initial TYPE column, so it widens it.
            "5    delete  deployment/web  erin\n",
        ]
    );
}

#[test]
fn audit_follow_streamed_rows_align_with_the_initial_table() {
    let mut c = InProcess::default();
    ok(
        &mut c,
        "apply -f m --as alice-long-name --reason first",
        DEPLOY,
    ); // rev 1
    let steps: Vec<Step> = vec![
        Box::new(|c| {
            ok(
                c,
                "scale deployment web --replicas 9 --as bob --reason grow",
                "",
            );
        }), // rev 2: same object, shorter actor
        Box::new(|c| {
            ok(
                c,
                "apply -f m --as carol --reason wider",
                &DEPLOY.replace("\"web\"", "\"web-longer-name\""),
            );
        }), // rev 3: wider object widens the column
        Box::new(|c| {
            ok(
                c,
                "scale deployment web --replicas 3 --as bob --reason again",
                "",
            );
        }), // rev 4: aligns with the widened column
    ];
    let (out, r) = streamed(c, "audit --follow", steps);
    r.unwrap();
    let text = out.concat();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 5, "header + initial + 3 streamed: {text:?}");
    let offset = |line: &str, cell: &str| line.find(cell).unwrap();
    // Streamed rev 2 uses the initial widths: every column starts where the
    // initial row's column starts, despite the shorter actor.
    for cell in ["deployment/web", "bob"] {
        let initial = if cell == "bob" {
            offset(lines[1], "alice-long-name")
        } else {
            offset(lines[1], cell)
        };
        assert_eq!(offset(lines[2], cell), initial, "{cell} offset in {text:?}");
    }
    assert_eq!(offset(lines[2], "grow"), offset(lines[1], "first"));
    // The wider object at rev 3 widens OBJECT; rev 4's actor then starts at
    // the same offset as rev 3's actor, not the initial one.
    assert!(offset(lines[3], "carol") > offset(lines[1], "alice-long-name"));
    assert_eq!(offset(lines[4], "bob"), offset(lines[3], "carol"));
    assert_eq!(offset(lines[4], "again"), offset(lines[3], "wider"));
}

#[test]
fn audit_follow_honours_from_rev_and_json_lines() {
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m --as a --reason one", DEPLOY); // rev 1
    ok(
        &mut c,
        "apply -f m --as a --reason two",
        &DEPLOY.replace(":2,", ":3,"),
    ); // rev 2
    let steps: Vec<Step> = vec![Box::new(put_deploy(8, "web"))]; // rev 3
    let (out, r) = streamed(c, "audit --follow --from-rev 1 -o json", steps);
    r.unwrap();
    let revs: Vec<u64> = out
        .concat()
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["rev"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(revs, [2, 3], "from-rev is exclusive; no duplicates");
}

fn pod_with_logs(logs: &str) -> InProcess {
    let mut c = InProcess::default();
    let pod = r#"{"kind":"Pod","metadata":{"name":"p"},"spec":{"containers":[{"name":"a","image":"oci:/i"}]}}"#;
    ok(&mut c, "apply -f m", pod);
    c.logs.insert("p".into(), logs.into());
    c
}

fn append_logs(text: &'static str) -> Step<'static> {
    Box::new(move |c: &mut InProcess| {
        c.logs.get_mut("p").unwrap().push_str(text);
    })
}

#[test]
fn logs_follow_prints_existing_output_once_then_new_lines_as_they_arrive() {
    let c = pod_with_logs("first\nsecond\n");
    let steps: Vec<Step> = vec![append_logs("third\n"), append_logs("fourth\n")];
    let (out, r) = streamed(c, "logs p -f", steps);
    r.unwrap();
    // The pre-existing output exactly once, then each later line without re-invoking.
    assert_eq!(out.concat(), "first\nsecond\nthird\nfourth\n");
}

#[test]
fn logs_follow_aligns_a_sliding_capped_snapshot_without_repeating_lines() {
    // The snapshot cap drops older lines behind a marker line: the tail overlaps, so
    // only the genuinely new lines print.
    let marker = "[fleetr: older log output truncated]\n";
    let c = pod_with_logs(&format!("{marker}l1\nl2\nl3\nl4\nl5\nl6\n"));
    let steps: Vec<Step> = vec![Box::new(move |c: &mut InProcess| {
        c.logs
            .insert("p".into(), format!("{marker}l3\nl4\nl5\nl6\nl7\nl8\n"));
    })];
    let (out, r) = streamed(c, "logs p --follow", steps);
    r.unwrap();
    assert_eq!(
        out.concat(),
        format!("{marker}l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n")
    );
}

#[test]
fn logs_follow_aligns_the_first_truncation_transition_without_repeating_lines() {
    // The snapshot crosses the cap for the first time: it gains the truncation marker
    // line that `seen` does not have, plus the tail and the new lines. Only the new
    // lines print; the capped snapshot is not re-shown behind a resync marker.
    let marker = "[fleetr: older log output truncated]\n";
    let c = pod_with_logs("l1\nl2\nl3\nl4\nl5\nl6\n");
    let steps: Vec<Step> = vec![Box::new(move |c: &mut InProcess| {
        c.logs
            .insert("p".into(), format!("{marker}l3\nl4\nl5\nl6\nl7\n"));
    })];
    let (out, r) = streamed(c, "logs p -f", steps);
    r.unwrap();
    assert_eq!(out.concat(), "l1\nl2\nl3\nl4\nl5\nl6\nl7\n");
}

#[test]
fn logs_follow_prints_nothing_when_the_snapshot_is_a_pure_suffix() {
    // Retention dropped older output and nothing new was written between polls: the
    // current body is exactly a suffix of what was shown, so nothing prints — no
    // resync marker and no re-show of lines already on screen.
    let marker = "[fleetr: older log output truncated]\n";
    let initial = format!("{marker}l1\nl2\nl3\nl4\nl5\nl6\n");
    let c = pod_with_logs(&initial);
    let steps: Vec<Step> = vec![Box::new(move |c: &mut InProcess| {
        c.logs
            .insert("p".into(), format!("{marker}l3\nl4\nl5\nl6\n"));
    })];
    let (out, r) = streamed(c, "logs p -f", steps);
    r.unwrap();
    assert_eq!(out.concat(), initial);
}

#[test]
fn logs_follow_says_so_and_reshows_output_that_does_not_extend_what_was_shown() {
    // A container restart replaces the output: no silent drop, no silent repeat.
    let c = pod_with_logs("old boot\nready\n");
    let steps: Vec<Step> = vec![Box::new(|c: &mut InProcess| {
        c.logs.insert("p".into(), "new boot\nready\n".into());
    })];
    let (out, r) = streamed(c, "logs p -f", steps);
    r.unwrap();
    let text = out.concat();
    assert!(text.starts_with("old boot\nready\n[fleetr: "), "{text}");
    assert!(text.contains("may repeat lines already shown"), "{text}");
    assert!(text.ends_with("new boot\nready\n"), "{text}");
}

#[test]
fn logs_follow_ends_with_a_message_when_the_pod_is_deleted() {
    let c = pod_with_logs("hello\n");
    let steps: Vec<Step> = vec![Box::new(|c: &mut InProcess| {
        ok(c, "delete pod p", "");
    })];
    let (out, r) = streamed(c, "logs p -f", steps);
    r.unwrap();
    assert_eq!(
        out.concat(),
        "hello\n[fleetr: logs for pod p are no longer available (not found); stopping follow]\n"
    );
}

#[test]
fn logs_follow_json_is_one_object_per_line_and_never_splits_a_line() {
    let c = pod_with_logs("one\ntw");
    let steps: Vec<Step> = vec![append_logs("o\nthree\n")];
    let (out, r) = streamed(c, "logs p -f -o json", steps);
    r.unwrap();
    let lines: Vec<Value> = out
        .concat()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        lines,
        vec![
            json!({"type": "log", "pod": "p", "line": "one"}),
            json!({"type": "log", "pod": "p", "line": "two"}),
            json!({"type": "log", "pod": "p", "line": "three"}),
        ]
    );
}

#[test]
fn streaming_flags_are_exclusive_with_time_travel_and_not_run_by_run() {
    assert!(Cli::try_parse_from(["ctl", "get", "pod", "-w", "--at-rev", "1"]).is_err());
    assert!(Cli::try_parse_from(["ctl", "get", "pod", "-w", "--at-time", "1"]).is_err());
    let mut c = InProcess::default();
    for args in [
        "get pod -w",
        "describe pod p -w",
        "audit --follow",
        "logs p -f",
    ] {
        let msg = ctl(&mut c, args, "").unwrap_err().to_string();
        assert!(msg.contains("stream"), "{args}: {msg}");
    }
    let one_shot = Cli::try_parse_from(["ctl", "get", "pod"]).unwrap();
    assert!(!is_streaming(&one_shot));
    let one_shot = Cli::try_parse_from(["ctl", "logs", "p"]).unwrap();
    assert!(!is_streaming(&one_shot));
    let one_shot = Cli::try_parse_from(["ctl", "describe", "pod", "p"]).unwrap();
    assert!(!is_streaming(&one_shot));
}

#[test]
fn transports_without_watch_say_so() {
    struct NoWatch(InProcess);
    impl Client for NoWatch {
        fn get(&self, k: Kind, n: &str, a: Option<u64>) -> Result<Value, Error> {
            self.0.get(k, n, a)
        }
        fn list(&self, k: Kind, a: Option<u64>) -> Result<Vec<Value>, Error> {
            self.0.list(k, a)
        }
        fn create(&mut self, k: Kind, o: Value, a: Audit) -> Result<Value, Error> {
            self.0.create(k, o, a)
        }
        fn update(&mut self, k: Kind, o: Value, a: Audit) -> Result<Value, Error> {
            self.0.update(k, o, a)
        }
        fn delete(&mut self, k: Kind, n: &str, a: Audit) -> Result<u64, Error> {
            self.0.delete(k, n, a)
        }
        fn revision_at_time(&self, t: u64) -> Result<u64, Error> {
            self.0.revision_at_time(t)
        }
        fn audit(&self, f: Option<u64>) -> Result<Vec<Event>, Error> {
            self.0.audit(f)
        }
        fn logs(&self, p: &str, q: &fleetr_api::http::LogQuery) -> Result<String, Error> {
            self.0.logs(p, q)
        }
        fn top(
            &self,
            q: &fleetr_api::http::MetricsQuery,
        ) -> Result<fleetr_api::http::MetricsReport, Error> {
            self.0.top(q)
        }
    }
    let cli = Cli::try_parse_from(["ctl", "get", "pod", "-w"]).unwrap();
    let err = stream(
        cli,
        &NoWatch(InProcess::default()),
        &mut |_| Flow::Continue,
        &mut || Flow::Stop,
    )
    .unwrap_err();
    assert!(err.to_string().contains("not supported"), "{err}");
}

/// Create, then change the replicas (alice, "scale-up") and the status (agent-a, "ready").
fn history_of_web(c: &mut InProcess) {
    ok(c, "--as alice apply -f m --reason launch", DEPLOY);
    ok(
        c,
        "--as bob scale deployment web --replicas 3 --reason scale-up",
        "",
    );
    let mut d: Deployment = c.api.get("web", None).unwrap();
    d.status.ready_replicas = 3;
    c.api
        .update_status(d, Audit::new("agent-a", Some("ready")))
        .unwrap();
}

#[test]
fn describe_shows_state_and_that_objects_events_in_order() {
    let mut c = InProcess::default();
    history_of_web(&mut c);
    // Another object's writes must not leak into web's history.
    ok(
        &mut c,
        "--as mallory apply -f m",
        &DEPLOY.replace("web", "other"),
    );

    let out = ok(&mut c, "describe deployment web", "");
    assert!(
        out.starts_with("deployment/web  (resourceVersion 3)\n"),
        "{out}"
    );
    assert!(
        out.contains("REPLICAS: 3\n") && out.contains("READY: 3\n"),
        "{out}"
    );
    assert!(!out.contains("mallory") && !out.contains("other"), "{out}");
    let events: Vec<&str> = out.split("Events:\n").nth(1).unwrap().lines().collect();
    assert_eq!(events.len(), 1 + 3, "{out}");
    for (line, (rev, actor, reason)) in events[1..].iter().zip([
        ("1", "alice", "launch"),
        ("2", "bob", "scale-up"),
        ("3", "agent-a", "ready"),
    ]) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(cols, [rev, "put", actor, reason], "{out}");
    }
    // Kind aliases work like in `get`.
    assert_eq!(ok(&mut c, "describe deploy web", ""), out);
}

#[test]
fn describe_caps_events_and_honours_the_overrides() {
    let mut c = InProcess::default();
    history_of_web(&mut c);
    let out = ok(&mut c, "describe deployment web --events 1", "");
    assert!(out.contains("(2 older events not shown"), "{out}");
    assert!(
        out.contains("agent-a") && !out.contains("alice") && !out.contains("bob"),
        "{out}"
    );
    // clap rejects the combination rather than silently picking one.
    assert!(ctl(
        &mut c,
        "describe deployment web --events 1 --all-events",
        ""
    )
    .is_err());
    let all = ok(&mut c, "describe deployment web --all-events", "");
    assert!(all.contains("alice") && !all.contains("not shown"), "{all}");

    // The default cap is 20: 25 writes show the newest 20.
    for i in 0..22 {
        let mut d: Deployment = c.api.get("web", None).unwrap();
        d.status.ready_replicas = i;
        c.api
            .update_status(d, Audit::new("agent-a", Some("tick")))
            .unwrap();
    }
    let out = ok(&mut c, "describe deployment web", "");
    assert!(out.contains("(5 older events not shown"), "{out}");
    assert_eq!(
        out.split("Events:\n").nth(1).unwrap().lines().count(),
        1 + 1 + 20
    );
    // The override shows every row (25), not just the default 20.
    let out = ok(&mut c, "describe deployment web --all-events", "");
    assert!(!out.contains("not shown"), "{out}");
    assert_eq!(
        out.split("Events:\n").nth(1).unwrap().lines().count(),
        1 + 25
    );
    let out = ok(&mut c, "describe deployment web --exclude-reason tick", "");
    assert!(!out.contains("tick") && out.contains("launch"), "{out}");
}

#[test]
fn describe_json_shape_is_pinned() {
    let mut c = InProcess::default();
    history_of_web(&mut c);
    let j: Value = serde_json::from_str(&ok(
        &mut c,
        "describe deployment web --events 2 -o json",
        "",
    ))
    .unwrap();
    let obj = j.as_object().unwrap();
    let mut keys: Vec<_> = obj.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        ["events", "eventsOmitted", "found", "kind", "name", "object"]
    );
    assert_eq!(
        (&j["kind"], &j["name"], &j["found"]),
        (&json!("deployment"), &json!("web"), &json!(true))
    );
    assert_eq!(j["eventsOmitted"], 1);
    assert_eq!(j["object"]["spec"]["replicas"], 3);
    assert_eq!(
        j["events"],
        json!([
            {"rev":2,"type":"put","kind":"deployment","name":"web","actor":"bob","reason":"scale-up"},
            {"rev":3,"type":"put","kind":"deployment","name":"web","actor":"agent-a","reason":"ready"},
        ])
    );
}

#[test]
fn describe_deleted_object_shows_its_history_and_unknown_is_not_found() {
    let mut c = InProcess::default();
    history_of_web(&mut c);
    ok(
        &mut c,
        "delete deployment web --as carol --reason cleanup",
        "",
    );

    let out = ok(&mut c, "describe deployment web", "");
    assert!(
        out.starts_with("deployment/web  (deleted at revision 4 by carol; showing history)\n"),
        "{out}"
    );
    assert!(!out.contains("REPLICAS"), "no current state to show: {out}");
    assert!(out.contains("launch") && out.contains("cleanup"), "{out}");
    let j: Value =
        serde_json::from_str(&ok(&mut c, "describe deployment web -o json", "")).unwrap();
    assert_eq!((&j["found"], &j["object"]), (&json!(false), &Value::Null));
    assert_eq!(j["events"].as_array().unwrap().len(), 4);
    assert_eq!(j["events"][3]["type"], "delete");

    // Never existed: the plain error, not an empty page.
    let err = ctl(&mut c, "describe deployment ghost", "").unwrap_err();
    assert!(matches!(err, Error::Api(ApiError::NotFound)), "{err:?}");
}

#[test]
fn describe_object_without_audit_rows_renders_cleanly() {
    let mut c = InProcess::default();
    ok(&mut c, "--as alice apply -f m", DEPLOY);
    ok(&mut c, "--as bob scale deployment web --replicas 3", "");
    // Compaction drops the rows of revisions it covers; the object itself survives.
    c.api.compact(2).unwrap();
    let out = ok(&mut c, "describe deployment web --events 0", "");
    assert!(out.contains("REPLICAS: 3\n"), "{out}");
    assert!(out.contains("Events:\n  <none>"), "{out}");
    assert!(
        !out.contains("older events"),
        "--events 0 on an empty list: {out}"
    );
}

#[test]
fn describe_events_zero_still_reports_omitted_history_and_deleter() {
    let mut c = InProcess::default();
    history_of_web(&mut c);
    let out = ok(&mut c, "describe deployment web --events 0", "");
    assert!(out.contains("(3 older events not shown"), "{out}");
    assert!(!out.contains("<none>"), "{out}");

    ok(
        &mut c,
        "delete deployment web --as carol --reason cleanup",
        "",
    );
    let out = ok(&mut c, "describe deployment web --events 0", "");
    assert!(
        out.starts_with("deployment/web  (deleted at revision 4 by carol;"),
        "{out}"
    );
    assert!(
        out.contains("(4 older events not shown") && !out.contains("<none>"),
        "{out}"
    );
    // History that exists but is entirely filtered out is not "not found".
    let out = ok(
        &mut c,
        "describe deployment web --exclude-reason launch --exclude-reason scale-up --exclude-reason ready --exclude-reason cleanup",
        "",
    );
    assert!(
        out.starts_with("deployment/web  (deleted at revision 4 by carol;"),
        "{out}"
    );
    assert!(
        out.contains("<none>") && out.contains("filtered out"),
        "{out}"
    );
    // Hiding the delete row by reason must not hide who deleted the object.
    let out = ok(
        &mut c,
        "describe deployment web --exclude-reason cleanup",
        "",
    );
    assert!(
        out.starts_with("deployment/web  (deleted at revision 4 by carol;"),
        "{out}"
    );
}

#[test]
fn describe_ignores_events_of_other_kinds_with_the_same_name() {
    let mut c = InProcess::default();
    history_of_web(&mut c);
    let pod = r#"{"kind":"Pod","metadata":{"name":"web"},"spec":{"containers":[{"name":"app","image":"oci:/img"}]}}"#;
    ok(&mut c, "--as mallory apply -f m --reason sneaky", pod);
    let out = ok(&mut c, "describe deployment web", "");
    assert!(!out.contains("mallory") && !out.contains("sneaky"), "{out}");
    assert_eq!(
        out.split("Events:\n").nth(1).unwrap().lines().count(),
        1 + 3
    );
}

#[test]
fn actor_defaults_to_anonymous_and_caller_identity_overrides() {
    // No identity stated by the caller: the in-process audit actor is `anonymous`.
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    let who = ok(&mut c, "audit", "");
    assert!(who.contains("anonymous"), "{who}");
    // The caller stating its certificate identity records that identity.
    let mut c = InProcess::default();
    ok(&mut c, "--as riya apply -f m", DEPLOY);
    let who = ok(&mut c, "audit", "");
    assert!(who.contains("riya") && !who.contains("anonymous"), "{who}");
    // There is no self-declared actor flag: the server stamps the identity.
    assert!(
        Cli::try_parse_from(["ctl", "--as", "riya", "get", "pod"]).is_err(),
        "--as must not parse"
    );
    let help = Cli::command().render_long_help().to_string();
    assert!(!help.contains("--as"), "{help}");
}

#[test]
fn connection_flags_parse_as_global_options() {
    let cli = Cli::try_parse_from([
        "ctl",
        "get",
        "pod",
        "--context",
        "lab",
        "--config",
        "/c.toml",
    ])
    .unwrap();
    assert_eq!(cli.context.as_deref(), Some("lab"));
    assert_eq!(cli.config.as_deref(), Some("/c.toml"));
    let help = Cli::command().render_long_help().to_string();
    assert!(
        help.contains("FLEETR_SERVER") && help.contains("explicit flags"),
        "{help}"
    );
}

#[test]
fn context_identity_reaches_the_audit_entry_through_run() {
    use crate::config::{resolve, Flags};
    use std::collections::BTreeMap;
    let cfg = "current-context = \"lab\"\n[contexts.lab]\nserver = \"127.0.0.1:1=n1\"\nidentity = \"lab-id\"\n";
    let run_apply = |flags: Flags| {
        let settings = resolve(&flags, &BTreeMap::new(), Some(cfg)).unwrap();
        let mut cli = Cli::try_parse_from(["ctl", "apply", "-f", "m"]).unwrap();
        settings.apply_to(&mut cli);
        let mut c = InProcess::default();
        run(cli, &mut c, &mut |_: &str| Ok(DEPLOY.to_string())).unwrap();
        ok(&mut c, "audit", "")
    };
    let who = run_apply(Flags::default());
    assert!(
        who.contains("lab-id") && !who.contains("anonymous"),
        "{who}"
    );
    // An explicit --identity beats the context's identity, in the audit entry too.
    let who = run_apply(Flags {
        identity: Some("riya".into()),
        ..Flags::default()
    });
    assert!(who.contains("riya") && !who.contains("lab-id"), "{who}");
}

// ---- validate / render (fleetr-ctl#27) ----

const KCL_WEB: &str = r#"
replicas = option("replicas") or 2
web = Deployment {
    kind = "Deployment"
    metadata.name = "web"
    spec = {
        replicas = int(replicas)
        selector = {app = "web"}
        template = {
            labels = {app = "web"}
            spec.containers = [{name = "app", image = "oci:/img"}]
        }
    }
}
"#;

/// A client that fails the test on any use: proves validate/render never touch a cluster.
struct NoCluster;
impl Client for NoCluster {
    fn get(&self, _: Kind, _: &str, _: Option<u64>) -> Result<Value, Error> {
        panic!("client used")
    }
    fn list(&self, _: Kind, _: Option<u64>) -> Result<Vec<Value>, Error> {
        panic!("client used")
    }
    fn create(&mut self, _: Kind, _: Value, _: Audit) -> Result<Value, Error> {
        panic!("client used")
    }
    fn update(&mut self, _: Kind, _: Value, _: Audit) -> Result<Value, Error> {
        panic!("client used")
    }
    fn delete(&mut self, _: Kind, _: &str, _: Audit) -> Result<u64, Error> {
        panic!("client used")
    }
    fn revision_at_time(&self, _: u64) -> Result<u64, Error> {
        panic!("client used")
    }
    fn audit(&self, _: Option<u64>) -> Result<Vec<Event>, Error> {
        panic!("client used")
    }
    fn logs(&self, _: &str, _: &fleetr_api::http::LogQuery) -> Result<String, Error> {
        panic!("client used")
    }
    fn top(
        &self,
        _: &fleetr_api::http::MetricsQuery,
    ) -> Result<fleetr_api::http::MetricsReport, Error> {
        panic!("client used")
    }
}

fn offline(args: &str, manifest: &str) -> Result<String, Error> {
    let cli = Cli::try_parse_from(std::iter::once("ctl").chain(args.split_whitespace()))
        .map_err(|e| Error::Manifest(e.to_string()))?;
    assert!(is_offline(&cli));
    run_offline(&cli, &mut |_| Ok(manifest.to_string()), &mut |_, _| Ok(()))
}

#[test]
fn validate_and_render_never_use_a_client() {
    for args in ["validate -f m", "render -f m"] {
        let cli =
            Cli::try_parse_from(std::iter::once("ctl").chain(args.split_whitespace())).unwrap();
        // Through `run` too: the panicking client proves it is never called.
        run(cli, &mut NoCluster, &mut |_| Ok(DEPLOY.to_string())).unwrap();
    }
    let get = Cli::try_parse_from(["ctl", "get", "pod"]).unwrap();
    assert!(!is_offline(&get));
    assert!(run_offline(&get, &mut |_| Ok(String::new()), &mut |_, _| Ok(())).is_err());
}

#[test]
fn config_view_and_use_context_run_offline() {
    const CFG: &str = "# keep this comment\ncurrent-context = \"lab\"\n\n[contexts.lab]\nserver = \"127.0.0.1:1=n1\"\nidentity = \"lab-id\"\n\n[contexts.prod]\nserver = \"127.0.0.1:3=n3\"\n";
    // view: path, current context marked, no client involved.
    let cli = Cli::try_parse_from(["ctl", "--config", "/x/config.toml", "config", "view"]).unwrap();
    assert!(is_offline(&cli));
    let out = run_offline(&cli, &mut |_| Ok(CFG.to_string()), &mut |_, _| {
        panic!("view must not write")
    })
    .unwrap();
    assert!(out.contains("config file: /x/config.toml\n"), "{out}");
    assert!(out.contains("* lab\n"), "{out}");

    // use-context: only the current-context line changes.
    let cli = Cli::try_parse_from([
        "ctl",
        "--config",
        "/x/config.toml",
        "config",
        "use-context",
        "prod",
    ])
    .unwrap();
    let mut written = String::new();
    let out = run_offline(
        &cli,
        &mut |_| Ok(CFG.to_string()),
        &mut |path: &str, text: &str| {
            assert_eq!(path, "/x/config.toml");
            written = text.to_string();
            Ok(())
        },
    )
    .unwrap();
    assert!(out.contains("current-context set to \"prod\""), "{out}");
    assert_eq!(written, CFG.replace("\"lab\"", "\"prod\""));

    // Unknown context: error naming the known ones, writer never called, so the
    // file is unchanged.
    let cli = Cli::try_parse_from([
        "ctl",
        "--config",
        "/x/config.toml",
        "config",
        "use-context",
        "staging",
    ])
    .unwrap();
    let err = run_offline(&cli, &mut |_| Ok(CFG.to_string()), &mut |_, _| {
        panic!("unknown context must not write")
    })
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("staging") && err.contains("lab, prod"),
        "{err}"
    );

    // No config file: use-context fails naming that no contexts are defined;
    // view still prints the path.
    let not_found =
        &mut |_: &str| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
    let err = run_offline(&cli, not_found, &mut |_, _| panic!("must not write"))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("/x/config.toml") && err.contains("no contexts"),
        "{err}"
    );
    let cli = Cli::try_parse_from(["ctl", "--config", "/x/config.toml", "config", "view"]).unwrap();
    let out = run_offline(&cli, not_found, &mut |_, _| Ok(())).unwrap();
    assert!(out.contains("(no config file)"), "{out}");
}

#[test]
fn validate_json_and_kcl_print_one_ok_line_per_object() {
    assert_eq!(
        offline("validate -f m", DEPLOY).unwrap(),
        "deployment/web ok\n"
    );
    assert_eq!(
        offline("validate -f m.k", KCL_WEB).unwrap(),
        "deployment/web ok\n"
    );
    let two = format!(
        "[{DEPLOY}, {}]",
        DEPLOY
            .replace("\"web\"", "\"api\"")
            .replace("\"app\":\"api\"", "\"app\":\"web\"")
    );
    assert_eq!(
        offline("validate -f m", &two).unwrap(),
        "deployment/web ok\ndeployment/api ok\n"
    );
}

#[test]
fn validate_reports_every_failure_and_applies_resource_rules() {
    let no_kind = DEPLOY.replace(r#""kind":"Deployment","#, "");
    let unknown_field = DEPLOY.replace(r#""replicas""#, r#""replica":1,"replicas""#);
    let bad_kind = DEPLOY.replace("Deployment", "Service");
    let no_name = DEPLOY.replace(r#""name":"web""#, r#""name":"""#);
    for m in [&no_kind, &unknown_field, &bad_kind, &no_name] {
        let err = offline("validate -f m", m).unwrap_err().to_string();
        assert!(err.contains("1 invalid object(s)"), "{err}");
    }
    // Two bad objects and one good one: both failures are listed, nothing is hidden.
    let mixed = format!("[{unknown_field}, {DEPLOY}, {no_name}]");
    let err = offline("validate -f m", &mixed).unwrap_err().to_string();
    assert!(err.contains("2 invalid object(s)"), "{err}");
    assert!(err.contains("unknown field"), "{err}");
    assert!(
        err.contains("object 0") || err.contains("deployment/web"),
        "{err}"
    );
    // Empty and unparsable manifests fail too.
    for cmd in ["validate -f m", "render -f m"] {
        let err = offline(cmd, "[]").unwrap_err().to_string();
        assert!(
            err.contains("m: the manifest has no objects"),
            "{cmd}: {err}"
        );
    }
    // render refuses what validate refuses.
    assert!(offline("render -f m", &no_name).is_err());
    // apply keeps treating an empty array as a no-op.
    assert_eq!(ok(&mut InProcess::default(), "apply -f m", "[]"), "");
    assert!(offline("validate -f m", "not json").is_err());
}

#[test]
fn validate_kcl_type_error_is_located_and_empty_manifest_fails() {
    let bad = KCL_WEB.replace("replicas = int(replicas)", "replicas = \"two\"");
    let err = offline("validate -f m.k", &bad).unwrap_err().to_string();
    assert!(err.contains("m.k"), "error must name the manifest: {err}");
    let err = offline("validate -f m.k", "x = 1\n")
        .unwrap_err()
        .to_string();
    assert!(err.contains("no objects"), "{err}");
    let err = offline("validate -f m -D a=b", DEPLOY)
        .unwrap_err()
        .to_string();
    assert!(err.contains("-D only applies"), "{err}");
}

#[test]
fn render_prints_canonical_objects_and_defines_change_the_output() {
    let two = offline("render -f m.k -D replicas=2", KCL_WEB).unwrap();
    let five = offline("render -f m.k -D replicas=5", KCL_WEB).unwrap();
    let v2: Value = serde_json::from_str(&two).unwrap();
    let v5: Value = serde_json::from_str(&five).unwrap();
    assert_eq!(v2[0]["kind"], "Deployment");
    assert_eq!(v2[0]["spec"]["replicas"], 2);
    assert_eq!(v5[0]["spec"]["replicas"], 5);
    // Defaults are filled in: the rendered object has more than the manifest said.
    assert!(v2[0]["metadata"].get("resourceVersion").is_some(), "{two}");
    // Deterministic: byte-identical on a second run, and -o does not change it.
    assert_eq!(
        two,
        offline("render -f m.k -D replicas=2", KCL_WEB).unwrap()
    );
    assert_eq!(
        two,
        offline("-o json render -f m.k -D replicas=2", KCL_WEB).unwrap()
    );
}

#[test]
fn rendered_output_round_trips_through_apply_unchanged() {
    let rendered = offline("render -f m", DEPLOY).unwrap();
    // Rendering the rendered output is a fixpoint.
    assert_eq!(offline("render -f m", &rendered).unwrap(), rendered);
    // Applying the manifest and applying its render give the same stored object.
    let mut a = InProcess::default();
    let mut b = InProcess::default();
    ok(&mut a, "apply -f m", DEPLOY);
    ok(&mut b, "apply -f m", &rendered);
    assert_eq!(
        a.get(Kind::Deployment, "web", None).unwrap(),
        b.get(Kind::Deployment, "web", None).unwrap()
    );
    assert_eq!(
        ok(&mut b, "apply -f m", DEPLOY),
        "deployment/web unchanged\n"
    );
}

#[test]
fn help_states_the_client_side_boundary() {
    let help = Cli::command().render_long_help().to_string();
    let mut cmd = Cli::command();
    for name in ["validate", "render"] {
        let sub = cmd
            .find_subcommand_mut(name)
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(
            sub.contains("server"),
            "{name} help must mention the server: {sub}"
        );
        assert!(sub.contains("manifest"), "{name}: {sub}");
    }
    assert!(help.contains("validate") && help.contains("render"));
}

#[test]
fn get_deployment_shows_asleep_state_and_never_sleep_note() {
    // Opted in, idle window 300s; no Service yet.
    let deploy = DEPLOY.replace(
        "\"replicas\":2,",
        "\"replicas\":2,\"scaleToZero\":{\"idleAfterSeconds\":300,\"wakeReplicas\":1},",
    );
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", &deploy);
    // Awake and unselected: AWAKE with the window, plus the note that
    // nothing can wake it so it will never sleep.
    let out = ok(&mut c, "get deployment", "");
    assert!(out.contains("AWAKE (idle 300s)"), "{out}");
    assert!(
        out.contains(
            "deployment/web: scaleToZero is set but no Service selects it; \
             it will never sleep"
        ),
        "{out}"
    );
    // Asleep at 0/0 reads ASLEEP, distinct from broken at 0/0.
    let mut d: Deployment = c.api.get("web", None).unwrap();
    d.status.scaled_to_zero = true;
    d.status.scaled_to_zero_since_ms = 42;
    c.api.update_status(d, Audit::new("ctrl", None)).unwrap();
    let out = ok(&mut c, "get deployment web", "");
    assert!(out.contains("ASLEEP (idle 300s)"), "{out}");
    // A selecting Service removes the note; the state stays.
    ok(&mut c, "apply -f m", SERVICE);
    let out = ok(&mut c, "get deployment", "");
    assert!(out.contains("ASLEEP (idle 300s)"), "{out}");
    assert!(!out.contains("never sleep"), "{out}");
    // Not opted in: STATE is `-` and no note, Service or not.
    let mut c = InProcess::default();
    ok(&mut c, "apply -f m", DEPLOY);
    let out = ok(&mut c, "get deployment", "");
    assert!(out.contains(" - "), "{out}");
    assert!(!out.contains("never sleep"), "{out}");
}

// ---- top: Pod/Node usage with stale marking (fleetr#147) ----

/// A client answering `top` with a seeded report and recording the query,
/// so a test can prove an invalid window never reaches the client.
struct TopClient {
    report: fleetr_api::http::MetricsReport,
    calls: std::cell::Cell<usize>,
    window_ms: std::cell::Cell<u64>,
}

impl TopClient {
    fn new(report: fleetr_api::http::MetricsReport) -> Self {
        TopClient {
            report,
            calls: std::cell::Cell::new(0),
            window_ms: std::cell::Cell::new(0),
        }
    }
}

impl Client for TopClient {
    fn get(&self, _: Kind, _: &str, _: Option<u64>) -> Result<Value, Error> {
        unimplemented!()
    }
    fn list(&self, _: Kind, _: Option<u64>) -> Result<Vec<Value>, Error> {
        unimplemented!()
    }
    fn create(&mut self, _: Kind, _: Value, _: Audit) -> Result<Value, Error> {
        unimplemented!()
    }
    fn update(&mut self, _: Kind, _: Value, _: Audit) -> Result<Value, Error> {
        unimplemented!()
    }
    fn delete(&mut self, _: Kind, _: &str, _: Audit) -> Result<u64, Error> {
        unimplemented!()
    }
    fn revision_at_time(&self, _: u64) -> Result<u64, Error> {
        unimplemented!()
    }
    fn audit(&self, _: Option<u64>) -> Result<Vec<Event>, Error> {
        unimplemented!()
    }
    fn logs(&self, _: &str, _: &fleetr_api::http::LogQuery) -> Result<String, Error> {
        unimplemented!()
    }
    fn top(
        &self,
        q: &fleetr_api::http::MetricsQuery,
    ) -> Result<fleetr_api::http::MetricsReport, Error> {
        self.calls.set(self.calls.get() + 1);
        self.window_ms.set(q.window_ms);
        Ok(self.report.clone())
    }
}

fn top_run(c: &mut TopClient, args: &str) -> Result<String, Error> {
    let cli = Cli::try_parse_from(std::iter::once("ctl").chain(args.split_whitespace()))
        .map_err(|e| Error::Manifest(e.to_string()))?;
    run(cli, c, &mut |_| unreachable!())
}

/// Seeded report: pods deliberately unsorted, one stale, one with every
/// measurement missing, and one unreachable Node.
fn seeded_report() -> fleetr_api::http::MetricsReport {
    use fleetr_api::http::{NodeUsage, PodUsage};
    let mib = 1024.0 * 1024.0;
    fleetr_api::http::MetricsReport {
        generated_at_ms: 1_000_000,
        window_ms: 60_000,
        pods: vec![
            PodUsage {
                pod: "web".into(),
                node: "node-a".into(),
                cpu_millis: Some(100.0),
                memory_bytes: Some(512.0 * mib),
                memory_mean_bytes: Some(256.0 * mib),
                restarts: Some(2.0),
                sample_age_ms: Some(5_000),
                stale: false,
            },
            PodUsage {
                pod: "db".into(),
                node: "node-b".into(),
                cpu_millis: Some(1500.0),
                memory_bytes: Some(1.5 * 1024.0 * mib),
                memory_mean_bytes: None,
                restarts: None,
                sample_age_ms: Some(120_000),
                stale: true,
            },
            PodUsage {
                pod: "idle".into(),
                node: "node-a".into(),
                cpu_millis: None,
                memory_bytes: None,
                memory_mean_bytes: None,
                restarts: None,
                sample_age_ms: None,
                stale: false,
            },
        ],
        nodes: vec![
            NodeUsage {
                node: "node-b".into(),
                cpu_capacity_millis: Some(4000.0),
                memory_capacity_bytes: Some(8.0 * 1024.0 * mib),
                memory_bytes: Some(2.0 * 1024.0 * mib),
                pods_running: Some(3.0),
                sample_age_ms: Some(7_200_000),
                stale: true,
            },
            NodeUsage {
                node: "node-a".into(),
                cpu_capacity_millis: Some(2000.0),
                memory_capacity_bytes: None,
                memory_bytes: Some(512.0 * 1024.0),
                pods_running: None,
                sample_age_ms: Some(3_000),
                stale: false,
            },
        ],
        unavailable: vec!["node-c".into()],
    }
}

#[test]
fn top_pods_sorted_by_cpu_desc_missing_last_stale_marked() {
    let mut c = TopClient::new(seeded_report());
    let out = top_run(&mut c, "top").unwrap();
    // Default target is pods and the default window is 60s.
    assert_eq!(c.window_ms.get(), 60_000);
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[0].starts_with("POD") && lines[0].contains("CPU(m)") && lines[0].contains("AGE"),
        "{out}"
    );
    // CPU descending (db 1500 before web 100), missing CPU last: an
    // ascending sort or missing-as-zero would put idle first or second.
    assert!(lines[1].starts_with("db"), "{out}");
    assert!(lines[2].starts_with("web"), "{out}");
    assert!(lines[3].starts_with("idle"), "{out}");
    // Stale is marked with its age, never shown as a current 2m.
    assert!(lines[1].contains("STALE 2m"), "{out}");
    assert!(
        !lines[2].contains("STALE") && lines[2].contains("5s"),
        "{out}"
    );
    // Humanized memory; missing measurements are `-`, never 0.
    assert!(lines[1].contains("1.5Gi"), "{out}");
    assert!(
        lines[2].contains("512Mi") && lines[2].contains("256Mi"),
        "{out}"
    );
    assert!(!lines[3].contains('0'), "missing rendered as zero: {out}");
    assert_eq!(
        lines[3].split_whitespace().filter(|c| *c == "-").count(),
        5,
        "{out}"
    );
    // The unreachable Node is listed after the table, not dropped.
    assert_eq!(lines[4], "unavailable: node-c", "{out}");
}

#[test]
fn top_nodes_sorted_by_name_with_unavailable() {
    let mut c = TopClient::new(seeded_report());
    let out = top_run(&mut c, "top nodes --window 30").unwrap();
    assert_eq!(c.window_ms.get(), 30_000);
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[0].contains("CPU-CAPACITY(m)") && lines[0].contains("MEMORY-CAPACITY"),
        "{out}"
    );
    assert!(lines[1].starts_with("node-a"), "{out}");
    assert!(lines[2].starts_with("node-b"), "{out}");
    // 512Ki humanized; missing capacity and pod count are `-`, not 0.
    assert!(lines[1].contains("512Ki"), "{out}");
    assert_eq!(
        lines[1].split_whitespace().filter(|c| *c == "-").count(),
        2,
        "{out}"
    );
    assert!(
        lines[2].contains("8Gi") && lines[2].contains("STALE 2h"),
        "{out}"
    );
    assert_eq!(lines[3], "unavailable: node-c", "{out}");
}

#[test]
fn top_rejects_invalid_window_before_calling_client() {
    let mut c = TopClient::new(seeded_report());
    for args in [
        "top --window 0",
        "top pods --window 3601",
        "top nodes --window 99999",
    ] {
        let err = top_run(&mut c, args).unwrap_err().to_string();
        assert!(err.contains("--window"), "{args}: {err}");
    }
    assert_eq!(c.calls.get(), 0, "invalid window reached the client");
    // The bounds themselves are accepted and converted to milliseconds.
    top_run(&mut c, "top --window 1").unwrap();
    assert_eq!(c.window_ms.get(), 1_000);
    top_run(&mut c, "top --window 3600").unwrap();
    assert_eq!(c.window_ms.get(), 3_600_000);
    // An unknown target is a parse error, also before any client call.
    assert!(top_run(&mut c, "top bogus").is_err());
    assert_eq!(c.calls.get(), 2);
}

#[test]
fn top_json_and_in_process_seeding() {
    let mut c = TopClient::new(seeded_report());
    let out = top_run(&mut c, "-o json top").unwrap();
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["unavailable"], json!(["node-c"]));
    assert_eq!(v["pods"][1]["stale"], json!(true));
    // The in-process client answers from its seeded report and echoes the
    // queried window; unseeded it errors instead of inventing usage.
    let mut c = InProcess::default();
    assert!(ctl(&mut c, "top", "").is_err());
    c.metrics = Some(seeded_report());
    let out = ok(&mut c, "top pods --window 10", "");
    assert!(
        out.contains("STALE 2m") && out.contains("unavailable: node-c"),
        "{out}"
    );
}

#[test]
fn top_humanizes_memory_and_ages() {
    assert_eq!(fmt_mem(Some(512.0)), "512B");
    assert_eq!(fmt_mem(Some(2048.0)), "2Ki");
    assert_eq!(fmt_mem(Some(3.0 * 1024.0 * 1024.0)), "3Mi");
    assert_eq!(fmt_mem(Some(2.5 * 1024.0 * 1024.0 * 1024.0)), "2.5Gi");
    assert_eq!(fmt_mem(None), "-");
    assert_eq!(fmt_mem(Some(f64::NAN)), "-");
    assert_eq!(fmt_age(Some(45_000), false), "45s");
    assert_eq!(fmt_age(Some(90_000), false), "1m");
    assert_eq!(fmt_age(Some(7_200_000), true), "STALE 2h");
    assert_eq!(fmt_age(None, false), "-");
    assert_eq!(fmt_age(None, true), "STALE -");
    assert_eq!(fmt_num(Some(0.0)), "0");
    assert_eq!(fmt_num(None), "-");
}
