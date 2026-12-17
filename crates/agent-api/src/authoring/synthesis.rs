//! Slice S4 — platform material reads, job proposal synthesis with per-field provenance.
//!
//! [`draft_proposal`] is deterministic platform-material synthesis: it resolves the industry/department candidate
//! (slice S3's [`classify`](super::classify::classify), falling back to the tenant profile when the tenant has no
//! usable generator provider), reads the department's required knowledge kinds from the pinned template fold and the
//! tenant's pinnable published platform packs from `platform_pack`, and stores an open `create_job` proposal with
//! every suggestion marked `platform_default` or `tenant_evidence`. The assistant never writes job configuration:
//! accepting a proposal calls the ordinary D54 handlers (see `routes/authoring/synthesis.rs`).
use agent_model::compile::{Selection, SelectionDimensions};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::store;
use super::types::*;
use crate::error::{ApiError, ApiResult};
use crate::knowledge::kinds;
use crate::platform::templates::{self, TemplatePin};
use crate::release::bundle::SelectionOptions;
use crate::release::compile::db_options;
use crate::state::AppState;
use crate::tenancy::TenantCtx;

/// The tenant's company profile as the synthesis reads it (D124/D132).
struct TenantProfile {
    industry: String,
    departments: Vec<String>,
    region: Option<String>,
    languages: Vec<String>,
}

async fn read_profile(c: &mut PgConnection, tenant: Uuid) -> ApiResult<TenantProfile> {
    let row: (String, Vec<String>, Option<String>, Vec<String>) = sqlx::query_as(
        "SELECT industry, departments, region, languages FROM tenants WHERE id = $1",
    )
    .bind(tenant)
    .fetch_optional(&mut *c)
    .await?
    .ok_or_else(|| ApiError::Missing("tenant_not_found", format!("no tenant {tenant}")))?;
    Ok(TenantProfile {
        industry: row.0,
        departments: row.1,
        region: row.2,
        languages: row.3,
    })
}

/// The chosen industry/department pair, with where it came from.
struct Chosen {
    industry: String,
    /// The department layer key (`industry_dept/<industry>/<dept>`).
    department: String,
    evidence: Vec<Evidence>,
    from_profile_industry: bool,
    from_profile_department: bool,
}

fn normalize_industry(raw: &str) -> String {
    let s = raw.trim();
    s.strip_prefix("industry/").unwrap_or(s).to_string()
}

fn normalize_department(industry: &str, raw: &str) -> String {
    let s = raw.trim();
    if s.starts_with("industry_dept/") {
        s.to_string()
    } else {
        agent_model::compile::department_key(industry, s)
    }
}

fn valid_pair(options: &SelectionOptions, industry: &str, department: &str) -> bool {
    options
        .industries
        .iter()
        .any(|i| i.key.as_str() == industry)
        && options
            .departments
            .iter()
            .any(|d| d.key.as_str() == department && d.industry.as_deref() == Some(industry))
}

/// The tenant profile's industry and its first department (stored profile department, else the first option
/// department of that industry) when both are valid platform options.
fn profile_fallback(options: &SelectionOptions, profile: &TenantProfile) -> Option<Chosen> {
    let industry = normalize_industry(&profile.industry);
    if industry.is_empty() || industry == "unassigned" {
        return None;
    }
    if !options
        .industries
        .iter()
        .any(|i| i.key.as_str() == industry.as_str())
    {
        return None;
    }
    let stored: Option<String> = profile
        .departments
        .iter()
        .find(|d| {
            options.departments.iter().any(|o| {
                o.key.as_str() == d.as_str() && o.industry.as_deref() == Some(industry.as_str())
            })
        })
        .cloned();
    let from_profile_department = stored.is_some();
    let department = stored.or_else(|| {
        options
            .departments
            .iter()
            .find(|o| o.industry.as_deref() == Some(industry.as_str()))
            .map(|o| o.key.clone())
    })?;
    let evidence = vec![
        Evidence {
            kind: "tenant_profile".into(),
            quote: format!("industry={industry}"),
            source: Some("tenants".into()),
        },
        Evidence {
            kind: "layer_key".into(),
            quote: department.clone(),
            source: Some("layer".into()),
        },
    ];
    Some(Chosen {
        industry,
        department,
        evidence,
        from_profile_industry: true,
        from_profile_department,
    })
}

