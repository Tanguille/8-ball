use std::os::unix::fs::PermissionsExt;

use sqlx::{Connection, SqliteConnection};

use domain::verdict::{Bands, Report};
use store::{NewDecision, Store};

async fn fixture(path: &std::path::Path) -> SqliteConnection {
    SqliteConnection::connect_with(&sqlx::sqlite::SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

async fn opened() -> (tempfile::TempDir, std::path::PathBuf, Store) {
    let directory = tempfile::Builder::new().prefix("8ball-").tempdir().unwrap();
    let path = directory.path().join("db.sqlite");
    let store = Store::open(&path).await.unwrap();

    (directory, path, store)
}
/// Makes every stored decision a day old, so `prune(0)` sees it.
async fn age_all(path: &std::path::Path) {
    sqlx::query("UPDATE decisions SET ts=datetime('now','-1 day')")
        .execute(&mut fixture(path).await)
        .await
        .unwrap();
}
async fn insert(store: &Store, decision: NewDecision) -> i64 {
    store.insert_many(vec![decision]).await.unwrap()[0]
}
async fn cached(
    store: &Store,
    state_hash: &str,
    spec: Option<&str>,
) -> Option<(i64, domain::Probs)> {
    store
        .cached("model-question", state_hash, spec)
        .await
        .unwrap()
}
fn decision(state_hash: &str) -> NewDecision {
    NewDecision {
        spec: Some("greeting".into()),
        question_hash: "question".into(),
        question: r#"{"instructions":"Greeting?","type":"noul"}"#.into(),
        calibration_id: "model-question".into(),
        state_hash: state_hash.into(),
        state: "hello".into(),
        answer: vec![0.9, 0.1],
        verdict: "yes".into(),
        endpoint: "d3".into(),
    }
}
const fn report() -> Report {
    Report {
        examples: 40,
        decided: 40,
        correct: 40,
        precision: 1.0,
        coverage: 1.0,
        target: 0.95,
        lost: std::collections::BTreeMap::new(),
        warnings: vec![],
    }
}
#[tokio::test]
async fn file_is_private_and_migrations_are_idempotent() {
    let (directory, path, _first) = opened().await;
    let _second = Store::open(&path).await.unwrap();
    for name in ["db.sqlite", "db.sqlite-wal", "db.sqlite-shm"] {
        assert_eq!(
            std::fs::metadata(directory.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}
#[tokio::test]
async fn insert_and_cache_lookup() {
    let (_directory, _, store) = opened().await;
    let id = insert(&store, decision("first")).await;
    let (cached_id, answer) = cached(&store, "first", Some("greeting")).await.unwrap();
    assert_eq!(cached_id, id);
    assert!((answer[0] - 0.9).abs() < 1e-9);
    assert!(cached(&store, "other", Some("greeting")).await.is_none());
    assert!(
        store
            .cached("other-model", "first", Some("greeting"))
            .await
            .unwrap()
            .is_none()
    );
}
#[tokio::test]
async fn labels_can_be_replaced_and_are_scoped() {
    let (_directory, _, store) = opened().await;
    let id = insert(&store, decision("first")).await;
    assert!(store.set_label(id, "yes").await.unwrap());
    let rows = store.labelled(Some("greeting"), "question").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label, "yes");
    assert_eq!(rows[0].id, id);
    store.set_label(id, "no").await.unwrap();
    assert_eq!(
        store.labelled(Some("greeting"), "question").await.unwrap()[0].label,
        "no"
    );
    assert!(
        store
            .labelled(Some("greeting"), "edited-question")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!store.set_label(99_999, "yes").await.unwrap());
}
#[tokio::test]
async fn pruning_preserves_labelled_rows() {
    let (_directory, path, store) = opened().await;
    insert(
        &store,
        NewDecision {
            question_hash: "old-question".into(),
            ..decision("old")
        },
    )
    .await;
    insert(&store, decision("first")).await;
    let labelled = insert(&store, decision("second")).await;
    store.set_label(labelled, "yes").await.unwrap();
    age_all(&path).await;
    assert_eq!(store.prune(0).await.unwrap(), 2);
    assert!(cached(&store, "first", Some("greeting")).await.is_none());
    assert!(cached(&store, "second", Some("greeting")).await.is_some());
    // The labelled decision keeps its question text; the pruned old version loses its own.
    assert!(store.question("question").await.unwrap().is_some());
    assert!(store.question("old-question").await.unwrap().is_none());
}
/// An escalated state is labelled on the big endpoint's row; the default endpoint's row must stay so its refit still
/// counts the state.
#[tokio::test]
async fn pruning_keeps_other_rows_of_a_labelled_state() {
    let (_directory, path, store) = opened().await;
    insert(&store, decision("a")).await;
    let escalated = insert(
        &store,
        NewDecision {
            calibration_id: "big-question".into(),
            endpoint: "big".into(),
            ..decision("a")
        },
    )
    .await;
    store.set_label(escalated, "yes").await.unwrap();
    age_all(&path).await;
    assert_eq!(store.prune(0).await.unwrap(), 0);
    assert_eq!(
        store
            .labelled_states(Some("greeting"), "question", "model-question")
            .await
            .unwrap(),
        1
    );
}
/// A calibration under a new model stores a spec row for a state whose label is on an ad-hoc row.
#[tokio::test]
async fn pruning_keeps_spec_rows_of_a_state_labelled_ad_hoc() {
    let (_directory, path, store) = opened().await;
    let mut anonymous = decision("a");
    anonymous.spec = None;
    anonymous.calibration_id = "old-model".into();
    let ad_hoc = insert(&store, anonymous).await;
    store.set_label(ad_hoc, "yes").await.unwrap();
    insert(&store, decision("a")).await;
    age_all(&path).await;
    assert_eq!(store.prune(0).await.unwrap(), 0);
}
#[tokio::test]
async fn calibration_upsert_keeps_latest_bands() {
    let (_directory, path, store) = opened().await;
    store
        .put_calibration(
            "cid",
            Some("greeting"),
            &Bands::Noul {
                yes_at: 0.9,
                no_at: 0.1,
            },
            &report(),
        )
        .await
        .unwrap();
    store
        .put_calibration(
            "cid",
            Some("greeting"),
            &Bands::Noul {
                yes_at: 0.8,
                no_at: 0.2,
            },
            &report(),
        )
        .await
        .unwrap();
    let (bands, report) = store
        .calibration("cid", Some("greeting"))
        .await
        .unwrap()
        .unwrap();
    let Bands::Noul { yes_at, no_at } = bands else {
        panic!("noul bands")
    };
    assert!((yes_at - 0.8).abs() < 1e-9);
    assert!((no_at - 0.2).abs() < 1e-9);
    assert_eq!(report.examples, 40);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM calibrations")
            .fetch_one(&mut fixture(&path).await)
            .await
            .unwrap(),
        1
    );
}
#[tokio::test]
async fn batch_insert_returns_each_row_id() {
    let (_directory, _, store) = opened().await;
    let ids = store
        .insert_many(vec![decision("one"), decision("two")])
        .await
        .unwrap();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    assert_eq!(
        cached(&store, "two", Some("greeting")).await.unwrap().0,
        ids[1]
    );
}

#[tokio::test]
async fn pruned_ids_never_label_replacement_rows() {
    let (_directory, path, store) = opened().await;
    let old = insert(&store, decision("old")).await;
    age_all(&path).await;
    assert_eq!(store.prune(0).await.unwrap(), 1);
    drop(store);
    let reopened = Store::open(&path).await.unwrap();
    let new = insert(&reopened, decision("replacement")).await;
    assert!(new > old, "pruned id {old} was reused as {new}");
    assert!(!reopened.set_label(old, "yes").await.unwrap());
    assert!(
        reopened
            .labelled(Some("greeting"), "question")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn batch_failure_rolls_back_all_rows() {
    let (_directory, path, store) = opened().await;
    sqlx::raw_sql("CREATE TRIGGER reject_bad BEFORE INSERT ON decisions WHEN NEW.state_hash='bad' BEGIN SELECT RAISE(ABORT,'rejected'); END;")
        .execute(&mut fixture(&path).await)
        .await
        .unwrap();
    assert!(
        store
            .insert_many(vec![decision("good"), decision("bad")])
            .await
            .is_err()
    );
    assert!(cached(&store, "good", Some("greeting")).await.is_none());
}

#[tokio::test]
async fn cache_preserves_null_scope_and_latest_row_and_rejects_bad_json() {
    let (_directory, path, store) = opened().await;
    insert(&store, decision("same")).await;
    let mut anonymous = decision("same");
    anonymous.spec = None;
    let id = insert(&store, anonymous).await;
    assert_eq!(cached(&store, "same", None).await.unwrap().0, id);
    let newest = insert(&store, decision("same")).await;
    assert_eq!(
        cached(&store, "same", Some("greeting")).await.unwrap().0,
        newest
    );
    sqlx::query("UPDATE decisions SET answer='invalid' WHERE id=?1")
        .bind(newest)
        .execute(&mut fixture(&path).await)
        .await
        .unwrap();
    assert!(
        store
            .cached("model-question", "same", Some("greeting"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn remembered_finds_the_newest_label_under_any_model() {
    let (_directory, _, store) = opened().await;
    let older = insert(&store, decision("same")).await;
    let mut newer = decision("same");
    newer.calibration_id = "other-model".into();
    insert(&store, newer).await;
    store.set_label(older, "no").await.unwrap();
    let (id, answer, label) = store
        .remembered(Some("greeting"), "question", "same")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((id, label.as_str()), (older, "no"));
    assert!((answer[0] - 0.9).abs() < 1e-9);
    assert!(
        store
            .remembered(None, "question", "same")
            .await
            .unwrap()
            .is_none()
    );
    let mut anonymous = decision("same");
    anonymous.spec = None;
    let ad_hoc = insert(&store, anonymous).await;
    store.set_label(ad_hoc, "yes").await.unwrap();
    assert_eq!(
        store
            .remembered(None, "question", "same")
            .await
            .unwrap()
            .unwrap()
            .0,
        ad_hoc
    );
    assert_eq!(
        store
            .remembered(Some("greeting"), "question", "same")
            .await
            .unwrap()
            .unwrap()
            .0,
        older
    );
}

#[tokio::test]
async fn labelled_states_and_rows_are_scoped_by_spec() {
    let (_directory, _, store) = opened().await;
    let first = insert(&store, decision("one")).await;
    let second = insert(&store, decision("two")).await;
    insert(&store, decision("three")).await;
    let mut anonymous = decision("one");
    anonymous.spec = None;
    let ad_hoc = insert(&store, anonymous).await;
    let other_model = insert(
        &store,
        NewDecision {
            calibration_id: "other-model".into(),
            ..decision("four")
        },
    )
    .await;
    for id in [first, second, ad_hoc, other_model] {
        store.set_label(id, "yes").await.unwrap();
    }
    let count = |spec, calibration_id| {
        let store = store.clone();
        async move {
            store
                .labelled_states(spec, "question", calibration_id)
                .await
                .unwrap()
        }
    };
    assert_eq!(count(Some("greeting"), "model-question").await, 2);
    assert_eq!(count(None, "model-question").await, 1);
    assert_eq!(count(Some("greeting"), "other-model").await, 1);
    let rows = store.labelled(None, "question").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, ad_hoc);
}

#[tokio::test]
async fn a_spec_reads_ad_hoc_labels_but_never_the_reverse() {
    let (_directory, _, store) = opened().await;
    let mut anonymous = decision("a");
    anonymous.spec = None;
    let ad_hoc = insert(&store, anonymous).await;
    let named = insert(&store, decision("b")).await;
    for id in [ad_hoc, named] {
        store.set_label(id, "yes").await.unwrap();
    }
    for (spec, expected) in [
        (Some("greeting"), vec![ad_hoc, named]),
        (Some("greeting-copy"), vec![ad_hoc]),
        (None, vec![ad_hoc]),
    ] {
        let rows = store.labelled(spec, "question").await.unwrap();
        let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
        assert_eq!(ids, expected, "{spec:?}");
        let count = store
            .labelled_states(spec, "question", "model-question")
            .await
            .unwrap();
        assert_eq!(count, expected.len(), "{spec:?}");
        for (state_hash, id) in [("a", ad_hoc), ("b", named)] {
            let remembered = store.remembered(spec, "question", state_hash).await;
            assert_eq!(
                remembered.unwrap().map(|(id, ..)| id),
                expected.contains(&id).then_some(id),
                "{spec:?} {state_hash}"
            );
        }
    }
}

#[tokio::test]
async fn labelled_prefers_the_label_of_the_spec_over_an_ad_hoc_one() {
    let (_directory, _, store) = opened().await;
    let mut anonymous = decision("a");
    anonymous.spec = None;
    let ad_hoc = insert(&store, anonymous).await;
    let named = insert(&store, decision("a")).await;
    store.set_label(ad_hoc, "yes").await.unwrap();
    store.set_label(named, "no").await.unwrap();
    for (spec, expected) in [
        (Some("greeting"), (named, "no")),
        (Some("greeting-copy"), (ad_hoc, "yes")),
        (None, (ad_hoc, "yes")),
    ] {
        let rows = store.labelled(spec, "question").await.unwrap();
        let labels: Vec<_> = rows
            .iter()
            .map(|row| (row.id, row.label.as_str()))
            .collect();
        assert_eq!(labels, [expected], "{spec:?}");
    }
}

#[tokio::test]
async fn metadata_returns_spec_question_and_state() {
    let (_directory, _, store) = opened().await;
    let id = insert(&store, decision("one")).await;
    assert_eq!(
        store.metadata(id).await.unwrap(),
        Some((Some("greeting".into()), "question".into(), "one".into()))
    );
}

#[tokio::test]
async fn endpoints_lists_who_answered_a_state_once() {
    let (_directory, _, store) = opened().await;
    for endpoint in ["d3", "big", "d3"] {
        insert(
            &store,
            NewDecision {
                endpoint: endpoint.into(),
                ..decision("a")
            },
        )
        .await;
    }
    insert(&store, decision("b")).await;
    assert_eq!(
        store
            .endpoints(Some("greeting"), "question", "a")
            .await
            .unwrap(),
        ["d3", "big"]
    );
}

#[tokio::test]
async fn unlabelled_lists_one_row_per_state() {
    let (_directory, _, store) = opened().await;
    let primary = insert(&store, decision("a")).await;
    let escalated = insert(
        &store,
        NewDecision {
            endpoint: "big".into(),
            ..decision("a")
        },
    )
    .await;
    let other = insert(&store, decision("b")).await;
    let listed = |unlabelled| {
        let store = store.clone();
        async move {
            store
                .decisions(Some("greeting"), "question", unlabelled, 10)
                .await
                .unwrap()
                .into_iter()
                .map(|row| (row.id, row.endpoint))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        listed(true).await,
        [(other, "d3".to_owned()), (escalated, "big".to_owned())]
    );
    store.set_label(primary, "yes").await.unwrap();
    assert_eq!(listed(true).await, [(other, "d3".to_owned())]);
    assert_eq!(listed(false).await.len(), 3);
    // A label on the ad-hoc twin of a state counts too, because the spec already uses it.
    let mut anonymous = decision("b");
    anonymous.spec = None;
    let ad_hoc = insert(&store, anonymous).await;
    store.set_label(ad_hoc, "yes").await.unwrap();
    assert_eq!(listed(true).await, []);
    let at = &store
        .decisions(Some("greeting"), "question", false, 1)
        .await
        .unwrap()[0]
        .at;
    let last_at = &store.questions(1).await.unwrap()[0].last_at;
    assert!(
        at.ends_with('Z') && last_at.ends_with('Z'),
        "{at} {last_at}"
    );
}

/// sqlx refuses to open a database whose applied migration text changed, so a shipped migration must stay
/// byte-identical. Add a new numbered migration instead, and pin its checksum here: this list must name every
/// migration, so a new one fails this test until it is added.
#[tokio::test]
async fn shipped_migrations_keep_their_checksums() {
    let (_directory, path, _store) = opened().await;
    // Version and checksum together, so a failure names the migration that changed.
    let checksums: Vec<(i64, String)> = sqlx::query_as(
        "SELECT version,lower(hex(checksum)) FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(&mut fixture(&path).await)
    .await
    .unwrap();
    let pinned = [
        "7e65d034202713c733154edf263c45e77a17d8c5624ed8a0f34a17252c4bb1e0bf2d0b520e517556a49704d0792a6223",
        "15c8c29ba14d413817497585c856c2e43dd46fb5ae52b476774e28f2dd8c7aaba5f5535413325b879b6e52c38ff0f5ea",
        "3e0c740f10e925e7ddcf8874bf9d0f216b66af730fb4c1ac26cd85f67ec89207c13c865b484a6249cf5b4c6fb168b5c9",
        "c2d6f8c37d6652c7b96a193ff23c3e2275b5d7038bd55e0109dafe7cb72efc6deaf0bd519797d89581520f4b30e5ed56",
        "138b061b6b2432429ac172e7bae76535b046b61e0dbf9889517d2b69f18fb8ac323e8366107a69e3e92bd9f1b3906015",
    ];
    assert_eq!(
        checksums,
        (1..)
            .zip(pinned.map(String::from))
            .collect::<Vec<(i64, String)>>(),
        "a migration changed after it shipped"
    );
}
#[tokio::test]
async fn question_calibrations_use_the_newest_model_of_each_endpoint() {
    let (_directory, _, store) = opened().await;
    // (spec, endpoint, model), oldest first.
    for (spec, endpoint, model) in [
        (None, "d3", "old"),
        (None, "d3", "new"),
        (None, "big", "big"),
        (None, "swapped", "old"),
        (None, "swapped", "uncalibrated"),
        (Some("greeting"), "d3", "new"),
        (Some("greeting"), "big", "big"),
    ] {
        insert(
            &store,
            NewDecision {
                spec: spec.map(Into::into),
                endpoint: endpoint.into(),
                calibration_id: model.into(),
                ..decision("state")
            },
        )
        .await;
    }
    for (model, spec, min_confidence) in [
        ("old", None, 0.1),
        ("new", None, 0.2),
        ("big", None, 0.3),
        ("big", Some("greeting"), 0.4),
    ] {
        store
            .put_calibration(model, spec, &Bands::Level { min_confidence }, &report())
            .await
            .unwrap();
    }
    let rows: Vec<_> = store
        .question_calibrations()
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.spec, row.question_hash, row.endpoint, row.bands))
        .collect();
    let expected = [
        (None, "big", 0.3),
        (None, "d3", 0.2),
        (Some("greeting"), "big", 0.4),
    ]
    .map(|(spec, endpoint, min_confidence)| {
        (
            spec.map(String::from),
            "question".to_owned(),
            endpoint.to_owned(),
            Bands::Level { min_confidence },
        )
    });
    assert_eq!(rows, expected);
}
#[tokio::test]
async fn calibration_floats_read_back_bit_identical() {
    let (_directory, _, store) = opened().await;
    // xorshift values in [0, 1), which use every mantissa bit.
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        f64::from_bits(0x3FF0_0000_0000_0000 | (seed >> 12)) - 1.0
    };
    let mut values = vec![51.248_178_375_505_404];
    values.extend((0..2000).map(|_| next()));
    for pair in values.chunks(2) {
        let bands = Bands::Noul {
            yes_at: pair[0],
            no_at: pair[pair.len() - 1],
        };
        store
            .put_calibration("cid", None, &bands, &report())
            .await
            .unwrap();
        let (stored, _) = store.calibration("cid", None).await.unwrap().unwrap();
        let (
            Bands::Noul { yes_at, no_at },
            Bands::Noul {
                yes_at: want_yes,
                no_at: want_no,
            },
        ) = (stored, bands)
        else {
            panic!("noul bands")
        };
        assert_eq!(
            (yes_at.to_bits(), no_at.to_bits()),
            (want_yes.to_bits(), want_no.to_bits()),
            "{pair:?}"
        );
    }
}
/// Calibrations from before the limit on lost answers can skip a rare answer, so migration 5 deletes those past the
/// default bands.
#[tokio::test]
async fn migration_5_resets_cutoffs_past_the_default_bands() {
    let (_directory, path, store) = opened().await;
    let noul = |yes_at, no_at| Bands::Noul { yes_at, no_at };
    let level = |min_confidence| Bands::Level { min_confidence };
    // (before, after): a reset row has no examples, so the next label refits it.
    let rows = [
        (noul(0.84, 0.15), Some(noul(0.85, 0.15))),
        (noul(0.97, 0.16), Some(noul(0.97, 0.15))),
        (noul(1.01, 0.8), Some(noul(1.01, 0.15))),
        (level(0.59), Some(level(0.6))),
        (noul(0.85, 0.15), None),
        (level(0.6), None),
        (noul(0.97, 0.03), None),
        (noul(1.01, -0.01), None),
        (level(1.01), None),
    ];
    for (index, (bands, _)) in rows.iter().enumerate() {
        store
            .put_calibration(&index.to_string(), Some("greeting"), bands, &report())
            .await
            .unwrap();
    }
    // The next open runs the migration again, over these rows.
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=5")
        .execute(&mut fixture(&path).await)
        .await
        .unwrap();
    let store = Store::open(&path).await.unwrap();
    for (index, (bands, reset)) in rows.into_iter().enumerate() {
        let (stored, report) = store
            .calibration(&index.to_string(), Some("greeting"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (stored, report.examples, report.target),
            reset.map_or((bands, 40, 0.95), |reset| (reset, 0, 0.95)),
            "{bands:?}"
        );
    }
}
