//! B6a T7: the platform store db layer (crate::platform::db) over migrations 0041–0043: revision writes and their
//! history, the family lock, validation refusals, family tags (membership snapshot, stack, content hash,
//! `nothing_to_tag`, `validation_red`), the untagged drafts and the override targets, one platform audit row per
//! write. Real Postgres 18 (one container for this binary, a fresh database per test). Fixtures create their own
//! layers (`job/t7_*`, `industry/t7*`) through the owner pool on an empty platform (`env_bare`: no boot seeder, no
//! test offering), so the global audit and tag counts are the fixtures' own.
use crate::common;

use agent_api::audit::Actor;
use agent_api::error::ApiError;
use agent_api::platform::db::{TagMember, layers, rows, tags};
use agent_api::platform::hooks::{BoxFuture, GeneratorGuard, NoHooks};
use agent_api::platform_db::begin_platform;
use agent_model::kinds::{Kind, Op};
use agent_model::tags::{draft_op, member_keys};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

const AUTHOR: &str = "t7-author";

fn actor() -> Actor {
    Actor::system("service:agent-api-t7-test")
}

/// A job head layer `job/<job>`; its key. Without a `selection` the head names its own industry and department
/// (`<job>_ind`, `industry_dept/<job>_ind/<job>_dept`): D106 refuses to register a template without both.
async fn job_layer(owner: &PgPool, job: &str, selection: Option<Value>) -> String {
    let key = format!("job/{job}");
    let selection = selection.unwrap_or_else(|| {
        json!({"industry": format!("{job}_ind"),
               "departments": [format!("industry_dept/{job}_ind/{job}_dept")], "profile": null})
    });
    sqlx::query(
        "INSERT INTO layer (key, scope, job, family, label, template_selection) \
         VALUES ($1, 'job', $2, $1, $3, $4)",
    )
    .bind(&key)
    .bind(job)
    .bind(format!("Job {job}"))
    .bind(selection)
    .execute(owner)
    .await
    .expect("insert a job layer");
    key
}

/// A job×dimension layer `job/<job>/<k>=<v>` of the family `job/<job>` (insert the head first); its key.
async fn dimension_layer(owner: &PgPool, job: &str, k: &str, v: &str) -> String {
    let key = format!("job/{job}/{k}={v}");
    sqlx::query(
        "INSERT INTO layer (key, scope, job, dimension_key, dimension_value, family) \
         VALUES ($1, 'job', $2, $3, $4, $5)",
    )
    .bind(&key)
    .bind(job)
    .bind(k)
    .bind(v)
    .bind(format!("job/{job}"))
    .execute(owner)
    .await
    .expect("insert a dimension layer");
    key
}

/// An industry head `industry/<i>`; its key.
async fn industry_layer(owner: &PgPool, industry: &str) -> String {
    let key = format!("industry/{industry}");
    sqlx::query("INSERT INTO layer (key, scope, industry, family) VALUES ($1, 'industry', $2, $1)")
        .bind(&key)
        .bind(industry)
        .execute(owner)
        .await
        .expect("insert an industry layer");
    key
}

/// An industry_dept head `industry_dept/<i>/<d>`; its key.
async fn dept_layer(owner: &PgPool, industry: &str, dept: &str) -> String {
    let key = format!("industry_dept/{industry}/{dept}");
    sqlx::query(
        "INSERT INTO layer (key, scope, industry, department, family) \
         VALUES ($1, 'industry_dept', $2, $3, $1)",
    )
    .bind(&key)
    .bind(industry)
    .bind(dept)
    .execute(owner)
    .await
    .expect("insert an industry_dept layer");
    key
}

/// `write_revision` in its own platform transaction, committed when it succeeds.
async fn write(
    db: &PgPool,
    layer: &str,
    kind: Kind,
    key: &str,
    op: Op,
    fields: Value,
) -> Result<rows::Row, ApiError> {
    let mut tx = begin_platform(db).await.expect("begin_platform");
    let r = rows::write_revision(&mut tx, &actor(), layer, kind, key, op, fields, AUTHOR).await;
    if r.is_ok() {
        tx.commit().await.expect("commit the revision");
    }
    r
}

/// `tag_family` in its own platform transaction, committed when it succeeds.
async fn cut(
    db: &PgPool,
    family: &str,
    guard: &dyn GeneratorGuard,
) -> Result<tags::TemplateTag, ApiError> {
    let mut tx = begin_platform(db).await.expect("begin_platform");
    let r = tags::tag_family(
        &mut tx,
        &actor(),
        family,
        "t7 tag",
        "t7-owner",
        guard,
        false,
    )
    .await;
    if r.is_ok() {
        tx.commit().await.expect("commit the tag");
    }
    r
}

/// A platform transaction for reads (dropped = rolled back).
async fn reader(db: &PgPool) -> Transaction<'static, Postgres> {
    begin_platform(db).await.expect("begin_platform")
}

fn entity(label: &str) -> Value {
    json!({"label": label, "synonyms": ["thing"]})
}

/// (status, code) of a refusal.
fn refusal<T: std::fmt::Debug>(r: Result<T, ApiError>) -> (u16, &'static str) {
    let e = r.expect_err("expected a refusal");
    let (status, code) = e.status_and_code();
    (status.as_u16(), code)
}

/// (status, code, message) of a plain `Unprocessable` refusal (`validation_incomplete`,
/// `validation_selection_underivable` — no `errors[]` payload).
fn refusal_message<T: std::fmt::Debug>(r: Result<T, ApiError>) -> (u16, &'static str, String) {
    let e = r.expect_err("expected a refusal");
    let (status, code) = e.status_and_code();
    (status.as_u16(), code, e.to_string())
}

/// The extra fields of a `Detailed` refusal.
fn extra<T: std::fmt::Debug>(r: Result<T, ApiError>) -> Map<String, Value> {
    match r.expect_err("expected a refusal") {
        ApiError::Detailed { extra, .. } => extra,
        other => panic!("expected a detailed refusal, got {other:?}"),
    }
}

async fn count(owner: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(owner)
        .await
        .expect("count")
}

#[tokio::test]
async fn revision_history_kept() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let layer = job_layer(&e.owner, "t7_hist", None).await;

    let r1 = write(db, &layer, Kind::Entity, "Order", Op::Add, entity("Order"))
        .await
        .expect("rev 1");
    assert_eq!((r1.rev, r1.is_current, r1.op.as_str()), (1, true, "add"));
    assert_eq!(r1.author, AUTHOR);
    // API writes recompute the summary; the hash covers the stored fields
    assert_eq!(r1.fields["summary"], "Order · thing");
    assert_eq!(
        r1.fields_hash,
        agent_model::canonical::fields_hash(&r1.fields)
    );

    let r2 = write(
        db,
        &layer,
        Kind::Entity,
        "Order",
        Op::Add,
        entity("Purchase"),
    )
    .await
    .expect("rev 2");
    let r3 = write(db, &layer, Kind::Entity, "Order", Op::Tombstone, json!({}))
        .await
        .expect("rev 3");
    assert_eq!((r2.rev, r3.rev, r3.op.as_str()), (2, 3, "tombstone"));
    assert_eq!(r3.fields, json!({}), "a tombstone carries no summary");

    let mut tx = reader(db).await;
    let l = layers::layer_by_key(&mut tx, &layer).await.unwrap();
    let revs = rows::revisions(&mut tx, l.id, Kind::Entity, "Order")
        .await
        .unwrap();
    assert_eq!(
        revs.iter()
            .map(|r| (r.rev, r.is_current))
            .collect::<Vec<_>>(),
        vec![(1, false), (2, false), (3, true)]
    );
    assert_eq!(revs[0].id, r1.id);
    assert_eq!(revs[0].fields, r1.fields, "history rows never change");
    assert_eq!(revs[0].fields_hash, r1.fields_hash);
    let head = rows::head_rows(&mut tx, l.id, None).await.unwrap();
    assert_eq!(head.len(), 1);
    assert_eq!(head[0].id, r3.id);
    let all = rows::layer_rows(&mut tx, l.id, Some(Kind::Entity), true)
        .await
        .unwrap();
    assert_eq!(all.len(), 3);
    assert!(
        rows::head_rows(&mut tx, l.id, Some(Kind::Attribute))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(rows::row_by_id(&mut tx, r1.id).await.unwrap().rev, 1);
    assert_eq!(
        refusal(rows::row_by_id(&mut tx, Uuid::new_v4()).await),
        (404, "row_not_found")
    );
    assert_eq!(
        refusal(rows::head_rows(&mut tx, Uuid::new_v4(), None).await),
        (404, "layer_not_found")
    );
    drop(tx);

    assert_eq!(
        refusal(
            write(
                db,
                "job/t7_missing",
                Kind::Entity,
                "Order",
                Op::Add,
                entity("O")
            )
            .await
        ),
        (404, "layer_not_found")
    );
}

#[tokio::test]
async fn concurrent_writes_one_current() {
    let e = common::env_bare().await;
    let layer = job_layer(&e.owner, "t7_conc", None).await;
    write(
        &e.state.db,
        &layer,
        Kind::Entity,
        "Order",
        Op::Add,
        entity("Order"),
    )
    .await
    .expect("rev 1");

    // two writers of the same key on two connections: the family lock serialises them
    let spawn = |label: &'static str| {
        let db = e.state.db.clone();
        let layer = layer.clone();
        tokio::spawn(async move {
            write(&db, &layer, Kind::Entity, "Order", Op::Add, entity(label))
                .await
                .map(|r| r.rev)
        })
    };
    let a = spawn("Order A");
    let b = spawn("Order B");
    let mut revs = vec![
        a.await.expect("join a").expect("write a"),
        b.await.expect("join b").expect("write b"),
    ];
    revs.sort_unstable();
    assert_eq!(revs, vec![2, 3]);

    let current = count(
        &e.owner,
        "SELECT count(*) FROM layer_row r JOIN layer l ON l.id = r.layer_id \
          WHERE l.key = 'job/t7_conc' AND r.key = 'Order' AND r.is_current",
    )
    .await;
    assert_eq!(current, 1, "exactly one current revision");
    let (rev, is_current): (i32, bool) = sqlx::query_as(
        "SELECT r.rev, r.is_current FROM layer_row r JOIN layer l ON l.id = r.layer_id \
          WHERE l.key = 'job/t7_conc' AND r.key = 'Order' ORDER BY r.rev DESC LIMIT 1",
    )
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!((rev, is_current), (3, true));
}