fn is_fallback_error(e: &ApiError) -> bool {
    match e {
        ApiError::Conflict(..) | ApiError::Unavailable(..) => true,
        ApiError::Detailed { status, .. } => {
            *status == StatusCode::CONFLICT || *status == StatusCode::SERVICE_UNAVAILABLE
        }
        _ => false,
    }
}

/// The normalised `(industry, department layer key)` of a raw industry/department pair.
fn normalize_pair(industry: &str, department: &str) -> (String, String) {
    let industry = normalize_industry(industry);
    let department = normalize_department(&industry, department);
    (industry, department)
}

/// A chosen pair built from a normalised, platform-validated industry/department with the given evidence.
/// `None` when the pair is not a valid platform option.
fn chosen_pair(
    options: &SelectionOptions,
    profile: &TenantProfile,
    industry: &str,
    department: &str,
    evidence: Vec<Evidence>,
) -> Option<Chosen> {
    if !valid_pair(options, industry, department) {
        return None;
    }
    let from_profile_industry = normalize_industry(&profile.industry).as_str() == industry;
    let from_profile_department = profile.departments.iter().any(|d| d.as_str() == department);
    Some(Chosen {
        industry: industry.to_string(),
        department: department.to_string(),
        evidence,
        from_profile_industry,
        from_profile_department,
    })
}

/// Evidence for an admin-picked industry/department the classifier did not return.
fn preferred_evidence(industry: &str, department: &str) -> Vec<Evidence> {
    vec![
        Evidence {
            kind: "layer_key".into(),
            quote: format!("industry/{industry}"),
            source: Some("layer".into()),
        },
        Evidence {
            kind: "layer_key".into(),
            quote: department.to_string(),
            source: Some("layer".into()),
        },
        Evidence {
            kind: "request".into(),
            quote: format!("admin picked industry={industry} department={department}"),
            source: None,
        },
    ]
}

#[allow(clippy::too_many_arguments)]
async fn choose_candidate(
    db: &PgPool,
    st: &AppState,
    t: &TenantCtx,
    session_id: Uuid,
    request: &str,
    artifacts: &[AuthoringArtifact],
    preferred: Option<(&str, &str)>,
    options: &SelectionOptions,
    profile: &TenantProfile,
) -> ApiResult<Chosen> {
    let no_candidate = || {
        ApiError::Unprocessable(
            "no_candidate",
            "No industry and department of the platform matches this company.".into(),
        )
    };
    // The admin's pick wins: matching a classifier candidate keeps that candidate's evidence; a
    // preference the classifier did not return (or could not be classified) is validated against
    // the platform options directly and carries admin-pick evidence.
    let preferred = preferred.map(|(industry, department)| normalize_pair(industry, department));
    match super::classify::classify(
        db,
        st,
        t.tenant,
        session_id,
        &t.caller.sub,
        request,
        artifacts,
    )
    .await
    {
        Ok(candidates) => {
            if let Some((pref_industry, pref_department)) = &preferred {
                if let Some(c) = candidates.iter().find(|c| {
                    let (industry, department) = normalize_pair(&c.industry, &c.department);
                    industry.as_str() == pref_industry.as_str()
                        && department.as_str() == pref_department.as_str()
                }) && let Some(chosen) = chosen_pair(
                    options,
                    profile,
                    pref_industry,
                    pref_department,
                    c.evidence.clone(),
                ) {
                    return Ok(chosen);
                }
                if let Some(chosen) = chosen_pair(
                    options,
                    profile,
                    pref_industry,
                    pref_department,
                    preferred_evidence(pref_industry, pref_department),
                ) {
                    return Ok(chosen);
                }
            }
            for c in candidates {
                let (industry, department) = normalize_pair(&c.industry, &c.department);
                if let Some(chosen) =
                    chosen_pair(options, profile, &industry, &department, c.evidence)
                {
                    return Ok(chosen);
                }
            }
            profile_fallback(options, profile).ok_or_else(no_candidate)
        }
        Err(e) if is_fallback_error(&e) => {
            if let Some((pref_industry, pref_department)) = &preferred
                && let Some(chosen) = chosen_pair(
                    options,
                    profile,
                    pref_industry,
                    pref_department,
                    preferred_evidence(pref_industry, pref_department),
                )
            {
                return Ok(chosen);
            }
            profile_fallback(options, profile).ok_or(e)
        }
        Err(e) => Err(e),
    }
}

