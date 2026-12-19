-- Before the limit on lost answers, a fit could go past the default bands (0.85, 0.15 and 0.6) with no label of the
-- answer that it skips. A row does not show if the labels allow its cutoff, so each cutoff past its default goes back
-- to the default. The other side stays, off (1.01 or -0.01) or not, and so does the precision target. With 0 examples,
-- the next label of a question with `recalibrate_after` labels fits it again under the new rule.
-- json_extract gives NULL for a cutoff that a row does not have, and NULL changes nothing.
-- A reranker has no default that decides, so each of its cutoffs needs the limit. But a row does not show that it
-- belongs to a reranker, so its cutoffs stay at or inside these numbers until its next refit.
UPDATE calibrations SET bands = json_set(bands, '$.yes_at', 0.85), report = json_set(report, '$.examples', 0)
WHERE json_extract(bands, '$.yes_at') < 0.85;
UPDATE calibrations SET bands = json_set(bands, '$.no_at', 0.15), report = json_set(report, '$.examples', 0)
WHERE json_extract(bands, '$.no_at') > 0.15;
UPDATE calibrations SET bands = json_set(bands, '$.min_confidence', 0.6), report = json_set(report, '$.examples', 0)
WHERE json_extract(bands, '$.min_confidence') < 0.6;
