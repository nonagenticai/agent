//! Slice S4 — platform material reads, job proposal synthesis with per-field provenance.
//!
//! [`draft_proposal`] is deterministic platform-material synthesis: it resolves the industry/department candidate
//! (slice S3's [`classify`](super::classify::classify), falling back to the tenant profile when the tenant has no
//! usable generator provider), reads the department's required knowledge kinds from the pinned template fold and the
//! tenant's pinnable published platform packs from `platform_pack`, and stores an open `create_job` proposal with
//! every suggestion marked `platform_default` or `tenant_evidence`. The assistant never writes job configuration:
//! accepting a proposal calls the ordinary D54 handlers (see `routes/authoring/synthesis.rs`).
use agent_model::compile::{Selection, SelectionDimensions};
use chrono::SecondsFormat;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::store;
use super::types::*;
use crate::error::{ApiError, ApiResult};
use crate::knowledge::{kinds, stores};
use crate::platform::db::profiles::{self as db_profiles, ProfileEntry};
use crate::platform::db::vocab::{self as db_vocab, AxisRuleRow};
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

pub(crate) fn valid_pair(options: &SelectionOptions, industry: &str, department: &str) -> bool {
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

/// Whether a classifier error means "the tenant has no usable generator provider" so synthesis falls back
/// to the tenant profile. Only `409 generator_provider_missing` qualifies: an unavailable (503) or malformed
/// answer from a bound provider propagates rather than silently switching to the profile.
fn is_fallback_error(e: &ApiError) -> bool {
    e.code() == "generator_provider_missing"
}

/// The normalised `(industry, department layer key)` of a raw industry/department pair.
pub(crate) fn normalize_pair(industry: &str, department: &str) -> (String, String) {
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
    let leaf = department.rsplit('/').next().unwrap_or(department);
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
            quote: format!("admin picked industry={industry} department={leaf}"),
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
    // The admin's pick wins: a valid platform pair is chosen directly, without calling the classifier at all,
    // and carries admin-pick evidence (`preferred_evidence`). An invalid preference falls through to the
    // classifier and profile fallback as before.
    let preferred = preferred.map(|(industry, department)| normalize_pair(industry, department));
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

/// The active tenant job a draft targets (`target_job`), with its own pinned template stack.
struct TargetJob {
    id: Uuid,
    key: String,
    label: String,
    pins: Vec<TemplatePin>,
    template_layer: Option<String>,
    template_version: Option<i32>,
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
        match templates::resolve_template(&mut *c, &layer, version).await {
            Ok(res) => {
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
            Err(ApiError::Missing("template_not_found", _))
            | Err(ApiError::Conflict("template_not_tagged", _)) => {}
            Err(e) => return Err(e),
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

/// The defaults an existing job's own pinned template offers (RH2): its template pointer when it has
/// one and that pinned template names the chosen pair, else the pair itself with no template tag. Later
/// tags of the template never leak into a job pinned to an older version.
async fn template_default_pinned(
    c: &mut PgConnection,
    job: &TargetJob,
    industry: &str,
    department: &str,
) -> ApiResult<TemplateDefault> {
    if let (Some(layer), Some(version)) = (&job.template_layer, job.template_version) {
        match templates::resolve_template(&mut *c, layer, version).await {
            Ok(res) => {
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
            Err(ApiError::Missing("template_not_found", _))
            | Err(ApiError::Conflict("template_not_tagged", _)) => {}
            Err(e) => return Err(e),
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

/// The department's required knowledge kinds and template pack pins, folded from the pinned hierarchy layers
/// (`base`, `industry/<i>`, its `base_dept/<a>` archetype when it extends one, and the department — the compile's
/// fold order), with the same `knowledge::kinds::template_seeds` fold a job's kinds are materialised from. A
/// selected region's sub-layer (`…/region/<r>`) rides its parent family's tag and is applied by the fold (D111);
/// it is never a pin of its own.
///
/// `job_pins: Some` is an existing job's own `jobs.pins` (RH2): the job's pinned versions win for every family it
/// pins, so a kind added by a later platform tag is never proposed for a job pinned to an older version. A family
/// the job does not pin (e.g. a department newly added to its selection) completes from the newest tag, exactly as
/// the accept's `complete_pins` will pin it.
async fn department_knowledge(
    c: &mut PgConnection,
    industry: &str,
    department: &str,
    selection: &Selection,
    job: Option<&crate::design::JobRef>,
    job_pins: Option<&[TemplatePin]>,
) -> ApiResult<Vec<kinds::KindSeed>> {
    let latest = templates::latest_tags(&mut *c).await?;
    let pinned: std::collections::HashMap<&str, i32> = job_pins
        .map(|pins| pins.iter().map(|p| (p.layer.as_str(), p.version)).collect())
        .unwrap_or_default();
    let extends: Option<String> =
        sqlx::query_as::<_, (Option<String>,)>("SELECT extends FROM layer WHERE key = $1")
            .bind(department)
            .fetch_optional(&mut *c)
            .await?
            .and_then(|r| r.0);
    // the compile's fold order: base → industry → the archetype's base_dept layer → the department
    let mut family_keys = vec!["base".to_string(), format!("industry/{industry}")];
    if let Some(a) = extends.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        let family = format!("base_dept/{a}");
        if !family_keys.contains(&family) {
            family_keys.push(family);
        }
    }
    family_keys.push(department.to_string());
    let mut pins: Vec<TemplatePin> = Vec::new();
    for family in family_keys {
        let version = match job_pins {
            Some(_) => pinned
                .get(family.as_str())
                .copied()
                .or_else(|| latest.get(&family).copied()),
            None => latest.get(&family).copied(),
        };
        if let Some(version) = version {
            pins.push(TemplatePin {
                layer: family,
                version,
            });
        }
    }
    if pins.is_empty() {
        return Ok(Vec::new());
    }
    let mut seeds = kinds::template_seeds(&mut *c, &pins, Some(selection), job).await?;
    seeds.sort_by(|a, b| {
        (a.stage.as_str(), a.kind.as_str()).cmp(&(b.stage.as_str(), b.kind.as_str()))
    });
    Ok(seeds)
}

/// The tenant's pinnable platform packs from the local cache: listed, readable, not excluded, classified
/// `published`, ranked by (key, version) and capped at 50 like `read_knowledge` (RL8: payloads stay bounded).
/// No strata call is made; a cold cache yields none.
async fn pinnable_packs(c: &mut PgConnection) -> ApiResult<Vec<(String, i32)>> {
    let cache = kinds::cached_packs(&mut *c).await?;
    let mut packs: Vec<(String, i32)> = cache
        .into_iter()
        .filter(|p| {
            p.listed
                && p.unreadable_at.is_none()
                && p.excluded_by.is_none()
                && p.state.as_deref() == Some("published")
        })
        .map(|p| (p.pack_key, p.version))
        .collect();
    packs.sort_by(|a, b| (a.0.as_str(), a.1).cmp(&(b.0.as_str(), b.1)));
    packs.truncate(50);
    Ok(packs)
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

/// The create-style defaults for the chosen industry/department: the template default's profile when the platform
/// still offers it, the template's areas filtered to the department's valid options, its channel filtered to the
/// channel vocabulary, and the region from the tenant profile (when valid) else the template default.
struct PairDefaults {
    profile: Option<String>,
    areas: Vec<String>,
    channel: Vec<String>,
    region: Option<String>,
}

fn pair_defaults(
    options: &SelectionOptions,
    profile: &TenantProfile,
    chosen: &Chosen,
    tpl: &TemplateDefault,
) -> PairDefaults {
    let profile_opt = pick_profile(options, &chosen.industry, Some(&tpl.selection));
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
    PairDefaults {
        profile: profile_opt,
        areas,
        channel,
        region: tenant_region.or(template_region),
    }
}

/// Deterministic business-model axis suggestions from the platform's published profiles and axis rules: the profile
/// entry matching the selection's profile key (else the chosen industry's profile); every axis in that profile's
/// selection becomes an `axis.<axis>` suggestion, with each fired rule's evidence (`Condition::eval`).
fn axis_suggestions(
    profiles: &[ProfileEntry],
    rules: &[AxisRuleRow],
    selection_profile: Option<&str>,
    industry: &str,
) -> Vec<Suggestion> {
    let entry = selection_profile
        .and_then(|key| profiles.iter().find(|p| p.key == key))
        .or_else(|| {
            profiles
                .iter()
                .find(|p| p.fields.industry.as_deref() == Some(industry))
        });
    let Some(entry) = entry else {
        return Vec::new();
    };
    let axis_profile = entry.fields.axis_profile();
    let mut fired: Vec<Evidence> = Vec::new();
    for rule in rules {
        let Ok(condition) =
            serde_json::from_value::<agent_model::axis::Condition>(rule.condition.clone())
        else {
            continue;
        };
        if condition.eval(&axis_profile) {
            fired.push(Evidence {
                kind: "axis_rule".into(),
                quote: format!(
                    "{} ({}): {}",
                    rule.key,
                    rule.layer_key,
                    condition.describe()
                ),
                source: Some("axis_rule".into()),
            });
        }
    }
    let mut out = Vec::new();
    for (axis, values) in &entry.fields.selection {
        let mut ev = vec![Evidence {
            kind: "profile".into(),
            quote: entry.key.clone(),
            source: Some(entry.layer_key.clone()),
        }];
        ev.extend(fired.iter().cloned());
        out.push(suggestion(
            format!("axis.{axis}"),
            json!(values.clone()),
            SOURCE_PLATFORM_DEFAULT,
            ev,
            0.8,
        ));
    }
    out
}

/// The full suggestion list of a selection proposal (shared by the create and existing-job paths): the selection
/// fields with their provenance, the department's knowledge kinds with their template pack pins, the tenant's
/// pinnable platform packs, and the axis-rule suggestions. `added_department` adds the
/// `selection.departments.added` suggestion for an existing job the chosen department is newly proposed to.
#[allow(clippy::too_many_arguments)]
fn selection_suggestions(
    chosen: &Chosen,
    profile: &TenantProfile,
    tpl: &TemplateDefault,
    artifact_evidence: &[Evidence],
    selection: &Selection,
    seeds: &[kinds::KindSeed],
    packs: &[(String, i32)],
    axis_suggestions: Vec<Suggestion>,
    added_department: bool,
) -> Vec<Suggestion> {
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
    let ind_source = if has_tenant_evidence {
        SOURCE_TENANT_EVIDENCE
    } else {
        SOURCE_PLATFORM_DEFAULT
    };

    let mut suggestions: Vec<Suggestion> = Vec::new();

    // selection.profile
    let mut profile_ev: Vec<Evidence> = Vec::new();
    if let Some(p) = &selection.profile {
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
        json!(selection.profile.clone()),
        SOURCE_PLATFORM_DEFAULT,
        profile_ev,
        if selection.profile.is_some() {
            0.9
        } else {
            0.5
        },
    ));

    // selection.industry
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
    suggestions.push(suggestion(
        "selection.industry".into(),
        json!(chosen.industry.clone()),
        ind_source,
        ind_ev,
        0.9,
    ));

    // selection.departments (+ the newly added department for an existing job)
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
        json!(selection.departments.clone()),
        ind_source,
        dept_ev.clone(),
        0.9,
    ));
    if added_department {
        suggestions.push(suggestion(
            "selection.departments.added".into(),
            json!(chosen.department.clone()),
            ind_source,
            dept_ev,
            0.9,
        ));
    }

    // selection.areas
    let mut areas_ev: Vec<Evidence> = template_ev.iter().cloned().collect();
    for a in &selection.areas {
        areas_ev.push(Evidence {
            kind: "option".into(),
            quote: a.clone(),
            source: Some("selection_options".into()),
        });
    }
    suggestions.push(suggestion(
        "selection.areas".into(),
        json!(selection.areas.clone()),
        SOURCE_PLATFORM_DEFAULT,
        areas_ev,
        0.8,
    ));

    // selection.dimensions.channel
    let mut channel_ev: Vec<Evidence> = template_ev.iter().cloned().collect();
    for ch in &selection.dimensions.channel {
        channel_ev.push(Evidence {
            kind: "option".into(),
            quote: ch.clone(),
            source: Some("selection_options".into()),
        });
    }
    suggestions.push(suggestion(
        "selection.dimensions.channel".into(),
        json!(selection.dimensions.channel.clone()),
        SOURCE_PLATFORM_DEFAULT,
        channel_ev,
        0.8,
    ));

    // selection.region
    let region_from_tenant = selection
        .region
        .as_deref()
        .is_some_and(|r| profile.region.as_deref().map(str::trim) == Some(r));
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
        json!(selection.region.clone()),
        if region_from_tenant {
            SOURCE_TENANT_EVIDENCE
        } else {
            SOURCE_PLATFORM_DEFAULT
        },
        region_ev,
        0.8,
    ));

    // selection.languages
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
    for seed in seeds {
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
            json!({"key": key.to_string(), "version": *version, "pin": pin.clone()}),
            SOURCE_PLATFORM_DEFAULT,
            vec![Evidence {
                kind: "platform_pack".into(),
                quote: pin,
                source: Some("platform_pack".into()),
            }],
            0.8,
        ));
    }

    suggestions.extend(axis_suggestions);
    suggestions
}

/// Whether an existing job's knowledge-kind row needs a binding proposal for `seed`: a missing row, a required kind
/// without the store (or packs) that satisfies it, or any unbound row a template pack pin can fill.
fn seed_needs_binding(seed: &kinds::KindSeed, row: Option<&kinds::KindRow>) -> bool {
    match row {
        None => true,
        Some(row) => {
            let unbound = row.store_path.is_none() && row.packs.is_empty();
            (seed.required
                && row.store_path.is_none()
                && (seed.tenant_data || row.packs.is_empty()))
                || (unbound && !seed.packs.is_empty())
        }
    }
}

/// Draft a proposal for `session` from the platform's own material (deterministic; no LLM call).
///
/// The candidate comes from slice S3's classifier, falling back to the tenant profile (industry + its first valid
/// department) when classification has no candidate or the tenant has no usable generator provider. When the
/// admin supplied a `preferred` `(industry, department)` pick that is a valid platform option, that pair is chosen
/// directly (admin-pick evidence) and the classifier is not called at all.
///
/// `target_job: None` drafts one `create_job` proposal (stored open with `job_id` NULL). `target_job: Some(key)`
/// drafts a `selection` proposal for that active tenant job (proposed selection, current selection, suggestions)
/// followed by up to three `knowledge_kind` proposals for knowledge kinds of the proposed selection that are not
/// bound yet. Every suggestion is marked `platform_default` or `tenant_evidence`.
#[allow(clippy::too_many_arguments)]
pub async fn draft_proposal(
    db: &PgPool,
    st: &AppState,
    t: &TenantCtx,
    session: &AuthoringSession,
    request: &str,
    artifacts: &[AuthoringArtifact],
    preferred: Option<(&str, &str)>,
    target_job: Option<&str>,
) -> ApiResult<Vec<AuthoringProposal>> {
    draft_proposal_inner(
        db, st, t, session, request, artifacts, preferred, target_job, None,
    )
    .await
}

/// Like [`draft_proposal`], but checks the session's turn lease inside the proposal-insert write
/// transaction: a lease taken over since the caller claimed it is `409 turn_lost` and nothing is written.
#[allow(clippy::too_many_arguments)]
pub async fn draft_proposal_for_turn(
    db: &PgPool,
    st: &AppState,
    t: &TenantCtx,
    session: &AuthoringSession,
    request: &str,
    artifacts: &[AuthoringArtifact],
    preferred: Option<(&str, &str)>,
    target_job: Option<&str>,
    turn_token: Uuid,
) -> ApiResult<Vec<AuthoringProposal>> {
    draft_proposal_inner(
        db,
        st,
        t,
        session,
        request,
        artifacts,
        preferred,
        target_job,
        Some(turn_token),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn draft_proposal_inner(
    db: &PgPool,
    st: &AppState,
    t: &TenantCtx,
    session: &AuthoringSession,
    request: &str,
    artifacts: &[AuthoringArtifact],
    preferred: Option<(&str, &str)>,
    target_job: Option<&str>,
    turn_token: Option<Uuid>,
) -> ApiResult<Vec<AuthoringProposal>> {
    // 1. the company profile and the platform's selection options (short read transaction)
    let (profile, options) = {
        let mut tx = t.begin(db).await?;
        let profile = read_profile(&mut tx, t.tenant).await?;
        let options = db_options(&mut tx).await?;
        tx.commit().await?;
        (profile, options)
    };
    // 1b. an existing job, when named (short tenant-scoped read; before any classifier call)
    let target: Option<TargetJob> = match target_job {
        Some(key) => {
            let mut tx = t.begin(db).await?;
            #[allow(clippy::type_complexity)]
            let row: Option<(
                Uuid,
                String,
                String,
                Value,
                Option<String>,
                Option<i32>,
            )> = sqlx::query_as(
                "SELECT id, key, label, pins, template_layer, template_version \
                       FROM jobs WHERE key = $1 AND status <> 'archived'",
            )
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            let (id, key, label, pins_raw, template_layer, template_version) =
                row.ok_or_else(|| {
                    ApiError::Unprocessable("unknown_job", "No active job with that key.".into())
                })?;
            let pins: Vec<TemplatePin> = serde_json::from_value(pins_raw).map_err(|e| {
                ApiError::Internal(anyhow::anyhow!("jobs.pins of {key} is unreadable: {e}"))
            })?;
            Some(TargetJob {
                id,
                key,
                label,
                pins,
                template_layer,
                template_version,
            })
        }
        None => None,
    };
    // 2. the industry/department candidate (classify may call the tenant provider; no transaction open)
    let chosen = choose_candidate(
        db, st, t, session.id, request, artifacts, preferred, &options, &profile,
    )
    .await?;
    let artifact_evidence = super::ingest::evidence_from_artifacts(artifacts);
    // 3. platform material + proposal insert(s) (no network inside the transaction)
    let mut tx = t.begin(db).await?;
    if let Some(token) = turn_token {
        store::touch_turn(&mut tx, session.id, token).await?;
    }
    let tpl = match &target {
        None => template_default(&mut tx, &chosen.industry, &chosen.department).await?,
        Some(job) => {
            template_default_pinned(&mut tx, job, &chosen.industry, &chosen.department).await?
        }
    };
    let defaults = pair_defaults(&options, &profile, &chosen, &tpl);
    let create_selection = Selection {
        profile: defaults.profile.clone(),
        industry: chosen.industry.clone(),
        departments: vec![chosen.department.clone()],
        areas: defaults.areas.clone(),
        dimensions: SelectionDimensions {
            channel: defaults.channel.clone(),
        },
        region: defaults.region.clone(),
    };
    let profiles = db_profiles::profiles(&mut tx).await?;
    let rules = db_vocab::axis_rules(&mut tx).await?;
    let packs = pinnable_packs(&mut tx).await?;
    let waived = store::waived_question_ids(&mut tx, session.id).await?;

    let proposals: Vec<AuthoringProposal> = match target {
        None => {
            let seeds = department_knowledge(
                &mut tx,
                &chosen.industry,
                &chosen.department,
                &create_selection,
                None,
                None,
            )
            .await?;
            let axis = axis_suggestions(
                &profiles,
                &rules,
                create_selection.profile.as_deref(),
                &chosen.industry,
            );
            let suggestions = selection_suggestions(
                &chosen,
                &profile,
                &tpl,
                &artifact_evidence,
                &create_selection,
                &seeds,
                &packs,
                axis,
                false,
            );
            let selection_json = serde_json::to_value(&create_selection)
                .map_err(|e| ApiError::Internal(e.into()))?;
            let payload = json!({
                "selection": selection_json,
                "suggestions": suggestions,
                "waived_question_ids": waived.clone(),
            });
            let existing_open = store::list_proposals(&mut tx, session.id).await?;
            let duplicate = existing_open.iter().any(|p| {
                p.kind == "create_job"
                    && p.state == "open"
                    && p.payload.get("selection").is_some_and(|sel| {
                        sel.get("industry").and_then(Value::as_str)
                            == Some(chosen.industry.as_str())
                            && sel
                                .get("departments")
                                .and_then(Value::as_array)
                                .is_some_and(|ds| {
                                    ds.iter()
                                        .any(|d| d.as_str() == Some(chosen.department.as_str()))
                                })
                    })
            });
            if duplicate {
                Vec::new()
            } else {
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
                vec![proposal]
            }
        }
        Some(job) => {
            let job_id = job.id;
            let job_key = job.key;
            let job_label = job.label;
            let job_pins = job.pins;
            let raw: Option<(Option<Value>, Option<chrono::DateTime<chrono::Utc>>)> =
                sqlx::query_as("SELECT selection, updated_at FROM job_target WHERE job_id = $1")
                    .bind(job_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let (raw_selection, expected_updated_at) = match raw {
                Some((sel, Some(at))) => {
                    (sel, json!(at.to_rfc3339_opts(SecondsFormat::AutoSi, true)))
                }
                // a row exists but has never been written (created by the job-creation hook)
                Some((sel, None)) => (sel, json!({"present": true, "at": null})),
                // no row at draft time: a row appearing since is an intervening selection change
                None => (None, Value::Null),
            };
            let current = match raw_selection {
                Some(v) => crate::design::read::selection_of_value(&v)
                    .map_err(|e| ApiError::Internal(e.into()))?,
                None => Selection::default(),
            };
            let same_industry = current.industry == chosen.industry;
            let selection = if same_industry {
                let profile_opt = current
                    .profile
                    .clone()
                    .filter(|p| {
                        options
                            .profiles
                            .iter()
                            .any(|x| x.key.as_str() == p.as_str())
                    })
                    .or_else(|| defaults.profile.clone());
                let mut departments: Vec<String> = Vec::new();
                for d in current
                    .departments
                    .iter()
                    .cloned()
                    .chain(std::iter::once(chosen.department.clone()))
                {
                    if !departments.contains(&d) {
                        departments.push(d);
                    }
                }
                let valid_areas: Vec<String> = current
                    .areas
                    .iter()
                    .filter(|a| {
                        options.areas.iter().any(|o| {
                            o.key.as_str() == a.as_str()
                                && o.industry_dept
                                    .as_deref()
                                    .is_some_and(|d| departments.iter().any(|pd| pd == d))
                        })
                    })
                    .cloned()
                    .collect();
                let areas = if valid_areas.is_empty() {
                    defaults.areas.clone()
                } else {
                    valid_areas
                };
                let valid_channel: Vec<String> = current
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
                let channel = if valid_channel.is_empty() {
                    defaults.channel.clone()
                } else {
                    valid_channel
                };
                let region = current
                    .region
                    .clone()
                    .filter(|r| {
                        options
                            .dimensions
                            .region
                            .values
                            .iter()
                            .any(|v| v.key.as_str() == r.as_str())
                    })
                    .or_else(|| defaults.region.clone());
                Selection {
                    profile: profile_opt,
                    industry: chosen.industry.clone(),
                    departments,
                    areas,
                    dimensions: SelectionDimensions { channel },
                    region,
                }
            } else {
                create_selection
            };
            let department_added = !current.departments.contains(&chosen.department);
            let job_ref = crate::design::JobRef {
                id: job_id,
                key: job_key.clone(),
            };
            let seeds = department_knowledge(
                &mut tx,
                &chosen.industry,
                &chosen.department,
                &selection,
                Some(&job_ref),
                Some(&job_pins),
            )
            .await?;
            let axis = axis_suggestions(
                &profiles,
                &rules,
                selection.profile.as_deref(),
                &chosen.industry,
            );
            let suggestions = selection_suggestions(
                &chosen,
                &profile,
                &tpl,
                &artifact_evidence,
                &selection,
                &seeds,
                &packs,
                axis,
                department_added,
            );
            let selection_json =
                serde_json::to_value(&selection).map_err(|e| ApiError::Internal(e.into()))?;
            let current_json =
                serde_json::to_value(&current).map_err(|e| ApiError::Internal(e.into()))?;
            let payload = json!({
                "selection": selection_json,
                "suggestions": suggestions,
                "waived_question_ids": waived.clone(),
                "job_key": job_key.clone(),
                "job_label": job_label.clone(),
                "current_selection": current_json,
                // RM1: the draft-time baseline the accept's optimistic check compares against
                "expected_updated_at": expected_updated_at.clone(),
            });
            let existing_open = store::list_proposals(&mut tx, session.id).await?;
            let mut out: Vec<AuthoringProposal> = Vec::new();
            let duplicate_selection = existing_open.iter().any(|p| {
                p.kind == "selection"
                    && p.state == "open"
                    && p.job_id == Some(job_id)
                    && p.payload.get("selection") == Some(&selection_json)
            });
            if !duplicate_selection {
                let selection_proposal = store::insert_proposal(
                    &mut tx,
                    session.id,
                    Some(job_id),
                    "selection",
                    "release",
                    "J14",
                    "selection",
                    &payload,
                )
                .await?;
                out.push(selection_proposal);
            }

            // the session's leaf store path (for tenant-data kinds); None until the session has an uploaded file
            // (or when its store is not a leaf of the tenant's tree)
            let leaf_path: Option<String> = match session.leaf_store_id {
                Some(id) => {
                    let all = stores::all(&mut tx).await?;
                    if all.iter().any(|s| s.id == id && s.is_leaf()) {
                        let path = stores::path_of(&all, id).join("/");
                        if path.is_empty() { None } else { Some(path) }
                    } else {
                        None
                    }
                }
                None => None,
            };
            let rows = kinds::rows(&mut tx, job_id).await?;
            let mut kind_proposals = 0usize;
            for seed in &seeds {
                if kind_proposals >= 3 {
                    break;
                }
                // RM8: only an actionable binding is drafted — non-empty template packs, or a tenant-data
                // kind bound to the session's leaf store
                let has_binding = if seed.tenant_data {
                    leaf_path.is_some()
                } else {
                    !seed.packs.is_empty()
                };
                if !has_binding {
                    continue;
                }
                let row = rows
                    .iter()
                    .find(|r| r.stage == seed.stage && r.kind == seed.kind);
                if !seed_needs_binding(seed, row) {
                    continue;
                }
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
                let store_value = if seed.tenant_data {
                    json!(leaf_path.clone())
                } else {
                    Value::Null
                };
                let kind_suggestion = suggestion(
                    format!("knowledge_kind.{}.{}", seed.stage, seed.kind),
                    json!({
                        "stage": seed.stage.clone(),
                        "kind": seed.kind.clone(),
                        "required": seed.required,
                        "tenant_data": seed.tenant_data,
                        "packs": seed.packs.clone(),
                        "store": store_value,
                        "description": seed.description.clone(),
                    }),
                    SOURCE_PLATFORM_DEFAULT,
                    ev,
                    if seed.required { 0.9 } else { 0.7 },
                );
                let mut payload = json!({
                    "stage": seed.stage.clone(),
                    "kind": seed.kind.clone(),
                    "suggestions": [kind_suggestion],
                    "waived_question_ids": waived.clone(),
                    "job_key": job_key.clone(),
                    "job_label": job_label.clone(),
                });
                if !seed.packs.is_empty() {
                    payload["packs"] = json!(seed.packs.clone());
                }
                if seed.tenant_data
                    && let Some(path) = &leaf_path
                {
                    payload["store"] = json!(path.clone());
                }
                let target_kind = format!("{}|{}", seed.stage, seed.kind);
                let duplicate = existing_open.iter().any(|p| {
                    p.kind == "knowledge_kind"
                        && p.state == "open"
                        && p.job_id == Some(job_id)
                        && p.target_kind == target_kind
                });
                if duplicate {
                    // an open proposal for this kind already covers the slot; a duplicate does
                    // not count against the per-draft cap on NEW proposals
                    continue;
                }
                let proposal = store::insert_proposal(
                    &mut tx,
                    session.id,
                    Some(job_id),
                    "knowledge_kind",
                    "knowledge",
                    "J10",
                    &target_kind,
                    &payload,
                )
                .await?;
                out.push(proposal);
                kind_proposals += 1;
            }
            // E2: one journey_draft proposal (appended after selection + knowledge kinds, so proposals[0]
            // stays the selection). Skipped when the session already has an open journey_draft for the job.
            let open_journey: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM authoring_proposal \
                  WHERE session_id = $1 AND job_id = $2 AND kind = 'journey_draft' AND state = 'open' \
                  ORDER BY created_at, id LIMIT 1",
            )
            .bind(session.id)
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?;
            if open_journey.is_none() {
                // the generator needs a department of the job's current selection: the chosen leaf only
                // when the job already selects it, else empty
                let journey_department = if current.departments.contains(&chosen.department) {
                    chosen
                        .department
                        .rsplit('/')
                        .next()
                        .unwrap_or(chosen.department.as_str())
                        .to_string()
                } else {
                    String::new()
                };
                let mut parts: Vec<String> = Vec::new();
                if !request.trim().is_empty() {
                    parts.push(request.trim().to_string());
                }
                // Document-derived quotes (passages/artifacts) are untrusted: keep them out of the
                // generator instruction text (the stored evidence payload still carries them).
                for ev in chosen
                    .evidence
                    .iter()
                    .chain(artifact_evidence.iter())
                    .filter(|ev| ev.kind != "passage" && ev.kind != "artifact")
                    .take(6)
                {
                    let quote = crate::authoring::session::truncate_chars(ev.quote.trim(), 200);
                    if !quote.is_empty() {
                        parts.push(format!("{}: {}", ev.kind, quote));
                    }
                }
                let description =
                    crate::authoring::session::truncate_chars(&parts.join("\n"), 4000);
                let journey_evidence: Vec<Evidence> = chosen
                    .evidence
                    .iter()
                    .cloned()
                    .chain(artifact_evidence.iter().cloned())
                    .collect();
                let journey_payload = json!({
                    "job_key": job_key.clone(),
                    "job_label": job_label.clone(),
                    "department": journey_department,
                    "description": description,
                    "evidence": journey_evidence,
                    "waived_question_ids": waived.clone(),
                });
                let proposal = store::insert_proposal(
                    &mut tx,
                    session.id,
                    Some(job_id),
                    "journey_draft",
                    "journey",
                    "J4",
                    "activity",
                    &journey_payload,
                )
                .await?;
                out.push(proposal);
            }
            out
        }
    };
    store::touch_session(&mut tx, session.id).await?;
    tx.commit().await?;
    Ok(proposals)
}