#[tokio::test]
async fn tag_freezes_members() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let family = job_layer(&e.owner, "t7_tag", None).await;
    let email = dimension_layer(&e.owner, "t7_tag", "channel", "email").await;
    write(db, &family, Kind::Entity, "Order", Op::Add, entity("Order"))
        .await
        .unwrap();
    write(db, &family, Kind::Entity, "Party", Op::Add, entity("Party"))
        .await
        .unwrap();
    write(
        db,
        &email,
        Kind::Entity,
        "Order",
        Op::Patch,
        json!({"hidden": true}),
    )
    .await
    .unwrap();

    let mut tx = reader(db).await;
    let before = layers::layer_summaries(&mut tx, Some(family.as_str()))
        .await
        .unwrap();
    assert_eq!(
        before
            .iter()
            .map(|s| (s.layer_key.as_str(), s.untagged, s.latest_tag))
            .collect::<Vec<_>>(),
        vec![(family.as_str(), 2, None), (email.as_str(), 1, None)]
    );
    assert_eq!((before[0].adds, before[1].patches), (2, 1));
    drop(tx);

    // a sublayer is not a family
    assert_eq!(
        refusal(cut(db, &email, &NoHooks).await),
        (404, "layer_not_found")
    );

    let v1 = cut(db, &family, &NoHooks).await.expect("tag v1");
    assert_eq!((v1.version, v1.provisional), (1, false));
    assert_eq!(v1.tagged_by, "t7-owner");
    let mut tx = reader(db).await;
    let members_v1 = tags::tag_members(&mut tx, &family, 1).await.unwrap();
    assert_eq!(
        members_v1.len(),
        3,
        "every current row of every family layer"
    );
    let as_members: Vec<TagMember> = members_v1
        .iter()
        .map(|r| TagMember {
            layer: r.layer_key.clone(),
            kind: r.kind.clone(),
            key: r.key.clone(),
            op: r.op.clone(),
            fields_hash: r.fields_hash.clone(),
        })
        .collect();
    assert_eq!(v1.content_hash, tags::tag_content_hash(&as_members));
    let after = layers::layer_summaries(&mut tx, Some(family.as_str()))
        .await
        .unwrap();
    assert!(
        after
            .iter()
            .all(|s| s.untagged == 0 && s.latest_tag == Some(1)),
        "{after:?}"
    );
    assert!(
        rows::untagged_rows(&mut tx, &family)
            .await
            .unwrap()
            .is_empty()
    );
    drop(tx);

    // writes after the tag are drafts; the tag does not move
    write(
        db,
        &family,
        Kind::Entity,
        "Order",
        Op::Add,
        entity("Purchase"),
    )
    .await
    .unwrap();
    let mut tx = reader(db).await;
    let s = layers::layer_summaries(&mut tx, Some(family.as_str()))
        .await
        .unwrap();
    assert_eq!(s[0].untagged, 1);
    drop(tx);
    write(
        db,
        &family,
        Kind::Entity,
        "Basket",
        Op::Add,
        entity("Basket"),
    )
    .await
    .unwrap();
    write(
        db,
        &family,
        Kind::Entity,
        "Party",
        Op::Tombstone,
        json!({"reason": "merged"}),
    )
    .await
    .unwrap();

    let mut tx = reader(db).await;
    let drafts = rows::untagged_rows(&mut tx, &family).await.unwrap();
    assert_eq!(
        drafts
            .iter()
            .map(|d| (d.key.as_str(), d.draft_op.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("Basket", "add"),
            ("Order", "patch"),
            ("Party", "tombstone")
        ]
    );
    let still = tags::tag_members(&mut tx, &family, 1).await.unwrap();
    assert_eq!(
        still.iter().map(|r| r.id).collect::<Vec<_>>(),
        members_v1.iter().map(|r| r.id).collect::<Vec<_>>(),
        "a tag's members never change"
    );
    assert_eq!(
        tags::tag(&mut tx, &family, 1).await.unwrap().content_hash,
        v1.content_hash
    );
    assert_eq!(
        refusal(tags::tag(&mut tx, &family, 9).await),
        (404, "tag_not_found")
    );
    drop(tx);

    let v2 = cut(db, &family, &NoHooks).await.expect("tag v2");
    assert_eq!(v2.version, 2);
    assert_ne!(v2.content_hash, v1.content_hash);
    let mut tx = reader(db).await;
    assert_eq!(
        tags::tag_members(&mut tx, &family, 2).await.unwrap().len(),
        4
    );
    assert_eq!(
        tags::tag_members(&mut tx, &family, 1).await.unwrap().len(),
        3
    );
    assert_eq!(
        tags::latest_tags(&mut tx).await.unwrap().get(&family),
        Some(&2)
    );
    assert_eq!(
        tags::latest_tag(&mut tx, &family)
            .await
            .unwrap()
            .map(|t| t.version),
        Some(2)
    );
    let fams = layers::families(&mut tx).await.unwrap();
    let fam = fams.iter().find(|f| f.key == family).expect("the family");
    assert_eq!(fam.layers, vec![family.clone(), email.clone()]);
    assert_eq!((fam.latest_tag, fam.untagged), (Some(2), 0));
    assert_eq!(tags::tags_of(&mut tx, &family).await.unwrap().len(), 2);
}

#[tokio::test]
async fn nothing_to_tag_409() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let family = job_layer(&e.owner, "t7_empty", None).await;
    assert_eq!(
        refusal(cut(db, &family, &NoHooks).await),
        (409, "nothing_to_tag")
    );
    write(db, &family, Kind::Entity, "Order", Op::Add, entity("Order"))
        .await
        .unwrap();
    assert_eq!(cut(db, &family, &NoHooks).await.unwrap().version, 1);
    assert_eq!(
        refusal(cut(db, &family, &NoHooks).await),
        (409, "nothing_to_tag")
    );
    assert_eq!(
        count(
            &e.owner,
            "SELECT count(*) FROM platform_audit WHERE action = 'template.tag'"
        )
        .await,
        1,
        "a refused tag writes nothing"
    );
    assert_eq!(
        count(
            &e.owner,
            "SELECT count(*) FROM layer_tag WHERE family = 'job/t7_empty'"
        )
        .await,
        1
    );
}

struct Red;

impl GeneratorGuard for Red {
    fn red_items<'a>(
        &'a self,
        _conn: &'a mut sqlx::PgConnection,
        family: &'a str,
    ) -> BoxFuture<'a, agent_api::error::ApiResult<Vec<String>>> {
        Box::pin(async move { Ok(vec![format!("{family}: gate GT has no options")]) })
    }
}

#[tokio::test]
async fn validation_red_422() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let family = job_layer(&e.owner, "t7_red", None).await;
    write(db, &family, Kind::Entity, "Order", Op::Add, entity("Order"))
        .await
        .unwrap();
    let refused = cut(db, &family, &Red).await;
    assert!(
        matches!(&refused, Err(e) if e.code() == "validation_red"),
        "{refused:?}"
    );
    assert_eq!(
        extra(refused)["items"],
        json!(["job/t7_red: gate GT has no options"])
    );
    assert_eq!(
        count(
            &e.owner,
            "SELECT count(*) FROM layer_tag WHERE family = 'job/t7_red'"
        )
        .await,
        0
    );
    assert_eq!(cut(db, &family, &NoHooks).await.unwrap().version, 1);
}