/// What the newest tagged template for the selection offers as defaults.
struct TemplateDefault {
    selection: Selection,
    /// `layer@vN` of the resolved template, when one resolved.
    template: Option<String>,
}

/// Resolve the newest tagged template whose default selection has the chosen industry and department; absent one,
/// a selection holding only the pair (the options still supply profile/region).
async fn template_default(
    c: &mut PgConnection,
    industry: &str,
    department: &str,
) -> ApiResult<TemplateDefault> {
    let tags: Vec<(String, i32)> = sqlx::query_as(
        "SELECT layer, version FROM job_template_tag \
          WHERE status = 'tagged' AND retired_at IS NULL AND industry = $1 \
          ORDER BY CASE WHEN layer LIKE 'job/%' THEN 0 WHEN layer = $2 THEN 1 ELSE 2 END, version DESC",
    )
    .bind(industry)
    .bind(department)
    .fetch_all(&mut *c)
    .await?;
    for (layer, version) in tags {
        if let Ok(res) = templates::resolve_template(&mut *c, &layer, version).await {
            let sel = res.default_selection;
            if sel.industry.as_str() == industry
                && sel.departments.iter().any(|d| d.as_str() == department)
            {
                return Ok(TemplateDefault {
                    selection: sel,
                    template: Some(format!("{layer}@v{version}")),
                });
            }
        }
    }
    Ok(TemplateDefault {
        selection: Selection {
            industry: industry.to_string(),
            departments: vec![department.to_string()],
            ..Selection::default()
        },
        template: None,
    })
}

/// The business profile the proposal starts with: the template default's when the platform still offers it, else
/// the first profile of the industry, else the first industry-less profile.
fn pick_profile(
    options: &SelectionOptions,
    industry: &str,
    template: Option<&Selection>,
) -> Option<String> {
    if let Some(p) = template.and_then(|s| s.profile.clone())
        && options
            .profiles
            .iter()
            .any(|x| x.key.as_str() == p.as_str())
    {
        return Some(p);
    }
    options
        .profiles
        .iter()
        .find(|p| p.industry.as_deref() == Some(industry))
        .or_else(|| options.profiles.iter().find(|p| p.industry.is_none()))
        .map(|p| p.key.clone())
}

