# fleetr-ctl

CLI library behind 'fleetr ctl': apply, get, delete, logs, audit, top, config.

Part of [fleetr](https://github.com/fleetr-project/fleetr). Goals, rules and the task queue live in the integration repo:
[GOAL.md](https://github.com/fleetr-project/fleetr/blob/main/GOAL.md), [RULES.md](https://github.com/fleetr-project/fleetr/blob/main/RULES.md), [Issues](https://github.com/fleetr-project/fleetr/issues).

Run the quality gate with `bash scripts/check.sh`.

## Manifests
`apply -f x.k -D env=prod` evaluates a KCL manifest with the embedded evaluator (pinned `kcl-lang`, see `docs/poc-kcl.md` in the integration repo). A manifest may `import fleetr` and use `fleetr.Deployment`, `fleetr.Container`, ...: the generated schema from fleetr-schema is materialised as an on-disk package (`fleetr/fleetr.k` plus `kcl.mod`) in a cache directory keyed by the schema hash (`$XDG_CACHE_HOME/fleetr/`, else `~/.cache/fleetr/`), because the embedded loader resolves imports from disk only. A manifest without the import keeps working with the schema names (`Deployment`, `Container`, ...) in scope unqualified. Repeat `-f` to evaluate several KCL files as one manifest (shared top-level names; each file that needs schema names imports `fleetr` itself). Every top-level object with a `kind`, or list of them, is applied; type and `check:` errors are reported with file, line and column before anything is sent. Other files are read as canonical JSON (one file only). The server re-validates everything. Library callers evaluating manifest texts they already hold can resolve sibling packages beside a chosen directory with `kcl::eval_sources_anchored(anchor_dir, sources, defines)` (the supplied texts are evaluated, never a same-named file in the anchor directory, in either form); unanchored in-memory evaluation (`kcl::eval` / `kcl::eval_sources`) cannot resolve sibling imports and says so in a hint.

`fixtures/shop.k` is a copy of `examples/shop.k` from the integration repo. Evaluation creates `~/.kcl/kpm` as a side effect of the KCL library.
