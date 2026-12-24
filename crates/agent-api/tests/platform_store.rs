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

/// A `base_dept/<department>` layer; its key.
async fn base_dept_layer(owner: &PgPool, dept: &str) -> String {
    let key = format!("base_dept/{dept}");
    sqlx::query(
        "INSERT INTO layer (key, scope, department, family) VALUES ($1, 'base_dept', $2, $1)",
    )
    .bind(&key)
    .bind(dept)
    .execute(owner)
    .await
    .expect("insert a base_dept layer");
    key
}

/// An `industry_dept/<industry>/<dept>` layer extending the archetype `<archetype>`; its key.
async fn arch_dept_layer(owner: &PgPool, industry: &str, dept: &str, archetype: &str) -> String {
    let key = format!("industry_dept/{industry}/{dept}");
    sqlx::query(
        "INSERT INTO layer (key, scope, industry, department, family, extends) \
         VALUES ($1, 'industry_dept', $2, $3, $1, $4)",
    )
    .bind(&key)
    .bind(industry)
    .bind(dept)
    .bind(archetype)
    .execute(owner)
    .await
    .expect("insert an extending industry_dept layer");
    key
}

/// A `base_dept/<department>/region/<region>` sub-layer; its key.
async fn base_dept_region_layer(owner: &PgPool, dept: &str, region: &str) -> String {
    let parent = format!("base_dept/{dept}");
    let key = format!("{parent}/region/{region}");
    sqlx::query(
        "INSERT INTO layer (key, scope, department, region, family) \
         VALUES ($1, 'base_dept', $2, $3, $4)",
    )
    .bind(&key)
    .bind(dept)
    .bind(region)
    .bind(&parent)
    .execute(owner)
    .await
    .expect("insert a base_dept region sub-layer");
    key
}

