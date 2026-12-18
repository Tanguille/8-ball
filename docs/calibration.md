# Calibration and learning

Bands are score ranges for clear answers. Outside them, 8-ball returns `unsure`. Calibration adjusts the bands using known answers, called labels.

Precision is the share of clear answers on one side that are correct. For each side, calibration picks the cutoff that answers the most labeled cases while meeting the target precision. The cutoff is always the score of a correct case. Set the target with `--precision` (default 0.95).

Precision does not protect a rare answer. So a cutoff goes past its default only if each answer that it can skip has 10 labels or more, and loses at most 10% of them. The defaults are 0.85 for `yes`, 0.15 for `no`, and 0.6 for choice and score. An option without labels does not block the cutoff. A reranker has no default for `yes` and `no`, so there the rule applies to each cutoff.

If the default bands are more precise than the target, calibration can trade some precision for more answers. To keep precision high, set a high target.

## Calibrate a saved question

Each side needs at least 1 / (1 − precision) labeled cases with clear answers. That means 20 for 0.95, 50 for 0.98, and 100 for 0.99. With fewer labels, or if the 10% rule leaves no cutoff with enough cases, `8ball calibrate` stops that side from giving clear answers. An automatic recalibration keeps that side's previous cutoff instead, unless the 10% rule does not allow it or the labels show that the side misses the target.

1. Review the question and save it as a spec in the configuration. If the type and the text stay the same, the spec keeps the labels of the ad-hoc question. The text includes the criteria. If you change the text, the labels do not carry over. If the ad-hoc question and the spec both have a label for a state, 8-ball uses the label of the spec.
2. List unlabeled decisions with `8ball decisions --spec <spec> --unlabelled`. Save each label with `8ball label <id> <value>`. Use evidence such as the outcome of the work to choose the label. An agent can use `decision_review` and `decision_label`.
3. Run `8ball calibrate <spec>`.

The report uses the calibration cases. For an independent test, use a holdout. It contains labeled cases that calibration did not use.

8-ball checks the model again every minute. If the question or the model file changes, 8-ball stops using the old calibration. A new llama.cpp build keeps the calibration if the model file stays the same. If `learning.ad_hoc` is on, 8-ball keeps separate calibrations for questions asked on the spot, keyed by their exact text.

To see if a question is calibrated, run `8ball questions`. It lists ad-hoc questions too. A calibrated question has a `calibrations` field with the bands and the report of each endpoint. A spec is in this list after its first stored answer. `8ball doctor` shows the calibration of every spec, also before that.

Calibration can add right answers and wrong answers at the same time. Before you accept a calibration, check both counts on unseen cases.

8-ball recalibrates each endpoint when its labeled cases pass a multiple of `recalibrate_after`. It uses saved answers for this step, so it makes no model calls. It keeps the target precision of the last calibration. A side without enough labels keeps its cutoff, or gets its default back if the 10% rule does not allow that cutoff. If the labels show that a side misses the target, that side returns `unsure` until a later recalibration turns it on again. A label that contradicts a clear answer starts this check at once, but new cutoffs wait for the next recalibration. If you change a label, 8-ball recalibrates at once, so a side that the wrong label turned off can come back. You can still run `8ball calibrate` for a spec. During a holdout comparison, set `recalibrate_after = 0` to keep the calibration fixed.

Each endpoint has its own bands and cache. The escalation endpoint uses only the cases where the default endpoint returned `unsure`. A label applies to every endpoint that judged the case. Each endpoint counts only the cases it judged toward `recalibrate_after`. The review tools list each case once.

## Learning

- By default, 8-ball returns about 5% of answers it would skip as `unsure`. This gives the agent a sample to review. Set the share with `explore`. Set `report = false` to stop exploration.
- Metrics count explored answers as `unsure` and remembered answers as `cached`. The `questions` and `decisions` listings show the saved model verdict, even for explored answers.
- A label becomes the answer for that exact question and state. Anyone with the API key can set it. To fix a wrong label, label the same id again.
- To turn learning off, set `report = false`, `remember = false`, `explore = 0.0`, `recalibrate_after = 0`, and `ad_hoc = false`.