#[tokio::test]
async fn validation_422() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let layer = job_layer(&e.owner, "t7_valid", None).await;

    let bad_fields = write(db, &layer, Kind::Entity, "Order", Op::Add, json!({})).await;
    assert!(
        matches!(&bad_fields, Err(e) if e.code() == "invalid_row"),
        "{bad_fields:?}"
    );
    assert_eq!(extra(bad_fields)["errors"][0]["code"], "missing_field");

    let bad_key = write(db, &layer, Kind::Entity, "order", Op::Add, entity("Order")).await;
    assert!(
        matches!(&bad_key, Err(e) if e.code() == "invalid_key"),
        "{bad_key:?}"
    );
    assert_eq!(extra(bad_key)["errors"][0]["field"], "key");

    let bad_tombstone = write(
        db,
        &layer,
        Kind::Entity,
        "Order",
        Op::Tombstone,
        entity("x"),
    )
    .await;
    assert_eq!(refusal(bad_tombstone), (422, "invalid_row"));

    assert_eq!(
        count(
            &e.owner,
            "SELECT count(*) FROM layer_row r JOIN layer l ON l.id = r.layer_id WHERE l.key = 'job/t7_valid'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &e.owner,
            "SELECT count(*) FROM platform_audit WHERE action = 'layer.revision'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn kind_not_allowed_in_layer_422() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let job = job_layer(&e.owner, "t7_scope", None).await;
    let industry = industry_layer(&e.owner, "t7scope").await;

    // error states live in base only, procedures in job layers only
    let refused = write(
        db,
        &job,
        Kind::ErrorState,
        "not_found",
        Op::Add,
        json!({"description": "No such thing."}),
    )
    .await;
    assert!(
        matches!(&refused, Err(e) if e.code() == "kind_not_allowed_in_layer"),
        "{refused:?}"
    );
    assert_eq!(extra(refused)["allowed_scopes"], json!(["base"]));
    assert_eq!(
        refusal(
            write(
                db,
                &industry,
                Kind::Procedure,
                "return_request@2",
                Op::Add,
                json!({"label": "Returns"}),
            )
            .await
        ),
        (422, "kind_not_allowed_in_layer")
    );
    assert_eq!(
        count(
            &e.owner,
            "SELECT count(*) FROM layer_row r JOIN layer l ON l.id = r.layer_id \
              WHERE l.key IN ('job/t7_scope', 'industry/t7scope')"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn one_audit_row_per_write() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let family = job_layer(&e.owner, "t7_audit", None).await;
    let email = dimension_layer(&e.owner, "t7_audit", "channel", "email").await;
    write(db, &family, Kind::Entity, "Order", Op::Add, entity("Order"))
        .await
        .unwrap();
    write(
        db,
        &family,
        Kind::Entity,
        "Order",
        Op::Add,
        entity("Purchase"),
    )
    .await
    .unwrap();
    write(
        db,
        &email,
        Kind::Entity,
        "Order",
        Op::Patch,
        json!({"hidden": true}),
    )
    .await
    .unwrap();

    let audited: Vec<(String, String, String, String, Value)> = sqlx::query_as(
        "SELECT actor_id, actor_type, subject_label, status, details FROM platform_audit \
          WHERE action = 'layer.revision' ORDER BY id",
    )
    .fetch_all(&e.owner)
    .await
    .unwrap();
    assert_eq!(audited.len(), 3, "one row per write");
    let (who, kind, subject, status, details) = &audited[2];
    assert_eq!(
        (
            who.as_str(),
            kind.as_str(),
            subject.as_str(),
            status.as_str()
        ),
        ("service:agent-api-t7-test", "system", email.as_str(), "ok")
    );
    assert_eq!(
        details,
        &json!({"family": family, "layer": email, "kind": "entity", "key": "Order", "op": "patch", "rev": 1})
    );
    assert_eq!(audited[1].4["rev"], 2);

    cut(db, &family, &NoHooks).await.unwrap();
    let (subject, details): (String, Value) = sqlx::query_as(
        "SELECT subject_label, details FROM platform_audit WHERE action = 'template.tag'",
    )
    .fetch_one(&e.owner)
    .await
    .unwrap();
    assert_eq!(subject, family);
    assert_eq!(
        (&details["version"], &details["members"]),
        (&json!(1), &json!(2))
    );
    assert!(
        details["content_hash"]
            .as_str()
            .is_some_and(|h| h.starts_with("sha256:")),
        "{details}"
    );
}

#[tokio::test]
async fn tag_stack_names_lower_heads() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let ind = industry_layer(&e.owner, "t7ind").await;
    let other = industry_layer(&e.owner, "t7other").await;
    let dept = dept_layer(&e.owner, "t7ind", "t7dept").await;
    let job = job_layer(
        &e.owner,
        "t7_stack",
        Some(json!({"industry": "t7ind", "departments": ["industry_dept/t7ind/t7dept"], "profile": null})),
    )
    .await;
    for l in [&ind, &other, &dept, &job] {
        write(db, l, Kind::Entity, "Order", Op::Add, entity("Order"))
            .await
            .unwrap();
    }
    cut(db, &ind, &NoHooks).await.unwrap();
    cut(db, &other, &NoHooks).await.unwrap();
    let dept_tag = cut(db, &dept, &NoHooks).await.unwrap();
    let job_tag = cut(db, &job, &NoHooks).await.unwrap();

    // `base` and any selected department's base_dept sit in the stack; these assertions look at the industry heads
    // only
    let industry_part = |stack: &Value| -> Vec<Value> {
        stack
            .as_array()
            .expect("stack is a list")
            .iter()
            .filter(|s| {
                s["layer"]
                    .as_str()
                    .is_some_and(|l| l != "base" && !l.starts_with("base_dept/"))
            })
            .cloned()
            .collect()
    };
    assert_eq!(
        industry_part(&dept_tag.stack),
        vec![json!({"layer": "industry/t7ind", "version": 1})]
    );
    assert_eq!(
        industry_part(&job_tag.stack),
        vec![
            json!({"layer": "industry/t7ind", "version": 1}),
            json!({"layer": "industry_dept/t7ind/t7dept", "version": 1}),
        ]
    );
}

#[tokio::test]
async fn override_targets_find_the_nearest_add() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let job = job_layer(&e.owner, "t7_over", None).await;
    let email = dimension_layer(&e.owner, "t7_over", "channel", "email").await;
    let add = write(db, &job, Kind::Entity, "Order", Op::Add, entity("Order"))
        .await
        .unwrap();
    let patch = write(
        db,
        &email,
        Kind::Entity,
        "Order",
        Op::Patch,
        json!({"hidden": true}),
    )
    .await
    .unwrap();
    let orphan = write(db, &email, Kind::Entity, "Ghost", Op::Tombstone, json!({}))
        .await
        .unwrap();

    let mut tx = reader(db).await;
    let l = layers::layer_by_key(&mut tx, &email).await.unwrap();
    let targets = rows::override_targets(&mut tx, l.id).await.unwrap();
    let found: Vec<(Uuid, Option<String>, Option<Uuid>)> = targets
        .iter()
        .map(|t| {
            (
                t.row_id,
                t.target.as_ref().map(|l| l.key.clone()),
                t.target_row_id,
            )
        })
        .collect();
    assert_eq!(
        found,
        vec![
            (orphan.id, None, None),
            (patch.id, Some(job.clone()), Some(add.id)),
        ]
    );
    // the head's own add has nothing to override
    let head = layers::layer_by_key(&mut tx, &job).await.unwrap();
    assert!(
        rows::override_targets(&mut tx, head.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        refusal(rows::override_targets(&mut tx, Uuid::new_v4()).await),
        (404, "layer_not_found")
    );
}

/// Ruling 16: the SQL draft op of `untagged_rows` equals `agent_model::tags::draft_op` over the latest tag's
/// members, including the case that fixes the order (a tombstone of a key the tag does not hold is `tombstone`).
#[tokio::test]
async fn sql_draft_op_equals_agent_model_draft_op() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let family = job_layer(&e.owner, "t3_draft", None).await;
    let email = dimension_layer(&e.owner, "t3_draft", "channel", "email").await;
    write(db, &family, Kind::Entity, "Order", Op::Add, entity("Order"))
        .await
        .unwrap();
    write(db, &family, Kind::Entity, "Party", Op::Add, entity("Party"))
        .await
        .unwrap();
    cut(db, &family, &NoHooks).await.expect("tag v1");

    write(
        db,
        &family,
        Kind::Entity,
        "Order",
        Op::Add,
        entity("Purchase"),
    )
    .await
    .unwrap();
    write(
        db,
        &family,
        Kind::Entity,
        "Basket",
        Op::Add,
        entity("Basket"),
    )
    .await
    .unwrap();
    write(db, &family, Kind::Entity, "Party", Op::Tombstone, json!({}))
        .await
        .unwrap();
    write(db, &family, Kind::Entity, "Ghost", Op::Tombstone, json!({}))
        .await
        .unwrap();
    write(
        db,
        &email,
        Kind::Entity,
        "Order",
        Op::Patch,
        json!({"hidden": true}),
    )
    .await
    .unwrap();

    let mut tx = reader(db).await;
    let members: Vec<TagMember> = tags::tag_members(&mut tx, &family, 1)
        .await
        .unwrap()
        .iter()
        .map(|r| TagMember {
            layer: r.layer_key.clone(),
            kind: r.kind.clone(),
            key: r.key.clone(),
            op: r.op.clone(),
            fields_hash: r.fields_hash.clone(),
        })
        .collect();
    let latest = member_keys(&members);
    let drafts = rows::untagged_rows(&mut tx, &family).await.unwrap();
    let got: Vec<(String, String, String, String)> = drafts
        .iter()
        .map(|d| {
            let op: Op = serde_json::from_value(Value::String(d.op.clone())).expect("row op");
            let model = draft_op(op, &d.layer_key, &d.kind, &d.key, &latest);
            assert_eq!(
                d.draft_op,
                model.as_str(),
                "SQL vs agent_model draft op of {} {}",
                d.layer_key,
                d.key
            );
            (
                d.layer_key.clone(),
                d.key.clone(),
                d.op.clone(),
                d.draft_op.clone(),
            )
        })
        .collect();
    let want = |layer: &str, key: &str, op: &str, draft: &str| {
        (
            layer.to_owned(),
            key.to_owned(),
            op.to_owned(),
            draft.to_owned(),
        )
    };
    assert_eq!(
        got,
        vec![
            want(family.as_str(), "Basket", "add", "add"),
            want(family.as_str(), "Ghost", "tombstone", "tombstone"),
            want(family.as_str(), "Order", "add", "patch"),
            want(family.as_str(), "Party", "tombstone", "tombstone"),
            want(email.as_str(), "Order", "patch", "add"),
        ]
    );
}

// --- issue #251 Part B: procedure success_criteria write-time validation ---------------------------------------

/// A `base_dept/<dept>` layer; its key.
async fn base_dept_layer(owner: &PgPool, dept: &str) -> String {
    let key = format!("base_dept/{dept}");
    sqlx::query(
        "INSERT INTO layer (key, scope, department, family, label) VALUES ($1, 'base_dept', $2, $1, $3)",
    )
    .bind(&key)
    .bind(dept)
    .bind(format!("Base {dept}"))
    .execute(owner)
    .await
    .expect("insert a base_dept layer");
    key
}

/// An industry_dept head with an optional D116 archetype `extends`; its key.
async fn dept_layer_ext(
    owner: &PgPool,
    industry: &str,
    dept: &str,
    extends: Option<&str>,
) -> String {
    let key = format!("industry_dept/{industry}/{dept}");
    sqlx::query(
        "INSERT INTO layer (key, scope, industry, department, extends, family) \
         VALUES ($1, 'industry_dept', $2, $3, $4, $1)",
    )
    .bind(&key)
    .bind(industry)
    .bind(dept)
    .bind(extends)
    .execute(owner)
    .await
    .expect("insert an industry_dept layer with extends");
    key
}

/// A region sub-layer `<parent>/region/<region>` of an existing layer; its key.
async fn region_layer(owner: &PgPool, parent: &str, region: &str) -> String {
    let key = format!("{parent}/region/{region}");
    sqlx::query(
        "INSERT INTO layer (key, scope, industry, department, job, region, family, label) \
         SELECT $1, scope, industry, department, job, $2, key, label FROM layer WHERE key = $3",
    )
    .bind(&key)
    .bind(region)
    .bind(parent)
    .execute(owner)
    .await
    .expect("insert a region sub-layer");
    key
}

/// A job head layer `job/<job>` with an optional explicit `template_selection`; its key.
async fn job_layer_sel(owner: &PgPool, job: &str, selection: Option<Value>) -> String {
    let key = format!("job/{job}");
    sqlx::query(
        "INSERT INTO layer (key, scope, job, family, label, template_selection) \
         VALUES ($1, 'job', $2, $1, $3, $4)",
    )
    .bind(&key)
    .bind(job)
    .bind(format!("Job {job}"))
    .bind(selection)
    .execute(owner)
    .await
    .expect("insert a job layer");
    key
}

/// A tenant job row (`jobs`) with its pins and optional stored `job_target.selection` (NULL when `None`).
async fn tenant_job(owner: &PgPool, job_key: &str, selection: Option<Value>, pins: Value) -> Uuid {
    let tenant = Uuid::new_v4();
    common::insert_tenant(owner, tenant, &format!("T {job_key}")).await;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (tenant_id, key, label, pins, created_by) \
         VALUES ($1, $2, $3, $4, 'test') RETURNING id",
    )
    .bind(tenant)
    .bind(job_key)
    .bind(format!("Job {job_key}"))
    .bind(&pins)
    .fetch_one(owner)
    .await
    .expect("insert a job");
    if let Some(sel) = selection {
        sqlx::query(
            "INSERT INTO job_target (tenant_id, job_id, selection, updated_by, updated_at) \
             VALUES ($1, $2, $3, 'test', now())",
        )
        .bind(tenant)
        .bind(id)
        .bind(sel)
        .execute(owner)
        .await
        .expect("insert a job_target selection");
    }
    id
}

