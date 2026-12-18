# HTTP and MCP API

If `EIGHTBALL_API_KEY` is set on the server, the protected routes need `Authorization: Bearer <key>`. A missing or wrong key returns 401. Without a key, `/mcp` and `/v1` accept only the hosts `localhost`, `127.0.0.1`, and `::1`, and other hosts get 403. This check stops a web page from reaching a local server through DNS rebinding. To serve other hosts, set a key.

| Route | Protected | Purpose |
| --- | --- | --- |
| `POST /v1/ask`, `POST /v1/triage` | Yes | Take the input of `decision_ask` and `decision_triage`. |
| `POST /v1/label`, `POST /v1/calibrate` | Yes | Take the CLI arguments as JSON: `id`, `value`, `spec`, `precision`, `dry_run`. |
| `POST /v1/questions`, `POST /v1/decisions` | Yes | Take the CLI arguments as JSON: `limit`, `spec`, `question`, `unlabelled`. `limit` is 1 to 500, and 50 by default. Each `/v1/decisions` row has the `endpoint` that answered. See [Questions](#questions) for the calibrations in `/v1/questions`. |
| `GET /v1/doctor` | Yes | Return the `doctor` report. |
| `/mcp` | Yes | Serve HTTP MCP. |
| `GET /healthz` | No | Return `ok`. |
| `GET /metrics` | No | Return OpenMetrics: `eightball_decisions_total` (with a `cached` label), `eightball_backend_errors_total` (missed request deadlines included), `eightball_trimmed_states_total`, `eightball_escalations_total` (with `endpoint` and `outcome`: `decided`, `unsure`, `error`, `budget`), and the histogram `eightball_backend_request_duration_seconds`. |
| `POST /register`, `GET /.well-known/{*rest}` | No | Return 404, because 8-ball does not use OAuth. |

Service, authentication, and host errors are JSON with an `error` field. Rejected request bodies return plain text.

## MCP tools

| Tool | Purpose |
| --- | --- |
| `decision_ask` | Ask typed questions about `state`. It takes `spec` or `questions`, and an optional `endpoint`, `learn`, and `escalate`. An empty or blank `state` returns 400. |
| `decision_triage` | Judge at most 64 `items` with one `spec` or `question`. It also takes optional `context`, `keep`, `top_k`, `endpoint`, `learn`, and `escalate`. Every index is in exactly one of `kept`, `unsure`, `rejected`, or `prefiltered` (the items that `top_k` leaves out). `dropped` counts the `rejected` and `prefiltered` items. Identical items share one decision. |
| `decision_questions` | List the stored questions with their decision, `unsure`, and label counts, and their [calibrations](#questions). |
| `decision_review` | List the unlabeled decisions of a `spec` with their ids and states. It leaves out the model's answer, so a label stays independent. |
| `decision_label` | Label a decision `id` with a `value`, as `label` does. Agents call it for each decision with `report: true`, after the work. |

## Questions

`/v1/questions` and `decision_questions` list saved and ad-hoc questions. A calibrated question has a `calibrations` list, with one entry per endpoint:

```json
{"endpoint":"d3","bands":{"yes_at":0.97,"no_at":0.15},"report":{"examples":25,"decided":25,"correct":24,"precision":0.96,"coverage":1.0,"target":0.95,"lost":{"no":1},"warnings":["no side: not enough evidence for the target"]}}
```

For choice and score questions, `bands` has `min_confidence` instead. Without the field, the question has no calibration and uses the default bands. `lost` counts, for each label, the cases that get a different clear answer. Here, 1 `no` case gets `yes`. 8-ball reads the list from its database, so it also works while an endpoint is down. An entry is for the model that gave the endpoint's newest stored answer. After a model change, the entry stays on the old model until the new model answers the question. If `learning.ad_hoc` is off, 8-ball does not use the calibration of an ad-hoc question.

## Decisions

`results[].id` is the saved row id for `label`. `results[].question` is the question id of the caller. `results[].type` is the question type. An identical request within a spec reuses a row. Ad-hoc questions and different specs have separate rows. Invalid backend probabilities return a backend error.

`calibrated: true` means that the bands come from a calibration. `cached: true` means that the answer was reused from the store. A score question also has `score`, the expected level Σ i·p[i].

A result can also have `report`, `explored`, and `remembered`. `report: true` asks the caller to do the work, then label the id with what the work showed. `explored: true` means that the model skipped the item (noul `no`, triage `rejected`), but 8-ball returns `unsure` so that the caller checks it. `remembered: true` means that the verdict is a label reported earlier for the same question and state. `/v1/ask` and `/v1/triage` take `"learn": false` (default `true`) to turn all 3 off for one request.

A decision has `escalated: true` when its verdict came from the [escalation endpoint](configuration.md#escalation), after the default endpoint was `unsure` or failed. Its `id` is then the escalation's stored row. `escalate: false` on a request keeps the `unsure` answer and turns off the failover.

A single `ask` has a 20 second deadline, escalation included; a primary answer that misses it fails the request. A triage has a 90 second deadline, prefilter and escalation included. An escalation that misses its deadline keeps the `unsure` answer. A triage item that failed (backend error, store error, or the deadline) comes back in `unsure` with an `error` field and `id: 0`. 8-ball does not store or learn from it. The response `warning` then says `<n> of <total> items failed and are unsure: <first error>`. If every item failed, the request fails with the first error.

With `context`, each triage state is the JSON object `{"context": ..., "item": ...}`. The context is part of the stored state, so a new context gets new decisions. If one context and item pair is longer than the endpoint's state limit, 8-ball rejects the whole batch before it judges any item. The limit is `max_state_chars`, or 2000 characters by default (no limit for logprob). The error gives the length and the limit. 8-ball keeps the key order of JSON objects, so reordered objects are different states.

`top_k` must be at least 1, or the request returns 400. The prefilter ranks the item text, not the context. If the embedder fails, 8-ball judges every item, and `warning` says `prefilter skipped: <error>`.