/// The department's required knowledge kinds and template pack pins, folded from the newest tagged hierarchy layers
/// (`base`, `industry/<i>`, the department, and its `base_dept/<a>` archetype when it extends one) with the same
/// `knowledge::kinds::template_seeds` fold a job's kinds are materialised from.
async fn department_knowledge(
    c: &mut PgConnection,
    industry: &str,
    department: &str,
    selection: &Selection,
) -> ApiResult<Vec<kinds::KindSeed>> {
    let latest = templates::latest_tags(&mut *c).await?;
    let extends: Option<String> =
        sqlx::query_as::<_, (Option<String>,)>("SELECT extends FROM layer WHERE key = $1")
            .bind(department)
            .fetch_optional(&mut *c)
            .await?
            .and_then(|r| r.0);
    let mut families = vec![
        "base".to_string(),
        format!("industry/{industry}"),
        department.to_string(),
    ];
    if let Some(a) = extends.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        let family = format!("base_dept/{a}");
        if !families.contains(&family) {
            families.push(family);
        }
    }
    let mut pins: Vec<TemplatePin> = Vec::new();
    for family in families {
        if let Some(version) = latest.get(&family) {
            pins.push(TemplatePin {
                layer: family,
                version: *version,
            });
        }
    }
    if pins.is_empty() {
        return Ok(Vec::new());
    }
    let mut seeds = kinds::template_seeds(&mut *c, &pins, Some(selection), None).await?;
    seeds.sort_by(|a, b| {
        (a.stage.as_str(), a.kind.as_str()).cmp(&(b.stage.as_str(), b.kind.as_str()))
    });
    Ok(seeds)
}

/// The tenant's pinnable platform packs from the local cache: listed, readable, not excluded, classified
/// `published`. No strata call is made; a cold cache yields none.
async fn pinnable_packs(c: &mut PgConnection) -> ApiResult<Vec<(String, i32)>> {
    let cache = kinds::cached_packs(&mut *c).await?;
    Ok(cache
        .into_iter()
        .filter(|p| {
            p.listed
                && p.unreadable_at.is_none()
                && p.excluded_by.is_none()
                && p.state.as_deref() == Some("published")
        })
        .map(|p| (p.pack_key, p.version))
        .collect())
}

fn suggestion(
    field: String,
    value: Value,
    source: &str,
    evidence: Vec<Evidence>,
    confidence: f32,
) -> Suggestion {
    Suggestion {
        field,
        value,
        source: source.to_string(),
        evidence,
        confidence,
    }
}