/// An `industry_dept/<industry>/<dept>/region/<region>` sub-layer; its key.
async fn industry_dept_region_layer(
    owner: &PgPool,
    industry: &str,
    dept: &str,
    region: &str,
) -> String {
    let parent = format!("industry_dept/{industry}/{dept}");
    let key = format!("{parent}/region/{region}");
    sqlx::query(
        "INSERT INTO layer (key, scope, industry, department, region, family) \
         VALUES ($1, 'industry_dept', $2, $3, $4, $5)",
    )
    .bind(&key)
    .bind(industry)
    .bind(dept)
    .bind(region)
    .bind(&parent)
    .execute(owner)
    .await
    .expect("insert an industry_dept region sub-layer");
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

/// A typed runnable `procedure` row's `success_criteria` must name its steps: prose entries the runtime's
/// `base_criteria` would drop are refused `422 invalid_row` naming the `success_criteria` field, while step-name
/// criteria and legacy bare-count prose rows are accepted. Mutation: before this check the prose criteria were
/// stored and the runtime ran the procedure with `success_criteria: []`.
#[tokio::test]
async fn typed_procedure_criteria_must_name_its_steps() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let layer = job_layer(&e.owner, "t7_criteria", None).await;
    let step = |n: u32, name: &str, op: &str, effect: &str| {
        json!({
            "step_number": n, "phase": n - 1, "name": name, "operation": op, "variant": null,
            "modality": if effect == "R" { "observe" } else { "request" }, "side_effect": effect,
            "identity_level": "2", "confirm_back": false, "gate": false, "args": {},
            "preconditions": [], "postconditions": [], "performed_by": null, "max_per_case": null,
        })
    };
    let steps = json!([
        step(1, "complaint", "case.create", "W"),
        step(2, "handover", "case.create", "W"),
    ]);
    let prose = json!([
        "every complaint is recorded as a case",
        "the person gets a reference and an expected response time",
        "the complaint is described neutrally, without judging who is at fault",
        "personal details are used only to handle the complaint",
    ]);

    let bad = write(
        db,
        &layer,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Add,
        json!({
            "label": "Complaint intake",
            "context_space": "customer_service:complaints:complaint_intake",
            "steps": steps.clone(),
            "success_criteria": prose.clone(),
            "tool_requirements": ["case.create{complaint}", "case.create{handover}"],
        }),
    )
    .await;
    assert!(
        matches!(&bad, Err(e) if e.code() == "invalid_row"),
        "{bad:?}"
    );
    let errors = extra(bad);
    assert_eq!(errors["errors"][0]["field"], "success_criteria");
    assert!(
        errors["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("every complaint"),
        "{errors:?}"
    );

    // a patch carrying the same typed steps and prose criteria is refused the same way
    let bad_patch = write(
        db,
        &layer,
        Kind::Procedure,
        "complaint_intake@1",
        Op::Patch,
        json!({"steps": steps.clone(), "success_criteria": prose}),
    )
    .await;
    assert!(
        matches!(&bad_patch, Err(e) if e.code() == "invalid_row"),
        "{bad_patch:?}"
    );
    assert_eq!(extra(bad_patch)["errors"][0]["field"], "success_criteria");

    // valid step names succeed on add and patch
    let ok = write(
        db,
        &layer,
        Kind::Procedure,
        "complaint_intake@2",
        Op::Add,
        json!({
            "label": "Complaint intake",
            "context_space": "customer_service:complaints:complaint_intake",
            "steps": steps,
            "success_criteria": ["complaint", "handover"],
            "tool_requirements": ["case.create{complaint}", "case.create{handover}"],
        }),
    )
    .await
    .expect("step-name criteria are accepted");
    assert_eq!(ok.key, "complaint_intake@2");
    write(
        db,
        &layer,
        Kind::Procedure,
        "complaint_intake@2",
        Op::Patch,
        json!({"success_criteria": ["complaint"]}),
    )
    .await
    .expect("a valid criteria patch is accepted");

    // a legacy bare-count row keeps its prose criteria untouched
    write(
        db,
        &layer,
        Kind::Procedure,
        "legacy_complaint@1",
        Op::Add,
        json!({
            "label": "Legacy complaint",
            "steps": 5,
            "success_criteria": ["every complaint is recorded as a case"],
        }),
    )
    .await
    .expect("a legacy bare-count row keeps prose criteria");
}

/// A partial `patch` that carries only `success_criteria` is validated against the EFFECTIVE procedure fields:
/// over an inherited typed-step row (base_dept add + industry_dept patch) and over the layer's own typed-step row,
/// prose criteria is `422 invalid_row` naming `success_criteria` and valid step names are accepted. Mutation:
/// validating only the raw request fields let `{"success_criteria":[prose]}` through and left a typed runnable
/// procedure with `success_criteria: []`. A legacy bare-count row still accepts an unrelated partial patch.
#[tokio::test]
async fn partial_procedure_patch_validates_effective_fields() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let step = |n: u32, name: &str, op: &str, effect: &str| {
        json!({
            "step_number": n, "phase": n - 1, "name": name, "operation": op, "variant": null,
            "modality": if effect == "R" { "observe" } else { "request" }, "side_effect": effect,
            "identity_level": "2", "confirm_back": false, "gate": false, "args": {},
            "preconditions": [], "postconditions": [], "performed_by": null, "max_per_case": null,
        })
    };
    let steps = json!([
        step(1, "complaint", "case.create", "W"),
        step(2, "handover", "case.create", "W"),
    ]);
    let prose = json!([
        "every complaint is recorded as a case",
        "the person gets a reference and an expected response time",
    ]);
    let tool_requirements = json!(["case.create{complaint}", "case.create{handover}"]);

    // inherited: base_dept adds the typed procedure, industry_dept (extending its archetype) patches it
    let base = base_dept_layer(&e.owner, "t7_arch").await;
    let dept = arch_dept_layer(&e.owner, "t7ind", "t7dept", "t7_arch").await;
    write(
        db,
        &base,
        Kind::Procedure,
        "inherited_proc@1",
        Op::Add,
        json!({
            "label": "Inherited", "steps": steps.clone(),
            "success_criteria": ["complaint", "handover"], "tool_requirements": tool_requirements.clone(),
        }),
    )
    .await
    .expect("inherited typed procedure");

    // patch-only prose criteria over the inherited typed steps -> 422 naming success_criteria
    let bad = write(
        db,
        &dept,
        Kind::Procedure,
        "inherited_proc@1",
        Op::Patch,
        json!({"success_criteria": prose.clone()}),
    )
    .await;
    assert!(
        matches!(&bad, Err(e) if e.code() == "invalid_row"),
        "{bad:?}"
    );
    assert_eq!(extra(bad)["errors"][0]["field"], "success_criteria");

    // an unrelated partial patch over the valid inherited row succeeds (effective criteria still valid)
    write(
        db,
        &dept,
        Kind::Procedure,
        "inherited_proc@1",
        Op::Patch,
        json!({"label": "Inherited renamed"}),
    )
    .await
    .expect("unrelated label patch is accepted");

    // valid step names accepted on a patch over inherited typed steps
    write(
        db,
        &dept,
        Kind::Procedure,
        "inherited_proc@1",
        Op::Patch,
        json!({"success_criteria": ["handover"]}),
    )
    .await
    .expect("step-name criteria patch accepted");

    // a patch supplying typed steps and prose criteria over the inherited row is refused the same way
    let bad = write(
        db,
        &dept,
        Kind::Procedure,
        "inherited_proc@1",
        Op::Patch,
        json!({"steps": steps.clone(), "success_criteria": prose.clone()}),
    )
    .await;
    assert!(
        matches!(&bad, Err(e) if e.code() == "invalid_row"),
        "{bad:?}"
    );
    assert_eq!(extra(bad)["errors"][0]["field"], "success_criteria");

    // typed steps + valid step names accepted over the inherited row
    write(
        db,
        &dept,
        Kind::Procedure,
        "inherited_proc@1",
        Op::Patch,
        json!({"steps": steps.clone(), "success_criteria": ["complaint", "handover"]}),
    )
    .await
    .expect("steps + valid criteria patch accepted");

    // inherited legacy prose criteria: a patch supplying typed steps without fixing criteria is refused
    write(
        db,
        &base,
        Kind::Procedure,
        "legacy_proc@1",
        Op::Add,
        json!({
            "label": "Legacy", "steps": 5,
            "success_criteria": ["every complaint is recorded as a case"],
        }),
    )
    .await
    .expect("legacy bare-count row");
    let bad = write(
        db,
        &dept,
        Kind::Procedure,
        "legacy_proc@1",
        Op::Patch,
        json!({"steps": steps.clone()}),
    )
    .await;
    assert!(
        matches!(&bad, Err(e) if e.code() == "invalid_row"),
        "{bad:?}"
    );
    assert_eq!(extra(bad)["errors"][0]["field"], "success_criteria");
    write(
        db,
        &dept,
        Kind::Procedure,
        "legacy_proc@1",
        Op::Patch,
        json!({"steps": steps.clone(), "success_criteria": ["complaint", "handover"]}),
    )
    .await
    .expect("steps + valid criteria accepted over legacy prose criteria");

    // own-row patch: job layer adds a typed procedure, then patches only its criteria
    let own = job_layer(&e.owner, "t7_owncrit", None).await;
    write(
        db,
        &own,
        Kind::Procedure,
        "own_proc@1",
        Op::Add,
        json!({
            "label": "Own", "steps": steps.clone(),
            "success_criteria": ["complaint", "handover"], "tool_requirements": tool_requirements,
        }),
    )
    .await
    .expect("own typed procedure");
    let bad = write(
        db,
        &own,
        Kind::Procedure,
        "own_proc@1",
        Op::Patch,
        json!({"success_criteria": prose.clone()}),
    )
    .await;
    assert!(
        matches!(&bad, Err(e) if e.code() == "invalid_row"),
        "{bad:?}"
    );
    assert_eq!(extra(bad)["errors"][0]["field"], "success_criteria");
    write(
        db,
        &own,
        Kind::Procedure,
        "own_proc@1",
        Op::Patch,
        json!({"label": "Own renamed"}),
    )
    .await
    .expect("unrelated label patch on an own row is accepted");
    write(
        db,
        &own,
        Kind::Procedure,
        "own_proc@1",
        Op::Patch,
        json!({"success_criteria": ["complaint"]}),
    )
    .await
    .expect("step-name criteria patch on an own row is accepted");
    let bad = write(
        db,
        &own,
        Kind::Procedure,
        "own_proc@1",
        Op::Patch,
        json!({"steps": steps.clone(), "success_criteria": prose}),
    )
    .await;
    assert!(
        matches!(&bad, Err(e) if e.code() == "invalid_row"),
        "{bad:?}"
    );
    assert_eq!(extra(bad)["errors"][0]["field"], "success_criteria");
    write(
        db,
        &own,
        Kind::Procedure,
        "own_proc@1",
        Op::Patch,
        json!({"steps": steps, "success_criteria": ["complaint", "handover"]}),
    )
    .await
    .expect("steps + valid criteria patch on an own row is accepted");

    // a legacy bare-count row accepts an unrelated partial patch in the inheriting layer
    write(
        db,
        &base,
        Kind::Procedure,
        "legacy_label@1",
        Op::Add,
        json!({
            "label": "Legacy label", "steps": 5,
            "success_criteria": ["every complaint is recorded as a case"],
        }),
    )
    .await
    .expect("legacy bare-count row for a label patch");
    write(
        db,
        &dept,
        Kind::Procedure,
        "legacy_label@1",
        Op::Patch,
        json!({"label": "Legacy label renamed"}),
    )
    .await
    .expect("an unrelated partial patch on a legacy bare-count row is accepted");
}