/// A full `ProcedureStep` object (the shape `procedure_steps_decode` / `base_steps` require).
fn proc_step(n: u32, name: &str, operation: &str) -> Value {
    json!({
        "step_number": n, "phase": n - 1, "name": name, "operation": operation,
        "variant": null, "modality": "observe", "side_effect": "R", "identity_level": "0",
        "confirm_back": false, "gate": false, "args": {},
        "preconditions": [], "postconditions": [], "performed_by": null, "max_per_case": null
    })
}

/// A runnable procedure row's fields: `label`, typed `steps` and `success_criteria`.
fn procedure(label: &str, steps: Value, criteria: Value) -> Value {
    json!({"label": label, "steps": steps, "success_criteria": criteria})
}

/// The stored JSON of the default selection of `industry_dept/<industry>/<dept>`.
fn dept_selection(industry: &str, dept: &str) -> Value {
    json!({
        "profile": null,
        "industry": industry,
        "departments": [format!("industry_dept/{industry}/{dept}")],
    })
}

/// Insert a current `layer_row` directly as the owner (a legacy fixture bypassing `write_revision`).
async fn insert_current_row(
    owner: &PgPool,
    layer_key: &str,
    kind: Kind,
    key: &str,
    op: Op,
    fields: Value,
) -> Uuid {
    let layer_id: Uuid = sqlx::query_scalar("SELECT id FROM layer WHERE key = $1")
        .bind(layer_key)
        .fetch_one(owner)
        .await
        .expect("layer id");
    let hash = agent_model::canonical::fields_hash(&fields);
    sqlx::query_scalar(
        "INSERT INTO layer_row (layer_id, kind, key, op, fields, rev, is_current, author, fields_hash) \
         VALUES ($1, $2, $3, $4, $5, 1, true, 'legacy-fixture', $6) RETURNING id",
    )
    .bind(layer_id)
    .bind(kind.as_str())
    .bind(key)
    .bind(op.as_str())
    .bind(&fields)
    .bind(&hash)
    .fetch_one(owner)
    .await
    .expect("insert a legacy row")
}

/// The id of layer `key`.
async fn layer_id_of(owner: &PgPool, key: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM layer WHERE key = $1")
        .bind(key)
        .fetch_one(owner)
        .await
        .unwrap_or_else(|e| panic!("layer {key}: {e}"))
}

/// `POST /api/layers/{id}/rows` as super_admin: (status, body).
async fn post_row(
    e: &common::TestEnv,
    layer_key: &str,
    body: Value,
) -> (axum::http::StatusCode, Value) {
    let id = layer_id_of(&e.owner, layer_key).await;
    common::send(
        &e.app,
        common::json(
            "POST",
            &format!("/api/layers/{id}/rows"),
            Some(&common::super_admin()),
            body,
        ),
    )
    .await
}

/// (status, code) and the error object's `errors[]` of a detailed refusal.
fn detailed(r: Result<rows::Row, ApiError>) -> ((u16, &'static str), Map<String, Value>) {
    match r.expect_err("expected a refusal") {
        ApiError::Detailed {
            status,
            code,
            extra,
            ..
        } => ((status.as_u16(), code), extra),
        other => panic!("expected a detailed refusal, got {other:?}"),
    }
}

/// The effective folded `procedure` fields of `key` for the default selection of `industry_dept/<industry>/<dept>`
/// over the head rows (what a release cut from head would compile).
async fn effective_procedure(
    db: &PgPool,
    industry: &str,
    dept: &str,
    key: &str,
) -> Option<Map<String, Value>> {
    let mut tx = reader(db).await;
    let head = agent_api::platform::templates::head_model(&mut tx)
        .await
        .expect("head model");
    let layer_key = format!("industry_dept/{industry}/{dept}");
    let layer_id: Uuid = sqlx::query_scalar("SELECT id FROM layer WHERE key = $1")
        .bind(&layer_key)
        .fetch_one(&mut *tx)
        .await
        .expect("layer id");
    let selection = agent_model::compile::Selection {
        industry: industry.to_owned(),
        departments: vec![layer_key],
        ..Default::default()
    };
    let input = head.input();
    agent_model::compile::fold_overlay_item(
        &input,
        &selection,
        None,
        &layer_id.to_string(),
        Kind::Procedure,
        key,
    )
    .expect("fold the procedure")
    .fields
}

/// The effective step names of `key` for the default retail/customer_service selection; empty = non-runnable.
async fn effective_step_names(db: &PgPool, key: &str) -> Vec<String> {
    let folded = effective_procedure(db, "retail", "customer_service", key)
        .await
        .expect("effective procedure");
    agent_api::runtime::spaces::base_steps(key, &folded)
        .into_iter()
        .map(|s| s.name)
        .collect()
}

#[tokio::test]
async fn procedure_criteria_decision_1a_accepts_empty_and_valid_step_names() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let dept = dept_layer(&e.owner, "retail", "customer_service").await;

    // [] is valid for a runnable procedure: "no designed final check"
    let empty = write(
        db,
        &dept,
        Kind::Procedure,
        "order_status@1",
        Op::Add,
        procedure(
            "Order status",
            json!([proc_step(1, "order", "order.read")]),
            json!([]),
        ),
    )
    .await
    .expect("empty success_criteria is valid");
    assert_eq!(empty.rev, 1);

    // valid ids naming the effective step names pass
    write(
        db,
        &dept,
        Kind::Procedure,
        "return_request@1",
        Op::Add,
        procedure(
            "Return request",
            json!([
                proc_step(1, "order", "order.read"),
                proc_step(2, "rma", "case.create")
            ]),
            json!(["order", "rma"]),
        ),
    )
    .await
    .expect("valid step names pass");

    // an absent success_criteria field reads as [] at runtime
    write(
        db,
        &dept,
        Kind::Procedure,
        "cancel_order@1",
        Op::Add,
        json!({"label": "Cancel", "steps": [proc_step(1, "order", "order.read")]}),
    )
    .await
    .expect("absent criteria is valid");
}