/// Draft a `create_job` proposal for `session` from the platform's own material (deterministic; no LLM call).
///
/// The candidate comes from slice S3's classifier, falling back to the tenant profile (industry + its first valid
/// department) when classification has no candidate or the tenant has no usable generator provider. When the
/// admin supplied a `preferred` `(industry, department)` pick, that pair is chosen instead whenever it is a valid
/// platform option (keeping the matching classifier candidate's evidence). Every suggestion is marked
/// `platform_default` or `tenant_evidence`; the proposal is stored open with `job_id` NULL.
pub async fn draft_proposal(
    db: &PgPool,
    st: &AppState,
    t: &TenantCtx,
    session: &AuthoringSession,
    request: &str,
    artifacts: &[AuthoringArtifact],
    preferred: Option<(&str, &str)>,
) -> ApiResult<AuthoringProposal> {
    // 1. the company profile and the platform's selection options (short read transaction)
    let (profile, options) = {
        let mut tx = t.begin(db).await?;
        let profile = read_profile(&mut tx, t.tenant).await?;
        let options = db_options(&mut tx).await?;
        tx.commit().await?;
        (profile, options)
    };
    // 2. the industry/department candidate (classify may call the tenant provider; no transaction open)
    let chosen = choose_candidate(
        db, st, t, session.id, request, artifacts, preferred, &options, &profile,
    )
    .await?;
    let artifact_evidence = super::ingest::evidence_from_artifacts(artifacts);
    // 3. platform material + proposal insert (no network inside the transaction)
    let mut tx = t.begin(db).await?;
    let tpl = template_default(&mut tx, &chosen.industry, &chosen.department).await?;
    let profile_opt = pick_profile(&options, &chosen.industry, Some(&tpl.selection));
    let areas: Vec<String> = tpl
        .selection
        .areas
        .iter()
        .filter(|a| {
            options.areas.iter().any(|o| {
                o.key.as_str() == a.as_str()
                    && o.industry_dept.as_deref() == Some(chosen.department.as_str())
            })
        })
        .cloned()
        .collect();
    let channel: Vec<String> = tpl
        .selection
        .dimensions
        .channel
        .iter()
        .filter(|ch| {
            options
                .dimensions
                .channel
                .values
                .iter()
                .any(|v| v.key.as_str() == ch.as_str())
        })
        .cloned()
        .collect();
    let tenant_region = profile
        .region
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .filter(|r| {
            options
                .dimensions
                .region
                .values
                .iter()
                .any(|v| v.key.as_str() == *r)
        })
        .map(str::to_string);
    let template_region = tpl
        .selection
        .region
        .as_deref()
        .filter(|r| {
            options
                .dimensions
                .region
                .values
                .iter()
                .any(|v| v.key.as_str() == *r)
        })
        .map(str::to_string);
    let region_from_tenant = tenant_region.is_some();
    let region = tenant_region.or(template_region);
    let selection = Selection {
        profile: profile_opt.clone(),
        industry: chosen.industry.clone(),
        departments: vec![chosen.department.clone()],
        areas: areas.clone(),
        dimensions: SelectionDimensions {
            channel: channel.clone(),
        },
        region: region.clone(),
    };
    let seeds =
        department_knowledge(&mut tx, &chosen.industry, &chosen.department, &selection).await?;
    let packs = pinnable_packs(&mut tx).await?;
    let waived = store::waived_question_ids(&mut tx, session.id).await?;

    let template_ev = tpl.template.as_ref().map(|tag| Evidence {
        kind: "template_tag".into(),
        quote: tag.clone(),
        source: Some("template".into()),
    });
    let has_tenant_evidence = !artifact_evidence.is_empty()
        || chosen.evidence.iter().any(|e| {
            matches!(
                e.kind.as_str(),
                "passage" | "request" | "tenant_profile" | "artifact"
            )
        })
        || chosen.from_profile_industry
        || chosen.from_profile_department;

    let mut suggestions: Vec<Suggestion> = Vec::new();

    // selection fields
    let mut profile_ev: Vec<Evidence> = Vec::new();
    if let Some(p) = &profile_opt {
        profile_ev.push(Evidence {
            kind: "profile".into(),
            quote: p.clone(),
            source: Some("platform".into()),
        });
    }
    if let Some(e) = &template_ev {
        profile_ev.push(e.clone());
    }
    suggestions.push(suggestion(
        "selection.profile".into(),
        json!(profile_opt.clone()),
        SOURCE_PLATFORM_DEFAULT,
        profile_ev,
        if profile_opt.is_some() { 0.9 } else { 0.5 },
    ));

    let mut ind_ev = vec![Evidence {
        kind: "layer_key".into(),
        quote: format!("industry/{}", chosen.industry),
        source: Some("layer".into()),
    }];
    if chosen.from_profile_industry {
        ind_ev.push(Evidence {
            kind: "tenant_profile".into(),
            quote: format!("industry={}", profile.industry),
            source: Some("tenants".into()),
        });
    }
    for e in chosen.evidence.iter().chain(artifact_evidence.iter()) {
        if !ind_ev.contains(e) {
            ind_ev.push(e.clone());
        }
    }
    let ind_source = if has_tenant_evidence {
        SOURCE_TENANT_EVIDENCE
    } else {
        SOURCE_PLATFORM_DEFAULT
    };
    suggestions.push(suggestion(
        "selection.industry".into(),
        json!(chosen.industry.clone()),
        ind_source,
        ind_ev,
        0.9,
    ));

    let mut dept_ev = vec![Evidence {
        kind: "layer_key".into(),
        quote: chosen.department.clone(),
        source: Some("layer".into()),
    }];
    if chosen.from_profile_department {
        dept_ev.push(Evidence {
            kind: "tenant_profile".into(),
            quote: format!("departments includes {}", chosen.department),
            source: Some("tenants".into()),
        });
    }
    for e in chosen.evidence.iter().chain(artifact_evidence.iter()) {
        if !dept_ev.contains(e) {
            dept_ev.push(e.clone());
        }
    }
    suggestions.push(suggestion(
        "selection.departments".into(),
        json!([chosen.department.clone()]),
        ind_source,
        dept_ev,
        0.9,
    ));

    let mut areas_ev: Vec<Evidence> = template_ev.iter().cloned().collect();
    for a in &areas {
        areas_ev.push(Evidence {
            kind: "option".into(),
            quote: a.clone(),
            source: Some("selection_options".into()),
        });
    }
    suggestions.push(suggestion(
        "selection.areas".into(),
        json!(areas.clone()),
        SOURCE_PLATFORM_DEFAULT,
        areas_ev,
        0.8,
    ));

    let mut channel_ev: Vec<Evidence> = template_ev.iter().cloned().collect();
    for ch in &channel {
        channel_ev.push(Evidence {
            kind: "option".into(),
            quote: ch.clone(),
            source: Some("selection_options".into()),
        });
    }
    suggestions.push(suggestion(
        "selection.dimensions.channel".into(),
        json!(channel.clone()),
        SOURCE_PLATFORM_DEFAULT,
        channel_ev,
        0.8,
    ));

    let region_ev: Vec<Evidence> = if region_from_tenant {
        vec![Evidence {
            kind: "tenant_profile".into(),
            quote: format!("region={}", profile.region.as_deref().unwrap_or("")),
            source: Some("tenants".into()),
        }]
    } else {
        template_ev.iter().cloned().collect()
    };
    suggestions.push(suggestion(
        "selection.region".into(),
        json!(region.clone()),
        if region_from_tenant {
            SOURCE_TENANT_EVIDENCE
        } else {
            SOURCE_PLATFORM_DEFAULT
        },
        region_ev,
        0.8,
    ));

    suggestions.push(suggestion(
        "selection.languages".into(),
        json!(profile.languages.clone()),
        SOURCE_TENANT_EVIDENCE,
        vec![Evidence {
            kind: "tenant_profile".into(),
            quote: format!("languages={}", profile.languages.join(",")),
            source: Some("tenants".into()),
        }],
        0.8,
    ));

    // department knowledge kinds (the template fold) with their template pack pins
    for seed in &seeds {
        let mut ev = vec![Evidence {
            kind: "knowledge_kind".into(),
            quote: format!("{}|{}", seed.stage, seed.kind),
            source: Some("template_fold".into()),
        }];
        for pin in &seed.packs {
            ev.push(Evidence {
                kind: "platform_pack".into(),
                quote: pin.clone(),
                source: Some("template_pack".into()),
            });
        }
        suggestions.push(suggestion(
            format!("knowledge_kind.{}.{}", seed.stage, seed.kind),
            json!({
                "required": seed.required,
                "tenant_data": seed.tenant_data,
                "packs": seed.packs.clone(),
                "description": seed.description.clone(),
            }),
            SOURCE_PLATFORM_DEFAULT,
            ev,
            if seed.required { 0.9 } else { 0.7 },
        ));
    }

    // the tenant's pinnable published platform packs
    for (key, version) in packs {
        let pin = format!("{key}@{version}");
        suggestions.push(suggestion(
            format!("platform_pack.{pin}"),
            json!({"key": key.clone(), "version": version, "pin": pin.clone()}),
            SOURCE_PLATFORM_DEFAULT,
            vec![Evidence {
                kind: "platform_pack".into(),
                quote: pin,
                source: Some("platform_pack".into()),
            }],
            0.8,
        ));
    }

    let selection_json =
        serde_json::to_value(&selection).map_err(|e| ApiError::Internal(e.into()))?;
    let payload = json!({
        "selection": selection_json,
        "suggestions": suggestions,
        "waived_question_ids": waived,
    });
    let proposal = store::insert_proposal(
        &mut tx,
        session.id,
        None,
        "create_job",
        "jobs",
        "J1",
        "",
        &payload,
    )
    .await?;
    store::touch_session(&mut tx, session.id).await?;
    tx.commit().await?;
    Ok(proposal)
}