/// The effective-fields chain follows `compile::fold_order` for region sub-layers: a region sub-layer write sees
/// the base_dept archetype before the parent department, and a non-region department patch sees the base_dept
/// archetype's same-region child's typed steps. Mutation: omitting those inherited rows let a patch-only prose
/// success_criteria through at the region sub-layer and over a base-dept region child's typed steps.
#[tokio::test]
async fn region_and_inherited_patches_validate_with_fold_order() {
    let e = common::env_bare().await;
    let db = &e.state.db;
    let step = |n: u32, name: &str, op: &str, effect: &str| {
        json!({
            "step_number": n, "phase": n - 1, "name": name, "operation": op, "variant": null,
            "modality": if effect == "R" { "observe" } else { "request" }, "side_effect": effect,
            "identity_level": "2", "confirm_back": false, "gate": false, "args": {},
            "preconditions": [], "postconditions": [], "performed_by": null, "max_per_case": null,
        })
    };
    let steps = json!([
        step(1, "complaint", "case.create", "W"),
        step(2, "handover", "case.create", "W"),
    ]);
    let prose = json!(["every complaint is recorded as a case"]);
    let tool_requirements = json!(["case.create{complaint}", "case.create{handover}"]);

    // region sub-layer of a department extending a typed base_dept archetype
    let base = base_dept_layer(&e.owner, "t7_regarch").await;
    let _dept = arch_dept_layer(&e.owner, "t7regind", "t7regdept", "t7_regarch").await;
    let region = industry_dept_region_layer(&e.owner, "t7regind", "t7regdept", "nl").await;
    write(
        db,
        &base,
        Kind::Procedure,
        "region_proc@1",
        Op::Add,
        json!({
            "label": "Region procedure", "steps": steps.clone(),
            "success_criteria": ["complaint", "handover"],
            "tool_requirements": tool_requirements.clone(),
        }),
    )
    .await
    .expect("base_dept typed procedure");
    let bad = write(
        db,
        &region,
        Kind::Procedure,
        "region_proc@1",
        Op::Patch,
        json!({"success_criteria": prose.clone()}),
    )
    .await;
    assert!(
        matches!(&bad, Err(e) if e.code() == "invalid_row"),
        "{bad:?}"
    );
    assert_eq!(extra(bad)["errors"][0]["field"], "success_criteria");
    write(
        db,
        &region,
        Kind::Procedure,
        "region_proc@1",
        Op::Patch,
        json!({"success_criteria": ["handover"]}),
    )
    .await
    .expect("step-name criteria patch at the region sub-layer is accepted");

    // non-region department patch over typed steps carried by the base_dept region child
    let base2 = base_dept_layer(&e.owner, "t7_regarch2").await;
    let base2_nl = base_dept_region_layer(&e.owner, "t7_regarch2", "nl").await;
    let dept2 = arch_dept_layer(&e.owner, "t7regind", "t7regdept2", "t7_regarch2").await;
    write(
        db,
        &base2,
        Kind::Procedure,
        "region_child_proc@1",
        Op::Add,
        json!({"label": "Region child procedure", "steps": 5}),
    )
    .await
    .expect("base_dept bare-count row");
    write(
        db,
        &base2_nl,
        Kind::Procedure,
        "region_child_proc@1",
        Op::Patch,
        json!({
            "steps": steps.clone(), "success_criteria": ["complaint", "handover"],
            "tool_requirements": tool_requirements,
        }),
    )
    .await
    .expect("base_dept region child typed steps");
    let bad = write(
        db,
        &dept2,
        Kind::Procedure,
        "region_child_proc@1",
        Op::Patch,
        json!({"success_criteria": prose.clone()}),
    )
    .await;
    assert!(
        matches!(&bad, Err(e) if e.code() == "invalid_row"),
        "{bad:?}"
    );
    assert_eq!(extra(bad)["errors"][0]["field"], "success_criteria");
    write(
        db,
        &dept2,
        Kind::Procedure,
        "region_child_proc@1",
        Op::Patch,
        json!({"success_criteria": ["complaint", "handover"]}),
    )
    .await
    .expect("valid step-name criteria over the base-dept region child steps is accepted");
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
