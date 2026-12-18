# GitOps digest triage with Hermes

Use 8-ball to estimate which digest candidates merit deeper investigation. A candidate is one item in the digest. Hermes calls 8-ball over MCP. Until a labeled holdout shows that the verdicts are good, let Hermes investigate every candidate. This guide does not install a plugin, create or edit cron jobs, change profiles, or suppress work.

## A reviewed decision spec

Add the `[specs.gitops-investigate]` table from `examples/hermes/config.toml` to your server configuration, next to an existing endpoint.

A runnable local configuration and synthetic examples are in `examples/hermes/`. The examples demonstrate the interface, not model accuracy.

## Contextual triage

Triage filters a list of items with one question. REST `/v1/triage` and MCP `decision_triage` accept optional `context` text that every item shares:

```json
{"spec":"gitops-investigate","context":"We use kopiur and CNPG; we do not use VolSync.","items":[{"id":"change-1","title":"Kopiur restore compatibility change"}]}
```

The CLI equivalent is:

```sh
8ball triage --spec gitops-investigate --context-file inventory.txt < candidates.json
```

Instructions stay in the reviewed spec. Supply compact, current evidence. Do not silently remove details to make an assertion pass.

[Decisions](http-api.md#decisions) explains how 8-ball judges `context`. [MCP tools](http-api.md#mcp-tools) lists the response fields, and [CLI](cli.md) explains how `8ball triage` splits more than 64 items.

Do not interpret a prefiltered item as a confident rejection. Items with identical serialized state share one decision, and each keeps its own index. Do not set `top_k` here, because you must judge every candidate to measure missed candidates.

Report the outcomes so that 8-ball learns. After Hermes investigates, label each candidate whose decision has `report: true` with `decision_label` or `8ball label`. The label is `yes` if investigating was worthwhile, else `no`.

## Replay a separate labeled holdout

A holdout is a labeled set that calibration never sees. Prepare JSONL with a unique id, the original item, its original context, and an independently reviewed `expected_keep` boolean, as in `examples/hermes/holdout.jsonl`.

The label records whether investigation was worthwhile, not whether Hermes happened to investigate. Review a sample of rejected and `unsure` items as well as kept items. Split by source, event, or time so that duplicate or near-duplicate items do not leak between calibration and evaluation. Never fit bands (the calibrated verdict thresholds) on the holdout. Keep the endpoint, spec, and calibration fixed during a comparison. Set `recalibrate_after = 0` in `[learning]`, so that new labels do not refit the bands.

```sh
umask 077
8ball doctor > /tmp/8ball-models-before.json
8ball evaluate --spec gitops-investigate --endpoint d3 \
  < examples/hermes/holdout.jsonl > /tmp/8ball-d3-evaluation.json
# Repeat with another configured endpoint against the same reviewed holdout.
```

`evaluate` makes sure that the complete dataset is valid before it sends requests. It replays one item per request through `/v1/triage` and writes one JSON report with per-case observations. It never sends expected labels to the server and never calls label or calibrate. It sends `"learn": false` and `"escalate": false`, so remembered labels, exploration, and escalation do not change the verdicts. The report measures only the chosen endpoint. Normal triage persistence still saves unlabeled decisions and can reuse cached answers.

Save the configuration and the `doctor` output with the experiment to identify model, spec, and calibration changes. The report does not repeat raw fixture text. Keep the original dataset beside the report.

[Commands](cli.md) lists the `evaluate` flags.

Exit 0 means that all cases produced valid responses. It does not mean that the model is accurate. Exit 4 with a JSON report means that one or more cases failed. An invalid dataset exits 4 before inference, with a stderr diagnostic.

Read these report fields:

- `missed_useful`: Useful cases that were confidently rejected. This is the primary failure to inspect.
- `unnecessary_keeps`: Unhelpful cases that were confidently kept. `unsure` and error fallbacks are separate.
- `coverage`: Decided cases divided by all cases.
- `decision_accuracy`: Accuracy that excludes errors and `unsure` verdicts.
- `skip_precision`: The fraction of proposed skips that were unhelpful.
- `useful_recall`: Useful cases that were kept, including `unsure` and error fallbacks. High recall alone can mean that the service failed on everything. Always inspect errors and coverage.
- `errors`: Transport failures and responses that the evaluator cannot interpret. These cases always fail open (`would_keep: true`). They never count as skips or misses and add no latency samples. Their per-case error messages explain the failure. Recall does not establish accuracy on these cases.
- `would_skip_fraction`: Potential downstream items avoided. It does not measure token, money, or latency savings.
- `cached_latency` and `uncached_latency`: Separate nearest-rank p50 and p95 end-to-end request timings for successful cases. Uncached timings include server, probe, queue, and storage overhead, not only inference. Errors keep per-case durations but do not enter either latency distribution.

Ratios with zero denominators are `null`.

Before you propose enforcement, compare these results with measured Hermes calls, latency, and token usage. If you enable filtering later, `unsure` and error outcomes must keep the normal workflow. Incomplete or stale source evidence must not count as a negative decision. This guide sets no automatic promotion threshold.