#[tokio::test]
async fn procedure_criteria_decision_1a_rejects_prose_unknown_and_duplicates() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let dept = dept_layer(&e.owner, "retail", "customer_service").await;
    let steps = json!([
        proc_step(1, "order", "order.read"),
        proc_step(2, "delivery", "delivery.read")
    ]);

    let ((status, code), extra) = detailed(
        write(
            db,
            &dept,
            Kind::Procedure,
            "complaint_intake@1",
            Op::Add,
            procedure(
                "Complaint intake",
                steps.clone(),
                json!(["every complaint is recorded as a case"]),
            ),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    assert_eq!(extra["errors"][0]["field"], json!("success_criteria"));
    let msg = extra["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("not a step name"), "{msg}");

    let ((status, code), extra) = detailed(
        write(
            db,
            &dept,
            Kind::Procedure,
            "complaint_intake@2",
            Op::Add,
            procedure("Complaint intake", steps.clone(), json!(["refund"])),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    let msg = extra["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("names no step"), "{msg}");

    let ((status, code), extra) = detailed(
        write(
            db,
            &dept,
            Kind::Procedure,
            "complaint_intake@3",
            Op::Add,
            procedure("Complaint intake", steps, json!(["order", "order"])),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    let msg = extra["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("repeats"), "{msg}");

    // the refusals wrote no row and no audit entry
    assert_eq!(
        count(
            &e.owner,
            "SELECT count(*) FROM layer_row WHERE kind = 'procedure'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &e.owner,
            "SELECT count(*) FROM platform_audit WHERE action = 'layer.revision'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn procedure_partial_patch_validates_the_inherited_effective_row() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let bd = base_dept_layer(&e.owner, "customer_service").await;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;

    // the steps live in the archetype layer (base_dept); the department patches only fields
    write(
        db,
        &bd,
        Kind::Procedure,
        "return_request@1",
        Op::Add,
        procedure(
            "Return request",
            json!([
                proc_step(1, "order", "order.read"),
                proc_step(2, "rma", "case.create")
            ]),
            json!(["order", "rma"]),
        ),
    )
    .await
    .expect("base_dept add");

    // a partial patch with only success_criteria folds over the inherited typed steps
    for (label, criteria) in [
        ("prose", json!(["the return was filed"])),
        ("unknown", json!(["refund"])),
        ("duplicate", json!(["order", "order"])),
    ] {
        let refused = write(
            db,
            &cs,
            Kind::Procedure,
            "return_request@1",
            Op::Patch,
            json!({"success_criteria": criteria}),
        )
        .await;
        assert_eq!(refusal(refused), (422, "invalid_row"), "{label}");
    }
    let mut tx = reader(db).await;
    let l = layers::layer_by_key(&mut tx, &cs).await.unwrap();
    assert!(
        rows::revisions(&mut tx, l.id, Kind::Procedure, "return_request@1")
            .await
            .unwrap()
            .is_empty(),
        "refused patches wrote no revision"
    );
    drop(tx);

    // [] and valid step names are accepted
    let empty = write(
        db,
        &cs,
        Kind::Procedure,
        "return_request@1",
        Op::Patch,
        json!({"success_criteria": []}),
    )
    .await
    .expect("[] accepted");
    assert_eq!(empty.rev, 1);
    let valid = write(
        db,
        &cs,
        Kind::Procedure,
        "return_request@1",
        Op::Patch,
        json!({"success_criteria": ["order", "rma"]}),
    )
    .await
    .expect("valid step names accepted");
    assert_eq!(valid.rev, 2);

    // a patch touching steps drops "rma" while the inherited criteria still name it -> refused
    let ((status, code), extra) = detailed(
        write(
            db,
            &cs,
            Kind::Procedure,
            "return_request@1",
            Op::Patch,
            json!({"steps": [proc_step(1, "order", "order.read")]}),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    let msg = extra["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("rma"), "{msg}");

    // giving both fields keeps the effective row valid
    let ok = write(
        db,
        &cs,
        Kind::Procedure,
        "return_request@1",
        Op::Patch,
        json!({
            "steps": [proc_step(1, "order", "order.read")],
            "success_criteria": ["order"],
        }),
    )
    .await
    .expect("steps + matching criteria accepted");
    assert_eq!(ok.rev, 3);

    // a label-only patch is still validated on the effective fold; here the lower layer keeps the procedure
    // runnable with valid criteria, so it is accepted
    let ok = write(
        db,
        &cs,
        Kind::Procedure,
        "return_request@1",
        Op::Patch,
        json!({"label": "Return request v2"}),
    )
    .await
    .expect("label patch accepted");
    assert_eq!(ok.rev, 4);
}

#[tokio::test]
async fn procedure_orphan_base_dept_fails_closed_when_another_layer_defines_the_key() {
    // An orphan `base_dept/<a>` row is validated stand-alone ONLY when no other layer of any scope defines a
    // procedure row for the same key. Legal procedure holders — a job head, a non-extending industry_dept
    // layer and its region sub-layer, another department's base_dept layer — all make the write fail closed
    // with `validation_selection_underivable` (no fold context is guessed or merged).
    let e = common::env_bare().await;
    let bd = base_dept_layer(&e.owner, "cs").await;
    let steps = json!([
        proc_step(1, "order", "order.read"),
        proc_step(2, "notify", "channel.send")
    ]);

    // a job head layer with its own template selection; its procedure row is created through the route
    job_layer_sel(
        &e.owner,
        "j",
        Some(dept_selection("retail", "customer_service")),
    )
    .await;
    let (s, b) = post_row(
        &e,
        "job/j",
        json!({
            "kind": "procedure",
            "key": "job_proc@1",
            "op": "add",
            "fields": procedure("Job", steps.clone(), json!([]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // a non-extending industry_dept layer and its region sub-layer (a stored selection names region nl)
    let dept = dept_layer_ext(&e.owner, "retail", "accounts", None).await;
    let (s, b) = post_row(
        &e,
        &dept,
        json!({
            "kind": "procedure",
            "key": "dept_proc@1",
            "op": "add",
            "fields": procedure("Accounts", steps.clone(), json!([]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let dept_nl = region_layer(&e.owner, &dept, "nl").await;
    let mut nl_selection = dept_selection("retail", "accounts");
    nl_selection["region"] = json!("nl");
    tenant_job(&e.owner, "region_nl_job", Some(nl_selection), json!([])).await;
    let (s, b) = post_row(
        &e,
        &dept_nl,
        json!({
            "kind": "procedure",
            "key": "region_proc@1",
            "op": "add",
            "fields": procedure("Accounts NL", steps.clone(), json!([]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // another department's base_dept layer
    let other_bd = base_dept_layer(&e.owner, "hr").await;
    let (s, b) = post_row(
        &e,
        &other_bd,
        json!({
            "kind": "procedure",
            "key": "other_bd_proc@1",
            "op": "add",
            "fields": procedure("HR", steps.clone(), json!([]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // a job dimension layer (job/j/channel=email) folded by a stored selection naming channel=email
    let dim_email = dimension_layer(&e.owner, "j", "channel", "email").await;
    let mut email_selection = dept_selection("retail", "accounts");
    email_selection["dimensions"] = json!({"channel": ["email"]});
    tenant_job(
        &e.owner,
        "dim_email_job",
        Some(email_selection),
        json!([{"layer": "job/j", "version": 1}]),
    )
    .await;
    let (s, b) = post_row(
        &e,
        &dim_email,
        json!({
            "kind": "procedure",
            "key": "dim_proc@1",
            "op": "add",
            "fields": procedure("Email channel", steps.clone(), json!([]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    for key in [
        "job_proc@1",
        "dept_proc@1",
        "region_proc@1",
        "other_bd_proc@1",
        "dim_proc@1",
    ] {
        let (s, b) = post_row(
            &e,
            &bd,
            json!({
                "kind": "procedure",
                "key": key,
                "op": "add",
                "fields": procedure("Orphan", steps.clone(), json!(["notify"]))
            }),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{key}: {b}");
        assert_eq!(
            b["error"]["code"], "validation_selection_underivable",
            "{key}: {b}"
        );
    }

    // a tombstoned current row in another layer counts conservatively too
    let (s, b) = post_row(
        &e,
        "job/j",
        json!({
            "kind": "procedure",
            "key": "job_proc@1",
            "op": "tombstone",
            "expected_rev": 1,
            "fields": {}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": "job_proc@1",
            "op": "add",
            "fields": procedure("Orphan", steps.clone(), json!(["notify"]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(
        b["error"]["code"], "validation_selection_underivable",
        "{b}"
    );

    // an orphan base_dept row that already has its own live row for a key while another layer also defines
    // that key: a patch on the orphan still fails closed (never validated stand-alone, never merged)
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": "shared_live@1",
            "op": "add",
            "fields": procedure("Shared", steps.clone(), json!([]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_row(
        &e,
        "job/j",
        json!({
            "kind": "procedure",
            "key": "shared_live@1",
            "op": "add",
            "fields": procedure("Shared job", steps.clone(), json!([]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": "shared_live@1",
            "op": "patch",
            "expected_rev": 1,
            "fields": {"success_criteria": ["the customer was told"]}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(
        b["error"]["code"], "validation_selection_underivable",
        "{b}"
    );

    // an unrelated key in another layer does not block the archetype
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": "unrelated_proc@1",
            "op": "add",
            "fields": procedure("Orphan", steps.clone(), json!(["notify"]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["rev"], 1, "{b}");
}

#[tokio::test]
async fn procedure_orphan_base_dept_route_own_row_semantics() {
    // An orphan `base_dept/<a>` layer with no row in any other layer validates its own row sequence through
    // the authored route: add/patch/tombstone semantics, criteria on the runnable row, and the runnable ->
    // non-runnable rule.
    let e = common::env_bare().await;
    let db = &e.state.db;
    let bd = base_dept_layer(&e.owner, "orphan_route").await;
    let key = "orphan_proc@1";
    let steps = json!([
        proc_step(1, "order", "order.read"),
        proc_step(2, "handover", "case.create")
    ]);

    // a patch on a missing own row -> 404 row_not_found (authored-route semantics)
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": key,
            "op": "patch",
            "expected_rev": 1,
            "fields": {"success_criteria": ["order"]}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
    assert_eq!(b["error"]["code"], "row_not_found", "{b}");

    // prose criteria on a runnable add -> 422 invalid_row, field success_criteria
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": key,
            "op": "add",
            "fields": procedure("Orphan", steps.clone(), json!(["the customer was told"]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], "invalid_row", "{b}");
    assert_eq!(b["error"]["errors"][0]["field"], "success_criteria", "{b}");

    // valid steps + criteria -> 201
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": key,
            "op": "add",
            "fields": procedure("Orphan", steps.clone(), json!(["order", "handover"]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["rev"], 1, "{b}");

    // an add over the existing own row -> 409 duplicate_add; a direct store write matches the route semantics
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": key,
            "op": "add",
            "fields": procedure("Orphan", steps.clone(), json!(["order"]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], "duplicate_add", "{b}");
    let refused = write(
        db,
        &bd,
        Kind::Procedure,
        key,
        Op::Add,
        procedure("Orphan", steps.clone(), json!(["order"])),
    )
    .await;
    assert_eq!(refusal(refused), (409, "duplicate_add"));
    let refused = write(
        db,
        &bd,
        Kind::Procedure,
        "missing@1",
        Op::Patch,
        json!({"success_criteria": ["order"]}),
    )
    .await;
    assert_eq!(refusal(refused), (404, "row_not_found"));

    // a partial prose patch over the runnable row drops the typed steps -> 422 invalid_row, field steps
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": key,
            "op": "patch",
            "expected_rev": 1,
            "fields": {"success_criteria": ["the customer was told"]}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["error"]["code"], "invalid_row", "{b}");
    assert_eq!(b["error"]["errors"][0]["field"], "steps", "{b}");

    // a full-fields patch with matching criteria -> 201 rev 2
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": key,
            "op": "patch",
            "expected_rev": 1,
            "fields": procedure(
                "Orphan v2",
                json!([proc_step(1, "order", "order.read")]),
                json!(["order"])
            )
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["rev"], 2, "{b}");

    // a tombstone removes the row -> 201 rev 3; adding the retired key again is add_tombstoned
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": key,
            "op": "tombstone",
            "expected_rev": 2,
            "fields": {}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(b["rev"], 3, "{b}");
    assert_eq!(b["op"], "tombstone", "{b}");
    let (s, b) = post_row(
        &e,
        &bd,
        json!({
            "kind": "procedure",
            "key": key,
            "op": "add",
            "fields": procedure("Orphan", steps.clone(), json!(["order"]))
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["error"]["code"], "add_tombstoned", "{b}");
}

#[tokio::test]
async fn procedure_partial_patch_cannot_drop_steps_over_legacy_lower_layer() {
    // The live production shape (2026-12-25): the lower archetype layer holds a legacy bare-count row (`steps: 5`,
    // prose criteria) and the department layer holds the full runnable row (typed steps, valid criteria). A partial
    // patch on the department layer folds over the bare-count lower row: `base_steps` becomes empty and the result
    // is grandfathered as a legacy non-runnable row unless the runnable -> non-runnable transition is refused.
    let e = common::env_bare().await;
    let db = &e.state.db;
    let bd = base_dept_layer(&e.owner, "customer_service").await;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;

    // lower layer: legacy bare-count row (steps: 5, prose criteria)
    write(
        db,
        &bd,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Add,
        json!({
            "label": "Complaint intake",
            "steps": 5,
            "uses_slots": ["helpdesk"],
            "description": "Acknowledge the complaint and record it.",
            "context_space": "customer_service:complaints:complaint_intake",
            "success_criteria": [
                "every complaint is recorded as a case",
                "the person gets a reference and an expected response time"
            ],
            "tool_requirements": ["case.create{complaint}", "interaction.send"]
        }),
    )
    .await
    .expect("legacy bare-count lower-layer row");

    // upper layer: the runnable row (typed steps + valid criteria), a patch over the lower layer as in production
    let steps = json!([
        proc_step(1, "complaint", "case.create"),
        proc_step(2, "handover", "case.create")
    ]);
    let full = json!({
        "label": "Complaint intake",
        "steps": steps.clone(),
        "success_criteria": ["complaint", "handover"]
    });
    write(
        db,
        &cs,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Patch,
        full.clone(),
    )
    .await
    .expect("full runnable row over the legacy lower layer");
    assert_eq!(
        effective_step_names(db, "complaint_intake@1").await,
        ["complaint", "handover"]
    );

    let mut tx = reader(db).await;
    let cs_layer = layers::layer_by_key(&mut tx, &cs).await.expect("layer");
    let revs_before = rows::revisions(&mut tx, cs_layer.id, Kind::Procedure, "complaint_intake@1")
        .await
        .expect("revisions")
        .len();
    drop(tx);

    // the exact live probe: partial success_criteria patch with prose over the bare-count lower layer -> refused
    let ((status, code), extra) = detailed(
        write(
            db,
            &cs,
            Kind::Procedure,
            "complaint_intake@1",
            Op::Patch,
            json!({"success_criteria": ["every complaint is recorded as a case"]}),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    assert_eq!(extra["errors"][0]["field"], json!("steps"));
    let msg = extra["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("drops the procedure's typed steps"), "{msg}");
    assert!(msg.contains("non-runnable"), "{msg}");
    assert!(msg.contains("full fields"), "{msg}");

    // a partial patch naming a step id is refused the same way (it drops the steps just the same)
    let ((status, code), extra) = detailed(
        write(
            db,
            &cs,
            Kind::Procedure,
            "complaint_intake@1",
            Op::Patch,
            json!({"success_criteria": ["not_a_step"]}),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    assert_eq!(extra["errors"][0]["field"], json!("steps"));

    // a label-only partial patch on the runnable row also drops the layer's typed steps -> refused
    let ((status, code), extra) = detailed(
        write(
            db,
            &cs,
            Kind::Procedure,
            "complaint_intake@1",
            Op::Patch,
            json!({"label": "Complaint intake v2"}),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    assert_eq!(extra["errors"][0]["field"], json!("steps"));

    // full-fields patch with prose criteria is still refused on criteria validation (field success_criteria)
    let ((status, code), extra) = detailed(
        write(
            db,
            &cs,
            Kind::Procedure,
            "complaint_intake@1",
            Op::Patch,
            json!({
                "label": "Complaint intake",
                "steps": steps.clone(),
                "success_criteria": ["every complaint is recorded as a case"]
            }),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    assert_eq!(extra["errors"][0]["field"], json!("success_criteria"));
    let msg = extra["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("not a step name"), "{msg}");

    // every refusal wrote no revision and left the effective procedure runnable with its criteria intact
    let mut tx = reader(db).await;
    let revs_after = rows::revisions(&mut tx, cs_layer.id, Kind::Procedure, "complaint_intake@1")
        .await
        .expect("revisions")
        .len();
    drop(tx);
    assert_eq!(revs_after, revs_before, "refused patches wrote no revision");
    let folded = effective_procedure(db, "retail", "customer_service", "complaint_intake@1")
        .await
        .expect("effective procedure");
    assert_eq!(
        folded.get("success_criteria").cloned(),
        Some(json!(["complaint", "handover"]))
    );
    assert_eq!(
        effective_step_names(db, "complaint_intake@1").await,
        ["complaint", "handover"]
    );

    // restored full-fields patch with valid criteria is accepted
    let restored = write(
        db,
        &cs,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Patch,
        full.clone(),
    )
    .await
    .expect("restored full-fields patch accepted");
    assert_eq!(restored.op.as_str(), "patch");
    assert_eq!(
        effective_step_names(db, "complaint_intake@1").await,
        ["complaint", "handover"]
    );

    // a label-only patch on a truly legacy non-runnable row stays accepted (grandfathering boundary)
    write(
        db,
        &cs,
        Kind::Procedure,
        "order_status@1",
        Op::Add,
        json!({
            "label": "Order status",
            "steps": 4,
            "success_criteria": ["the customer was told where the parcel is"]
        }),
    )
    .await
    .expect("legacy bare-count row with prose criteria");
    let relabel = write(
        db,
        &cs,
        Kind::Procedure,
        "order_status@1",
        Op::Patch,
        json!({"label": "Order status v2"}),
    )
    .await
    .expect("label-only patch on a legacy non-runnable row accepted");
    assert_eq!(relabel.op.as_str(), "patch");

    // a tombstone is never validated and stays accepted
    let tomb = write(
        db,
        &cs,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Tombstone,
        json!({}),
    )
    .await
    .expect("tombstone accepted");
    assert_eq!(tomb.op.as_str(), "tombstone");
}

#[tokio::test]
async fn procedure_label_patch_with_unreadable_head_is_refused() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let bd = base_dept_layer(&e.owner, "customer_service").await;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;

    // production shape: bare-count lower row + full runnable upper row
    write(
        db,
        &bd,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Add,
        json!({
            "label": "Complaint intake",
            "steps": 5,
            "success_criteria": ["every complaint is recorded as a case"]
        }),
    )
    .await
    .expect("legacy bare-count lower row");
    write(
        db,
        &cs,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Patch,
        procedure(
            "Complaint intake",
            json!([
                proc_step(1, "complaint", "case.create"),
                proc_step(2, "handover", "case.create")
            ]),
            json!(["complaint", "handover"]),
        ),
    )
    .await
    .expect("full runnable upper row");

    // an unreadable definition row anywhere in the head (here a malformed profile) must not let a label-only
    // patch skip validation: 422 validation_incomplete, never 201 (the label-only patch would drop the typed steps
    // over the bare-count lower layer)
    sqlx::query("INSERT INTO layer (key, scope, family) VALUES ('base', 'base', 'base')")
        .execute(&e.owner)
        .await
        .expect("base layer");
    insert_current_row(
        &e.owner,
        "base",
        Kind::Profile,
        "broken_profile",
        Op::Add,
        json!({}),
    )
    .await;

    let (status, code, message) = refusal_message(
        write(
            db,
            &cs,
            Kind::Procedure,
            "complaint_intake@1",
            Op::Patch,
            json!({"label": "Complaint intake v2"}),
        )
        .await,
    );
    assert_eq!((status, code), (422, "validation_incomplete"));
    assert!(message.contains("unreadable definition rows"), "{message}");
    assert!(message.contains("broken_profile"), "{message}");

    let mut tx = reader(db).await;
    let l = layers::layer_by_key(&mut tx, &cs).await.expect("layer");
    assert_eq!(
        rows::revisions(&mut tx, l.id, Kind::Procedure, "complaint_intake@1")
            .await
            .expect("revisions")
            .len(),
        1,
        "the refused label patch wrote no revision"
    );
}

#[tokio::test]
async fn procedure_label_patch_that_breaks_the_fold_is_refused() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;
    // a job layer whose selection folds the department layer; it adds the procedure with typed steps
    let job = job_layer_sel(
        &e.owner,
        "care",
        Some(dept_selection("retail", "customer_service")),
    )
    .await;
    write(
        db,
        &job,
        Kind::Procedure,
        "job_proc@1",
        Op::Add,
        procedure(
            "Job proc",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await
    .expect("job layer add");

    // the department layer has no current row for job_proc@1; a rev-1 label patch there has no earlier layer to
    // extend and makes the after fold fail (patch_missing): 422 validation_incomplete, never swallowed / 201
    let (status, code, message) = refusal_message(
        write(
            db,
            &cs,
            Kind::Procedure,
            "job_proc@1",
            Op::Patch,
            json!({"label": "x"}),
        )
        .await,
    );
    assert_eq!((status, code), (422, "validation_incomplete"));
    assert!(message.contains("effective fold failed"), "{message}");
    assert!(message.contains("job_proc@1"), "{message}");

    let mut tx = reader(db).await;
    let l = layers::layer_by_key(&mut tx, &cs).await.expect("layer");
    assert!(
        rows::revisions(&mut tx, l.id, Kind::Procedure, "job_proc@1")
            .await
            .expect("revisions")
            .is_empty(),
        "the refused label patch wrote no revision"
    );
}

#[tokio::test]
async fn procedure_label_patch_reverting_to_lower_prose_is_refused() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let bd = base_dept_layer(&e.owner, "customer_service").await;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;

    // lower layer: legacy runnable row with prose criteria (owner SQL fixture)
    insert_current_row(
        &e.owner,
        &bd,
        Kind::Procedure,
        "legacy@1",
        Op::Add,
        json!({
            "label": "Legacy",
            "steps": [
                proc_step(1, "order", "order.read"),
                proc_step(2, "delivery", "delivery.read")
            ],
            "success_criteria": ["the customer was told where the parcel is"]
        }),
    )
    .await;
    // upper layer: full runnable row with valid criteria
    write(
        db,
        &cs,
        Kind::Procedure,
        "legacy@1",
        Op::Patch,
        procedure(
            "Legacy",
            json!([
                proc_step(1, "order", "order.read"),
                proc_step(2, "delivery", "delivery.read")
            ]),
            json!(["order", "delivery"]),
        ),
    )
    .await
    .expect("valid upper row");

    // a label-only patch at the upper layer would drop its fields and fall back to the lower layer's prose
    // criteria: refused on criteria validation (field success_criteria), not silently reverted
    let ((status, code), extra) = detailed(
        write(
            db,
            &cs,
            Kind::Procedure,
            "legacy@1",
            Op::Patch,
            json!({"label": "Legacy v2"}),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    assert_eq!(extra["errors"][0]["field"], json!("success_criteria"));
    assert_eq!(
        effective_step_names(db, "legacy@1").await,
        ["order", "delivery"],
        "the refused patch left the effective procedure runnable"
    );

    // truly legacy non-runnable rows stay editable: label-only patch on a bare-count row is accepted
    write(
        db,
        &cs,
        Kind::Procedure,
        "order_status@1",
        Op::Add,
        json!({
            "label": "Order status",
            "steps": 4,
            "success_criteria": ["the customer was told where the parcel is"]
        }),
    )
    .await
    .expect("bare-count legacy row");
    write(
        db,
        &cs,
        Kind::Procedure,
        "order_status@1",
        Op::Patch,
        json!({"label": "Order status v2"}),
    )
    .await
    .expect("label-only patch on legacy non-runnable row accepted");
}

#[tokio::test]
async fn procedure_legacy_non_runnable_rows_are_grandfathered() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let bd = base_dept_layer(&e.owner, "customer_service").await;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;

    // a legacy runnable row with prose criteria, written before validation existed (owner SQL fixture)
    insert_current_row(
        &e.owner,
        &bd,
        Kind::Procedure,
        "legacy@1",
        Op::Add,
        json!({
            "label": "Legacy",
            "steps": [
                proc_step(1, "order", "order.read"),
                proc_step(2, "delivery", "delivery.read")
            ],
            "success_criteria": ["the customer was told where the parcel is"]
        }),
    )
    .await;

    // every write is validated on the effective fold, including a label-only patch: the inherited legacy prose
    // criteria of a runnable row are refused (a label edit cannot hide them)
    let ((status, code), extra) = detailed(
        write(
            db,
            &cs,
            Kind::Procedure,
            "legacy@1",
            Op::Patch,
            json!({"label": "Renamed"}),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    assert_eq!(extra["errors"][0]["field"], json!("success_criteria"));

    // a patch touching success_criteria is validated against the inherited steps: prose refused, valid accepted
    let refused = write(
        db,
        &cs,
        Kind::Procedure,
        "legacy@1",
        Op::Patch,
        json!({"success_criteria": ["another prose sentence"]}),
    )
    .await;
    assert_eq!(refusal(refused), (422, "invalid_row"));
    write(
        db,
        &cs,
        Kind::Procedure,
        "legacy@1",
        Op::Patch,
        json!({"success_criteria": ["order"]}),
    )
    .await
    .expect("valid criterion accepted");

    // a bare-count row with prose criteria stays accepted (non-runnable, grandfathered)
    write(
        db,
        &cs,
        Kind::Procedure,
        "order_status@1",
        Op::Add,
        json!({
            "label": "Order status",
            "steps": 4,
            "success_criteria": ["the customer was told where the parcel is"]
        }),
    )
    .await
    .expect("bare-count row with prose criteria is grandfathered");

    // a full prose-step rewrite is still refused by procedure_steps_decode
    let ((status, code), extra) = detailed(
        write(
            db,
            &cs,
            Kind::Procedure,
            "prose_steps@1",
            Op::Add,
            json!({
                "label": "Prose steps",
                "steps": [{"step_number": 1, "phase": 0, "name": "ask", "operation": null}],
                "success_criteria": ["prose"]
            }),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    assert_eq!(extra["errors"][0]["field"], json!("steps"));
}

#[tokio::test]
async fn procedure_region_and_archetype_validation_follows_fold_order() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let bd = base_dept_layer(&e.owner, "customer_service").await;
    let bd_nl = region_layer(&e.owner, &bd, "nl").await;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;
    let cs_nl = region_layer(&e.owner, &cs, "nl").await;
    // a stored selection naming region nl: only selections naming a region fold its sub-layers
    let mut nl_selection = dept_selection("retail", "customer_service");
    nl_selection["region"] = json!("nl");
    tenant_job(&e.owner, "region_nl_job", Some(nl_selection), json!([])).await;
    // a region sub-layer no stored selection names is refused validation_selection_underivable
    let cs_be = region_layer(&e.owner, &cs, "be").await;

    write(
        db,
        &bd,
        Kind::Procedure,
        "handover@1",
        Op::Add,
        procedure(
            "Handover",
            json!([
                proc_step(1, "handover", "case.create"),
                proc_step(2, "notify", "channel.send")
            ]),
            json!([]),
        ),
    )
    .await
    .expect("base_dept archetype add");

    write(
        db,
        &cs,
        Kind::Procedure,
        "handover@1",
        Op::Patch,
        json!({"success_criteria": ["notify"]}),
    )
    .await
    .expect("department patch over the archetype steps");

    // a region sub-layer patch folds after the archetype and the department: prose criteria refused
    let refused = write(
        db,
        &cs_nl,
        Kind::Procedure,
        "handover@1",
        Op::Patch,
        json!({"success_criteria": ["the person was told"]}),
    )
    .await;
    assert_eq!(refusal(refused), (422, "invalid_row"));
    write(
        db,
        &cs_nl,
        Kind::Procedure,
        "handover@1",
        Op::Patch,
        json!({"success_criteria": ["handover"]}),
    )
    .await
    .expect("region sub-layer patch with a valid step name");

    // the archetype's own region sub-layer validates the same way (a key no department layer patches)
    write(
        db,
        &bd,
        Kind::Procedure,
        "archetype@1",
        Op::Add,
        procedure(
            "Archetype",
            json!([proc_step(1, "notify", "channel.send")]),
            json!([]),
        ),
    )
    .await
    .expect("base_dept archetype add for the region sub-layer check");
    let refused = write(
        db,
        &bd_nl,
        Kind::Procedure,
        "archetype@1",
        Op::Patch,
        json!({"success_criteria": ["the person was told"]}),
    )
    .await;
    assert_eq!(refusal(refused), (422, "invalid_row"));
    write(
        db,
        &bd_nl,
        Kind::Procedure,
        "archetype@1",
        Op::Patch,
        json!({"success_criteria": ["notify"]}),
    )
    .await
    .expect("archetype region sub-layer patch with a valid step name");

    // a region sub-layer no stored selection names folds under no selection: fail closed
    let refused = write(
        db,
        &cs_be,
        Kind::Procedure,
        "handover@1",
        Op::Patch,
        json!({"success_criteria": ["notify"]}),
    )
    .await;
    assert_eq!(
        refusal(refused),
        (422, "validation_selection_underivable"),
        "a region sub-layer no stored selection names is refused"
    );
}

#[tokio::test]
async fn procedure_channel_language_and_multi_department_validation() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;
    let billing = dept_layer_ext(&e.owner, "retail", "billing", Some("billing")).await;
    let job = job_layer_sel(
        &e.owner,
        "care",
        Some(dept_selection("retail", "customer_service")),
    )
    .await;
    let chan_email = dimension_layer(&e.owner, "care", "channel", "email").await;
    let chan_chat = dimension_layer(&e.owner, "care", "channel", "web_chat").await;
    let lang_nl = dimension_layer(&e.owner, "care", "language", "nl").await;
    assert_eq!(job, "job/care");

    // a tenant job whose stored selection names channel=email (Decision 2 helper path)
    let mut email_selection = dept_selection("retail", "customer_service");
    email_selection["dimensions"] = json!({"channel": ["email"]});
    tenant_job(
        &e.owner,
        "care_email",
        Some(email_selection),
        json!([{"layer": "job/care", "version": 1}]),
    )
    .await;

    // channel=email folds only for a selection naming that channel
    let refused = write(
        db,
        &chan_email,
        Kind::Procedure,
        "email_reply@1",
        Op::Add,
        procedure(
            "Email reply",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["the customer was emailed"]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "invalid_row"));
    write(
        db,
        &chan_email,
        Kind::Procedure,
        "email_reply@1",
        Op::Add,
        procedure(
            "Email reply",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await
    .expect("channel=email add with valid criterion");

    // channel=web_chat is folded by no derived selection -> fail closed
    let refused = write(
        db,
        &chan_chat,
        Kind::Procedure,
        "chat_reply@1",
        Op::Add,
        procedure(
            "Chat reply",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "validation_selection_underivable"));

    // language layers fold for every selection
    let refused = write(
        db,
        &lang_nl,
        Kind::Procedure,
        "lang_only@1",
        Op::Add,
        procedure(
            "Lang",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["the customer was told in Dutch"]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "invalid_row"));
    write(
        db,
        &lang_nl,
        Kind::Procedure,
        "lang_only@1",
        Op::Add,
        procedure(
            "Lang",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await
    .expect("language layer add with valid criterion");

    // a multi-department stored selection folds every declared department
    let mut multi = dept_selection("retail", "customer_service");
    multi["departments"] = json!([
        "industry_dept/retail/customer_service",
        "industry_dept/retail/billing"
    ]);
    let job_multi = job_layer_sel(&e.owner, "care_multi", Some(multi.clone())).await;
    tenant_job(
        &e.owner,
        "care_multi_job",
        Some(multi.clone()),
        json!([{"layer": job_multi, "version": 1}]),
    )
    .await;
    let refused = write(
        db,
        &billing,
        Kind::Procedure,
        "multi@1",
        Op::Add,
        procedure(
            "Multi",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["prose criterion"]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "invalid_row"));
    write(
        db,
        &billing,
        Kind::Procedure,
        "multi@1",
        Op::Add,
        procedure(
            "Multi",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await
    .expect("multi-department add with valid criterion");

    // mutation-proof isolation: a job layer with no template_selection folded ONLY by the multi-department
    // stored selection (no single-department selection names this job) — if the multi-department selection were
    // ignored the write would be 422 validation_selection_underivable instead of validated/refused on criteria
    let multi_only = job_layer_sel(&e.owner, "care_multi_only", None).await;
    tenant_job(
        &e.owner,
        "care_multi_only_job",
        Some(multi),
        json!([{"layer": multi_only, "version": 1}]),
    )
    .await;
    let refused = write(
        db,
        &multi_only,
        Kind::Procedure,
        "job_only@1",
        Op::Add,
        procedure(
            "Job only",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["prose through the multi-department selection"]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "invalid_row"));
    write(
        db,
        &multi_only,
        Kind::Procedure,
        "job_only@1",
        Op::Add,
        procedure(
            "Job only",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await
    .expect("the multi-department selection alone folds the job layer");
    let _ = cs;
}

#[tokio::test]
async fn procedure_job_layer_selection_fallback_and_fail_closed() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;

    // fallback 1: a job layer's own template_selection when job_target.selection is NULL
    let fallback = job_layer_sel(
        &e.owner,
        "fallback",
        Some(dept_selection("retail", "customer_service")),
    )
    .await;
    tenant_job(
        &e.owner,
        "fallback_job",
        None,
        json!([{"layer": fallback, "version": 1}]),
    )
    .await;
    let refused = write(
        db,
        &fallback,
        Kind::Procedure,
        "job_proc@1",
        Op::Add,
        procedure(
            "Job proc",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["prose on the job layer"]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "invalid_row"));
    write(
        db,
        &fallback,
        Kind::Procedure,
        "job_proc@1",
        Op::Add,
        procedure(
            "Job proc",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await
    .expect("fallback template_selection validates the job layer");

    // fallback 2: stored job_target.selection drives the fold when the job layer has no template_selection
    let stored = job_layer_sel(&e.owner, "stored", None).await;
    tenant_job(
        &e.owner,
        "stored_job",
        Some(dept_selection("retail", "customer_service")),
        json!([{"layer": stored, "version": 1}]),
    )
    .await;
    let refused = write(
        db,
        &stored,
        Kind::Procedure,
        "job_proc@1",
        Op::Add,
        procedure(
            "Job proc",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["prose from stored selection"]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "invalid_row"));
    write(
        db,
        &stored,
        Kind::Procedure,
        "job_proc@1",
        Op::Add,
        procedure(
            "Job proc",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await
    .expect("stored job_target.selection validates the job layer");

    // fail closed: a job layer with neither a stored selection nor a template_selection
    let noselect = job_layer_sel(&e.owner, "noselect", None).await;
    tenant_job(
        &e.owner,
        "noselect_job",
        None,
        json!([{"layer": noselect, "version": 1}]),
    )
    .await;
    let refused = write(
        db,
        &noselect,
        Kind::Procedure,
        "job_proc@1",
        Op::Add,
        procedure(
            "Job proc",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "validation_selection_underivable"));

    // a base_dept archetype no department extends validates its own row stand-alone (not fail closed)
    let orphan = base_dept_layer(&e.owner, "orphan").await;
    write(
        db,
        &orphan,
        Kind::Procedure,
        "orphan@1",
        Op::Add,
        procedure(
            "Orphan",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await
    .expect("an orphan base_dept archetype validates its own row");

    // an unparseable stored selection is skipped per candidate, never poisoning unrelated writes
    let broken = job_layer_sel(&e.owner, "broken", None).await;
    tenant_job(
        &e.owner,
        "broken_job",
        Some(json!({"industry": "retail", "departments": "not-a-list"})),
        json!([{"layer": broken, "version": 1}]),
    )
    .await;
    let refused = write(
        db,
        &broken,
        Kind::Procedure,
        "job_proc@1",
        Op::Add,
        procedure(
            "Job proc",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "validation_selection_underivable"));
    // an unparseable template_selection is skipped the same way
    let broken_tpl = job_layer_sel(
        &e.owner,
        "broken_tpl",
        Some(json!({"industry": "retail", "departments": "not-a-list"})),
    )
    .await;
    let refused = write(
        db,
        &broken_tpl,
        Kind::Procedure,
        "job_proc@1",
        Op::Add,
        procedure(
            "Job proc",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "validation_selection_underivable"));
    // unrelated procedure writes on a folded layer still succeed (a bad selection does not poison them)
    write(
        db,
        &cs,
        Kind::Procedure,
        "order_status@1",
        Op::Add,
        procedure(
            "Order status",
            json!([proc_step(1, "order", "order.read")]),
            json!([]),
        ),
    )
    .await
    .expect("an unparseable stored selection does not poison an unrelated write");

    // fail closed: unreadable fold inputs (a malformed profile definition row) are validation_incomplete
    sqlx::query("INSERT INTO layer (key, scope, family) VALUES ('base', 'base', 'base')")
        .execute(&e.owner)
        .await
        .expect("base layer");
    insert_current_row(
        &e.owner,
        "base",
        Kind::Profile,
        "broken_profile",
        Op::Add,
        json!({}),
    )
    .await;
    let refused = write(
        db,
        &cs,
        Kind::Procedure,
        "order_status@1",
        Op::Add,
        procedure(
            "Order status",
            json!([proc_step(1, "order", "order.read")]),
            json!([]),
        ),
    )
    .await;
    assert_eq!(refusal(refused), (422, "validation_incomplete"));
}

#[tokio::test]
async fn procedure_tombstone_removal_is_accepted() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;

    // a legacy runnable row with prose criteria (owner SQL fixture): the tombstone removes the effective
    // procedure entirely (after fold no fields), so it is accepted without criteria validation
    insert_current_row(
        &e.owner,
        &cs,
        Kind::Procedure,
        "legacy@1",
        Op::Add,
        json!({
            "label": "Legacy",
            "steps": [proc_step(1, "order", "order.read")],
            "success_criteria": ["the order was read"]
        }),
    )
    .await;

    let tomb = write(
        db,
        &cs,
        Kind::Procedure,
        "legacy@1",
        Op::Tombstone,
        json!({}),
    )
    .await
    .expect("tombstone that removes the effective procedure accepted");
    assert_eq!((tomb.rev, tomb.op.as_str()), (2, "tombstone"));
    assert!(tomb.is_current);
    assert!(
        effective_procedure(db, "retail", "customer_service", "legacy@1")
            .await
            .is_none(),
        "the effective procedure is gone"
    );

    // a tombstone on an orphan base_dept archetype (no derived selection folds it) removes the layer's own
    // row stand-alone, like a tombstone that removes the effective procedure
    let orphan = base_dept_layer(&e.owner, "orphan_tomb").await;
    insert_current_row(
        &e.owner,
        &orphan,
        Kind::Procedure,
        "orphan_legacy@1",
        Op::Add,
        json!({
            "label": "Legacy",
            "steps": [proc_step(1, "order", "order.read")],
            "success_criteria": ["the order was read"]
        }),
    )
    .await;
    let tomb = write(
        db,
        &orphan,
        Kind::Procedure,
        "orphan_legacy@1",
        Op::Tombstone,
        json!({}),
    )
    .await
    .expect("tombstone on an orphan base_dept archetype removes it");
    assert_eq!((tomb.rev, tomb.op.as_str()), (2, "tombstone"));

    // a tombstone on a NON-base_dept layer no derived selection folds is still refused (fail closed):
    // validation cannot prove the removal removes the effective procedure
    let noselect = job_layer_sel(&e.owner, "orphan_tomb_job", None).await;
    insert_current_row(
        &e.owner,
        &noselect,
        Kind::Procedure,
        "legacy@1",
        Op::Add,
        json!({
            "label": "Legacy",
            "steps": [proc_step(1, "order", "order.read")],
            "success_criteria": ["the order was read"]
        }),
    )
    .await;
    let refused = write(
        db,
        &noselect,
        Kind::Procedure,
        "legacy@1",
        Op::Tombstone,
        json!({}),
    )
    .await;
    assert_eq!(refusal(refused), (422, "validation_selection_underivable"));
}

#[tokio::test]
async fn procedure_tombstone_that_leaves_a_non_runnable_stub_is_refused() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let bd = base_dept_layer(&e.owner, "customer_service").await;
    let cs = dept_layer_ext(
        &e.owner,
        "retail",
        "customer_service",
        Some("customer_service"),
    )
    .await;

    // production shape: lower layer holds the typed steps, higher layer overrides with a label-only patch
    write(
        db,
        &bd,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Add,
        procedure(
            "Complaint intake",
            json!([
                proc_step(1, "complaint", "case.create"),
                proc_step(2, "handover", "case.create")
            ]),
            json!(["complaint", "handover"]),
        ),
    )
    .await
    .expect("lower layer add");
    // upper override patch rev1 then rev2: after a lower-layer tombstone, rev > 1 re-creates the entry from its
    // own fields (apply_overlay: patch with no entry below at rev > 1 acts as the add)
    write(
        db,
        &cs,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Patch,
        json!({"label": "Complaint intake"}),
    )
    .await
    .expect("upper patch rev1");
    let patched = write(
        db,
        &cs,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Patch,
        json!({"label": "Complaint intake v2"}),
    )
    .await
    .expect("upper patch rev2");
    assert_eq!(patched.rev, 2);
    assert_eq!(
        effective_step_names(db, "complaint_intake@1").await,
        ["complaint", "handover"]
    );

    // tombstoning the lower layer would let the upper patch rev2 re-create a non-runnable stub (typed steps
    // silently dropped) -> 422 invalid_row field steps, no tombstone written
    let ((status, code), extra) = detailed(
        write(
            db,
            &bd,
            Kind::Procedure,
            "complaint_intake@1",
            Op::Tombstone,
            json!({}),
        )
        .await,
    );
    assert_eq!((status, code), (422, "invalid_row"));
    assert_eq!(extra["errors"][0]["field"], json!("steps"));
    let msg = extra["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("tombstone"), "{msg}");
    assert!(msg.contains("non-runnable"), "{msg}");
    assert_eq!(
        effective_step_names(db, "complaint_intake@1").await,
        ["complaint", "handover"],
        "the refused tombstone left the effective procedure runnable"
    );

    // upper patch at rev 1 only: after a lower tombstone it has no entry to extend and no rev > 1 -> patch_missing
    // fold error -> 422 validation_incomplete (never 201 while the head compile for that selection is broken)
    write(
        db,
        &bd,
        Kind::Procedure,
        "upper_rev1@1",
        Op::Add,
        procedure(
            "Upper rev1",
            json!([proc_step(1, "notify", "channel.send")]),
            json!(["notify"]),
        ),
    )
    .await
    .expect("lower layer add for the rev1 case");
    write(
        db,
        &cs,
        Kind::Procedure,
        "upper_rev1@1",
        Op::Patch,
        json!({"label": "Upper rev1"}),
    )
    .await
    .expect("upper patch rev1");
    let (status, code, message) = refusal_message(
        write(
            db,
            &bd,
            Kind::Procedure,
            "upper_rev1@1",
            Op::Tombstone,
            json!({}),
        )
        .await,
    );
    assert_eq!((status, code), (422, "validation_incomplete"));
    assert!(message.contains("effective fold failed"), "{message}");
    assert!(message.contains("upper_rev1@1"), "{message}");

    // neither lower-layer row was tombstoned
    let mut tx = reader(db).await;
    let l = layers::layer_by_key(&mut tx, &bd).await.expect("layer");
    assert_eq!(
        rows::revisions(&mut tx, l.id, Kind::Procedure, "complaint_intake@1")
            .await
            .expect("revisions")
            .len(),
        1
    );
    assert_eq!(
        rows::revisions(&mut tx, l.id, Kind::Procedure, "upper_rev1@1")
            .await
            .expect("revisions")
            .len(),
        1
    );
    drop(tx);

    // a legitimate removal is still accepted: tombstoning the upper layer removes the effective procedure
    // (lower add + upper tombstone -> after fold no fields)
    let tomb = write(
        db,
        &cs,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Tombstone,
        json!({}),
    )
    .await
    .expect("upper-layer tombstone that removes the effective procedure accepted");
    assert_eq!(tomb.op.as_str(), "tombstone");
    assert!(
        effective_procedure(db, "retail", "customer_service", "complaint_intake@1")
            .await
            .is_none(),
        "the effective procedure is gone"
    );
}

#[tokio::test]
async fn procedure_add_without_steps_or_criteria_is_still_validated() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    // an add defines the row: a label-only add on a non-base_dept layer no selection folds still fails closed
    let noselect = job_layer_sel(&e.owner, "orphan_add_job", None).await;
    let refused = write(
        db,
        &noselect,
        Kind::Procedure,
        "label_only@1",
        Op::Add,
        json!({"label": "Label only"}),
    )
    .await;
    assert_eq!(refusal(refused), (422, "validation_selection_underivable"));

    // an orphan base_dept archetype validates its own row stand-alone: a label-only add is a legacy
    // non-runnable row (no steps -> grandfathered, no criteria to check) and is accepted
    let orphan = base_dept_layer(&e.owner, "orphan_add").await;
    write(
        db,
        &orphan,
        Kind::Procedure,
        "label_only@1",
        Op::Add,
        json!({"label": "Label only"}),
    )
    .await
    .expect("label-only add on an orphan base_dept archetype is accepted stand-alone");

    // on a folded layer the same label-only add is accepted (no steps -> non-runnable; no criteria to check)
    let dept = dept_layer(&e.owner, "retail", "customer_service").await;
    write(
        db,
        &dept,
        Kind::Procedure,
        "label_only@1",
        Op::Add,
        json!({"label": "Label only"}),
    )
    .await
    .expect("label-only add on a folded layer is accepted");
}
