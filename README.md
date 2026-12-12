# fleetr-ctl

CLI library behind 'fleetr ctl': apply, get, delete, logs, audit.

Part of [fleetr](https://github.com/fleetr-project/fleetr). Goals, rules and the task queue live in the integration repo:
[GOAL.md](https://github.com/fleetr-project/fleetr/blob/main/GOAL.md), [RULES.md](https://github.com/fleetr-project/fleetr/blob/main/RULES.md), [Issues](https://github.com/fleetr-project/fleetr/issues).

Run the quality gate with `bash scripts/check.sh`.

## Manifests
`apply -f x.k -D env=prod` evaluates a KCL manifest with the embedded evaluator (pinned `kcl-lang`, see `docs/poc-kcl.md` in the integration repo). The generated schema `fleetr.k` from fleetr-schema is in the same package, so `Deployment`, `Container`, ... are usable without an import. Every top-level object with a `kind`, or list of them, is applied; type and `check:` errors are reported with file, line and column before anything is sent. Other files are read as canonical JSON. The server re-validates everything.

`fixtures/shop.k` is a copy of `examples/shop.k` from the integration repo. Evaluation creates `~/.kcl/kpm` as a side effect of the KCL library.
